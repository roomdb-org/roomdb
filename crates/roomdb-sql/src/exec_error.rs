//! Errors from running a statement: the binder's refusals, the row and catalog layers, evaluation,
//! and transaction control, which the executor does not run.

use crate::catalog_error::CatalogError;
use crate::error::Error;
use crate::eval_error::EvalError;
use crate::row_error::RowError;

/// Result type for [`crate::execute`].
pub type ExecResult<T> = std::result::Result<T, ExecError>;

/// Why a statement could not run. The executor has already rolled the statement back when this is
/// returned, so the transaction stays open. An error that dooms the transaction is the exception,
/// and then the caller must roll back (see [`crate::execute`]).
#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    /// The binder refused the statement: an unknown name, a type mismatch, a duplicate, or a
    /// construct the executor does not run (joins, a UNIQUE constraint in CREATE TABLE).
    #[error(transparent)]
    Bind(#[from] Error),
    /// The row layer refused the statement: a constraint, a value that cannot be stored, a missing
    /// primary key, or a storage failure.
    #[error(transparent)]
    Row(#[from] RowError),
    /// The catalog refused a CREATE or DROP, or a catalog read failed.
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// An expression failed at run time, such as an integer overflow or a division by zero.
    #[error(transparent)]
    Eval(#[from] EvalError),
    /// BEGIN, COMMIT, ROLLBACK, SAVEPOINT and SET TRANSACTION are for the caller, who owns the
    /// transaction. The executor does not run them.
    #[error("transaction control is run by the caller, not by the executor")]
    TransactionControl,
}

impl ExecError {
    /// Whether this is a write conflict with another open transaction, or a doom. The statement has
    /// been rolled back. The caller may retry it once the other transaction ends, unless the
    /// transaction is doomed, and then it must roll back (see [`crate::execute`]).
    pub fn is_conflict(&self) -> bool {
        match self {
            Self::Row(error) => error.is_conflict(),
            Self::Catalog(error) => error.is_conflict(),
            Self::Bind(_) | Self::Eval(_) | Self::TransactionControl => false,
        }
    }
}

#[cfg(test)]
#[path = "exec_error_tests.rs"]
mod tests;
