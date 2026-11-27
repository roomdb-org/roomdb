//! The statement executor: binds one parsed statement against the transaction's catalog, then runs
//! it inside that transaction.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::ast::Statement;
use crate::bound_statement::BoundStatement;
use crate::exec_ddl;
use crate::exec_delete;
use crate::exec_error::{ExecError, ExecResult};
use crate::exec_insert;
use crate::exec_select;
use crate::exec_update;
use crate::output::Output;
use crate::stored_catalog::StoredCatalog;

/// Runs one parsed statement inside transaction `txn` of `tree`.
///
/// The statement is bound against the catalog as `txn` sees it, so DDL earlier in the same
/// transaction is visible. Then it runs: SELECT returns its rows, INSERT, UPDATE and DELETE return
/// the number of rows they affected, and CREATE and DROP return [`Output::Ddl`]. The executor parses
/// nothing. Transaction control (BEGIN, COMMIT, ROLLBACK, SAVEPOINT, SET TRANSACTION) is refused with
/// [`ExecError::TransactionControl`], because the caller owns the transaction.
///
/// # Statement contract
///
/// - A run-time error in an expression, and a type or NOT NULL error, stop the statement before its
///   first write. INSERT and UPDATE evaluate every expression and check every new row first, so
///   such an error leaves nothing written by that statement.
/// - A duplicate key or a unique value, a write conflict, and a storage failure can stop a
///   statement after some of its rows are written. There are no savepoints. After any error from
///   `execute`, the caller must roll back `txn`, and [`ExecError::is_conflict`] tells the caller
///   when a retry makes sense.
/// - UPDATE and DELETE select their rows from the table as the statement began. Their WHERE and
///   SET expressions read the old row, and a SET never sees another SET of the same statement.
///   An UPDATE that moves a primary key onto a key another row of the same statement is about to
///   vacate is refused as a duplicate, because rows are written one at a time.
///
/// # Constraints
///
/// CHECK and FOREIGN KEY constraints in CREATE TABLE are bound but not stored, and the executor
/// ignores them. A UNIQUE constraint in CREATE TABLE is refused, because it cannot be stored yet.
/// Use CREATE UNIQUE INDEX instead.
///
/// # Joins
///
/// The binder accepts joins, and the executor refuses them with an unsupported-construct error.
///
/// # Errors
///
/// - [`ExecError::Bind`] for a name that does not exist, a type mismatch, a duplicate, or a
///   construct the executor does not run.
/// - [`ExecError::Row`] for a constraint, a value that cannot be stored, or a storage failure.
/// - [`ExecError::Catalog`] for a CREATE or DROP that the catalog refuses.
/// - [`ExecError::Eval`] for an overflow or a division by zero.
/// - [`ExecError::TransactionControl`] for BEGIN, COMMIT, ROLLBACK, SAVEPOINT and SET TRANSACTION.
pub fn execute<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    statement: &Statement,
) -> ExecResult<Output> {
    match bind_statement(tree, txn, statement)? {
        BoundStatement::Select(select) => exec_select::select(tree, txn, &select).map(Output::Rows),
        BoundStatement::Insert(insert) => {
            exec_insert::insert(tree, txn, &insert).map(Output::Affected)
        }
        BoundStatement::Update(update) => {
            exec_update::update(tree, txn, &update).map(Output::Affected)
        }
        BoundStatement::Delete(delete) => {
            exec_delete::delete(tree, txn, &delete).map(Output::Affected)
        }
        BoundStatement::CreateTable(create) => {
            exec_ddl::create_table(tree, txn, &create).map(|()| Output::Ddl)
        }
        BoundStatement::DropTable(drop) => {
            exec_ddl::drop_table(tree, txn, &drop).map(|()| Output::Ddl)
        }
        BoundStatement::CreateIndex(create) => {
            exec_ddl::create_index(tree, txn, &create).map(|()| Output::Ddl)
        }
        BoundStatement::DropIndex(drop) => {
            exec_ddl::drop_index(tree, txn, &drop).map(|()| Output::Ddl)
        }
        BoundStatement::Control(_) => Err(ExecError::TransactionControl),
    }
}

/// Binds the statement against the catalog as `txn` sees it.
///
/// A catalog read that fails looks like a missing name to the binder, so the storage error is
/// reported first when there is one.
fn bind_statement<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    statement: &Statement,
) -> ExecResult<BoundStatement> {
    let catalog = StoredCatalog::new(tree, txn);
    let bound = crate::bind(statement, &catalog);
    let finished = catalog.finish();
    finished?;
    Ok(bound?)
}

#[cfg(test)]
#[path = "execute_tests.rs"]
mod tests;
