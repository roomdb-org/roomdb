use super::*;
use proptest::prelude::*;

/// Bytes weighted toward `0x00` and `0x01`, the values the escape and terminator use.
fn tricky_bytes() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(
        prop_oneof![Just(0u8), Just(1u8), Just(0xFFu8), any::<u8>()],
        0..8,
    )
}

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

    #[test]
    fn bytes_byte_order_matches_value_order(a in proptest::option::of(tricky_bytes()), b in proptest::option::of(tricky_bytes())) {
        prop_assert_eq!(
            encode_bytes(a.as_deref()).cmp(&encode_bytes(b.as_deref())),
            a.cmp(&b)
        );
    }

    #[test]
    fn f64_byte_order_matches_numeric_order(a in any::<f64>(), b in any::<f64>()) {
        prop_assume!(!a.is_nan() && !b.is_nan());
        prop_assert_eq!(
            encode_f64(Some(a)).cmp(&encode_f64(Some(b))),
            a.partial_cmp(&b).unwrap()
        );
    }

    #[test]
    fn every_encoding_decodes_back_and_reports_its_length(
        i in proptest::option::of(any::<i64>()),
        r in proptest::option::of(any::<f64>().prop_filter("not NaN", |v| !v.is_nan())),
        b in proptest::option::of(any::<bool>()),
        bytes in proptest::option::of(tricky_bytes()),
    ) {
        let mut key = encode_i64(i);
        key.extend(encode_f64(r));
        key.extend(encode_bool(b));
        key.extend(encode_bytes(bytes.as_deref()));

        let (di, n1) = decode_i64(&key).unwrap();
        let (dr, n2) = decode_f64(&key[n1..]).unwrap();
        let (db, n3) = decode_bool(&key[n1 + n2..]).unwrap();
        let (dy, n4) = decode_bytes(&key[n1 + n2 + n3..]).unwrap();
        prop_assert_eq!(di, i);
        prop_assert_eq!(dr, r.map(|v| if v == 0.0 { 0.0 } else { v }));
        prop_assert_eq!(db, b);
        prop_assert_eq!(dy, bytes);
        prop_assert_eq!(n1 + n2 + n3 + n4, key.len());
    }

    #[test]
    fn composite_text_then_integer_sorts_like_the_tuple(
        a in proptest::option::of(tricky_bytes()),
        x in proptest::option::of(any::<i64>()),
        b in proptest::option::of(tricky_bytes()),
        y in proptest::option::of(any::<i64>()),
    ) {
        let key = |t: &Option<Vec<u8>>, n: Option<i64>| {
            let mut k = encode_bytes(t.as_deref());
            k.extend(encode_i64(n));
            k
        };
        prop_assert_eq!(key(&a, x).cmp(&key(&b, y)), (&a, x).cmp(&(&b, y)));
    }

    #[test]
    fn a_text_prefix_never_sorts_inside_a_longer_text_key(
        a in tricky_bytes(),
        b in tricky_bytes(),
    ) {
        // With a terminator, "a" + 5 and "ab" + 1 must compare as the strings do, whatever the
        // numbers after them.
        let mut left = encode_bytes(Some(&a));
        left.extend(encode_i64(Some(5)));
        let mut right = encode_bytes(Some(&b));
        right.extend(encode_i64(Some(1)));
        prop_assert_eq!(left.cmp(&right), (&a, 5).cmp(&(&b, 1)));
    }
}

#[test]
fn null_sorts_before_every_value() {
    assert!(encode_i64(None) < encode_i64(Some(i64::MIN)));
    assert!(encode_text(None) < encode_text(Some("")));
    assert!(encode_bytes(None) < encode_bytes(Some(&[])));
    assert!(encode_f64(None) < encode_f64(Some(f64::NEG_INFINITY)));
    assert!(encode_bool(None) < encode_bool(Some(false)));
}

#[test]
fn float_order_puts_negative_infinity_first_and_nan_last() {
    let ordered = [
        f64::NEG_INFINITY,
        -1.5,
        -f64::MIN_POSITIVE,
        0.0,
        f64::MIN_POSITIVE,
        1.5,
        f64::INFINITY,
        f64::NAN,
    ];
    for pair in ordered.windows(2) {
        assert!(
            encode_f64(Some(pair[0])) < encode_f64(Some(pair[1])),
            "{pair:?}"
        );
    }
}

#[test]
fn negative_and_positive_zero_are_the_same_key() {
    assert_eq!(encode_f64(Some(-0.0)), encode_f64(Some(0.0)));
    let (decoded, _) = decode_f64(&encode_f64(Some(-0.0))).unwrap();
    assert_eq!(decoded.map(f64::to_bits), Some(0.0f64.to_bits()));
}

#[test]
fn nan_payloads_all_encode_the_same() {
    let other = f64::from_bits(0xFFF8_0000_0000_0001);
    assert!(other.is_nan());
    assert_eq!(encode_f64(Some(other)), encode_f64(Some(f64::NAN)));
}

#[test]
fn a_text_key_is_not_a_byte_prefix_of_a_longer_text_key() {
    // "a" must not be a byte prefix of the encoding of "a\0" or of "ab".
    let a = encode_text(Some("a"));
    assert!(!encode_text(Some("ab")).starts_with(&a));
    assert!(!encode_text(Some("a\0")).starts_with(&a));
    // "a" followed by a zero byte and "a\0" are different keys.
    assert_ne!(encode_text(Some("a\0")), encode_text(Some("a")));
}

#[test]
fn a_zero_byte_in_a_blob_is_escaped() {
    assert_eq!(
        encode_bytes(Some(&[0x00, 0x01])),
        vec![0x01, 0x00, 0xFF, 0x01, 0x00, 0x01]
    );
}

#[test]
fn malformed_encodings_do_not_decode() {
    assert_eq!(decode_i64(&[]), None);
    assert_eq!(decode_i64(&[0x01, 0, 0, 0]), None);
    assert_eq!(decode_i64(&[0x02; 9]), None);
    assert_eq!(decode_f64(&[0x7F; 4]), None);
    assert_eq!(decode_bool(&[0x01, 0x02]), None);
    assert_eq!(decode_bool(&[0x01]), None);
    assert_eq!(decode_bytes(&[0x01, b'a']), None, "no terminator");
    assert_eq!(decode_bytes(&[0x01, 0x00, 0x02]), None, "bad escape");
    assert_eq!(decode_bytes(&[0x01, 0x00]), None, "escape cut short");
}

#[test]
fn decoding_a_null_reports_one_byte() {
    assert_eq!(decode_i64(&[0x00, 0x01]), Some((None, 1)));
    assert_eq!(decode_f64(&[0x00]), Some((None, 1)));
    assert_eq!(decode_bool(&[0x00]), Some((None, 1)));
    assert_eq!(decode_bytes(&[0x00, 0x01]), Some((None, 1)));
}
