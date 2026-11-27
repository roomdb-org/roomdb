//! Lookups that the foreign key checks and the catalog share: the foreign keys that reference a
//! table, whether a referenced key has a row, and the rows that reference a key.
//!
//! Every lookup is a point read or a read of one index range. None of them reads a whole table.

use std::collections::BTreeSet;
use std::ops::Bound;

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::bound_constraint::BoundConstraint;
use crate::bound_foreign_key::BoundForeignKey;
use crate::catalog_error::CatalogResult;
use crate::catalog_ops::load_table;
use crate::row_error::{RowError, RowResult};
use crate::row_ops::index_scan;
use crate::row_schema::RowSchema;
use crate::value::Value;

/// The foreign keys that reference the table `parent`, as pairs of the referencing table's name and
/// the key. `referenced_by` is the list stored in the parent's row. The parent itself is in the
/// list when it references itself.
///
/// # Errors
///
/// `Corrupt` when a listed table has no row, and storage errors.
pub(crate) fn referencing_foreign_keys<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    parent: &str,
    referenced_by: &[String],
) -> CatalogResult<Vec<(String, BoundForeignKey)>> {
    let mut found = Vec::new();
    for child_name in referenced_by {
        let Some(child) = load_table(tree, txn, child_name)? else {
            return Err(crate::catalog_error::CatalogError::corrupt(format!(
                "table `{parent}` lists `{child_name}` as a referencing table, which has no row"
            )));
        };
        for constraint in child.constraints {
            if let BoundConstraint::ForeignKey(foreign_key) = constraint
                && foreign_key.ref_table == parent
            {
                found.push((child_name.clone(), foreign_key));
            }
        }
    }
    Ok(found)
}

/// Whether two lists of column positions name the same set of columns. Both lists hold no repeats.
pub(crate) fn same_columns(a: &[usize], b: &[usize]) -> bool {
    a.iter().copied().collect::<BTreeSet<usize>>() == b.iter().copied().collect::<BTreeSet<usize>>()
}

/// Whether the parent table has a row with the referenced key `values`.
///
/// `positions` are the referenced columns of `parent`, and `values` the key in the same order. When
/// those columns are the primary key, the row is found by its row key. Otherwise they are the
/// columns of a unique index, and the index entry is found by its key. A key with a NULL never
/// reaches this function, because the caller skips it.
///
/// # Errors
///
/// `Corrupt` when `positions` name neither the primary key nor a unique index of `parent`, and
/// storage errors.
pub(crate) fn key_present<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    parent: &RowSchema,
    positions: &[usize],
    values: &[Value],
) -> RowResult<bool> {
    if same_columns(positions, &parent.pk) {
        let mut pk_values = Vec::with_capacity(parent.pk.len());
        for position in &parent.pk {
            pk_values.push(value_at(positions, *position, values, parent)?);
        }
        let pk = parent.typed_key(&pk_values)?;
        let pk_bytes = parent.encode_pk(&pk);
        return Ok(tree.get(txn, &parent.row_key(&pk_bytes))?.is_some());
    }
    for index in &parent.indexes {
        if index.unique && same_columns(&index.positions, positions) {
            let mut ordered = Vec::with_capacity(index.positions.len());
            for position in &index.positions {
                ordered.push(value_at(positions, *position, values, parent)?);
            }
            return Ok(tree.get(txn, &index.prefix(&ordered))?.is_some());
        }
    }
    Err(RowError::corrupt(format!(
        "a foreign key references columns of `{}` that are neither its primary key nor a unique index",
        parent.name()
    )))
}

/// The rows of `child` whose values in the index `index` equal `key`, in index order. `key` is in
/// the order of the index's columns, which is the order of the foreign key's columns.
///
/// # Errors
///
/// `Corrupt` when the index is not on `child`, and storage errors.
pub(crate) fn referencing_rows<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    child: &RowSchema,
    index: &str,
    key: &[Value],
) -> RowResult<Vec<Vec<Value>>> {
    if child.index(index).is_none() {
        return Err(RowError::corrupt(format!(
            "foreign key of `{}` names index `{index}`, which is not on the table",
            child.name()
        )));
    }
    index_scan(
        tree,
        txn,
        child.name(),
        index,
        Bound::Included(key),
        Bound::Included(key),
    )
}

/// The value of the referenced column `position` within the key `values`, whose columns are
/// `positions`.
fn value_at(
    positions: &[usize],
    position: usize,
    values: &[Value],
    parent: &RowSchema,
) -> RowResult<Value> {
    let Some(at) = positions.iter().position(|&p| p == position) else {
        return Err(RowError::corrupt(format!(
            "a key of `{}` does not cover one of its key columns",
            parent.name()
        )));
    };
    Ok(values[at].clone())
}
