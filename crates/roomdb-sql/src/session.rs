//! A session: one database connection that runs parsed SQL statements, with at most one open transaction.
//!
//! The session owns one storage handle. A statement outside an explicit transaction runs in
//! autocommit: it gets its own serializable transaction, which commits when the statement succeeds
//! and rolls back when it fails. BEGIN opens an explicit transaction. The statements after it run in
//! that transaction until COMMIT or ROLLBACK ends it. Transaction control is in `session_control.rs`.
//! The transaction state is in `session_state.rs`, which a caller can use on a tree it shares.

use roomdb_common::Vfs;
use roomdb_storage::BTree;

use crate::ast::Statement;
use crate::script_failure::ScriptFailure;
use crate::session_error::SessionResult;
use crate::session_output::SessionOutput;
use crate::session_state::SessionState;

/// One connection to a RoomDB database. It runs parsed SQL statements and owns their transactions.
///
/// The session never parses text. It takes a [`Statement`], which the caller parsed with
/// [`crate::parse`].
///
/// # Transactions
///
/// - Outside an explicit transaction, each statement is autocommit. It runs in a serializable
///   transaction, which commits on success. On failure the transaction is rolled back, so a failed
///   autocommit statement leaves nothing behind.
/// - BEGIN opens an explicit transaction, at the isolation level it names or serializable by
///   default. At most one is open. A second BEGIN fails with
///   [`crate::SessionError::TransactionAlreadyOpen`] and changes nothing.
/// - SET TRANSACTION ISOLATION LEVEL sets the level of the open explicit transaction, overriding
///   the level BEGIN named, but only before the transaction's first statement. A later one wins over
///   an earlier one. After a statement (a query, DML, DDL or SAVEPOINT) has run in the transaction,
///   it fails with [`crate::SessionError::SetTransactionTooLate`] and leaves the transaction open,
///   usable and at its level. Outside an explicit transaction it fails with
///   [`crate::SessionError::NoTransaction`]. See `session_control.rs`.
/// - A statement that fails inside an explicit transaction is rolled back to its own start, as the
///   executor does. The transaction stays open and usable, and the error is returned.
/// - A statement that dooms the transaction, which is a conflict with a write made after BEGIN, also
///   fails. The transaction then refuses every later statement, reads included, until ROLLBACK ends
///   it. COMMIT on a doomed transaction returns the conflict and ends the transaction, so ROLLBACK
///   after it fails with [`crate::SessionError::NoTransaction`]. See `session_control.rs`.
/// - Dropping a session does not end an open explicit transaction. The storage handle keeps it until
///   the database is reopened, the same as dropping the [`BTree`] directly.
///
/// # Savepoints
///
/// SAVEPOINT, RELEASE and ROLLBACK TO work only inside an explicit transaction. The rules are in
/// `session_control.rs`.
pub struct Session<V: Vfs> {
    pub(crate) tree: BTree<V>,
    pub(crate) state: SessionState,
}

impl<V: Vfs> std::fmt::Debug for Session<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("in_transaction", &self.in_transaction())
            .field("savepoints", &self.state.savepoints)
            .finish_non_exhaustive()
    }
}

impl<V: Vfs> Session<V> {
    /// Starts a session on `tree`. No transaction is open.
    pub fn new(tree: BTree<V>) -> Self {
        Self {
            tree,
            state: SessionState::default(),
        }
    }

    /// Whether an explicit transaction is open. An autocommit statement never leaves one open.
    pub fn in_transaction(&self) -> bool {
        self.state.in_transaction()
    }

    /// Runs one parsed statement and returns its output.
    ///
    /// Transaction control is run by the session. Every other statement goes to the executor, in
    /// the open transaction, or in its own autocommit transaction when none is open. See
    /// [`Session`] for what a failure leaves behind.
    ///
    /// # Errors
    ///
    /// - [`crate::SessionError::TransactionAlreadyOpen`] for BEGIN inside a transaction.
    /// - [`crate::SessionError::NoTransaction`] for COMMIT, ROLLBACK, SAVEPOINT, RELEASE, ROLLBACK
    ///   TO or SET TRANSACTION with no transaction open.
    /// - [`crate::SessionError::SavepointNotFound`] for RELEASE or ROLLBACK TO a name that is not open.
    /// - [`crate::SessionError::SetTransactionTooLate`] for SET TRANSACTION after a statement has run
    ///   in the transaction.
    /// - [`crate::SessionError::Exec`] for a statement the executor refused or failed.
    /// - [`crate::SessionError::Storage`] for a storage failure on a transaction call.
    pub fn execute(&mut self, statement: &Statement) -> SessionResult<SessionOutput> {
        self.state.execute(&mut self.tree, statement)
    }

    /// Runs the statements of a script in order and stops at the first error.
    ///
    /// Each statement runs as [`Session::execute`] runs it, so the transaction state carries from
    /// one statement to the next. On success the outputs are returned in order. On failure the
    /// outputs of the statements that ran before the failing one are returned with the error, and
    /// the statements after it do not run.
    ///
    /// # Errors
    ///
    /// Returns [`ScriptFailure`] at the first statement that fails.
    pub fn run_script(
        &mut self,
        statements: &[Statement],
    ) -> Result<Vec<SessionOutput>, ScriptFailure> {
        self.state.run_script(&mut self.tree, statements)
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
