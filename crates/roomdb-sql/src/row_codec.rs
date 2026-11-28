//! The value of a row: the non-key columns, in column order.
//!
//! The layout is a version byte, then one tagged value per column:
//!
//! - `0x00`: NULL, no payload.
//! - `0x01`: INTEGER, 8 bytes big-endian.
//! - `0x02`: REAL, the 8 bytes of the IEEE bits, big-endian. NaN is never stored.
//! - `0x03`: TEXT, a `u32` big-endian length, then UTF-8 bytes.
//! - `0x04`: BLOB, a `u32` big-endian length, then the bytes.
//! - `0x05`: BOOLEAN, one byte, `0x00` or `0x01`.
//! - `0x06`: TIMESTAMP, microseconds since the epoch as 8 bytes big-endian.
//!
//! Decoding checks each tag against the column's type and nullability, that the lengths fit, and
//! that no bytes are left over. Any mismatch is a `Corrupt` error. A damaged row is never read as a
//! default value.

use crate::ast::DataType;
use crate::column::Column;
use crate::row_error::{RowError, RowResult};
use crate::value::Value;

const ROW_VERSION: u8 = 1;
const TAG_NULL: u8 = 0x00;
const TAG_INTEGER: u8 = 0x01;
const TAG_REAL: u8 = 0x02;
const TAG_TEXT: u8 = 0x03;
const TAG_BLOB: u8 = 0x04;
const TAG_BOOLEAN: u8 = 0x05;
const TAG_TIMESTAMP: u8 = 0x06;

/// Encodes the values of the non-key columns of a row, in column order.
pub(crate) fn encode_row_value(values: &[Value]) -> Vec<u8> {
    let mut out = vec![ROW_VERSION];
    for value in values {
        match value {
            Value::Null => out.push(TAG_NULL),
            Value::Integer(i) => {
                out.push(TAG_INTEGER);
                out.extend_from_slice(&i.to_be_bytes());
            }
            Value::Real(r) => {
                out.push(TAG_REAL);
                out.extend_from_slice(&r.to_bits().to_be_bytes());
            }
            Value::Text(s) => {
                out.push(TAG_TEXT);
                put_length_prefixed(&mut out, s.as_bytes());
            }
            Value::Blob(b) => {
                out.push(TAG_BLOB);
                put_length_prefixed(&mut out, b);
            }
            Value::Boolean(b) => {
                out.push(TAG_BOOLEAN);
                out.push(u8::from(*b));
            }
            Value::Timestamp(t) => {
                out.push(TAG_TIMESTAMP);
                out.extend_from_slice(&t.to_be_bytes());
            }
        }
    }
    out
}

/// Decodes the values of the non-key columns of a row. `columns` are those non-key columns, in
/// column order.
///
/// # Errors
///
/// `Corrupt` when the version is wrong, a tag does not match its column, a NULL is in a NOT NULL
/// column, a length runs past the end, a REAL is NaN, or bytes are left over.
pub(crate) fn decode_row_value(columns: &[Column], bytes: &[u8]) -> RowResult<Vec<Value>> {
    let mut at = 0;
    let version = take(bytes, &mut at, 1)?[0];
    if version != ROW_VERSION {
        return Err(RowError::corrupt(format!(
            "row value has version {version}, expected {ROW_VERSION}"
        )));
    }
    let mut values = Vec::with_capacity(columns.len());
    for column in columns {
        let tag = take(bytes, &mut at, 1)?[0];
        let value = match tag {
            TAG_NULL => {
                if !column.nullable {
                    return Err(RowError::corrupt(format!(
                        "NULL stored in NOT NULL column `{}`",
                        column.name
                    )));
                }
                Value::Null
            }
            TAG_INTEGER => {
                expect(column, DataType::Integer)?;
                let raw: [u8; 8] = take(bytes, &mut at, 8)?.try_into().expect("8 bytes");
                Value::Integer(i64::from_be_bytes(raw))
            }
            TAG_REAL => {
                expect(column, DataType::Real)?;
                let raw: [u8; 8] = take(bytes, &mut at, 8)?.try_into().expect("8 bytes");
                let value = f64::from_bits(u64::from_be_bytes(raw));
                if value.is_nan() {
                    return Err(RowError::corrupt(format!(
                        "NaN stored in column `{}`",
                        column.name
                    )));
                }
                Value::Real(value)
            }
            TAG_TEXT => {
                expect(column, DataType::Text)?;
                let raw = take_length_prefixed(bytes, &mut at)?;
                let text = String::from_utf8(raw.to_vec()).map_err(|_| {
                    RowError::corrupt(format!(
                        "TEXT stored in column `{}` is not UTF-8",
                        column.name
                    ))
                })?;
                Value::Text(text)
            }
            TAG_BLOB => {
                expect(column, DataType::Blob)?;
                Value::Blob(take_length_prefixed(bytes, &mut at)?.to_vec())
            }
            TAG_BOOLEAN => {
                expect(column, DataType::Boolean)?;
                match take(bytes, &mut at, 1)?[0] {
                    0 => Value::Boolean(false),
                    1 => Value::Boolean(true),
                    other => {
                        return Err(RowError::corrupt(format!(
                            "BOOLEAN byte {other} is not 0 or 1"
                        )));
                    }
                }
            }
            TAG_TIMESTAMP => {
                expect(column, DataType::Timestamp)?;
                let raw: [u8; 8] = take(bytes, &mut at, 8)?.try_into().expect("8 bytes");
                Value::Timestamp(i64::from_be_bytes(raw))
            }
            other => {
                return Err(RowError::corrupt(format!(
                    "row value has unknown tag {other}"
                )));
            }
        };
        values.push(value);
    }
    if at != bytes.len() {
        return Err(RowError::corrupt("row value has trailing bytes"));
    }
    Ok(values)
}

fn expect(column: &Column, data_type: DataType) -> RowResult<()> {
    if column.data_type == data_type {
        Ok(())
    } else {
        Err(RowError::corrupt(format!(
            "row value tag does not match column `{}`",
            column.name
        )))
    }
}

fn take<'a>(bytes: &'a [u8], at: &mut usize, len: usize) -> RowResult<&'a [u8]> {
    let end = at
        .checked_add(len)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| RowError::corrupt("row value is shorter than its columns"))?;
    let slice = &bytes[*at..end];
    *at = end;
    Ok(slice)
}

fn take_length_prefixed<'a>(bytes: &'a [u8], at: &mut usize) -> RowResult<&'a [u8]> {
    let raw: [u8; 4] = take(bytes, at, 4)?.try_into().expect("4 bytes");
    let len = u32::from_be_bytes(raw) as usize;
    take(bytes, at, len)
}

fn put_length_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    // Values are bounded by the tree's value limit, far below u32::MAX.
    let len = u32::try_from(bytes.len()).expect("values fit in u32 lengths");
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

#[cfg(test)]
#[path = "row_codec_tests.rs"]
mod tests;
