//! Reading the rows of a table along an [`AccessPath`].
//!
//! Every read goes through [`BTree::range`] or [`BTree::get`] in the reading transaction, so it sees
//! what the transaction sees: its snapshot, its own writes, and the rules of its isolation level. A
//! serializable transaction records each range it scans, including a range that finds nothing, and
//! each row it then reads by primary key. A write into one of those ranges or rows by a concurrent
//! transaction is therefore a read-write dependency, as it is for a full scan.

use std::collections::BTreeMap;
use std::ops::Bound;

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::access_path::AccessPath;
use crate::key_codec::{decode_key_values, encode_key_values};
use crate::key_range::KeyRange;
use crate::key_space::{entries_in_range, entries_with_prefix, id_prefix, prefix_successor};
use crate::row_error::{RowError, RowResult};
use crate::row_schema::RowSchema;
use crate::value::Value;

/// The two ends of a range of keys.
type ByteRange = (Bound<Vec<u8>>, Bound<Vec<u8>>);

/// The rows of the table of `schema` that `path` covers, as `txn` sees them, in primary key order
/// and once each.
///
/// # Errors
///
/// Storage errors. A row or index entry that does not decode, an index the schema does not list,
/// and an index entry with no row are `Corrupt`.
pub(crate) fn read_path<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    schema: &RowSchema,
    path: &AccessPath,
) -> RowResult<Vec<Vec<Value>>> {
    let base_of_table = id_prefix(schema.id);
    match path {
        AccessPath::FullScan => entries_with_prefix(tree, txn, &base_of_table)?
            .iter()
            .map(|(key, value)| schema.materialize(&key[base_of_table.len()..], value))
            .collect(),
        AccessPath::PrimaryKey { ranges } => {
            let mut rows = BTreeMap::new();
            for range in ranges {
                let Some((lo, hi)) = encoded(&base_of_table, range) else {
                    continue;
                };
                for (key, value) in entries_in_range(tree, txn, as_slice(&lo), as_slice(&hi))? {
                    let pk_bytes = key[base_of_table.len()..].to_vec();
                    let row = schema.materialize(&pk_bytes, &value)?;
                    rows.insert(pk_bytes, row);
                }
            }
            Ok(rows.into_values().collect())
        }
        AccessPath::Index { index, ranges } => {
            let Some(index_def) = schema.index(index) else {
                return Err(RowError::corrupt(format!(
                    "the plan reads index `{index}`, which `{}` does not list",
                    schema.name()
                )));
            };
            let base = id_prefix(index_def.id);
            let types = index_def.key_types();
            let mut rows = BTreeMap::new();
            for range in ranges {
                let Some((lo, hi)) = encoded(&base, range) else {
                    continue;
                };
                for (key, entry_value) in entries_in_range(tree, txn, as_slice(&lo), as_slice(&hi))?
                {
                    let values_part = key.get(base.len()..).unwrap_or_default();
                    let (values, used) =
                        decode_key_values(&types, values_part).ok_or_else(|| {
                            RowError::corrupt(format!(
                                "index `{index}` has an entry that does not decode"
                            ))
                        })?;
                    let pk_bytes =
                        index_def.pk_of_entry(&values, &values_part[used..], &entry_value)?;
                    let Some(value) = tree.get(txn, &schema.row_key(&pk_bytes))? else {
                        return Err(RowError::corrupt(format!(
                            "index `{index}` has an entry with no row in `{}`",
                            schema.name()
                        )));
                    };
                    let row = schema.materialize(&pk_bytes, &value)?;
                    rows.insert(pk_bytes, row);
                }
            }
            Ok(rows.into_values().collect())
        }
    }
}

/// The byte bounds of `range` in the key space under `base`. `None` when the range is empty because
/// its start lies past every key.
fn encoded(base: &[u8], range: &KeyRange) -> Option<ByteRange> {
    let key = |values: &[Value]| {
        let mut key = base.to_vec();
        key.extend(encode_key_values(values));
        key
    };
    let lo = match &range.lo {
        Bound::Unbounded => Bound::Included(base.to_vec()),
        Bound::Included(values) => Bound::Included(key(values)),
        // Past every key that starts with the values.
        Bound::Excluded(values) => Bound::Included(prefix_successor(&key(values))?),
    };
    let hi = match &range.hi {
        Bound::Unbounded => end_of_prefix(base),
        Bound::Included(values) => end_of_prefix(&key(values)),
        Bound::Excluded(values) => Bound::Excluded(key(values)),
    };
    Some((lo, hi))
}

/// The end bound of the keys that start with `prefix`.
fn end_of_prefix(prefix: &[u8]) -> Bound<Vec<u8>> {
    match prefix_successor(prefix) {
        Some(end) => Bound::Excluded(end),
        None => Bound::Unbounded,
    }
}

fn as_slice(bound: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    bound.as_ref().map(Vec::as_slice)
}
