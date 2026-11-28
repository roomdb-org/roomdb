use super::*;
use proptest::prelude::*;

#[test]
fn each_value_has_its_type() {
    assert_eq!(Value::Null.data_type(), DataType::Null);
    assert_eq!(Value::Integer(1).data_type(), DataType::Integer);
    assert_eq!(Value::Real(1.0).data_type(), DataType::Real);
    assert_eq!(Value::Text(String::new()).data_type(), DataType::Text);
    assert_eq!(Value::Blob(Vec::new()).data_type(), DataType::Blob);
    assert_eq!(Value::Boolean(true).data_type(), DataType::Boolean);
    assert!(Value::Null.is_null());
    assert!(!Value::Integer(0).is_null());
}

#[test]
fn null_sorts_first_and_zero_sorts_with_zero() {
    assert_eq!(
        Value::Null.key_order(&Value::Integer(i64::MIN)),
        Ordering::Less
    );
    assert_eq!(
        Value::Real(-0.0).key_order(&Value::Real(0.0)),
        Ordering::Equal
    );
    assert_eq!(
        Value::Real(-1.0).key_order(&Value::Real(0.0)),
        Ordering::Less
    );
}

proptest! {
    #[test]
    fn key_order_of_integers_is_numeric(a in any::<i64>(), b in any::<i64>()) {
        prop_assert_eq!(Value::Integer(a).key_order(&Value::Integer(b)), a.cmp(&b));
    }

    #[test]
    fn key_order_of_texts_is_byte_order(a in ".{0,8}", b in ".{0,8}") {
        prop_assert_eq!(
            Value::Text(a.clone()).key_order(&Value::Text(b.clone())),
            a.as_bytes().cmp(b.as_bytes())
        );
    }
}
