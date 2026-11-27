//! Transaction control: BEGIN, COMMIT, ROLLBACK, SAVEPOINT, RELEASE and ROLLBACK TO.
//!
//! The session runs these itself. Every other statement goes to the executor through
//! `Session::run_statement`.
//!
//! # Savepoint rules
//!
//! - SAVEPOINT name records the transaction's current mark under `name`. It fails outside a
//!   transaction.
//! - RELEASE name drops that savepoint and every savepoint taken after it. The work stays. It fails
//!   outside a transaction, and when no savepoint has that name.
//! - ROLLBACK TO name undoes the writes made after the savepoint, and drops the savepoints taken
//!   after it. The named savepoint stays open. It fails outside a transaction, and when no savepoint
//!   has that name. A failure changes nothing: the savepoints stay as they were.
//! - A name taken twice resolves to the newer savepoint.
//! - A savepoint is not dropped by a failed statement. The executor rolls back only the statement.
//!
//! # Ending a transaction
//!
//! COMMIT and ROLLBACK end the transaction and drop every savepoint when they succeed. A COMMIT that
//! storage refuses with a conflict (the transaction was doomed, or it closed a dependency cycle), or
//! that finds the transaction expired, ends the transaction too. Storage has already rolled it back,
//! so the session does not roll it back again: the transaction is closed, and ROLLBACK after it fails
//! with `NoTransaction`. Any other COMMIT failure leaves the transaction open, and the caller may
//! ROLLBACK it.

use roomdb_common::Error as StorageError;
use roomdb_common::Vfs;
use roomdb_storage::{Isolation, TxnId};

use crate::ast::{IsolationLevel, Statement};
use crate::session::Session;
use crate::session_error::{SessionError, SessionResult};
use crate::session_output::SessionOutput;

impl<V: Vfs> Session<V> {
    /// Runs transaction control, or hands any other statement to the statement path.
    pub(crate) fn dispatch(&mut self, statement: &Statement) -> SessionResult<SessionOutput> {
        match statement {
            Statement::Begin { isolation } => self.begin(*isolation),
            Statement::Commit => self.commit(),
            Statement::Rollback { savepoint: None } => self.rollback(),
            Statement::Rollback {
                savepoint: Some(name),
            } => self.rollback_to(name),
            Statement::Savepoint { name } => self.savepoint(name),
            Statement::ReleaseSavepoint { name } => self.release(name),
            Statement::SetTransaction { .. } => Err(SessionError::SetTransactionUnsupported),
            Statement::CreateTable(_)
            | Statement::DropTable(_)
            | Statement::CreateIndex(_)
            | Statement::DropIndex(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Select(_) => self.run_statement(statement),
        }
    }

    /// BEGIN: opens the explicit transaction at the level named, or serializable by default.
    fn begin(&mut self, isolation: Option<IsolationLevel>) -> SessionResult<SessionOutput> {
        if self.txn.is_some() {
            return Err(SessionError::TransactionAlreadyOpen);
        }
        let txn = self.tree.begin_with(storage_level(isolation))?;
        self.txn = Some(txn);
        Ok(SessionOutput::Begun)
    }

    /// COMMIT: makes the open transaction durable and ends it. See the module docs for the failures.
    pub(crate) fn commit(&mut self) -> SessionResult<SessionOutput> {
        let txn = self.open_txn()?;
        match self.tree.commit(txn) {
            Ok(()) => {
                self.end_transaction();
                Ok(SessionOutput::Committed)
            }
            Err(error) => {
                if storage_ended(&error) {
                    self.end_transaction();
                }
                Err(error.into())
            }
        }
    }

    /// ROLLBACK: undoes the open transaction and ends it. A failure leaves the transaction open.
    pub(crate) fn rollback(&mut self) -> SessionResult<SessionOutput> {
        let txn = self.open_txn()?;
        self.tree.rollback(txn)?;
        self.end_transaction();
        Ok(SessionOutput::RolledBack)
    }

    /// SAVEPOINT name: records the current mark of the open transaction under `name`.
    fn savepoint(&mut self, name: &str) -> SessionResult<SessionOutput> {
        let txn = self.open_txn()?;
        let mark = self.tree.mark(txn)?;
        self.savepoints.push(name.to_owned(), mark);
        Ok(SessionOutput::Savepoint)
    }

    /// RELEASE name: drops the savepoint and every savepoint after it. The work is kept.
    fn release(&mut self, name: &str) -> SessionResult<SessionOutput> {
        self.open_txn()?;
        let index = self.savepoint_index(name)?;
        self.savepoints.release_from(index);
        Ok(SessionOutput::Released)
    }

    /// ROLLBACK TO name: undoes the writes after the savepoint and drops the savepoints after it.
    /// Storage refuses a rollback for a reason that leaves the savepoints unchanged, so the stack is
    /// updated only after storage succeeds.
    fn rollback_to(&mut self, name: &str) -> SessionResult<SessionOutput> {
        let txn = self.open_txn()?;
        let index = self.savepoint_index(name)?;
        let mark = self.savepoints.mark(index);
        self.tree.rollback_to(txn, mark)?;
        self.savepoints.keep_through(index);
        Ok(SessionOutput::RolledBackTo)
    }

    /// The transaction the session has open, or `NoTransaction`.
    fn open_txn(&self) -> SessionResult<TxnId> {
        self.txn.ok_or(SessionError::NoTransaction)
    }

    /// The position of the newest savepoint named `name`, or `SavepointNotFound`.
    fn savepoint_index(&self, name: &str) -> SessionResult<usize> {
        self.savepoints
            .newest(name)
            .ok_or_else(|| SessionError::SavepointNotFound {
                name: name.to_owned(),
            })
    }

    /// Forgets the open transaction and every savepoint in it.
    fn end_transaction(&mut self) {
        self.txn = None;
        self.savepoints.clear();
    }
}

/// The storage level for the isolation named in BEGIN. Serializable when none is named, as the
/// database default is.
fn storage_level(isolation: Option<IsolationLevel>) -> Isolation {
    match isolation {
        None | Some(IsolationLevel::Serializable) => Isolation::Serializable,
        Some(IsolationLevel::Snapshot) => Isolation::Snapshot,
        Some(IsolationLevel::ReadCommitted) => Isolation::ReadCommitted,
    }
}

/// Whether a failed COMMIT has already ended the transaction in storage. A conflict at commit
/// rolls the transaction back, and an expired transaction was rolled back when it expired.
fn storage_ended(error: &StorageError) -> bool {
    matches!(
        error,
        StorageError::Conflict(_) | StorageError::TransactionTooOld
    )
}
