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
use crate::session_error::SessionResult;
use crate::session_output::SessionOutput;

/// The transaction state of one session. See [`crate::Session`] for the rules, which apply to every
/// caller of this type.
#[derive(Debug, Default)]
pub struct SessionState {
    pub(crate) txn: Option<TxnId>,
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
    ///
    /// # Errors
    ///
    /// As [`crate::Session::execute`].
    pub fn execute<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        statement: &Statement,
    ) -> SessionResult<SessionOutput> {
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
    ) -> SessionResult<SessionOutput> {
        match self.txn {
            Some(txn) => {
                self.statement_run = true;
                Ok(SessionOutput::Statement(crate::execute::execute(
                    tree, txn, statement,
                )?))
            }
            None => self.autocommit(tree, statement),
        }
    }

    /// Runs one statement in its own serializable transaction. The transaction is recorded as the
    /// open one while it runs, so that a failure that leaves it open is visible to the caller.
    fn autocommit<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        statement: &Statement,
    ) -> SessionResult<SessionOutput> {
        let txn = tree.begin()?;
        self.txn = Some(txn);
        match crate::execute::execute(tree, txn, statement) {
            Ok(output) => {
                self.commit(tree)?;
                Ok(SessionOutput::Statement(output))
            }
            Err(error) => {
                self.rollback(tree)?;
                Err(error.into())
            }
        }
    }
}
