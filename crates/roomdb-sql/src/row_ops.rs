//! Row operations: insert, get, update, delete, scans, and an index that is filled for existing rows.
//!
//! Every operation takes a transaction, so a statement commits or rolls back with its index
//! entries. Each operation does its checks (types, NOT NULL, duplicate primary keys, duplicate
//! unique values) before it writes anything. Even so, a write can fail part way through, for
//! example with a conflict on a later key, and there are no savepoints. After any error from a
//! write, the caller must roll back the transaction.
//!
//! UNIQUE holds at every isolation level because a unique value with no NULL is the key of its
//! index entry (see `row_index.rs`). A unique insert first point-reads that key. A visible entry
//! there is a duplicate and the insert fails with `DuplicateUnique`, before anything is written.
//! When the read shows no entry but another open transaction holds the key, the write to it fails
//! with `Conflict` from the tree's key lock or first-committer check. Both paths are tested in
//! `tests/rows.rs` and `row_ops_tests.rs`.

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
        let (entry_key, entry_value) = index.entry(&row, &pk_bytes);
        writes.put(entry_key, entry_value);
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
        let (old_key, old_value) = index.entry(&old_row, &old_pk_bytes);
        let (new_key, new_value) = index.entry(&new_row, &new_pk_bytes);
        // A unique entry's key is the value alone. When the value stays and only the primary key
        // changes, the key is the same and the put overwrites the value with the new primary key.
        let same_key = old_key == new_key;
        if !same_key {
            writes.delete(old_key);
        }
        if !same_key || old_value != new_value {
            writes.put(new_key, new_value);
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
        let (entry_key, _) = index.entry(&row, &pk_bytes);
        writes.delete(entry_key);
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
    for (key, entry_value) in entries {
        let values_part = key.get(base.len()..).unwrap_or_default();
        let (values, used) = decode_key_values(&types, values_part).ok_or_else(|| {
            RowError::corrupt(format!("index `{index}` has an entry that does not decode"))
        })?;
        let pk_bytes = index_def.pk_of_entry(&values, &values_part[used..], &entry_value)?;
        let row_key = schema.row_key(&pk_bytes);
        let Some(value) = tree.get(txn, &row_key)? else {
            return Err(RowError::corrupt(format!(
                "index `{index}` has an entry with no row in `{table}`"
            )));
        };
        rows.push(schema.materialize(&pk_bytes, &value)?);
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
        let (entry_key, entry_value) = index_def.entry(&row, &pk_bytes);
        let mut writes = RowWrites::new();
        writes.put(entry_key, entry_value);
        writes.apply(tree, txn)?;
    }
    Ok(true)
}

/// Refuses a unique index value that another row already has.
///
/// A unique value with no NULL is its own key (see `row_index.rs`), so the check is one point read.
/// The three outcomes:
///
/// - No entry is visible. The value is free as far as this transaction can see. A concurrent
///   transaction may still hold the key. That is not seen here, and the write to the key then fails
///   with `Conflict`: the key lock if the other transaction is open, or the first-committer check
///   under snapshot and serializable when the other one committed after this one began. Under
///   read committed there is no first-committer check, but the read and the write run under one
///   `&mut BTree`, so no other transaction can commit between them.
/// - The entry is `own_pk`, the row being updated. Its value stays, so the check passes.
/// - Any other entry is a duplicate, and the check returns `DuplicateUnique`.
///
/// A value with a NULL is never checked.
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
    match tree.get(txn, &index.prefix(values))? {
        None => Ok(()),
        Some(pk) if own_pk == Some(pk.as_slice()) => Ok(()),
        Some(_) => Err(RowError::DuplicateUnique {
            index: index.name.clone(),
        }),
    }
}

#[cfg(test)]
#[path = "row_ops_tests.rs"]
mod tests;
