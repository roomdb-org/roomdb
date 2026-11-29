//! Transaction control: BEGIN, SET TRANSACTION, COMMIT, ROLLBACK, SAVEPOINT, RELEASE and
//! ROLLBACK TO.
//!
//! The session state runs these itself. Every other statement goes to the executor through
//! `SessionState::run_statement`.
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
//! # SET TRANSACTION
//!
//! - SET TRANSACTION ISOLATION LEVEL x works inside an explicit transaction before its first
//!   statement. It sets the transaction's level to x, overriding the level BEGIN named. A second one
//!   before the first statement is allowed, and the last one wins.
//! - Once a statement has run in the transaction (a query, DML, DDL or SAVEPOINT, whether it
//!   succeeded or failed), it fails with `SetTransactionTooLate`. The transaction is not doomed: it
//!   stays open, at its level, with its work and savepoints.
//! - Outside an explicit transaction it fails with `NoTransaction`, and nothing changes.
//!
//! BEGIN starts the storage transaction at once, and storage fixes the level for a transaction's
//! life. So SET TRANSACTION begins a new storage transaction at the new level, then rolls back the
//! one BEGIN started. That transaction has read and written nothing, so its rollback undoes
//! nothing, and storage's rollback drops it from the age limit, the serializable dependency tracker
//! and the level table. The new transaction's snapshot is taken at the SET TRANSACTION, which is
//! after BEGIN and before the first statement, so the transaction behaves exactly as if it had been
//! begun at that moment with `BEGIN TRANSACTION ISOLATION LEVEL x`. Its age is counted from the SET
//! TRANSACTION too, the same as ROLLBACK followed by a new BEGIN would give. The new transaction is
//! begun before the old one is rolled back, so a failed begin leaves the old transaction open at
//! its old level.
//!
//! # Ending a transaction
//!
//! COMMIT and ROLLBACK end the transaction and drop every savepoint when they succeed. A COMMIT that
//! storage refuses with a conflict (the transaction was doomed, or it closed a dependency cycle), or
//! that finds the transaction expired, ends the transaction too. Storage has already rolled it back,
//! so the session does not roll it back again: the transaction is closed, and ROLLBACK after it fails
//! with `NoTransaction`.
//!
//! A COMMIT whose log sync fails is different. Storage aborts the transaction when the wait fails,
//! so it is ended in storage, but the session keeps a marker for it. ROLLBACK then succeeds and
//! clears the marker without a storage call. Until that ROLLBACK, every other statement fails with
//! `TransactionAborted`. Any other COMMIT failure leaves the transaction open, and the caller may
//! ROLLBACK it.

use roomdb_common::Error as StorageError;
use roomdb_common::Vfs;
use roomdb_storage::{BTree, Isolation, TxnId};

use crate::ast::{IsolationLevel, Statement};
use crate::session_error::{SessionError, SessionResult};
use crate::session_output::SessionOutput;
use crate::session_state::{SessionState, SessionStep};

impl SessionState {
    /// Runs transaction control, or hands any other statement to the statement path.
    pub(crate) fn dispatch<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        statement: &Statement,
    ) -> SessionResult<SessionStep> {
        match statement {
            Statement::Begin { isolation } => self.begin(tree, *isolation).map(SessionStep::Done),
            Statement::Commit => self.request_commit(),
            Statement::Rollback { savepoint: None } => self.rollback(tree).map(SessionStep::Done),
            Statement::Rollback {
                savepoint: Some(name),
            } => self.rollback_to(tree, name).map(SessionStep::Done),
            Statement::Savepoint { name } => {
                if self.txn.is_some() {
                    self.statement_run = true;
                }
                self.savepoint(tree, name).map(SessionStep::Done)
            }
            Statement::ReleaseSavepoint { name } => self.release(name).map(SessionStep::Done),
            Statement::SetTransaction { isolation } => self
                .set_transaction(tree, *isolation)
                .map(SessionStep::Done),
            Statement::CreateTable(_)
            | Statement::DropTable(_)
            | Statement::CreateIndex(_)
            | Statement::DropIndex(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Select(_) => self.run_statement(tree, statement),
        }
    }

    /// BEGIN: opens the explicit transaction at the level named, or serializable by default.
    fn begin<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        isolation: Option<IsolationLevel>,
    ) -> SessionResult<SessionOutput> {
        if self.txn.is_some() {
            return Err(SessionError::TransactionAlreadyOpen);
        }
        let txn = tree.begin_with(storage_level(isolation))?;
        self.txn = Some(txn);
        self.statement_run = false;
        Ok(SessionOutput::Begun)
    }

    /// SET TRANSACTION: replaces the open transaction, before its first statement, with one at
    /// `isolation`. See the module docs for why this is the same as beginning at that level.
    fn set_transaction<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        isolation: IsolationLevel,
    ) -> SessionResult<SessionOutput> {
        let old = self.open_txn()?;
        if self.statement_run {
            return Err(SessionError::SetTransactionTooLate);
        }
        let new = tree.begin_with(storage_level(Some(isolation)))?;
        if let Err(error) = tree.rollback(old) {
            // Keep the old transaction as the open one, and drop the new one, which holds nothing.
            let _ = tree.rollback(new);
            return Err(error.into());
        }
        self.txn = Some(new);
        Ok(SessionOutput::TransactionSet)
    }

    /// COMMIT: asks the caller to commit the open transaction. Nothing is committed here, so the
    /// caller can run the commit without holding the tree lock. See [`SessionState::finish_commit`].
    pub(crate) fn request_commit(&mut self) -> SessionResult<SessionStep> {
        let txn = self.open_txn()?;
        Ok(SessionStep::Commit {
            txn,
            on_success: SessionOutput::Committed,
        })
    }

    /// Ends a COMMIT whose commit the caller ran, with the storage result `outcome`. On success the
    /// transaction ends and `on_success` is returned. On a failed begin the transaction ends too if
    /// storage ended it (see [`storage_ended`]). On a failed log sync storage has aborted it, so the
    /// session marks it aborted, and ROLLBACK clears the mark. The error is returned in every case.
    /// Any other failed begin leaves the transaction open.
    ///
    /// # Errors
    ///
    /// [`crate::SessionError::Storage`] for a failed commit.
    pub fn finish_commit(
        &mut self,
        on_success: SessionOutput,
        outcome: Result<(), CommitFailure>,
    ) -> SessionResult<SessionOutput> {
        match outcome {
            Ok(()) => {
                self.end_transaction();
                Ok(on_success)
            }
            Err(CommitFailure::Begin(error)) => {
                if storage_ended(&error) {
                    self.end_transaction();
                }
                Err(error.into())
            }
            Err(CommitFailure::Sync(error)) => {
                // Storage aborted the transaction when its wait failed. An autocommit statement has
                // no caller to ROLLBACK it, so it ends here. An explicit one keeps a marker, so that
                // ROLLBACK finds it and ends it without a storage call.
                if self.autocommit {
                    self.end_transaction();
                } else {
                    self.aborted = true;
                }
                Err(error.into())
            }
        }
    }

    /// ROLLBACK: undoes the open transaction and ends it. A failure leaves the transaction open. A
    /// transaction that storage aborted after a failed log sync has nothing left to undo, so
    /// ROLLBACK ends it without calling storage.
    pub(crate) fn rollback<V: Vfs>(&mut self, tree: &mut BTree<V>) -> SessionResult<SessionOutput> {
        if self.aborted {
            self.end_transaction();
            return Ok(SessionOutput::RolledBack);
        }
        let txn = self.open_txn()?;
        tree.rollback(txn)?;
        self.end_transaction();
        Ok(SessionOutput::RolledBack)
    }

    /// SAVEPOINT name: records the current mark of the open transaction under `name`.
    fn savepoint<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        name: &str,
    ) -> SessionResult<SessionOutput> {
        let txn = self.open_txn()?;
        let mark = tree.mark(txn)?;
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
    fn rollback_to<V: Vfs>(
        &mut self,
        tree: &mut BTree<V>,
        name: &str,
    ) -> SessionResult<SessionOutput> {
        let txn = self.open_txn()?;
        let index = self.savepoint_index(name)?;
        let mark = self.savepoints.mark(index);
        tree.rollback_to(txn, mark)?;
        self.savepoints.keep_through(index);
        Ok(SessionOutput::RolledBackTo)
    }

    /// The transaction the session has open, or `NoTransaction`.
    fn open_txn(&self) -> SessionResult<TxnId> {
        if self.aborted {
            return Err(SessionError::TransactionAborted);
        }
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
        self.aborted = false;
        self.autocommit = false;
        self.statement_run = false;
        self.savepoints.clear();
    }
}

/// Why a COMMIT's storage commit failed. [`SessionState::finish_commit`] acts on the phase, because
/// the two phases leave the transaction in different states in storage.
#[derive(Debug)]
pub enum CommitFailure {
    /// The commit failed before its log sync was waited for, or while it was published. Storage
    /// ended the transaction only for the errors [`storage_ended`] names.
    Begin(StorageError),
    /// The wait for the commit's log sync failed. Storage has aborted the transaction.
    Sync(StorageError),
}

impl CommitFailure {
    /// The storage error, for a caller that does not need the phase.
    pub fn into_error(self) -> StorageError {
        match self {
            Self::Begin(error) | Self::Sync(error) => error,
        }
    }
}

/// Commits `txn` on `tree` and says which phase failed. [`BTree::commit`] does the same, but it
/// returns one error for both phases. A read-only tree ends a snapshot, which has no log sync.
pub(crate) fn commit_in_tree<V: Vfs>(tree: &mut BTree<V>, txn: TxnId) -> Result<(), CommitFailure> {
    if tree.is_read_only() {
        return tree.commit(txn).map_err(CommitFailure::Begin);
    }
    let end = tree.commit_begin(txn).map_err(CommitFailure::Begin)?;
    match tree.commit_group().wait_durable(end) {
        Ok(()) => tree.commit_finish(txn).map_err(CommitFailure::Begin),
        Err(error) => {
            tree.commit_abandon(txn);
            Err(CommitFailure::Sync(error))
        }
    }
}

/// The storage level for the isolation named in BEGIN or SET TRANSACTION. Serializable when none is
/// named, as the database default is.
fn storage_level(isolation: Option<IsolationLevel>) -> Isolation {
    match isolation {
        None | Some(IsolationLevel::Serializable) => Isolation::Serializable,
        Some(IsolationLevel::Snapshot) => Isolation::Snapshot,
        Some(IsolationLevel::ReadCommitted) => Isolation::ReadCommitted,
    }
}

/// Whether a failed COMMIT's begin phase has already ended the transaction in storage. A conflict at
/// commit rolls the transaction back, and an expired transaction was rolled back when it expired.
/// A failed log sync is not listed here: it is [`CommitFailure::Sync`], which always ends it.
fn storage_ended(error: &StorageError) -> bool {
    matches!(
        error,
        StorageError::Conflict(_) | StorageError::TransactionTooOld
    )
}
