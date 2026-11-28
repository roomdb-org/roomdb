//! Type rules for the supported subset.
//!
//! NULL has the type [`DataType::Null`]. It fits any context that asks for a type. INTEGER and
//! REAL are the only numeric types. INTEGER widens to REAL. Arithmetic takes INTEGER or REAL, and
//! its result is REAL when either operand is REAL.

use crate::ast::DataType;
use crate::bound_expr::BoundExpr;
use crate::error::{Error, Result};

/// The SQL name of a type, for error messages.
pub(crate) fn type_name(data_type: DataType) -> &'static str {
    match data_type {
        DataType::Integer => "INTEGER",
        DataType::Real => "REAL",
        DataType::Text => "TEXT",
        DataType::Blob => "BLOB",
        DataType::Boolean => "BOOLEAN",
        DataType::Timestamp => "TIMESTAMP",
        DataType::Null => "NULL",
    }
}

/// The type two operands of a comparison are compared as, or `None` when they cannot be compared.
/// NULL takes the other side's type, and INTEGER against REAL compares as REAL.
pub(crate) fn common_type(left: DataType, right: DataType) -> Option<DataType> {
    match (left, right) {
        (DataType::Null, other) | (other, DataType::Null) => Some(other),
        (a, b) if a == b => Some(a),
        (DataType::Integer, DataType::Real) | (DataType::Real, DataType::Integer) => {
            Some(DataType::Real)
        }
        _ => None,
    }
}

/// Whether a value of type `from` can be stored in a column of type `to`.
pub(crate) fn assignable(from: DataType, to: DataType) -> bool {
    from == DataType::Null || from == to || (from == DataType::Integer && to == DataType::Real)
}

/// The error for a value of type `found` where `expected` is needed.
pub(crate) fn mismatch(context: &str, expected: DataType, found: DataType) -> Error {
    Error::TypeMismatch {
        context: context.to_owned(),
        expected: type_name(expected).to_owned(),
        found: type_name(found).to_owned(),
    }
}

/// Requires BOOLEAN or NULL.
pub(crate) fn require_boolean(expr: &BoundExpr, context: &str) -> Result<()> {
    match expr.data_type {
        DataType::Boolean | DataType::Null => Ok(()),
        found => Err(mismatch(context, DataType::Boolean, found)),
    }
}

/// Requires INTEGER, REAL or NULL.
pub(crate) fn require_numeric(expr: &BoundExpr, context: &str) -> Result<()> {
    match expr.data_type {
        DataType::Integer | DataType::Real | DataType::Null => Ok(()),
        found => Err(Error::TypeMismatch {
            context: context.to_owned(),
            expected: "INTEGER or REAL".to_owned(),
            found: type_name(found).to_owned(),
        }),
    }
}

/// Requires INTEGER or NULL. `%` takes these only.
pub(crate) fn require_integer(expr: &BoundExpr, context: &str) -> Result<()> {
    match expr.data_type {
        DataType::Integer | DataType::Null => Ok(()),
        found => Err(mismatch(context, DataType::Integer, found)),
    }
}

/// The type of arithmetic on two operands that have passed [`require_numeric`]. NULL on both
/// sides gives NULL, REAL when either side is REAL, and INTEGER otherwise.
pub(crate) fn arithmetic_type(left: DataType, right: DataType) -> DataType {
    match (left, right) {
        (DataType::Null, DataType::Null) => DataType::Null,
        (DataType::Real, _) | (_, DataType::Real) => DataType::Real,
        _ => DataType::Integer,
    }
}
