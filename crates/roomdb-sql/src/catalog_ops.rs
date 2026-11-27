//! Create and drop for tables and indexes. Each call writes the catalog rows and changes the data
//! inside the caller's transaction, so it commits or rolls back with that transaction.
//!
//! Each table and index has an id from a counter that only goes up. A committed id is never handed
//! out again, even after a drop. An id taken in a transaction that rolls back is handed out again,
//! since the counter rolls back with it and no key was written under it. The id is the prefix of the table's row keys, or of an index's entry keys. Dropping
//! a table or an index deletes those keys in the same transaction, so nothing is left behind under
//! an id that no catalog row names.
//!
//! Each call checks the existing rows in the same transaction before it writes, even when the
//! statement was bound earlier. Table rows carry the names of their indexes, so creating or dropping
//! an index rewrites the table row, and dropping a table removes its indexes. This needs only point
//! reads, writes and the range reads that collect a dropped key space.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::catalog_codec::{
    decode_index_row, decode_table_row, encode_index_row, encode_table_row,
};
use crate::catalog_error::{CatalogError, CatalogResult};
use crate::catalog_key::{
    check_user_key, counter_key, index_key, index_prefix, table_key, table_prefix,
};
use crate::error::Error;
use crate::index::Index;
use crate::key_space::{entries_with_prefix, id_prefix};
use crate::stored_index::StoredIndex;
use crate::stored_table::StoredTable;
use crate::table::Table;

/// The first id that is not handed out. Keys start with the 4-byte big-endian id, so an id at or
/// above `0xFF00_0000` would start with the catalog byte `0xFF`.
const ID_LIMIT: u32 = 0xFF00_0000;

/// Creates the table `table` in transaction `txn`. Returns `Ok(true)` when the row was written.
///
/// If the table already exists, `if_not_exists` makes this a no-op that returns `Ok(false)`.
/// Without it the call fails with [`Error::TableExists`].
///
/// # Errors
///
/// - [`Error::TableExists`] when the name is taken and `if_not_exists` is false.
/// - [`CatalogError::IdsExhausted`] when no id is left.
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
    let id = allocate_id(tree, txn)?;
    tree.put(
        txn,
        &table_key(&table.name),
        &encode_table_row(id, table, &[]),
    )?;
    Ok(true)
}

/// Drops the table `name`, every index on it, and every row and index entry under their ids, in
/// transaction `txn`. Returns `Ok(true)` when the table was dropped.
///
/// The keys under each id are collected with range reads first, and only then deleted. A table with
/// the same name created later gets a new id, so the old rows are not visible through it.
///
/// If the table does not exist, `if_exists` makes this a no-op that returns `Ok(false)`. Without it
/// the call fails with [`Error::UnknownTable`].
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
    let Some(stored) = load_table(tree, txn, name)? else {
        return if if_exists {
            Ok(false)
        } else {
            Err(Error::UnknownTable {
                name: name.to_owned(),
            }
            .into())
        };
    };
    let mut indexes = Vec::new();
    for index_name in &stored.index_names {
        let Some(index) = load_index(tree, txn, index_name)? else {
            return Err(CatalogError::corrupt(format!(
                "table `{name}` lists index `{index_name}`, which has no row"
            )));
        };
        indexes.push(index);
    }
    let mut doomed = entries_with_prefix(tree, txn, &id_prefix(stored.id))?;
    for index in &indexes {
        doomed.extend(entries_with_prefix(tree, txn, &id_prefix(index.id))?);
    }
    for (key, _) in doomed {
        check_user_key(&key)?;
        tree.delete(txn, &key)?;
    }
    for index in &indexes {
        if !tree.delete(txn, &index_key(&index.index.name))? {
            return Err(CatalogError::corrupt(format!(
                "index `{}` has no row to delete",
                index.index.name
            )));
        }
    }
    tree.delete(txn, &table_key(name))?;
    Ok(true)
}

/// Creates the index `index` on its table, in transaction `txn`. Returns `Ok(true)` when the
/// index row was written. This writes no entries: the row layer fills the index for rows that
/// already exist.
///
/// The table must exist in this transaction, and every indexed column must be one of its columns.
///
/// # Errors
///
/// - [`Error::IndexExists`] when the index name is taken and `if_not_exists` is false.
/// - [`Error::UnknownTable`] when the indexed table is missing.
/// - [`Error::UnknownColumn`] when an indexed column is not in the table.
/// - Storage errors, including a write conflict.
pub(crate) fn create_index<V: Vfs>(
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
    let Some(stored) = load_table(tree, txn, &index.table)? else {
        return Err(Error::UnknownTable {
            name: index.table.clone(),
        }
        .into());
    };
    for column in &index.columns {
        if stored.table.column_index(column).is_none() {
            return Err(Error::UnknownColumn {
                table: Some(index.table.clone()),
                name: column.clone(),
            }
            .into());
        }
    }
    let id = allocate_id(tree, txn)?;
    let mut index_names = stored.index_names;
    index_names.push(index.name.clone());
    tree.put(txn, &index_key(&index.name), &encode_index_row(id, index))?;
    tree.put(
        txn,
        &table_key(&index.table),
        &encode_table_row(stored.id, &stored.table, &index_names),
    )?;
    Ok(true)
}

/// Drops the index `name` and its entries, in transaction `txn`. Returns `Ok(true)` when the index
/// was dropped.
///
/// If the index does not exist, `if_exists` makes this a no-op that returns `Ok(false)`. Without it
/// the call fails with [`Error::UnknownIndex`].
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
    let Some(stored) = load_table(tree, txn, &index.index.table)? else {
        return Err(CatalogError::corrupt(format!(
            "index `{name}` is on table `{}`, which has no row",
            index.index.table
        )));
    };
    let mut index_names = stored.index_names.clone();
    let before = index_names.len();
    index_names.retain(|listed| listed != name);
    if index_names.len() + 1 != before {
        return Err(CatalogError::corrupt(format!(
            "table `{}` does not list index `{name}`",
            index.index.table
        )));
    }
    let doomed = entries_with_prefix(tree, txn, &id_prefix(index.id))?;
    for (key, _) in doomed {
        check_user_key(&key)?;
        tree.delete(txn, &key)?;
    }
    tree.put(
        txn,
        &table_key(&index.index.table),
        &encode_table_row(stored.id, &stored.table, &index_names),
    )?;
    tree.delete(txn, &index_key(name))?;
    Ok(true)
}

/// Hands out the next table or index id and advances the counter. The counter is a catalog row, so
/// the id is taken in `txn`. If `txn` rolls back, the counter rolls back with it, so the id is handed
/// out again. Only a committed id is never reused.
pub(crate) fn allocate_id<V: Vfs>(tree: &mut BTree<V>, txn: TxnId) -> CatalogResult<u32> {
    let key = counter_key();
    let next = match tree.get(txn, &key)? {
        None => 1,
        Some(bytes) => {
            let raw: [u8; 4] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| CatalogError::corrupt("the id counter is not four bytes"))?;
            u32::from_be_bytes(raw)
        }
    };
    if next >= ID_LIMIT {
        return Err(CatalogError::IdsExhausted);
    }
    tree.put(txn, &key, &(next + 1).to_be_bytes())?;
    Ok(next)
}

/// The names of all tables, in name order, as transaction `txn` sees them.
///
/// # Errors
///
/// Storage errors, including `Corrupt` for a name that is not UTF-8.
pub fn list_tables<V: Vfs>(tree: &mut BTree<V>, txn: TxnId) -> CatalogResult<Vec<String>> {
    list_names(tree, txn, &table_prefix())
}

/// The names of all indexes, in name order, as transaction `txn` sees them.
///
/// # Errors
///
/// Storage errors, including `Corrupt` for a name that is not UTF-8.
pub fn list_indexes<V: Vfs>(tree: &mut BTree<V>, txn: TxnId) -> CatalogResult<Vec<String>> {
    list_names(tree, txn, &index_prefix())
}

fn list_names<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    prefix: &[u8],
) -> CatalogResult<Vec<String>> {
    entries_with_prefix(tree, txn, prefix)?
        .into_iter()
        .map(|(key, _)| {
            String::from_utf8(key[prefix.len()..].to_vec())
                .map_err(|_| CatalogError::corrupt("catalog key holds a name that is not UTF-8"))
        })
        .collect()
}

/// The table row for `name`, as transaction `txn` sees it.
pub(crate) fn load_table<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    name: &str,
) -> CatalogResult<Option<StoredTable>> {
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
) -> CatalogResult<Option<StoredIndex>> {
    match tree.get(txn, &index_key(name))? {
        None => Ok(None),
        Some(bytes) => decode_index_row(name, &bytes).map(Some),
    }
}

#[cfg(test)]
#[path = "catalog_ops_tests.rs"]
mod tests;
