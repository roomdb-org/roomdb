//! How result values are written in a `query` record's expected lines.
//!
//! The sqllogictest crate compares the text of each value, and it does not format values itself,
//! so the harness does. The rules are:
//!
//! - NULL is `NULL`.
//! - INTEGER is its decimal digits.
//! - REAL has three decimal places, as in `2.500`, and the sign is kept. So a negative zero, or a
//!   value that rounds to zero from below, is written `-0.000`. The executor stores a zero as +0.0,
//!   and the `real_arithmetic` script depends on that rule, so the rendering does not hide it.
//! - BOOLEAN is `1` for true and `0` for false. Its column type is `I`, as for an integer.
//! - TEXT is its characters. An empty TEXT is `(empty)`, because the crate normalizes whitespace
//!   and an empty value would otherwise vanish from its line.
//! - BLOB is lowercase hex, and an empty BLOB is `(empty)`, as for TEXT. `blob_cast.slt` reads
//!   BLOB values.
//! - TIMESTAMP is its canonical text, as `2024-02-29 12:00:00` or `1969-12-31 23:59:59.999999`.
//!
//! A column's type letter is taken from its values: any REAL makes it `R`, any INTEGER or BOOLEAN
//! makes it `I`, any TEXT or TIMESTAMP makes it `T`, and a column with only NULL or BLOB values is
//! `?`.

use roomdb_sql::{Value, format_timestamp};
use sqllogictest::DefaultColumnType;

/// Writes one value as the text a script expects.
pub fn render_value(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_owned(),
        Value::Integer(number) => number.to_string(),
        Value::Real(number) => format!("{number:.3}"),
        Value::Boolean(true) => "1".to_owned(),
        Value::Boolean(false) => "0".to_owned(),
        Value::Text(text) if text.is_empty() => "(empty)".to_owned(),
        Value::Text(text) => text.clone(),
        Value::Blob(bytes) if bytes.is_empty() => "(empty)".to_owned(),
        Value::Blob(bytes) => bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
        Value::Timestamp(micros) => format_timestamp(*micros),
    }
}

/// Writes one row, one text per column.
pub fn render_row(row: &[Value]) -> Vec<String> {
    row.iter().map(render_value).collect()
}

/// The type letter of each of `columns` columns, read from the rows.
pub fn column_types(rows: &[Vec<Value>], columns: usize) -> Vec<DefaultColumnType> {
    (0..columns)
        .map(|index| {
            let values = rows.iter().filter_map(|row| row.get(index));
            column_type(values)
        })
        .collect()
}

fn column_type<'a>(values: impl Iterator<Item = &'a Value>) -> DefaultColumnType {
    let mut kind = DefaultColumnType::Any;
    for value in values {
        match value {
            Value::Real(_) => return DefaultColumnType::FloatingPoint,
            Value::Integer(_) | Value::Boolean(_) => kind = DefaultColumnType::Integer,
            Value::Text(_) | Value::Timestamp(_) if kind == DefaultColumnType::Any => {
                kind = DefaultColumnType::Text
            }
            Value::Text(_) | Value::Timestamp(_) | Value::Null | Value::Blob(_) => {}
        }
    }
    kind
}
