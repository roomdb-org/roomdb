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
