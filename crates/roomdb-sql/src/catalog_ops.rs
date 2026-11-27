//! Create and drop for tables and indexes. Each call writes the catalog rows inside the caller's
//! transaction, so it commits or rolls back with that transaction.
//!
//! Each call checks the existing rows in the same transaction before it writes, even when the
//! statement was bound earlier. Table rows carry the names of their indexes, so creating or
//! dropping an index rewrites the table row, and dropping a table removes its indexes. This needs
//! only point reads and writes.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::catalog_codec::{
    decode_index_row, decode_table_row, encode_index_row, encode_table_row,
};
use crate::catalog_error::{CatalogError, CatalogResult};
use crate::catalog_key::{index_key, table_key};
use crate::error::Error;
use crate::index::Index;
use crate::table::Table;

/// Creates the table `table` in transaction `txn`. Returns `Ok(true)` when the row was written.
///
/// If the table already exists, `if_not_exists` makes this a no-op that returns `Ok(false)`.
/// Without it the call fails with [`Error::TableExists`].
///
/// # Errors
///
/// - [`Error::TableExists`] when the name is taken and `if_not_exists` is false.
/// - Storage errors, including a write conflict when another open transaction holds the key.
pub fn create_table<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    table: &Table,
    if_not_exists: bool,
) -> CatalogResult<bool> {
    if load_table(tree, txn, &table.name)?.is_some() {
        return if if_not_exists {
            Ok(false)
        } else {
            Err(Error::TableExists {
                name: table.name.clone(),
            }
            .into())
        };
    }
    tree.put(txn, &table_key(&table.name), &encode_table_row(table, &[]))?;
    Ok(true)
}

/// Drops the table `name` and every index on it, in transaction `txn`. Returns `Ok(true)` when
/// the table was dropped. The rows of the table's data are not touched here.
///
/// If the table does not exist, `if_exists` makes this a no-op that returns `Ok(false)`. Without
/// it the call fails with [`Error::UnknownTable`].
///
/// # Errors
///
/// - [`Error::UnknownTable`] when the table is missing and `if_exists` is false.
/// - [`CatalogError::Storage`] with `Corrupt` when an index the table lists has no row.
/// - Storage errors, including a write conflict.
pub fn drop_table<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    name: &str,
    if_exists: bool,
) -> CatalogResult<bool> {
    let Some((_, index_names)) = load_table(tree, txn, name)? else {
        return if if_exists {
            Ok(false)
        } else {
            Err(Error::UnknownTable {
                name: name.to_owned(),
            }
            .into())
        };
    };
    for index_name in &index_names {
        if !tree.delete(txn, &index_key(index_name))? {
            return Err(CatalogError::corrupt(format!(
                "table `{name}` lists index `{index_name}`, which has no row"
            )));
        }
    }
    tree.delete(txn, &table_key(name))?;
    Ok(true)
}

/// Creates the index `index` on its table, in transaction `txn`. Returns `Ok(true)` when the
/// index was written.
///
/// The table must exist in this transaction, and every indexed column must be one of its columns.
///
/// # Errors
///
/// - [`Error::IndexExists`] when the index name is taken and `if_not_exists` is false.
/// - [`Error::UnknownTable`] when the indexed table is missing.
/// - [`Error::UnknownColumn`] when an indexed column is not in the table.
/// - Storage errors, including a write conflict.
pub fn create_index<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    index: &Index,
    if_not_exists: bool,
) -> CatalogResult<bool> {
    if load_index(tree, txn, &index.name)?.is_some() {
        return if if_not_exists {
            Ok(false)
        } else {
            Err(Error::IndexExists {
                name: index.name.clone(),
            }
            .into())
        };
    }
    let Some((table, mut index_names)) = load_table(tree, txn, &index.table)? else {
        return Err(Error::UnknownTable {
            name: index.table.clone(),
        }
        .into());
    };
    for column in &index.columns {
        if table.column_index(column).is_none() {
            return Err(Error::UnknownColumn {
                table: Some(index.table.clone()),
                name: column.clone(),
            }
            .into());
        }
    }
    index_names.push(index.name.clone());
    tree.put(txn, &index_key(&index.name), &encode_index_row(index))?;
    tree.put(
        txn,
        &table_key(&index.table),
        &encode_table_row(&table, &index_names),
    )?;
    Ok(true)
}

/// Drops the index `name`, in transaction `txn`. Returns `Ok(true)` when the index was dropped.
///
/// If the index does not exist, `if_exists` makes this a no-op that returns `Ok(false)`. Without
/// it the call fails with [`Error::UnknownIndex`].
///
/// # Errors
///
/// - [`Error::UnknownIndex`] when the index is missing and `if_exists` is false.
/// - [`CatalogError::Storage`] with `Corrupt` when the indexed table is missing or does not list
///   the index.
/// - Storage errors, including a write conflict.
pub fn drop_index<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    name: &str,
    if_exists: bool,
) -> CatalogResult<bool> {
    let Some(index) = load_index(tree, txn, name)? else {
        return if if_exists {
            Ok(false)
        } else {
            Err(Error::UnknownIndex {
                name: name.to_owned(),
            }
            .into())
        };
    };
    let Some((table, mut index_names)) = load_table(tree, txn, &index.table)? else {
        return Err(CatalogError::corrupt(format!(
            "index `{name}` is on table `{}`, which has no row",
            index.table
        )));
    };
    let before = index_names.len();
    index_names.retain(|listed| listed != name);
    if index_names.len() + 1 != before {
        return Err(CatalogError::corrupt(format!(
            "table `{}` does not list index `{name}`",
            index.table
        )));
    }
    tree.put(
        txn,
        &table_key(&index.table),
        &encode_table_row(&table, &index_names),
    )?;
    tree.delete(txn, &index_key(name))?;
    Ok(true)
}

/// The table row for `name`, as transaction `txn` sees it, with the names of its indexes.
pub(crate) fn load_table<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    name: &str,
) -> CatalogResult<Option<(Table, Vec<String>)>> {
    match tree.get(txn, &table_key(name))? {
        None => Ok(None),
        Some(bytes) => decode_table_row(name, &bytes).map(Some),
    }
}

/// The index row for `name`, as transaction `txn` sees it.
pub(crate) fn load_index<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    name: &str,
) -> CatalogResult<Option<Index>> {
    match tree.get(txn, &index_key(name))? {
        None => Ok(None),
        Some(bytes) => decode_index_row(name, &bytes).map(Some),
    }
}

#[cfg(test)]
#[path = "catalog_ops_tests.rs"]
mod tests;
