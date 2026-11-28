//! Evaluation of CAST between INTEGER, REAL, TEXT, BOOLEAN and NULL.
//!
//! Text rules. Leading and trailing ASCII whitespace (space, tab, LF, CR, form feed) is ignored.
//!
//! - To INTEGER: an optional sign, then one or more ASCII digits, and nothing else. No decimal point
//!   and no exponent, so `1.0` fails. The value must fit in i64.
//! - To REAL: an optional sign, then digits with an optional decimal point and fraction, or a point
//!   and fraction, then an optional exponent (`e` or `E`, an optional sign, digits). `1.`, `.5` and
//!   `1e3` are accepted. `inf`, `nan` and hexadecimal are not. The value must be finite.
//! - To BOOLEAN: `true` or `1`, and `false` or `0`, in any ASCII case.
//! - To TIMESTAMP: `YYYY-MM-DD` or `YYYY-MM-DD HH:MM:SS[.f]`, as [`parse_timestamp`] reads it.
//!
//! An empty string after trimming fails for every target. TIMESTAMP to TEXT writes the canonical
//! form of [`format_timestamp`].
//!
//! Number rules. REAL to INTEGER truncates toward zero, and fails when the truncated value is out of
//! the i64 range. INTEGER and BOOLEAN to REAL give 1.0, 0.0 and the value as a float. REAL to TEXT
//! uses Rust's shortest round-trip form with a fraction, such as `1.0`, `1.5` or `1e30`.
//!
//! BLOB rules. TEXT to BLOB gives the UTF-8 bytes of the text. BLOB to TEXT gives the text whose
//! UTF-8 bytes are the blob, and fails when the bytes are not valid UTF-8. BLOB to BLOB is the
//! identity. The binder refuses BLOB with any other type.

use crate::ast::DataType;
use crate::eval::normal_real;
use crate::eval_error::EvalError;
use crate::timestamp::{format_timestamp, parse_timestamp};
use crate::value::Value;

/// Converts `value` to the type `target`. NULL converts to NULL.
pub(crate) fn cast_value(value: &Value, target: DataType) -> Result<Value, EvalError> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    match (value, target) {
        (Value::Blob(bytes), DataType::Text) => blob_to_text(bytes).map(Value::Text),
        (Value::Blob(bytes), DataType::Blob) => Ok(Value::Blob(bytes.clone())),
        (Value::Blob(_), _) => Err(EvalError::TypeMismatch { operator: "CAST" }),
        (Value::Integer(i), DataType::Integer) => Ok(Value::Integer(*i)),
        (Value::Integer(i), DataType::Real) => Ok(Value::Real(*i as f64)),
        (Value::Integer(i), DataType::Text) => Ok(Value::Text(i.to_string())),
        (Value::Integer(i), DataType::Boolean) => Ok(Value::Boolean(*i != 0)),
        (Value::Real(r), DataType::Integer) => real_to_integer(*r).map(Value::Integer),
        (Value::Real(r), DataType::Real) => Ok(Value::Real(*r)),
        (Value::Real(r), DataType::Text) => Ok(Value::Text(format!("{r:?}"))),
        (Value::Real(r), DataType::Boolean) => Ok(Value::Boolean(*r != 0.0)),
        (Value::Text(s), DataType::Integer) => parse_integer(s).map(Value::Integer),
        (Value::Text(s), DataType::Real) => parse_real(s).map(Value::Real),
        (Value::Text(s), DataType::Text) => Ok(Value::Text(s.clone())),
        (Value::Text(s), DataType::Boolean) => parse_boolean(s).map(Value::Boolean),
        (Value::Text(s), DataType::Blob) => Ok(Value::Blob(s.as_bytes().to_vec())),
        (Value::Boolean(b), DataType::Integer) => Ok(Value::Integer(i64::from(*b))),
        (Value::Boolean(b), DataType::Real) => Ok(Value::Real(if *b { 1.0 } else { 0.0 })),
        (Value::Boolean(b), DataType::Text) => Ok(Value::Text(b.to_string())),
        (Value::Boolean(b), DataType::Boolean) => Ok(Value::Boolean(*b)),
        (Value::Text(s), DataType::Timestamp) => parse_timestamp(s)
            .map(Value::Timestamp)
            .ok_or_else(|| invalid(s, "TIMESTAMP")),
        (Value::Timestamp(t), DataType::Text) => Ok(Value::Text(format_timestamp(*t))),
        (Value::Timestamp(t), DataType::Timestamp) => Ok(Value::Timestamp(*t)),
        (Value::Timestamp(_), _) => Err(EvalError::TypeMismatch { operator: "CAST" }),
        (_, DataType::Null | DataType::Blob | DataType::Timestamp) => {
            Err(EvalError::TypeMismatch { operator: "CAST" })
        }
        (Value::Null, _) => Ok(Value::Null),
    }
}

/// BLOB to TEXT. The bytes must be valid UTF-8.
fn blob_to_text(bytes: &[u8]) -> Result<String, EvalError> {
    String::from_utf8(bytes.to_vec()).map_err(|error| EvalError::InvalidCast {
        message: format!(
            "BLOB is not valid UTF-8 at byte {}, so it cannot be cast to TEXT",
            error.utf8_error().valid_up_to()
        ),
    })
}

/// REAL to INTEGER, truncating toward zero. The result must fit in i64.
fn real_to_integer(value: f64) -> Result<i64, EvalError> {
    let truncated = value.trunc();
    // -2^63 is exact in f64, and 2^63 is the first value above the range.
    if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&truncated) {
        Ok(truncated as i64)
    } else {
        Err(EvalError::InvalidCast {
            message: format!("REAL value {value:?} is out of range for INTEGER"),
        })
    }
}

fn parse_integer(text: &str) -> Result<i64, EvalError> {
    let trimmed = trim(text);
    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid(text, "INTEGER"));
    }
    trimmed.parse::<i64>().map_err(|_| invalid(text, "INTEGER"))
}

fn parse_real(text: &str) -> Result<f64, EvalError> {
    let trimmed = trim(text);
    if !is_decimal_literal(trimmed) {
        return Err(invalid(text, "REAL"));
    }
    let value: f64 = trimmed.parse().map_err(|_| invalid(text, "REAL"))?;
    if !value.is_finite() {
        return Err(invalid(text, "REAL"));
    }
    Ok(normal_real(value))
}

fn parse_boolean(text: &str) -> Result<bool, EvalError> {
    let trimmed = trim(text);
    if trimmed.eq_ignore_ascii_case("true") || trimmed == "1" {
        Ok(true)
    } else if trimmed.eq_ignore_ascii_case("false") || trimmed == "0" {
        Ok(false)
    } else {
        Err(invalid(text, "BOOLEAN"))
    }
}

/// Strips leading and trailing ASCII whitespace.
fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_ascii_whitespace())
}

/// Whether the text is a decimal number in the form `[sign] (digits [. digits?] | . digits)
/// [(e|E) [sign] digits]`. Rust's float parser also takes `inf` and `nan`, so the shape is checked
/// first.
fn is_decimal_literal(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - int_start;
    let mut frac_digits = 0;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - frac_start;
    }
    if int_digits == 0 && frac_digits == 0 {
        return false;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

fn invalid(text: &str, target: &str) -> EvalError {
    EvalError::InvalidCast {
        message: format!("cannot cast {text:?} to {target}"),
    }
}

#[cfg(test)]
#[path = "eval_cast_tests.rs"]
mod tests;
