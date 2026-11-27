//! The error the sqllogictest harness returns, and the SQLSTATE code each RoomDB error maps to.
//!
//! The codes follow the SQL standard's classes, as PostgreSQL names them. The mapping is RoomDB's
//! own: the executor does not produce SQLSTATE codes. A script matches a code with
//! `statement error (23505)` or `query error (23505)`.

use std::error::Error;
use std::fmt;

use roomdb_sql::{CatalogError, Error as SqlError, EvalError, ExecError, RowError};

/// A failed statement: its message, and the SQLSTATE code it maps to, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SltError {
    message: String,
    sqlstate: Option<&'static str>,
}

impl SltError {
    /// A failure of the harness itself, not of a SQL statement. It has no SQLSTATE code, so a
    /// script cannot match it with an error record.
    pub fn harness(message: impl fmt::Display) -> Self {
        Self {
            message: message.to_string(),
            sqlstate: None,
        }
    }

    /// The SQLSTATE code the failure maps to.
    pub fn sqlstate(&self) -> Option<&'static str> {
        self.sqlstate
    }
}

impl fmt::Display for SltError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for SltError {}

/// The failure of a parse, with the code for the parse error.
pub fn parse_failure(error: &SqlError) -> SltError {
    SltError {
        message: error.to_string(),
        sqlstate: Some(sql_state(error)),
    }
}

/// The failure of an execution, with the code for the executor error.
pub fn exec_failure(error: &ExecError) -> SltError {
    SltError {
        message: error.to_string(),
        sqlstate: Some(exec_state(error)),
    }
}

fn sql_state(error: &SqlError) -> &'static str {
    match error {
        SqlError::Syntax { .. } | SqlError::ArityMismatch { .. } => "42601",
        SqlError::Unsupported { .. } => "0A000",
        SqlError::InvalidLiteral(_) => "22003",
        SqlError::UnknownTable { .. } => "42P01",
        SqlError::UnknownIndex { .. } => "42704",
        SqlError::UnknownColumn { .. } => "42703",
        SqlError::AmbiguousColumn { .. } => "42702",
        SqlError::DuplicateRelation { .. } => "42712",
        SqlError::DuplicateColumn { .. } => "42701",
        SqlError::TableExists { .. } | SqlError::IndexExists { .. } => "42P07",
        SqlError::TypeMismatch { .. } => "42804",
        SqlError::InvalidLimit { .. } => "2201W",
        SqlError::InvalidOffset { .. } => "2201X",
        SqlError::NotGrouped { .. } => "42803",
        SqlError::ReferencedKeyMissing { .. } => "42830",
        SqlError::TableReferenced { .. } | SqlError::IndexInUse { .. } => "2BP01",
        SqlError::InvalidDefinition { .. } => "42P16",
    }
}

fn exec_state(error: &ExecError) -> &'static str {
    match error {
        ExecError::Bind(error) => sql_state(error),
        ExecError::Row(error) => row_state(error),
        ExecError::Catalog(error) => catalog_state(error),
        ExecError::Eval(error) => eval_state(error),
        ExecError::TransactionControl => "25000",
    }
}

fn row_state(error: &RowError) -> &'static str {
    match error {
        RowError::Sql(error) => sql_state(error),
        RowError::NotNull { .. } => "23502",
        RowError::DuplicatePrimaryKey { .. } | RowError::DuplicateUnique { .. } => "23505",
        RowError::InvalidValue { .. } => "22000",
        RowError::KeyTooLarge { .. } | RowError::ValueTooLarge { .. } => "54000",
        RowError::ReservedKey => "42939",
        RowError::IdsExhausted => "53000",
        RowError::ForeignKeyMissingParent { .. } | RowError::ForeignKeyStillReferenced { .. } => {
            "23503"
        }
        RowError::CheckViolation { .. } => "23514",
        RowError::CascadeTooDeep { .. } => "54001",
        RowError::Storage(error) => storage_state(error),
    }
}

fn catalog_state(error: &CatalogError) -> &'static str {
    match error {
        CatalogError::Sql(error) => sql_state(error),
        CatalogError::ReservedKey => "42939",
        CatalogError::IdsExhausted => "53000",
        CatalogError::Storage(error) => storage_state(error),
    }
}

fn eval_state(error: &EvalError) -> &'static str {
    match error {
        EvalError::IntegerOverflow { .. } | EvalError::RealNotFinite { .. } => "22003",
        EvalError::DivisionByZero => "22012",
        EvalError::InvalidCast { .. } => "22018",
        EvalError::TypeMismatch { .. } => "42804",
        EvalError::Unsupported { .. } => "0A000",
        EvalError::MissingColumn { .. } => "XX000",
    }
}

fn storage_state(error: &roomdb_common::Error) -> &'static str {
    match error {
        roomdb_common::Error::Conflict(_) => "40001",
        roomdb_common::Error::KeyTooLarge { .. } | roomdb_common::Error::ValueTooLarge { .. } => {
            "54000"
        }
        _ => "58000",
    }
}
