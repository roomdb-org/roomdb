//! Unit tests for CAST evaluation to and from BLOB.

use super::*;
use proptest::prelude::*;

fn blob(bytes: &[u8]) -> Value {
    Value::Blob(bytes.to_vec())
}

#[test]
fn text_to_blob_gives_the_utf8_bytes() {
    let value = Value::Text("h\u{e9}".to_owned());
    assert_eq!(
        cast_value(&value, DataType::Blob),
        Ok(blob(&[0x68, 0xc3, 0xa9]))
    );
}

#[test]
fn empty_text_and_empty_blob_convert_to_each_other() {
    assert_eq!(
        cast_value(&Value::Text(String::new()), DataType::Blob),
        Ok(blob(&[]))
    );
    assert_eq!(
        cast_value(&blob(&[]), DataType::Text),
        Ok(Value::Text(String::new()))
    );
    assert_eq!(cast_value(&blob(&[]), DataType::Blob), Ok(blob(&[])));
}

#[test]
fn blob_to_text_accepts_valid_utf8() {
    assert_eq!(
        cast_value(&blob(b"abc"), DataType::Text),
        Ok(Value::Text("abc".to_owned()))
    );
    assert_eq!(
        cast_value(&blob(&[0xe2, 0x82, 0xac]), DataType::Text),
        Ok(Value::Text("\u{20ac}".to_owned()))
    );
}

#[test]
fn blob_to_text_fails_on_invalid_utf8_and_names_the_byte() {
    for (bytes, at) in [
        (&[0xff][..], 0),
        (&[0x61, 0x80][..], 1),
        // A truncated three-byte sequence.
        (&[0x61, 0x62, 0xe2, 0x82][..], 2),
        // An overlong encoding of `/`.
        (&[0xc0, 0xaf][..], 0),
    ] {
        let result = cast_value(&blob(bytes), DataType::Text);
        assert!(
            matches!(&result, Err(EvalError::InvalidCast { message })
                if message.contains("not valid UTF-8") && message.contains(&format!("byte {at}"))),
            "{bytes:?}: {result:?}"
        );
    }
}

#[test]
fn blob_to_blob_is_the_identity() {
    let bytes = [0x00, 0xff, 0x10];
    assert_eq!(cast_value(&blob(&bytes), DataType::Blob), Ok(blob(&bytes)));
}

#[test]
fn null_to_blob_is_null() {
    assert_eq!(cast_value(&Value::Null, DataType::Blob), Ok(Value::Null));
}

#[test]
fn blob_with_a_number_or_boolean_is_a_type_mismatch() {
    for target in [DataType::Integer, DataType::Real, DataType::Boolean] {
        assert_eq!(
            cast_value(&blob(b"1"), target),
            Err(EvalError::TypeMismatch { operator: "CAST" }),
            "{target:?}"
        );
    }
    for value in [Value::Integer(1), Value::Real(1.0), Value::Boolean(true)] {
        assert_eq!(
            cast_value(&value, DataType::Blob),
            Err(EvalError::TypeMismatch { operator: "CAST" }),
            "{value:?}"
        );
    }
}

proptest! {
    #[test]
    fn text_to_blob_to_text_round_trips(text in any::<String>()) {
        let as_blob = cast_value(&Value::Text(text.clone()), DataType::Blob).unwrap();
        prop_assert_eq!(&as_blob, &Value::Blob(text.as_bytes().to_vec()));
        prop_assert_eq!(cast_value(&as_blob, DataType::Text), Ok(Value::Text(text)));
    }

    #[test]
    fn blob_to_text_succeeds_exactly_when_the_bytes_are_utf8(
        bytes in proptest::collection::vec(any::<u8>(), 0..16),
    ) {
        let result = cast_value(&Value::Blob(bytes.clone()), DataType::Text);
        match String::from_utf8(bytes) {
            Ok(text) => prop_assert_eq!(result, Ok(Value::Text(text))),
            Err(_) => prop_assert!(
                matches!(result, Err(EvalError::InvalidCast { .. })),
                "{:?}",
                result
            ),
        }
    }
}
