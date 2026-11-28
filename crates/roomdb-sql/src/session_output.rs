//! What one statement run by a session returns.

use crate::output::Output;

/// The result of one call to [`crate::Session::execute`].
#[derive(Debug, Clone, PartialEq)]
pub enum SessionOutput {
    /// A statement the executor ran, with its output.
    Statement(Output),
    /// BEGIN opened an explicit transaction.
    Begun,
    /// COMMIT made the transaction durable and ended it.
    Committed,
    /// ROLLBACK undid the transaction and ended it.
    RolledBack,
    /// SAVEPOINT recorded a savepoint in the open transaction.
    Savepoint,
    /// RELEASE dropped a savepoint and kept the work done after it.
    Released,
    /// SET TRANSACTION set the isolation level of the open transaction.
    TransactionSet,
    /// ROLLBACK TO undid the work done after a savepoint. The savepoint stays open, and so does the
    /// transaction.
    RolledBackTo,
}
