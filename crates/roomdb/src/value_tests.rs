use super::*;

fn wrap(inner: roomdb_sql::Value) -> Value {
    Value::from_sql(inner)
}

#[test]
fn each_variant_maps_to_its_data_type() {
    let cases = [
        (roomdb_sql::Value::Null, DataType::Null),
        (roomdb_sql::Value::Integer(-3), DataType::Integer),
        (roomdb_sql::Value::Real(0.5), DataType::Real),
        (roomdb_sql::Value::Text("t".into()), DataType::Text),
        (roomdb_sql::Value::Blob(vec![1, 2]), DataType::Blob),
        (roomdb_sql::Value::Boolean(true), DataType::Boolean),
        (roomdb_sql::Value::Timestamp(7), DataType::Timestamp),
    ];
    for (inner, expected) in cases {
        assert_eq!(wrap(inner).data_type(), expected);
    }
}

#[test]
fn each_accessor_reads_its_own_type_and_no_other() {
    let integer = wrap(roomdb_sql::Value::Integer(42));
    assert_eq!(integer.as_integer(), Some(42));
    assert_eq!(integer.as_real(), None);
    assert_eq!(integer.as_text(), None);
    assert_eq!(integer.as_blob(), None);
    assert_eq!(integer.as_boolean(), None);
    assert_eq!(integer.as_timestamp(), None);
    assert!(!integer.is_null());

    let real = wrap(roomdb_sql::Value::Real(1.5));
    assert_eq!(real.as_real(), Some(1.5));
    assert_eq!(real.as_integer(), None);

    let text = wrap(roomdb_sql::Value::Text("abc".into()));
    assert_eq!(text.as_text(), Some("abc"));
    assert_eq!(text.as_blob(), None);

    let blob = wrap(roomdb_sql::Value::Blob(vec![0, 255]));
    assert_eq!(blob.as_blob(), Some(&[0u8, 255][..]));
    assert_eq!(blob.as_text(), None);

    let boolean = wrap(roomdb_sql::Value::Boolean(false));
    assert_eq!(boolean.as_boolean(), Some(false));
    assert_eq!(boolean.as_integer(), None);

    let timestamp = wrap(roomdb_sql::Value::Timestamp(-1));
    assert_eq!(timestamp.as_timestamp(), Some(-1));
    assert_eq!(
        timestamp.as_integer(),
        None,
        "a timestamp is not an integer"
    );

    let null = wrap(roomdb_sql::Value::Null);
    assert!(null.is_null());
    assert_eq!(null.as_integer(), None);
    assert_eq!(null.as_text(), None);
}

#[test]
fn values_compare_by_content() {
    assert_eq!(
        wrap(roomdb_sql::Value::Text("a".into())),
        wrap(roomdb_sql::Value::Text("a".into()))
    );
    assert_ne!(
        wrap(roomdb_sql::Value::Integer(1)),
        wrap(roomdb_sql::Value::Timestamp(1))
    );
}
