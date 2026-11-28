//! The statement executor: binds one parsed statement against the transaction's catalog, then runs
//! it inside that transaction.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::ast::Statement;
use crate::bound_statement::BoundStatement;
use crate::constant_fold::fold_statement;
use crate::exec_ddl;
use crate::exec_delete;
use crate::exec_error::{ExecError, ExecResult};
use crate::exec_insert;
use crate::exec_select;
use crate::exec_update;
use crate::output::Output;
use crate::row_error::RowError;
use crate::statement_check::StatementCheck;
use crate::stored_catalog::StoredCatalog;
use crate::table_reads::TableReads;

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
/// - A statement is atomic. Every DML and DDL statement takes a mark before its first write. If the
///   statement then fails for any reason, the executor rolls the transaction back to that mark
///   before it returns the error. The statement leaves no row, index entry or catalog entry behind,
///   the transaction stays open, and the caller can go on with it or retry the statement. A
///   SELECT writes nothing, so it takes no mark.
/// - The rollback is partial, and conservative. The key locks that the statement took stay held
///   until the transaction ends, so another open transaction still gets a conflict on those keys.
///   The reads and writes that the statement recorded for serializability also stay recorded. A
///   rolled-back statement can therefore make a serializable transaction refuse more than a
///   standard check would. A doom from the statement stays in force (see below).
/// - Some errors doom the transaction. A write to a key that changed after a snapshot or
///   serializable transaction began dooms it, and so does a serializable transaction that closes a
///   dependency cycle. The failing statement returns an error for which [`ExecError::is_conflict`]
///   is true, and the rollback to the mark still runs. Every later statement in that transaction
///   fails with a conflict, reads included. The caller must then roll the transaction back. The one
///   exception is COMMIT: a commit that a doom refuses ends the transaction itself, so a rollback
///   after it fails with `NoTransaction`, and that rollback must not be made.
/// - A run-time error in an expression, and a type or NOT NULL error, are found before the first
///   write, so they stop the statement with nothing to undo. A duplicate key or unique value, a write
///   conflict, and a storage failure can stop a statement after some of its writes. The mark undoes
///   those.
/// - The caller must still roll back a transaction it wants to abandon. The executor never ends a
///   transaction.
/// - UPDATE and DELETE select their rows from the table as the statement began. Their WHERE and
///   SET expressions read the old row, and a SET never sees another SET of the same statement.
/// - Primary key and UNIQUE checks apply to the state at the end of a statement. UPDATE deletes
///   every matched row before it inserts any new row, so a key that a matched row vacates is free
///   for a new row of the same statement, and a row can shift onto a key another matched row gives
///   up. A duplicate that is still there at the end is refused, and the statement is rolled back.
///
/// # Constraints
///
/// CREATE TABLE stores its UNIQUE, FOREIGN KEY and CHECK constraints in the catalog, and creates
/// the unique and referencing indexes they need. A write statement then checks them at its end,
/// after its own writes and before the statement is final (see `statement_check.rs`):
///
/// - A foreign key is checked on each row that the statement wrote, with a point read of the parent
///   key. A NULL in any referencing column satisfies it.
/// - A changed or removed parent key is checked at the end of the statement. NO ACTION and RESTRICT
///   refuse it while a row still references the old key. CASCADE deletes or re-keys the referencing
///   rows in the same statement, SET NULL sets their columns to NULL, and SET DEFAULT sets them to
///   their column defaults (NULL for a column with none). The rows that those changes write are
///   checked in turn, so a default that references a missing parent fails the statement.
/// - A CHECK is evaluated on each row that the statement wrote and still has. Only FALSE fails it.
///
/// A check that fails rolls the statement back to its start, like any other error here.
///
/// # Joins
///
/// A SELECT runs INNER JOIN and LEFT [OUTER] JOIN with an ON condition, any number of them, left to
/// right, as a nested-loop join (see `exec_join.rs`). A LEFT join keeps a left row that matches no
/// right row once, with NULL in every column of the joined table. Every table of the FROM clause
/// is read once through the transaction, so a serializable transaction records a read of each.
/// The parser refuses RIGHT, FULL, CROSS and NATURAL joins and USING by name. UPDATE and DELETE
/// take one table.
///
/// # Access paths
///
/// Each read of a table by SELECT, UPDATE or DELETE covers only the key ranges of its primary key
/// or of one of its indexes that the conjuncts of WHERE allow (`col = c`, `<`, `<=`, `>`, `>=`,
/// `BETWEEN`, `IN` and `IS NULL`, with `c` a constant), or the whole table when they allow no
/// narrower read. The choice is in `access_path.rs`. The whole WHERE is still evaluated on every
/// row read, so the result is the same, except that a run-time error WHERE would raise only on a
/// row outside the ranges is not raised. A serializable transaction records only the ranges and
/// rows it read.
///
/// # Constant folding and predicate pushdown
///
/// Before a statement runs, each constant subexpression is evaluated once and replaced by its value
/// (`constant_fold.rs`). A constant that fails is left in place, so its error is raised where it
/// was before. For a SELECT with joins, a WHERE or ON conjunct that refers to one relation filters
/// that relation's rows before the join, when it is valid for that relation (`predicate_pushdown.rs`).
/// Nothing is pushed into a LEFT JOIN's padded relation, and nothing is pushed at all unless no
/// conjunct of WHERE or of any ON can fail (`can_fail.rs`).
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
    execute_with(tree, txn, statement, &mut TableReads::new())
}

/// [`execute`], with the table reads of the statement made through `reads`. Tests pass reads that
/// scan every table, or look at the paths the reads took.
pub(crate) fn execute_with<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    statement: &Statement,
    reads: &mut TableReads,
) -> ExecResult<Output> {
    let bound = bind_statement(tree, txn, statement)?;
    let bound = if reads.folds_constants() {
        fold_statement(bound)
    } else {
        bound
    };
    match bound {
        BoundStatement::Select(select) => {
            exec_select::select(tree, txn, &select, reads).map(Output::Rows)
        }
        BoundStatement::Insert(insert) => atomically(tree, txn, |tree| {
            let mut changes = Vec::new();
            let affected = exec_insert::insert(tree, txn, &insert, &mut changes)?;
            StatementCheck::run(tree, txn, changes)?;
            Ok(affected)
        })
        .map(Output::Affected),
        BoundStatement::Update(update) => atomically(tree, txn, |tree| {
            let mut changes = Vec::new();
            let affected = exec_update::update(tree, txn, &update, &mut changes, reads)?;
            StatementCheck::run(tree, txn, changes)?;
            Ok(affected)
        })
        .map(Output::Affected),
        BoundStatement::Delete(delete) => atomically(tree, txn, |tree| {
            let mut changes = Vec::new();
            let affected = exec_delete::delete(tree, txn, &delete, &mut changes, reads)?;
            StatementCheck::run(tree, txn, changes)?;
            Ok(affected)
        })
        .map(Output::Affected),
        BoundStatement::CreateTable(create) => {
            atomically(tree, txn, |tree| exec_ddl::create_table(tree, txn, &create))
                .map(|()| Output::Ddl)
        }
        BoundStatement::DropTable(drop) => {
            atomically(tree, txn, |tree| exec_ddl::drop_table(tree, txn, &drop))
                .map(|()| Output::Ddl)
        }
        BoundStatement::CreateIndex(create) => {
            atomically(tree, txn, |tree| exec_ddl::create_index(tree, txn, &create))
                .map(|()| Output::Ddl)
        }
        BoundStatement::DropIndex(drop) => {
            atomically(tree, txn, |tree| exec_ddl::drop_index(tree, txn, &drop))
                .map(|()| Output::Ddl)
        }
        BoundStatement::Control(_) => Err(ExecError::TransactionControl),
    }
}

/// Runs one statement that writes, as a unit. A mark is taken first. If `run` fails, the transaction
/// is rolled back to the mark before the error is returned, so the failed statement leaves nothing
/// written. If that rollback itself fails, its error is returned instead, because the writes may
/// then still be there and the caller must roll the transaction back.
fn atomically<V: Vfs, T>(
    tree: &mut BTree<V>,
    txn: TxnId,
    run: impl FnOnce(&mut BTree<V>) -> ExecResult<T>,
) -> ExecResult<T> {
    let mark = tree.mark(txn).map_err(RowError::from)?;
    match run(tree) {
        Ok(value) => Ok(value),
        Err(error) => {
            tree.rollback_to(txn, mark).map_err(RowError::from)?;
            Err(error)
        }
    }
}

/// Binds the statement against the catalog as `txn` sees it.
///
/// A catalog read that fails looks like a missing name to the binder, so the storage error is
/// reported first when there is one.
pub(crate) fn bind_statement<V: Vfs>(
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
