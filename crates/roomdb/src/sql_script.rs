//! The helpers that every handle's SQL methods share: parsing, the read-only check, and running a
//! parsed script inside one storage transaction.

use roomdb_common::Vfs;
use roomdb_sql::ast::Statement;
use roomdb_storage::{BTree, TxnId};

use crate::sql_error::SqlError;
use crate::{Output, ResultSet};

/// Parses a script.
pub(crate) fn parse(sql: &str) -> Result<Vec<Statement>, SqlError> {
    roomdb_sql::parse(sql).map_err(SqlError::parse)
}

/// Refuses a script for a read-only handle before any of it runs: a statement that writes gives a
/// read-only error, and transaction control gives a transaction-control error. Both name the first
/// statement that is not a SELECT.
pub(crate) fn check_read_only(statements: &[Statement]) -> Result<(), SqlError> {
    for (index, statement) in statements.iter().enumerate() {
        match statement {
            Statement::Select(_) => {}
            Statement::CreateTable(_)
            | Statement::DropTable(_)
            | Statement::CreateIndex(_)
            | Statement::DropIndex(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_) => return Err(SqlError::read_only().at(index)),
            _ => return Err(SqlError::transaction_control().at(index)),
        }
    }
    Ok(())
}

/// Checks that a script is exactly one SELECT, for `query`.
pub(crate) fn check_query(statements: &[Statement]) -> Result<(), SqlError> {
    match statements {
        [Statement::Select(_)] => Ok(()),
        _ => Err(SqlError::not_a_query()),
    }
}

/// Runs each statement in `txn`, in order, and stops at the first error. Each statement is atomic,
/// as [`roomdb_sql::execute`] runs it. The script is not: the statements before a failing one keep
/// their effects in the transaction.
pub(crate) fn run<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    statements: &[Statement],
) -> Result<Vec<Output>, SqlError> {
    let mut outputs = Vec::with_capacity(statements.len());
    for (index, statement) in statements.iter().enumerate() {
        let output =
            roomdb_sql::execute(tree, txn, statement).map_err(|e| SqlError::exec(e).at(index))?;
        outputs.push(Output::from_sql(output));
    }
    Ok(outputs)
}

/// The rows of the single output of a script that [`check_query`] accepted.
pub(crate) fn into_rows(outputs: Vec<Output>) -> ResultSet {
    match outputs.into_iter().next().and_then(Output::into_rows) {
        Some(rows) => rows,
        // `check_query` accepted exactly one SELECT, and a SELECT returns rows.
        None => unreachable!("a checked query returns one row set"),
    }
}
