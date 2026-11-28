//! Key encodings of SQL values, built on the order-preserving encodings in `roomdb_storage::keyenc`.
//!
//! Every value encoding is self-delimiting, so a list of values encodes as the concatenation of
//! their encodings, and [`decode_key_values`] reads them back given the column types. NULL is `0x00`
//! for every type. A TIMESTAMP uses the INTEGER encoding of its microseconds, so keys sort in time
//! order.

use roomdb_storage::keyenc::{
    decode_bool, decode_bytes, decode_f64, decode_i64, encode_bool, encode_bytes, encode_f64,
    encode_i64,
};

use crate::ast::DataType;
use crate::value::Value;

/// Encodes one value as a key component.
pub(crate) fn encode_key_value(value: &Value) -> Vec<u8> {
    match value {
        // NULL is the same byte for every type, so the type does not need to be known to encode it.
        Value::Null => encode_i64(None),
        Value::Integer(i) => encode_i64(Some(*i)),
        Value::Real(r) => encode_f64(Some(*r)),
        Value::Text(s) => encode_bytes(Some(s.as_bytes())),
        Value::Blob(b) => encode_bytes(Some(b)),
        Value::Boolean(b) => encode_bool(Some(*b)),
        Value::Timestamp(t) => encode_i64(Some(*t)),
    }
}

/// Encodes a list of values as one composite key component, in order.
pub(crate) fn encode_key_values(values: &[Value]) -> Vec<u8> {
    values.iter().flat_map(encode_key_value).collect()
}

/// Decodes one value of type `data_type` from the front of `bytes`. Returns the value and the number
/// of bytes it used, or `None` if the bytes are not a valid encoding of that type. The NULL type has
/// no key encoding here and always returns `None`.
pub(crate) fn decode_key_value(data_type: DataType, bytes: &[u8]) -> Option<(Value, usize)> {
    match data_type {
        DataType::Integer => {
            let (value, used) = decode_i64(bytes)?;
            Some((value.map_or(Value::Null, Value::Integer), used))
        }
        DataType::Real => {
            let (value, used) = decode_f64(bytes)?;
            Some((value.map_or(Value::Null, Value::Real), used))
        }
        DataType::Boolean => {
            let (value, used) = decode_bool(bytes)?;
            Some((value.map_or(Value::Null, Value::Boolean), used))
        }
        DataType::Text => {
            let (value, used) = decode_bytes(bytes)?;
            let value = match value {
                None => Value::Null,
                Some(raw) => Value::Text(String::from_utf8(raw).ok()?),
            };
            Some((value, used))
        }
        DataType::Blob => {
            let (value, used) = decode_bytes(bytes)?;
            Some((value.map_or(Value::Null, Value::Blob), used))
        }
        DataType::Timestamp => {
            let (value, used) = decode_i64(bytes)?;
            Some((value.map_or(Value::Null, Value::Timestamp), used))
        }
        DataType::Null => None,
    }
}

/// Decodes a composite key of the given column types from the front of `bytes`. Returns the values
/// and the number of bytes used, or `None` if any part is malformed.
pub(crate) fn decode_key_values(types: &[DataType], bytes: &[u8]) -> Option<(Vec<Value>, usize)> {
    let mut at = 0;
    let mut values = Vec::with_capacity(types.len());
    for &data_type in types {
        let (value, used) = decode_key_value(data_type, bytes.get(at..)?)?;
        values.push(value);
        at += used;
    }
    Some((values, at))
}

#[cfg(test)]
#[path = "key_codec_tests.rs"]
mod tests;
