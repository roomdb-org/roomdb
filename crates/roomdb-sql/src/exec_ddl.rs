//! CREATE and DROP for tables and indexes, run through the catalog and the row layer in the caller's
//! transaction.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::bound_constraint::BoundConstraint;
use crate::bound_create_index::BoundCreateIndex;
use crate::bound_create_table::BoundCreateTable;
use crate::bound_drop_index::BoundDropIndex;
use crate::bound_drop_table::BoundDropTable;
use crate::catalog_ops;
use crate::error::Error;
use crate::exec_error::{ExecError, ExecResult};
use crate::row_ops;

/// Creates a table. CHECK and FOREIGN KEY constraints are bound but not stored, so they are
/// ignored here. A UNIQUE constraint cannot be stored yet, so it is refused before anything is
/// written.
///
/// The binder has already refused an existing name unless IF NOT EXISTS was given, so the catalog
/// call is always made with `if_not_exists` set. An existing table then does nothing, and its
/// constraints are not looked at.
pub(crate) fn create_table<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    create: &BoundCreateTable,
) -> ExecResult<()> {
    if create.already_exists {
        return Ok(());
    }
    if create
        .constraints
        .iter()
        .any(|constraint| matches!(constraint, BoundConstraint::Unique(_)))
    {
        return Err(ExecError::Bind(Error::Unsupported {
            construct: "UNIQUE constraint in CREATE TABLE (use CREATE UNIQUE INDEX)".to_owned(),
        }));
    }
    catalog_ops::create_table(tree, txn, &create.table, true)?;
    Ok(())
}

/// Drops a table, its indexes and all of its rows. The binder has already refused a missing name
/// unless IF EXISTS was given, so the catalog call is always made with `if_exists` set.
pub(crate) fn drop_table<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    drop: &BoundDropTable,
) -> ExecResult<()> {
    catalog_ops::drop_table(tree, txn, &drop.name, true)?;
    Ok(())
}

/// Creates an index and fills it with the rows that exist. A UNIQUE index that the existing rows
/// already violate fails. The catalog row and the entries written before the failure are rolled
/// back with the statement (see [`crate::execute`]).
pub(crate) fn create_index<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    create: &BoundCreateIndex,
) -> ExecResult<()> {
    row_ops::create_index(tree, txn, &create.index, create.already_exists)?;
    Ok(())
}

/// Drops an index. The binder has already refused a missing name unless IF EXISTS was given.
pub(crate) fn drop_index<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    drop: &BoundDropIndex,
) -> ExecResult<()> {
    catalog_ops::drop_index(tree, txn, &drop.name, true)?;
    Ok(())
}
