//! Errors from running SQL through the facade.

use roomdb_common::Error;
use roomdb_sql::{CatalogError, ExecError, RowError, SessionError};

/// What kind of failure a [`SqlError`] is. Callers branch on this, and on
/// [`SqlError::is_conflict`] to decide whether to retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SqlErrorKind {
    /// The text is not valid SQL, or a literal in it cannot be represented.
    Syntax,
    /// The text uses a construct outside what RoomDB runs. The message names it.
    Unsupported,
    /// A name is unknown, ambiguous or given twice, a type does not fit, or a definition is not
    /// well formed.
    Bind,
    /// A row breaks a constraint (NOT NULL, a primary key, UNIQUE, a foreign key, CHECK) or a limit
    /// on stored values.
    Constraint,
    /// An expression failed at run time, such as an integer overflow or a division by zero.
    Eval,
    /// A write conflict with another open transaction, or a doomed transaction. Retryable: roll
    /// the transaction back (a refused commit has already ended it) and run it again.
    Conflict,
    /// A statement that writes was given to a read-only handle: a [`crate::Snapshot`] or a
    /// [`crate::ReadOnly`]. Nothing in the script ran.
    ReadOnly,
    /// BEGIN, COMMIT, ROLLBACK, a savepoint statement or SET TRANSACTION was given to a
    /// [`crate::Transaction`] or [`crate::Snapshot`]. Those handles run no transaction control:
    /// use [`crate::Database::begin_with`] and [`crate::Transaction::commit`] and
    /// [`crate::Transaction::rollback`], or a [`crate::Connection`] for control in SQL text.
    TransactionControl,
    /// A transaction control statement does not fit the open transaction of a
    /// [`crate::Connection`]: BEGIN while one is open, COMMIT, ROLLBACK, a savepoint statement or
    /// SET TRANSACTION with none open, a savepoint name that is not open, or SET TRANSACTION after a
    /// statement has run. The message says which. See [`crate::Connection`] for what each leaves.
    TransactionState,
    /// `query` was given something other than exactly one SELECT.
    NotAQuery,
    /// The storage layer failed, for a reason other than a conflict. [`SqlError::storage_error`]
    /// returns the error.
    Storage,
}

/// Why a SQL call failed.
///
/// It is opaque: read it through [`SqlError::kind`], [`SqlError::is_conflict`],
/// [`SqlError::statement_index`] and [`SqlError::storage_error`], or display it for the message.
#[derive(Debug)]
pub struct SqlError {
    source: Source,
    statement: Option<usize>,
}

#[derive(Debug)]
enum Source {
    Parse(roomdb_sql::Error),
    Exec(Box<ExecError>),
    Storage(Error),
    Session(SessionError),
    ReadOnly,
    TransactionControl,
    NotAQuery,
}

impl SqlError {
    pub(crate) fn parse(error: roomdb_sql::Error) -> Self {
        Self::from_source(Source::Parse(error))
    }

    pub(crate) fn exec(error: ExecError) -> Self {
        match error {
            ExecError::TransactionControl => Self::from_source(Source::TransactionControl),
            error => Self::from_source(Source::Exec(Box::new(error))),
        }
    }

    pub(crate) fn storage(error: Error) -> Self {
        Self::from_source(Source::Storage(error))
    }

    /// An error from a connection's session. Execution and storage errors keep their kinds, so a
    /// conflict stays retryable. The transaction-state errors are [`SqlErrorKind::TransactionState`].
    pub(crate) fn session(error: SessionError) -> Self {
        match error {
            SessionError::Exec(error) => Self::exec(error),
            SessionError::Storage(error) => Self::storage(error),
            error => Self::from_source(Source::Session(error)),
        }
    }

    pub(crate) fn read_only() -> Self {
        Self::from_source(Source::ReadOnly)
    }

    pub(crate) fn transaction_control() -> Self {
        Self::from_source(Source::TransactionControl)
    }

    pub(crate) fn not_a_query() -> Self {
        Self::from_source(Source::NotAQuery)
    }

    pub(crate) fn at(mut self, statement: usize) -> Self {
        self.statement = Some(statement);
        self
    }

    fn from_source(source: Source) -> Self {
        Self {
            source,
            statement: None,
        }
    }

    /// The kind of failure.
    pub fn kind(&self) -> SqlErrorKind {
        match &self.source {
            Source::Parse(error) => parse_kind(error),
            Source::Exec(error) => exec_kind(error),
            Source::Storage(error) => storage_kind(error),
            Source::Session(_) => SqlErrorKind::TransactionState,
            Source::ReadOnly => SqlErrorKind::ReadOnly,
            Source::TransactionControl => SqlErrorKind::TransactionControl,
            Source::NotAQuery => SqlErrorKind::NotAQuery,
        }
    }

    /// Whether this is a write conflict or a doomed transaction, the retryable case. Same as
    /// `kind() == SqlErrorKind::Conflict`.
    pub fn is_conflict(&self) -> bool {
        self.kind() == SqlErrorKind::Conflict
    }

    /// The zero-based position in the script of the statement that failed, or `None` when the
    /// failure is not tied to one statement: a parse error, or a failure to begin or commit the
    /// transaction.
    pub fn statement_index(&self) -> Option<usize> {
        self.statement
    }

    /// The storage error underneath, if there is one, such as [`Error::Conflict`],
    /// [`Error::TransactionTooOld`] or [`Error::SnapshotTooOld`].
    pub fn storage_error(&self) -> Option<&Error> {
        match &self.source {
            Source::Storage(error) => Some(error),
            Source::Exec(error) => match error.as_ref() {
                ExecError::Row(RowError::Storage(error))
                | ExecError::Catalog(CatalogError::Storage(error)) => Some(error),
                _ => None,
            },
            _ => None,
        }
    }
}

impl std::fmt::Display for SqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(index) = self.statement {
            write!(f, "statement {}: ", index + 1)?;
        }
        match &self.source {
            Source::Parse(error) => write!(f, "{error}"),
            Source::Exec(error) => write!(f, "{error}"),
            Source::Storage(error) => write!(f, "{error}"),
            Source::Session(error) => write!(f, "{error}"),
            Source::ReadOnly => write!(f, "this handle is read-only, so it runs only SELECT"),
            Source::TransactionControl => write!(
                f,
                "transaction control is not run from SQL text; use the transaction handle"
            ),
            Source::NotAQuery => write!(f, "query takes exactly one SELECT statement"),
        }
    }
}

impl std::error::Error for SqlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.source {
            Source::Parse(error) => Some(error),
            Source::Exec(error) => Some(error.as_ref()),
            Source::Storage(error) => Some(error),
            Source::Session(error) => Some(error),
            Source::ReadOnly | Source::TransactionControl | Source::NotAQuery => None,
        }
    }
}

fn parse_kind(error: &roomdb_sql::Error) -> SqlErrorKind {
    match error {
        roomdb_sql::Error::Syntax { .. } | roomdb_sql::Error::InvalidLiteral(_) => {
            SqlErrorKind::Syntax
        }
        roomdb_sql::Error::Unsupported { .. } => SqlErrorKind::Unsupported,
        _ => SqlErrorKind::Bind,
    }
}

fn exec_kind(error: &ExecError) -> SqlErrorKind {
    if error.is_conflict() {
        return SqlErrorKind::Conflict;
    }
    match error {
        ExecError::Bind(error) => parse_kind(error),
        ExecError::Row(RowError::Sql(error)) | ExecError::Catalog(CatalogError::Sql(error)) => {
            parse_kind(error)
        }
        ExecError::Row(RowError::Storage(error))
        | ExecError::Catalog(CatalogError::Storage(error)) => storage_kind(error),
        ExecError::Eval(_) => SqlErrorKind::Eval,
        ExecError::TransactionControl => SqlErrorKind::TransactionControl,
        _ => SqlErrorKind::Constraint,
    }
}

fn storage_kind(error: &Error) -> SqlErrorKind {
    match error {
        Error::Conflict(_) => SqlErrorKind::Conflict,
        _ => SqlErrorKind::Storage,
    }
}
