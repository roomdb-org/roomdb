//! Order-preserving key encodings. For every pair of values, the byte order of the encodings equals
//! the order of the values. NULL sorts first.
//!
//! Every encoding is self-delimiting: a decoder reads exactly one value from the front of a byte
//! string and reports how many bytes it used. So encodings can be concatenated into a composite key,
//! and no value's encoding is a prefix of another value's encoding. That makes a byte prefix of a
//! composite key match exactly the values it names.
//!
//! Layout:
//!
//! - NULL is `0x00`, for every type.
//! - INTEGER is `0x01` and 8 bytes: the big-endian value with its sign bit flipped.
//! - REAL is `0x01` and 8 bytes of the IEEE bits, transformed so that byte order is numeric order.
//!   `-0.0` and `0.0` encode the same. NaN is canonicalised and sorts after `+inf`.
//! - BOOLEAN is `0x01` and one byte, `0x00` for false and `0x01` for true.
//! - TEXT and BLOB are `0x01`, the bytes with each `0x00` written as `0x00 0xFF`, and the terminator
//!   `0x00 0x01`. Byte order is then the order of the byte strings, and an encoding never sits inside
//!   a longer one.

const NULL_TAG: u8 = 0x00;
const VALUE_TAG: u8 = 0x01;
const ESCAPE: u8 = 0x00;
const ESCAPED_ZERO: u8 = 0xFF;
const TERMINATOR: u8 = 0x01;
const SIGN_BIT: u64 = 1 << 63;

/// Encodes an optional signed integer: NULL is `0x00`; otherwise `0x01` followed by the
/// big-endian value with its sign bit flipped.
pub fn encode_i64(value: Option<i64>) -> Vec<u8> {
    match value {
        None => vec![NULL_TAG],
        Some(v) => {
            let mut out = Vec::with_capacity(9);
            out.push(VALUE_TAG);
            out.extend_from_slice(&((v as u64) ^ SIGN_BIT).to_be_bytes());
            out
        }
    }
}

/// Encodes an optional float. `-0.0` is written as `0.0`, so the two are equal as keys. Every NaN
/// is written as the same canonical NaN, which sorts after `+inf`. The row layer refuses NaN
/// before it reaches a key, so this order is only a fallback.
pub fn encode_f64(value: Option<f64>) -> Vec<u8> {
    match value {
        None => vec![NULL_TAG],
        Some(v) => {
            let bits = if v.is_nan() {
                f64::NAN.to_bits()
            } else if v == 0.0 {
                0.0f64.to_bits()
            } else {
                v.to_bits()
            };
            let ordered = if bits & SIGN_BIT != 0 {
                !bits
            } else {
                bits ^ SIGN_BIT
            };
            let mut out = Vec::with_capacity(9);
            out.push(VALUE_TAG);
            out.extend_from_slice(&ordered.to_be_bytes());
            out
        }
    }
}

/// Encodes an optional boolean: NULL is `0x00`; otherwise `0x01` and `0x00` or `0x01`.
pub fn encode_bool(value: Option<bool>) -> Vec<u8> {
    match value {
        None => vec![NULL_TAG],
        Some(b) => vec![VALUE_TAG, u8::from(b)],
    }
}

/// Encodes optional bytes in an escaped, terminated form. NULL is `0x00`. Otherwise the encoding
/// is `0x01`, the bytes with each `0x00` written as `0x00 0xFF`, and the terminator `0x00 0x01`.
pub fn encode_bytes(value: Option<&[u8]>) -> Vec<u8> {
    match value {
        None => vec![NULL_TAG],
        Some(bytes) => {
            let mut out = Vec::with_capacity(bytes.len() + 3);
            out.push(VALUE_TAG);
            for &byte in bytes {
                if byte == ESCAPE {
                    out.extend_from_slice(&[ESCAPE, ESCAPED_ZERO]);
                } else {
                    out.push(byte);
                }
            }
            out.extend_from_slice(&[ESCAPE, TERMINATOR]);
            out
        }
    }
}

/// Encodes optional UTF-8 text in the same form as [`encode_bytes`]. UTF-8 byte order equals code
/// point order.
pub fn encode_text(value: Option<&str>) -> Vec<u8> {
    encode_bytes(value.map(str::as_bytes))
}

/// Decodes one optional integer from the front of `bytes`. Returns the value and the number of
/// bytes used, or `None` if the bytes are not a valid encoding.
pub fn decode_i64(bytes: &[u8]) -> Option<(Option<i64>, usize)> {
    match *bytes.first()? {
        NULL_TAG => Some((None, 1)),
        VALUE_TAG => {
            let raw: [u8; 8] = bytes.get(1..9)?.try_into().ok()?;
            let value = (u64::from_be_bytes(raw) ^ SIGN_BIT) as i64;
            Some((Some(value), 9))
        }
        _ => None,
    }
}

/// Decodes one optional float from the front of `bytes`. A zero comes back as `+0.0`, since
/// [`encode_f64`] writes both zeros the same way. Returns `None` for a malformed encoding.
pub fn decode_f64(bytes: &[u8]) -> Option<(Option<f64>, usize)> {
    match *bytes.first()? {
        NULL_TAG => Some((None, 1)),
        VALUE_TAG => {
            let raw: [u8; 8] = bytes.get(1..9)?.try_into().ok()?;
            let ordered = u64::from_be_bytes(raw);
            let bits = if ordered & SIGN_BIT != 0 {
                ordered ^ SIGN_BIT
            } else {
                !ordered
            };
            Some((Some(f64::from_bits(bits)), 9))
        }
        _ => None,
    }
}

/// Decodes one optional boolean from the front of `bytes`. Returns `None` for a malformed encoding,
/// including a payload byte other than `0x00` or `0x01`.
pub fn decode_bool(bytes: &[u8]) -> Option<(Option<bool>, usize)> {
    match *bytes.first()? {
        NULL_TAG => Some((None, 1)),
        VALUE_TAG => match *bytes.get(1)? {
            0 => Some((Some(false), 2)),
            1 => Some((Some(true), 2)),
            _ => None,
        },
        _ => None,
    }
}

/// Decodes one optional byte string from the front of `bytes`. Returns the bytes and the number of
/// encoded bytes used, or `None` if the encoding is malformed, such as one with no terminator.
pub fn decode_bytes(bytes: &[u8]) -> Option<(Option<Vec<u8>>, usize)> {
    match *bytes.first()? {
        NULL_TAG => Some((None, 1)),
        VALUE_TAG => {
            let mut out = Vec::new();
            let mut at = 1;
            loop {
                let byte = *bytes.get(at)?;
                if byte != ESCAPE {
                    out.push(byte);
                    at += 1;
                    continue;
                }
                match *bytes.get(at + 1)? {
                    ESCAPED_ZERO => {
                        out.push(ESCAPE);
                        at += 2;
                    }
                    TERMINATOR => return Some((Some(out), at + 2)),
                    _ => return None,
                }
            }
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "keyenc_tests.rs"]
mod tests;
