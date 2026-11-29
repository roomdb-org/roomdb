//! The transaction state of a session: the open transaction, its savepoints, and whether a
//! statement has run in it.
//!
//! The state holds no storage handle. Each call takes the tree it runs on, so a caller can keep a
//! state beside a tree that other handles share, and lock the tree only for one call. [`crate::Session`]
//! pairs a state with a tree it owns.

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::ast::Statement;
use crate::savepoint_stack::SavepointStack;
use crate::script_failure::ScriptFailure;
use crate::session_error::{SessionError, SessionResult};
use crate::session_output::SessionOutput;

/// What one statement leaves for its caller to do. See [`SessionState::step`].
#[derive(Debug)]
pub enum SessionStep {
    /// The statement finished, with this output.
    Done(SessionOutput),
    /// The transaction `txn` must commit before the statement is finished. The caller commits it
    /// and passes the storage result to [`SessionState::finish_commit`], with `on_success` as the
    /// output of a successful commit. A caller that shares its tree commits without holding the
    /// tree lock, so that concurrent commits share a log sync.
    Commit {
        /// The transaction to commit.
        txn: TxnId,
        /// The output of the statement when the commit succeeds.
        on_success: SessionOutput,
    },
}

/// The transaction state of one session. See [`crate::Session`] for the rules, which apply to every
/// caller of this type.
#[derive(Debug, Default)]
pub struct SessionState {
    pub(crate) txn: Option<TxnId>,
    /// Whether storage aborted the open transaction when its COMMIT's log sync failed. Storage has
    /// already ended it, so only ROLLBACK runs, and it clears this without a storage call.
    pub(crate) aborted: bool,
    /// Whether the open transaction is the implicit one of an autocommit statement, not one a
    /// BEGIN opened. Such a transaction has no caller who could ROLLBACK it, so a failed sync ends it.
    pub(crate) autocommit: bool,
    pub(crate) savepoints: SavepointStack,
    /// Whether a statement has run in the open explicit transaction since BEGIN. SET TRANSACTION is
    /// refused once it has. A statement that failed counts, since it may have read.
    pub(crate) statement_run: bool,
}

impl SessionState {
    /// Whether an explicit transaction is open. An autocommit statement never leaves one open.
    pub fn in_transaction(&self) -> bool {
        self.txn.is_some()
    }

    /// Runs one parsed statement on `tree` and returns its output. See [`crate::Session::execute`].
    /// The commit of a COMMIT, or of an autocommit statement, runs here with `tree` held. A caller
    /// that shares its tree uses [`SessionState::step`] instead.
    ///
    /// # Errors
    ///
    /// As [`crate::Session::execute`].
    pub fn execute<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        statement: &Statement,
    ) -> SessionResult<SessionOutput> {
        match self.step(tree, statement)? {
            SessionStep::Done(output) => Ok(output),
            SessionStep::Commit { txn, on_success } => {
                let outcome = crate::session_control::commit_in_tree(tree, txn);
                self.finish_commit(on_success, outcome)
            }
        }
    }

    /// Runs one parsed statement on `tree`. A statement that ends in a commit, which is COMMIT or
    /// an autocommit statement that succeeded, returns [`SessionStep::Commit`] without committing.
    /// The caller then commits the transaction, with the tree lock released if it shares the tree,
    /// and calls [`SessionState::finish_commit`] with the result. Nothing else is left to the caller.
    ///
    /// # Errors
    ///
    /// As [`crate::Session::execute`].
    pub fn step<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        statement: &Statement,
    ) -> SessionResult<SessionStep> {
        self.dispatch(tree, statement)
    }

    /// Runs the statements of a script on `tree` in order and stops at the first error. See
    /// [`crate::Session::run_script`].
    ///
    /// # Errors
    ///
    /// Returns [`ScriptFailure`] at the first statement that fails.
    pub fn run_script<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        statements: &[Statement],
    ) -> Result<Vec<SessionOutput>, ScriptFailure> {
        let mut outputs = Vec::with_capacity(statements.len());
        for statement in statements {
            match self.execute(tree, statement) {
                Ok(output) => outputs.push(output),
                Err(error) => return Err(ScriptFailure { outputs, error }),
            }
        }
        Ok(outputs)
    }

    /// Runs a statement that the executor runs: in the open transaction, or in autocommit.
    pub(crate) fn run_statement<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        statement: &Statement,
    ) -> SessionResult<SessionStep> {
        if self.aborted {
            return Err(SessionError::TransactionAborted);
        }
        match self.txn {
            Some(txn) => {
                self.statement_run = true;
                Ok(SessionStep::Done(SessionOutput::Statement(
                    crate::execute::execute(tree, txn, statement)?,
                )))
            }
            None => self.autocommit(tree, statement),
        }
    }

    /// Runs one statement in its own serializable transaction. The transaction is recorded as the
    /// open one while it runs, so that a failure that leaves it open is visible to the caller. When
    /// the statement succeeds, the commit is left to the caller as [`SessionStep::Commit`].
    fn autocommit<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        statement: &Statement,
    ) -> SessionResult<SessionStep> {
        let txn = tree.begin()?;
        self.txn = Some(txn);
        self.autocommit = true;
        match crate::execute::execute(tree, txn, statement) {
            Ok(output) => Ok(SessionStep::Commit {
                txn,
                on_success: SessionOutput::Statement(output),
            }),
            Err(error) => {
                self.rollback(tree)?;
                Err(error.into())
            }
        }
    }
}
