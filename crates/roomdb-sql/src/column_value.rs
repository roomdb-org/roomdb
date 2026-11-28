//! Checks and conversions of one value for one column, run before any row or key is written.
//!
//! INTEGER widens to REAL, as the binder decides for every other context. A REAL is stored with
//! `-0.0` turned into `0.0`, so that the two are one value in every row and key. NaN is refused, and so is a
//! TIMESTAMP outside the years 0001 to 9999.

use crate::ast::DataType;
use crate::bind_types::{assignable, type_name};
use crate::column::Column;
use crate::error::Error;
use crate::row_error::{RowError, RowResult};
use crate::timestamp::{TIMESTAMP_MAX, TIMESTAMP_MIN};
use crate::value::Value;

/// Refuses a column whose type the row layer cannot store.
///
/// # Errors
///
/// [`Error::Unsupported`] for the NULL column type.
pub(crate) fn storable(table: &str, column: &Column) -> RowResult<()> {
    match column.data_type {
        DataType::Null => Err(Error::Unsupported {
            construct: format!("column `{table}.{}` of type NULL", column.name),
        }
        .into()),
        DataType::Integer
        | DataType::Real
        | DataType::Text
        | DataType::Blob
        | DataType::Boolean
        | DataType::Timestamp => Ok(()),
    }
}

/// Converts `value` to the column's type. NULL passes through unchanged; NOT NULL is checked
/// separately by [`check_not_null`].
///
/// # Errors
///
/// - [`Error::TypeMismatch`] when the value's type cannot be stored in the column.
/// - [`RowError::InvalidValue`] for NaN, and for a TIMESTAMP outside its range.
pub(crate) fn coerce_typed(table: &str, column: &Column, value: Value) -> RowResult<Value> {
    storable(table, column)?;
    // The binder's rule decides which types may go into a column, so INTEGER widens to REAL in one
    // place for every context.
    if !assignable(value.data_type(), column.data_type) {
        return Err(Error::TypeMismatch {
            context: format!("column `{table}.{}`", column.name),
            expected: type_name(column.data_type).to_owned(),
            found: type_name(value.data_type()).to_owned(),
        }
        .into());
    }
    match (column.data_type, value) {
        (_, Value::Null) => Ok(Value::Null),
        (DataType::Integer, value @ Value::Integer(_)) => Ok(value),
        (DataType::Real, Value::Real(r)) => real(column, r),
        (DataType::Real, Value::Integer(i)) => real(column, i as f64),
        (DataType::Text, value @ Value::Text(_)) => Ok(value),
        (DataType::Blob, value @ Value::Blob(_)) => Ok(value),
        (DataType::Boolean, value @ Value::Boolean(_)) => Ok(value),
        (DataType::Timestamp, Value::Timestamp(t)) => timestamp(column, t),
        (expected, found) => Err(Error::TypeMismatch {
            context: format!("column `{table}.{}`", column.name),
            expected: type_name(expected).to_owned(),
            found: type_name(found.data_type()).to_owned(),
        }
        .into()),
    }
}

/// Refuses NULL in a NOT NULL column. A PRIMARY KEY column is NOT NULL even when the catalog says
/// it is nullable.
///
/// # Errors
///
/// [`RowError::NotNull`] when the column is not nullable or is part of the primary key, and the
/// value is NULL.
pub(crate) fn check_not_null(table: &str, column: &Column, value: &Value) -> RowResult<()> {
    if value.is_null() && (!column.nullable || column.primary_key) {
        Err(RowError::NotNull {
            table: table.to_owned(),
            column: column.name.clone(),
        })
    } else {
        Ok(())
    }
}

fn real(column: &Column, value: f64) -> RowResult<Value> {
    if value.is_nan() {
        Err(RowError::InvalidValue {
            column: column.name.clone(),
            message: "NaN cannot be stored".to_owned(),
        })
    } else if value == 0.0 {
        Ok(Value::Real(0.0))
    } else {
        Ok(Value::Real(value))
    }
}

fn timestamp(column: &Column, micros: i64) -> RowResult<Value> {
    if (TIMESTAMP_MIN..=TIMESTAMP_MAX).contains(&micros) {
        Ok(Value::Timestamp(micros))
    } else {
        Err(RowError::InvalidValue {
            column: column.name.clone(),
            message: format!("TIMESTAMP {micros} is outside the years 0001 to 9999"),
        })
    }
}
