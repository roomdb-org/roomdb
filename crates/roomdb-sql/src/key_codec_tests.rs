use super::*;
use proptest::prelude::*;

fn arb_value_of(data_type: DataType) -> BoxedStrategy<Value> {
    let value = match data_type {
        DataType::Integer => any::<i64>().prop_map(Value::Integer).boxed(),
        DataType::Real => any::<f64>()
            .prop_filter("not NaN", |v| !v.is_nan())
            .prop_map(Value::Real)
            .boxed(),
        DataType::Text => ".{0,6}".prop_map(Value::Text).boxed(),
        DataType::Blob => proptest::collection::vec(prop_oneof![Just(0u8), any::<u8>()], 0..6)
            .prop_map(Value::Blob)
            .boxed(),
        DataType::Boolean => any::<bool>().prop_map(Value::Boolean).boxed(),
        DataType::Timestamp => (crate::timestamp::TIMESTAMP_MIN..=crate::timestamp::TIMESTAMP_MAX)
            .prop_map(Value::Timestamp)
            .boxed(),
        DataType::Null => Just(Value::Null).boxed(),
    };
    prop_oneof![1 => Just(Value::Null), 9 => value].boxed()
}

const STORED_TYPES: [DataType; 6] = [
    DataType::Integer,
    DataType::Real,
    DataType::Text,
    DataType::Blob,
    DataType::Boolean,
    DataType::Timestamp,
];

#[test]
fn each_type_round_trips_including_null() {
    let samples = [
        (DataType::Integer, Value::Integer(-7)),
        (DataType::Real, Value::Real(2.5)),
        (DataType::Text, Value::Text("héllo\0".to_owned())),
        (DataType::Blob, Value::Blob(vec![0, 1, 0xFF])),
        (DataType::Boolean, Value::Boolean(true)),
        (DataType::Timestamp, Value::Timestamp(-1)),
    ];
    for (data_type, value) in samples {
        for candidate in [value, Value::Null] {
            let bytes = encode_key_value(&candidate);
            let (decoded, used) = decode_key_value(data_type, &bytes).unwrap();
            assert_eq!(decoded, candidate);
            assert_eq!(used, bytes.len());
        }
    }
}

#[test]
fn null_is_one_zero_byte_for_every_type() {
    for data_type in STORED_TYPES {
        assert_eq!(decode_key_value(data_type, &[0x00]), Some((Value::Null, 1)));
    }
}

#[test]
fn the_null_type_has_no_key_encoding() {
    assert_eq!(decode_key_value(DataType::Null, &[0x00]), None);
}

#[test]
fn a_timestamp_key_is_the_integer_key_of_its_microseconds() {
    for micros in [
        crate::timestamp::TIMESTAMP_MIN,
        -1,
        0,
        1,
        crate::timestamp::TIMESTAMP_MAX,
    ] {
        assert_eq!(
            encode_key_value(&Value::Timestamp(micros)),
            encode_key_value(&Value::Integer(micros))
        );
    }
}

#[test]
fn a_text_key_that_is_not_utf8_does_not_decode() {
    // 0x01, the byte 0xFF (not valid UTF-8 on its own), then the terminator.
    assert_eq!(
        decode_key_value(DataType::Text, &[0x01, 0xFF, 0x00, 0x01]),
        None
    );
}

#[test]
fn negative_zero_and_zero_encode_the_same_key() {
    assert_eq!(
        encode_key_value(&Value::Real(-0.0)),
        encode_key_value(&Value::Real(0.0))
    );
}

#[test]
fn a_composite_key_decodes_back_to_its_parts_and_length() {
    let types = [DataType::Text, DataType::Integer, DataType::Real];
    let values = vec![
        Value::Text("a\0b".to_owned()),
        Value::Null,
        Value::Real(-3.25),
    ];
    let mut bytes = encode_key_values(&values);
    let len = bytes.len();
    bytes.extend_from_slice(b"tail");
    let (decoded, used) = decode_key_values(&types, &bytes).unwrap();
    assert_eq!(decoded, values);
    assert_eq!(used, len);
}

#[test]
fn a_composite_key_cut_short_does_not_decode() {
    let values = vec![Value::Text("abc".to_owned()), Value::Integer(9)];
    let bytes = encode_key_values(&values);
    for cut in 0..bytes.len() {
        assert!(
            decode_key_values(&[DataType::Text, DataType::Integer], &bytes[..cut]).is_none(),
            "cut at {cut}"
        );
    }
}

proptest! {
    #[test]
    fn a_composite_key_sorts_like_the_tuple_of_values(
        a in arb_value_of(DataType::Text),
        b in arb_value_of(DataType::Text),
        x in arb_value_of(DataType::Integer),
        y in arb_value_of(DataType::Integer),
    ) {
        let left = encode_key_values(&[a.clone(), x.clone()]);
        let right = encode_key_values(&[b.clone(), y.clone()]);
        let expected = a.key_order(&b).then_with(|| x.key_order(&y));
        prop_assert_eq!(left.cmp(&right), expected);
    }

    #[test]
    fn values_round_trip_through_a_composite_key(
        i in arb_value_of(DataType::Integer),
        r in arb_value_of(DataType::Real),
        t in arb_value_of(DataType::Text),
        b in arb_value_of(DataType::Blob),
        f in arb_value_of(DataType::Boolean),
        s in arb_value_of(DataType::Timestamp),
    ) {
        let values = vec![i, r, t, b, f, s];
        let bytes = encode_key_values(&values);
        let (decoded, used) = decode_key_values(&STORED_TYPES, &bytes).unwrap();
        prop_assert_eq!(decoded, values);
        prop_assert_eq!(used, bytes.len());
    }
}
