use std::sync::{Arc, Mutex};

use crate::{Output, ResultSet};
use roomdb_common::Vfs;
use roomdb_sql::{SessionOutput, SessionState};
use roomdb_storage::BTree;

use crate::lock;
use crate::sql_error::SqlError;
use crate::sql_script;

/// A connection to a database, for one caller. It runs SQL in which the transaction is written in
/// the text: BEGIN, COMMIT, ROLLBACK, SAVEPOINT, RELEASE, ROLLBACK TO and SET TRANSACTION. Obtain
/// one from [`crate::Database::connect`].
///
/// A connection holds at most one open transaction, and its statements run in that transaction
/// until COMMIT or ROLLBACK ends it. Outside a transaction each statement runs in its own
/// serializable transaction and commits when it succeeds. Clones of a [`crate::Database`] share
/// the database, so a connection's committed work is seen by every handle once it commits.
///
/// # Transactions
///
/// - BEGIN opens a transaction at the isolation level it names, or serializable. A second BEGIN
///   while one is open fails with [`crate::SqlErrorKind::TransactionState`] and changes nothing.
/// - SET TRANSACTION ISOLATION LEVEL sets the level of the open transaction. It works only before
///   the transaction's first statement. After one has run (a query, DML, DDL or SAVEPOINT, whether
///   it succeeded or failed) it fails with `TransactionState` and the transaction stays open at its
///   level. With no transaction open it also fails with `TransactionState`.
/// - A statement that fails inside a transaction is undone alone. The transaction stays open. A
///   conflict that dooms the transaction (a write to a row a transaction committed after this one
///   began) fails the statement, and every later statement fails with a conflict until ROLLBACK.
/// - COMMIT makes the transaction durable and ends it. A COMMIT refused with a conflict also ends
///   it, so the next ROLLBACK fails with `TransactionState`. Any other COMMIT failure leaves the
///   transaction open.
/// - ROLLBACK undoes the transaction and ends it.
///
/// # Savepoints
///
/// SAVEPOINT name records a point in the open transaction. ROLLBACK TO name undoes the writes made
/// after that point, and keeps the savepoint open. RELEASE name drops the savepoint and any taken
/// after it, and keeps the work. A name taken twice resolves to the newer savepoint. All three fail
/// with `TransactionState` outside a transaction, or when no savepoint has that name. Committing or
/// rolling back the transaction drops every savepoint.
///
/// # Scripts and outputs
///
/// [`Connection::execute`] runs its statements in order and stops at the first error. The
/// statements before a failing one keep their effects, and the transaction, if one is open, stays
/// open. Outside a transaction, each statement commits on its own, so a script is not atomic: write
/// BEGIN and COMMIT in the text to make it one. Transaction control returns no output, so
/// [`Connection::execute`] returns one entry per statement that does, in order. The error's
/// statement index counts every statement in the script.
///
/// # Locking
///
/// A connection locks the database only for the length of one call. Other handles run between
/// calls, and a transaction's keys stay locked until it ends.
///
/// # Dropping
///
/// Dropping a connection rolls back its open transaction, as dropping a [`crate::Transaction`]
/// does. Its writes are discarded and its keys are released, so another handle can write them at
/// once. Dropping a connection with no open transaction does nothing. The rollback's error cannot
/// be reported from drop, so it is ignored. A transaction that the writer already expired for age
/// (see [`crate::Options::max_transaction_age`]) is released the same way. Commit or roll back
/// explicitly to see the result or any error.
pub struct Connection<V: Vfs> {
    tree: Arc<Mutex<BTree<V>>>,
    state: SessionState,
}

impl<V: Vfs> std::fmt::Debug for Connection<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("in_transaction", &self.state.in_transaction())
            .finish_non_exhaustive()
    }
}

impl<V: Vfs> Connection<V> {
    pub(crate) fn new(tree: Arc<Mutex<BTree<V>>>) -> Self {
        Self {
            tree,
            state: SessionState::default(),
        }
    }

    /// Runs a script of `;`-separated SQL statements, in this connection's transaction if one is
    /// open, and otherwise statement by statement in autocommit. Returns one output per statement
    /// that returns one. Transaction control returns none.
    ///
    /// # Errors
    ///
    /// A [`SqlError`]. A transaction state error is [`crate::SqlErrorKind::TransactionState`]. A
    /// conflict ([`SqlError::is_conflict`]) is retryable: ROLLBACK the transaction, then run it again.
    /// See the type's docs for what a failure leaves open.
    pub fn execute(&mut self, sql: &str) -> Result<Vec<Output>, SqlError> {
        let statements = sql_script::parse(sql)?;
        let run = {
            let mut tree = lock(&self.tree);
            self.state.run_script(&mut *tree, &statements)
        };
        match run {
            Ok(outputs) => Ok(outputs
                .into_iter()
                .filter_map(statement_output)
                .map(Output::from_sql)
                .collect()),
            Err(failure) => Err(SqlError::session(failure.error).at(failure.outputs.len())),
        }
    }

    /// Runs exactly one SELECT, in this connection's transaction if one is open, and returns its
    /// rows.
    ///
    /// # Errors
    ///
    /// [`crate::SqlErrorKind::NotAQuery`] for anything but one SELECT, and otherwise as
    /// [`Connection::execute`].
    pub fn query(&mut self, sql: &str) -> Result<ResultSet, SqlError> {
        let statements = sql_script::parse(sql)?;
        sql_script::check_query(&statements)?;
        let [statement] = statements.as_slice() else {
            return Err(SqlError::not_a_query());
        };
        let output = {
            let mut tree = lock(&self.tree);
            self.state.execute(&mut *tree, statement)
        };
        match output.map_err(SqlError::session)? {
            SessionOutput::Statement(roomdb_sql::Output::Rows(rows)) => {
                Ok(ResultSet::from_sql(rows))
            }
            _ => Err(SqlError::not_a_query()),
        }
    }
}

impl<V: Vfs> Drop for Connection<V> {
    fn drop(&mut self) {
        if !self.state.in_transaction() {
            return;
        }
        // ROLLBACK runs through the same session path as ROLLBACK in SQL text, which ends in the
        // storage rollback that Transaction's drop calls. The text is a constant, so it parses.
        // An error cannot be reported from drop and is ignored.
        if let Ok(rollback) = sql_script::parse("ROLLBACK") {
            let _ = self.state.run_script(&mut *lock(&self.tree), &rollback);
        }
    }
}

/// The output of a statement the executor ran. Transaction control has none.
fn statement_output(output: SessionOutput) -> Option<roomdb_sql::Output> {
    match output {
        SessionOutput::Statement(output) => Some(output),
        _ => None,
    }
}
