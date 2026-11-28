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
//!
//! Constraints live in the table row too. Creating a table with a foreign key also adds the table to
//! the `referenced_by` list of the parent, and dropping the table removes it again. So a DROP TABLE
//! can refuse a referenced table with point reads only, and the row layer finds the foreign keys
//! that reference a table without a scan of the catalog.

use std::collections::BTreeSet;

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::bound_constraint::BoundConstraint;
use crate::catalog_codec::{
    decode_index_row, decode_table_row, encode_index_row, encode_table_row,
};
use crate::catalog_error::{CatalogError, CatalogResult};
use crate::catalog_key::{
    check_user_key, counter_key, index_key, index_prefix, table_key, table_prefix,
};
use crate::error::Error;
use crate::foreign_key_lookup::{referencing_foreign_keys, same_columns};
use crate::index::Index;
use crate::key_space::{entries_with_prefix, id_prefix};
use crate::stored_index::StoredIndex;
use crate::stored_table::StoredTable;
use crate::table::Table;

/// The first id that is not handed out. Keys start with the 4-byte big-endian id, so the first byte
/// of a key is `0x00` for every id below this limit. An id at or above `0x0100_0000` would start
/// with `0x01`, the first byte of a key-value user key, and `0xFF` would start the catalog.
const ID_LIMIT: u32 = 0x0100_0000;

/// Creates the table `table` in transaction `txn`, with no constraints. Returns `Ok(true)` when the
/// row was written.
///
/// If the table already exists, `if_not_exists` makes this a no-op that returns `Ok(false)`. Without it
/// the call fails with [`Error::TableExists`].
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
    create_table_with_constraints(tree, txn, table, &[], if_not_exists)
}

/// Creates the table `table` with its constraints in transaction `txn`. Returns `Ok(true)` when the
/// row was written. The indexes that the constraints need are not created here: the caller creates
/// them with [`create_index`].
///
/// Each parent table of a foreign key gets the new table in its `referenced_by` list, in the same
/// transaction.
///
/// # Errors
///
/// - [`Error::TableExists`] when the name is taken and `if_not_exists` is false.
/// - [`Error::UnknownTable`] when a foreign key references a table that does not exist.
/// - [`CatalogError::IdsExhausted`] and storage errors, as for [`create_table`].
pub(crate) fn create_table_with_constraints<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    table: &Table,
    constraints: &[BoundConstraint],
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
    let mut parents = Vec::new();
    let mut self_referenced = false;
    for constraint in constraints {
        if let BoundConstraint::ForeignKey(foreign_key) = constraint {
            if foreign_key.ref_table == table.name {
                self_referenced = true;
            } else if !parents.contains(&foreign_key.ref_table) {
                parents.push(foreign_key.ref_table.clone());
            }
        }
    }
    let mut parent_rows = Vec::with_capacity(parents.len());
    for name in &parents {
        let Some(parent) = load_table(tree, txn, name)? else {
            return Err(Error::UnknownTable { name: name.clone() }.into());
        };
        parent_rows.push(parent);
    }

    let id = allocate_id(tree, txn)?;
    let stored = StoredTable {
        id,
        table: table.clone(),
        index_names: Vec::new(),
        constraints: constraints.to_vec(),
        referenced_by: if self_referenced {
            vec![table.name.clone()]
        } else {
            Vec::new()
        },
    };
    store_table(tree, txn, &stored)?;
    for mut parent in parent_rows {
        if !parent.referenced_by.contains(&table.name) {
            parent.referenced_by.push(table.name.clone());
        }
        store_table(tree, txn, &parent)?;
    }
    Ok(true)
}

/// Drops the table `name`, every index on it, and every row and index entry under their ids, in
/// transaction `txn`. Returns `Ok(true)` when the table was dropped.
///
/// The keys under each id are collected with range reads first, and only then deleted. A table with
/// the same name created later gets a new id, so the old rows are not visible through it. The table
/// is removed from the `referenced_by` list of each parent that its foreign keys reference.
///
/// If the table does not exist, `if_exists` makes this a no-op that returns `Ok(false)`. Without it
/// the call fails with [`Error::UnknownTable`].
///
/// # Errors
///
/// - [`Error::UnknownTable`] when the table is missing and `if_exists` is false.
/// - [`Error::TableReferenced`] when a foreign key of another table references this table. A
///   table that references itself can be dropped.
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
    if let Some(by) = stored
        .referenced_by
        .iter()
        .find(|child| child.as_str() != name)
    {
        return Err(Error::TableReferenced {
            name: name.to_owned(),
            by: by.clone(),
        }
        .into());
    }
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
    for parent_name in parent_names(&stored) {
        let Some(mut parent) = load_table(tree, txn, &parent_name)? else {
            return Err(CatalogError::corrupt(format!(
                "table `{name}` references `{parent_name}`, which has no row"
            )));
        };
        parent.referenced_by.retain(|child| child != name);
        store_table(tree, txn, &parent)?;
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
    let Some(mut stored) = load_table(tree, txn, &index.table)? else {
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
    tree.put(txn, &index_key(&index.name), &encode_index_row(id, index))?;
    stored.index_names.push(index.name.clone());
    store_table(tree, txn, &stored)?;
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
/// - [`Error::IndexInUse`] when a constraint needs the index: the index of a UNIQUE constraint, the
///   index that finds a foreign key's rows, or a unique index that a foreign key references.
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
    let Some(mut stored) = load_table(tree, txn, &index.index.table)? else {
        return Err(CatalogError::corrupt(format!(
            "index `{name}` is on table `{}`, which has no row",
            index.index.table
        )));
    };
    refuse_if_needed(tree, txn, &stored, &index.index)?;
    let before = stored.index_names.len();
    stored.index_names.retain(|listed| listed != name);
    if stored.index_names.len() + 1 != before {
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
    store_table(tree, txn, &stored)?;
    tree.delete(txn, &index_key(name))?;
    Ok(true)
}

/// Refuses to drop `index` while a constraint of `stored`, or a foreign key of another table,
/// needs it.
fn refuse_if_needed<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    stored: &StoredTable,
    index: &Index,
) -> CatalogResult<()> {
    for constraint in &stored.constraints {
        let needed = match constraint {
            BoundConstraint::Unique { index: name, .. } => name == &index.name,
            BoundConstraint::ForeignKey(foreign_key) => foreign_key.index == index.name,
            BoundConstraint::Check { .. } => false,
        };
        if needed {
            return Err(Error::IndexInUse {
                name: index.name.clone(),
                by: format!("the constraint {}", constraint.label(&stored.table)),
            }
            .into());
        }
    }
    if index.unique {
        let positions: Vec<usize> = index
            .columns
            .iter()
            .filter_map(|column| stored.table.column_index(column))
            .collect();
        for (child, foreign_key) in
            referencing_foreign_keys(tree, txn, &stored.table.name, &stored.referenced_by)?
        {
            if same_columns(&foreign_key.ref_columns, &positions) {
                return Err(Error::IndexInUse {
                    name: index.name.clone(),
                    by: format!("a foreign key of `{child}`"),
                }
                .into());
            }
        }
    }
    Ok(())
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

/// Writes the table row of `stored` over the old one, in transaction `txn`.
pub(crate) fn store_table<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    stored: &StoredTable,
) -> CatalogResult<()> {
    tree.put(
        txn,
        &table_key(&stored.table.name),
        &encode_table_row(stored),
    )?;
    Ok(())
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

/// The distinct tables that the foreign keys of `stored` reference, other than the table itself.
fn parent_names(stored: &StoredTable) -> Vec<String> {
    let mut names = BTreeSet::new();
    for constraint in &stored.constraints {
        if let BoundConstraint::ForeignKey(foreign_key) = constraint
            && foreign_key.ref_table != stored.table.name
        {
            names.insert(foreign_key.ref_table.clone());
        }
    }
    names.into_iter().collect()
}

#[cfg(test)]
#[path = "catalog_ops_tests.rs"]
mod tests;
