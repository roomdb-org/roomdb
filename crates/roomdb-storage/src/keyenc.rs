//! Order-preserving key encodings. For every pair of values, the byte order of
//! the encodings equals the order of the values. NULL sorts first.

/// Encodes an optional signed integer: NULL is `0x00`; otherwise `0x01` followed
/// by the big-endian value with its sign bit flipped.
pub fn encode_i64(value: Option<i64>) -> Vec<u8> {
    match value {
        None => vec![0x00],
        Some(v) => {
            let mut out = Vec::with_capacity(9);
            out.push(0x01);
            out.extend_from_slice(&((v as u64) ^ (1 << 63)).to_be_bytes());
            out
        }
    }
}

/// Encodes optional UTF-8 text: NULL is `0x00`; otherwise `0x01` followed by the
/// bytes. UTF-8 byte order equals code point order.
pub fn encode_text(value: Option<&str>) -> Vec<u8> {
    match value {
        None => vec![0x00],
        Some(s) => {
            let mut out = Vec::with_capacity(1 + s.len());
            out.push(0x01);
            out.extend_from_slice(s.as_bytes());
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn i64_byte_order_matches_value_order(a in proptest::option::of(any::<i64>()), b in proptest::option::of(any::<i64>())) {
            prop_assert_eq!(encode_i64(a).cmp(&encode_i64(b)), a.cmp(&b));
        }

        #[test]
        fn text_byte_order_matches_value_order(a in proptest::option::of(".{0,16}"), b in proptest::option::of(".{0,16}")) {
            prop_assert_eq!(
                encode_text(a.as_deref()).cmp(&encode_text(b.as_deref())),
                a.cmp(&b)
            );
        }
    }

    #[test]
    fn null_sorts_before_every_value() {
        assert!(encode_i64(None) < encode_i64(Some(i64::MIN)));
        assert!(encode_text(None) < encode_text(Some("")));
    }
}
