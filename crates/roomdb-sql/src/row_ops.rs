//! Row operations: insert, get, update, delete, scans, and an index that is filled for existing rows.
//!
//! Every operation takes a transaction, so a statement commits or rolls back with its index
//! entries. Each operation does its checks (types, NOT NULL, duplicate primary keys, duplicate
//! unique values) before it writes anything. Even so, a write can fail part way through, for
//! example with a conflict on a later key, and there are no savepoints. After any error from a
//! write, the caller must roll back the transaction.
//!
//! A serializable transaction records each range it reads, so a unique check that reads an index
//! prefix is recorded as a dependency. A snapshot or read committed transaction records no such
//! range, so two of them can each pass the check and both commit a duplicate unique value. See the
//! report on `create_index` and the tests in `row_ops_tests.rs`.

use std::ops::Bound;

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::catalog_ops;
use crate::index::Index;
use crate::key_codec::decode_key_values;
use crate::key_space::{entries_in_range, entries_with_prefix, id_prefix, prefix_successor};
use crate::row_error::{RowError, RowResult};
use crate::row_index::RowIndex;
use crate::row_schema::RowSchema;
use crate::row_writes::RowWrites;
use crate::value::Value;

/// Inserts a row into `table`. `values` has one value per column, in column order.
///
/// # Errors
///
/// - [`Error::UnknownTable`](crate::Error::UnknownTable) when the table does not exist.
/// - [`Error::ArityMismatch`](crate::Error::ArityMismatch) and
///   [`Error::TypeMismatch`](crate::Error::TypeMismatch) for a row of the wrong shape or type.
/// - [`RowError::NotNull`] for NULL in a NOT NULL or PRIMARY KEY column.
/// - [`RowError::DuplicatePrimaryKey`] when a row has the same primary key.
/// - [`RowError::DuplicateUnique`] when a UNIQUE index already has the same non-NULL values.
/// - [`RowError::InvalidValue`] for NaN, and the key and value size errors.
/// - Storage errors, including a write conflict.
pub fn insert_row<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    table: &str,
    values: &[Value],
) -> RowResult<()> {
    let schema = RowSchema::load(tree, txn, table)?;
    let row = schema.checked_row(values)?;
    let pk_bytes = schema.encode_pk(&schema.key_values(&row));
    let key = schema.row_key(&pk_bytes);
    if tree.get(txn, &key)?.is_some() {
        return Err(RowError::DuplicatePrimaryKey {
            table: table.to_owned(),
        });
    }
    let mut writes = RowWrites::new();
    for index in &schema.indexes {
        check_unique(tree, txn, index, &index.values_of(&row), None)?;
        writes.put(index.entry_key(&row, &pk_bytes), Vec::new());
    }
    writes.put(key, schema.encode_non_key(&row));
    writes.apply(tree, txn)
}

/// The row of `table` with primary key `pk` (one value per key column), as `txn` sees it.
///
/// A NULL key matches nothing, so the result is `None`.
///
/// # Errors
///
/// [`Error::UnknownTable`](crate::Error::UnknownTable), arity and type errors for the key, and
/// storage errors. A stored row that does not decode is `Corrupt`.
pub fn get_row<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    table: &str,
    pk: &[Value],
) -> RowResult<Option<Vec<Value>>> {
    let schema = RowSchema::load(tree, txn, table)?;
    let pk = schema.typed_key(pk)?;
    if pk.iter().any(Value::is_null) {
        return Ok(None);
    }
    let pk_bytes = schema.encode_pk(&pk);
    match tree.get(txn, &schema.row_key(&pk_bytes))? {
        None => Ok(None),
        Some(value) => schema.materialize(&pk_bytes, &value).map(Some),
    }
}

/// Replaces the row with primary key `pk` by `values`. The new row may have a different primary key,
/// and its index entries follow it. Returns `false` when no row has the key `pk`.
///
/// # Errors
///
/// The errors of [`insert_row`] for the new row. A new primary key that another row has is
/// [`RowError::DuplicatePrimaryKey`].
pub fn update_row<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    table: &str,
    pk: &[Value],
    values: &[Value],
) -> RowResult<bool> {
    let schema = RowSchema::load(tree, txn, table)?;
    let new_row = schema.checked_row(values)?;
    let old_pk = schema.typed_key(pk)?;
    if old_pk.iter().any(Value::is_null) {
        return Ok(false);
    }
    let old_pk_bytes = schema.encode_pk(&old_pk);
    let old_key = schema.row_key(&old_pk_bytes);
    let Some(old_value) = tree.get(txn, &old_key)? else {
        return Ok(false);
    };
    let old_row = schema.materialize(&old_pk_bytes, &old_value)?;

    let new_pk_bytes = schema.encode_pk(&schema.key_values(&new_row));
    let new_key = schema.row_key(&new_pk_bytes);
    if new_pk_bytes != old_pk_bytes && tree.get(txn, &new_key)?.is_some() {
        return Err(RowError::DuplicatePrimaryKey {
            table: table.to_owned(),
        });
    }

    let mut writes = RowWrites::new();
    for index in &schema.indexes {
        // The row's own old entry does not count as a duplicate of its new value.
        check_unique(
            tree,
            txn,
            index,
            &index.values_of(&new_row),
            Some(old_pk_bytes.as_slice()),
        )?;
        let old_entry = index.entry_key(&old_row, &old_pk_bytes);
        let new_entry = index.entry_key(&new_row, &new_pk_bytes);
        if old_entry != new_entry {
            writes.delete(old_entry);
            writes.put(new_entry, Vec::new());
        }
    }
    if new_key != old_key {
        writes.delete(old_key);
    }
    writes.put(new_key, schema.encode_non_key(&new_row));
    writes.apply(tree, txn)?;
    Ok(true)
}

/// Deletes the row with primary key `pk`, and its index entries. Returns `false` when no row has
/// the key.
///
/// # Errors
///
/// Arity and type errors for the key, and storage errors.
pub fn delete_row<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    table: &str,
    pk: &[Value],
) -> RowResult<bool> {
    let schema = RowSchema::load(tree, txn, table)?;
    let pk = schema.typed_key(pk)?;
    if pk.iter().any(Value::is_null) {
        return Ok(false);
    }
    let pk_bytes = schema.encode_pk(&pk);
    let key = schema.row_key(&pk_bytes);
    let Some(value) = tree.get(txn, &key)? else {
        return Ok(false);
    };
    let row = schema.materialize(&pk_bytes, &value)?;
    let mut writes = RowWrites::new();
    for index in &schema.indexes {
        writes.delete(index.entry_key(&row, &pk_bytes));
    }
    writes.delete(key);
    writes.apply(tree, txn)?;
    Ok(true)
}

/// Every row of `table`, in primary key order, as `txn` sees them.
///
/// The whole result is built in memory. A streaming scan is not available yet.
///
/// # Errors
///
/// [`Error::UnknownTable`](crate::Error::UnknownTable) and storage errors. A row that does not decode
/// is `Corrupt`.
pub fn scan_table<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    table: &str,
) -> RowResult<Vec<Vec<Value>>> {
    let schema = RowSchema::load(tree, txn, table)?;
    let prefix = id_prefix(schema.id);
    let entries = entries_with_prefix(tree, txn, &prefix)?;
    entries
        .iter()
        .map(|(key, value)| schema.materialize(&key[prefix.len()..], value))
        .collect()
}

/// The rows of `table` whose values in the index `index` lie between `lo` and `hi`, in index order
/// (by indexed values, then by primary key).
///
/// Each bound names the first values of the index: `Bound::Included(vec![v])` on a two-column index
/// means every row whose first column is `v`. A bound with fewer values than the index has columns
/// covers all entries with those leading values. Use `Bound::Unbounded` for an open end.
///
/// # Errors
///
/// [`Error::UnknownIndex`](crate::Error::UnknownIndex), [`Error::UnknownTable`](crate::Error::UnknownTable),
/// arity and type errors for a bound, and storage errors. An index entry with no row is `Corrupt`.
pub fn index_scan<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    table: &str,
    index: &str,
    lo: Bound<&[Value]>,
    hi: Bound<&[Value]>,
) -> RowResult<Vec<Vec<Value>>> {
    let schema = RowSchema::load(tree, txn, table)?;
    let Some(index_def) = schema.index(index) else {
        return Err(crate::error::Error::UnknownIndex {
            name: index.to_owned(),
        }
        .into());
    };
    let base = id_prefix(index_def.id);
    let start = match lo {
        Bound::Unbounded => Bound::Included(base.clone()),
        Bound::Included(values) => Bound::Included(index_def.bound_key(table, values)?),
        Bound::Excluded(values) => match prefix_successor(&index_def.bound_key(table, values)?) {
            Some(after) => Bound::Included(after),
            None => return Ok(Vec::new()),
        },
    };
    let end = match hi {
        Bound::Unbounded => upper_of_prefix(&base),
        Bound::Included(values) => upper_of_prefix(&index_def.bound_key(table, values)?),
        Bound::Excluded(values) => Bound::Excluded(index_def.bound_key(table, values)?),
    };
    let start_slice = start.as_ref().map(Vec::as_slice);
    let end_slice = end.as_ref().map(Vec::as_slice);
    let entries = entries_in_range(tree, txn, start_slice, end_slice)?;

    let types = index_def.key_types();
    let mut rows = Vec::with_capacity(entries.len());
    for (key, _) in entries {
        let values_part = key.get(base.len()..).unwrap_or_default();
        let (_, used) = decode_key_values(&types, values_part).ok_or_else(|| {
            RowError::corrupt(format!("index `{index}` has an entry that does not decode"))
        })?;
        let pk_bytes = &values_part[used..];
        let row_key = schema.row_key(pk_bytes);
        let Some(value) = tree.get(txn, &row_key)? else {
            return Err(RowError::corrupt(format!(
                "index `{index}` has an entry with no row in `{table}`"
            )));
        };
        rows.push(schema.materialize(pk_bytes, &value)?);
    }
    Ok(rows)
}

/// The end bound of the keys that start with `prefix`.
fn upper_of_prefix(prefix: &[u8]) -> Bound<Vec<u8>> {
    match prefix_successor(prefix) {
        Some(end) => Bound::Excluded(end),
        None => Bound::Unbounded,
    }
}

/// Creates the index `index` on its table, and fills it with the entries of the rows that exist.
/// Returns `Ok(true)` when the index was created, and `Ok(false)` when it existed and
/// `if_not_exists` is set.
///
/// A UNIQUE index is checked against the rows as it is filled, so existing duplicates are refused
/// with [`RowError::DuplicateUnique`]. The catalog row is written before the fill, so after an error
/// the caller must roll back.
///
/// # Errors
///
/// The errors of [`catalog_ops::create_index`] (name and column checks), `Unsupported` for an
/// indexed column of a type the row layer cannot store, and the errors of the fill.
pub fn create_index<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    index: &Index,
    if_not_exists: bool,
) -> RowResult<bool> {
    // Loading the table refuses a table the row layer cannot store, before the catalog is written.
    RowSchema::load(tree, txn, &index.table)?;
    if !catalog_ops::create_index(tree, txn, index, if_not_exists)? {
        return Ok(false);
    }
    let schema = RowSchema::load(tree, txn, &index.table)?;
    let Some(index_def) = schema.index(&index.name) else {
        return Err(RowError::corrupt(format!(
            "index `{}` was written but is not listed on `{}`",
            index.name, index.table
        )));
    };
    for row in scan_table(tree, txn, &index.table)? {
        let pk_bytes = schema.encode_pk(&schema.key_values(&row));
        let values = index_def.values_of(&row);
        check_unique(tree, txn, index_def, &values, None)?;
        let mut writes = RowWrites::new();
        writes.put(index_def.entry_key(&row, &pk_bytes), Vec::new());
        writes.apply(tree, txn)?;
    }
    Ok(true)
}

/// Refuses a unique index value that another row already has.
///
/// The check reads the index prefix of `values`. Any entry under it is a duplicate, except the
/// entry of the row being updated, which is passed as `own_pk`. A value with a NULL is never a
/// duplicate.
fn check_unique<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    index: &RowIndex,
    values: &[Value],
    own_pk: Option<&[u8]>,
) -> RowResult<()> {
    if !index.enforces_unique_for(values) {
        return Ok(());
    }
    let prefix = index.prefix(values);
    for (key, _) in entries_with_prefix(tree, txn, &prefix)? {
        let pk_part = &key[prefix.len()..];
        if own_pk != Some(pk_part) {
            return Err(RowError::DuplicateUnique {
                index: index.name.clone(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "row_ops_tests.rs"]
mod tests;
