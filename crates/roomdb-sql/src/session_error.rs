//! Errors from a session: transaction-state refusals, savepoint lookups, and the executor and
//! storage errors that a statement or a transaction call returns.

use roomdb_common::Error as StorageError;

use crate::exec_error::ExecError;

/// Result type for [`crate::Session`].
pub type SessionResult<T> = std::result::Result<T, SessionError>;

/// Why a session call failed.
///
/// A failed statement inside an explicit transaction leaves that transaction open, except when the
/// error is a conflict that dooms it. See [`crate::Session`] for what each call leaves behind.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// BEGIN was given while a transaction is already open. The open transaction is unchanged.
    #[error("a transaction is already open; COMMIT or ROLLBACK it first")]
    TransactionAlreadyOpen,
    /// COMMIT, ROLLBACK, SAVEPOINT, RELEASE, ROLLBACK TO or SET TRANSACTION was given with no
    /// transaction open.
    #[error("no transaction is open")]
    NoTransaction,
    /// RELEASE or ROLLBACK TO named a savepoint that is not open in the transaction.
    #[error("no savepoint named `{name}` is open in this transaction")]
    SavepointNotFound {
        /// The name as written.
        name: String,
    },
    /// The open transaction was aborted when its COMMIT's log sync failed, and storage has ended it.
    /// Only ROLLBACK is accepted; it ends the transaction, and the statement is not run.
    #[error("the transaction was aborted by a failed log sync; ROLLBACK ends it")]
    TransactionAborted,
    /// SET TRANSACTION was given after a statement had run in the open transaction. The level is
    /// unchanged, and the transaction stays open and usable.
    #[error(
        "SET TRANSACTION must come before any other statement in the transaction; the isolation level is unchanged"
    )]
    SetTransactionTooLate,
    /// The executor refused or failed a statement. See [`ExecError`]. A conflict that dooms the
    /// transaction is one of these, and then the transaction must be rolled back.
    #[error(transparent)]
    Exec(#[from] ExecError),
    /// The storage layer failed on BEGIN, COMMIT, ROLLBACK, a savepoint mark or a rollback to one.
    /// A [`roomdb_common::Error::Conflict`] from COMMIT means the transaction was refused and has
    /// ended. A COMMIT whose log sync failed also ends it in storage, and the session then accepts
    /// only ROLLBACK (see [`SessionError::TransactionAborted`]).
    #[error(transparent)]
    Storage(#[from] StorageError),
}

impl SessionError {
    /// Whether this is a write conflict or a doomed transaction, as [`ExecError::is_conflict`]
    /// reports it.
    pub fn is_conflict(&self) -> bool {
        match self {
            Self::Exec(error) => error.is_conflict(),
            Self::Storage(error) => matches!(error, StorageError::Conflict(_)),
            Self::TransactionAlreadyOpen
            | Self::NoTransaction
            | Self::SavepointNotFound { .. }
            | Self::SetTransactionTooLate
            | Self::TransactionAborted => false,
        }
    }
}
