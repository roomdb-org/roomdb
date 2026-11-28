use super::*;
use proptest::prelude::*;

fn column(name: &str, data_type: DataType, nullable: bool) -> Column {
    Column {
        name: name.to_owned(),
        data_type,
        nullable,
        primary_key: false,
        default: None,
    }
}

/// One nullable column of each stored type.
fn every_type() -> Vec<Column> {
    vec![
        column("i", DataType::Integer, true),
        column("r", DataType::Real, true),
        column("t", DataType::Text, true),
        column("b", DataType::Blob, true),
        column("f", DataType::Boolean, true),
        column("s", DataType::Timestamp, true),
    ]
}

fn or_null<T>(value: Option<T>, make: fn(T) -> Value) -> Value {
    value.map_or(Value::Null, make)
}

fn sample_values() -> Vec<Value> {
    vec![
        Value::Integer(i64::MIN),
        Value::Real(-2.5),
        Value::Text("naïve\0 🦀".to_owned()),
        Value::Blob(vec![0, 0xFF, 1]),
        Value::Boolean(true),
        Value::Timestamp(-1),
    ]
}

#[test]
fn every_type_round_trips() {
    let values = sample_values();
    let bytes = encode_row_value(&values);
    assert_eq!(decode_row_value(&every_type(), &bytes).unwrap(), values);
}

#[test]
fn null_round_trips_for_every_type() {
    let values = vec![Value::Null; 6];
    let bytes = encode_row_value(&values);
    assert_eq!(decode_row_value(&every_type(), &bytes).unwrap(), values);
}

#[test]
fn an_empty_row_round_trips() {
    let bytes = encode_row_value(&[]);
    assert_eq!(decode_row_value(&[], &bytes).unwrap(), Vec::<Value>::new());
}

#[test]
fn the_empty_and_zero_values_round_trip_and_keep_their_type() {
    let columns = vec![
        column("t", DataType::Text, false),
        column("b", DataType::Blob, false),
        column("i", DataType::Integer, false),
        column("r", DataType::Real, false),
    ];
    let values = vec![
        Value::Text(String::new()),
        Value::Blob(Vec::new()),
        Value::Integer(0),
        Value::Real(0.0),
    ];
    let bytes = encode_row_value(&values);
    assert_eq!(decode_row_value(&columns, &bytes).unwrap(), values);
}

#[test]
fn a_tag_that_does_not_match_its_column_is_corrupt() {
    let bytes = encode_row_value(&[Value::Integer(1)]);
    let wrong = [column("x", DataType::Text, true)];
    let error = decode_row_value(&wrong, &bytes).unwrap_err();
    assert!(matches!(
        error,
        RowError::Storage(roomdb_common::Error::Corrupt(_))
    ));
}

#[test]
fn null_in_a_not_null_column_is_corrupt() {
    let bytes = encode_row_value(&[Value::Null]);
    let strict = [column("x", DataType::Integer, false)];
    assert!(matches!(
        decode_row_value(&strict, &bytes),
        Err(RowError::Storage(roomdb_common::Error::Corrupt(_)))
    ));
}

#[test]
fn a_stored_nan_is_corrupt() {
    let mut bytes = vec![ROW_VERSION, TAG_REAL];
    bytes.extend_from_slice(&f64::NAN.to_bits().to_be_bytes());
    assert!(matches!(
        decode_row_value(&[column("r", DataType::Real, true)], &bytes),
        Err(RowError::Storage(roomdb_common::Error::Corrupt(_)))
    ));
}

#[test]
fn a_boolean_byte_other_than_zero_or_one_is_corrupt() {
    let bytes = [ROW_VERSION, TAG_BOOLEAN, 2];
    assert!(matches!(
        decode_row_value(&[column("f", DataType::Boolean, true)], &bytes),
        Err(RowError::Storage(roomdb_common::Error::Corrupt(_)))
    ));
}

#[test]
fn an_unknown_tag_and_a_wrong_version_are_corrupt() {
    let columns = [column("i", DataType::Integer, true)];
    assert!(decode_row_value(&columns, &[ROW_VERSION, 0x7E]).is_err());
    assert!(decode_row_value(&columns, &[ROW_VERSION + 1, TAG_NULL]).is_err());
}

#[test]
fn text_that_is_not_utf8_is_corrupt() {
    let bytes = [ROW_VERSION, TAG_TEXT, 0, 0, 0, 1, 0xFF];
    assert!(matches!(
        decode_row_value(&[column("t", DataType::Text, true)], &bytes),
        Err(RowError::Storage(roomdb_common::Error::Corrupt(_)))
    ));
}

#[test]
fn every_truncation_and_trailing_byte_is_corrupt_and_never_panics() {
    let bytes = encode_row_value(&sample_values());
    for cut in 0..bytes.len() {
        assert!(
            decode_row_value(&every_type(), &bytes[..cut]).is_err(),
            "cut at {cut} must be corrupt"
        );
    }
    let mut longer = bytes.clone();
    longer.push(0);
    assert!(decode_row_value(&every_type(), &longer).is_err());
}

#[test]
fn a_length_larger_than_the_row_is_corrupt() {
    let bytes = [ROW_VERSION, TAG_BLOB, 0xFF, 0xFF, 0xFF, 0xFF];
    assert!(decode_row_value(&[column("b", DataType::Blob, true)], &bytes).is_err());
}

proptest! {
    #[test]
    fn random_rows_round_trip(
        i in proptest::option::of(any::<i64>()),
        r in proptest::option::of(any::<f64>().prop_filter("not NaN", |v| !v.is_nan())),
        t in proptest::option::of(".{0,12}"),
        b in proptest::option::of(proptest::collection::vec(any::<u8>(), 0..12)),
        f in proptest::option::of(any::<bool>()),
        s in proptest::option::of(any::<i64>()),
    ) {
        let values = vec![
            or_null(i, Value::Integer),
            or_null(r, Value::Real),
            or_null(t, Value::Text),
            or_null(b, Value::Blob),
            or_null(f, Value::Boolean),
            or_null(s, Value::Timestamp),
        ];
        let bytes = encode_row_value(&values);
        prop_assert_eq!(decode_row_value(&every_type(), &bytes).unwrap(), values);
    }
}

#[test]
fn a_timestamp_is_tag_six_then_eight_big_endian_bytes() {
    let bytes = encode_row_value(&[Value::Timestamp(0x0102_0304_0506_0708)]);
    assert_eq!(bytes, [1, 0x06, 1, 2, 3, 4, 5, 6, 7, 8]);
    let columns = [column("s", DataType::Timestamp, false)];
    assert_eq!(
        decode_row_value(&columns, &bytes).unwrap(),
        [Value::Timestamp(0x0102_0304_0506_0708)]
    );
    // An INTEGER column does not take a TIMESTAMP tag, and a TIMESTAMP column does not take an
    // INTEGER tag, though both payloads are eight bytes.
    assert!(decode_row_value(&[column("i", DataType::Integer, false)], &bytes).is_err());
    let integer = encode_row_value(&[Value::Integer(5)]);
    assert!(decode_row_value(&columns, &integer).is_err());
}
