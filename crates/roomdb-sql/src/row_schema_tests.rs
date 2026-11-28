use super::*;
use crate::column::Column;
use roomdb_sim::SimVfs;

fn schema() -> RowSchema {
    let table = Table {
        name: "t".to_owned(),
        columns: vec![
            Column {
                name: "k".to_owned(),
                data_type: DataType::Real,
                nullable: false,
                primary_key: true,
                default: None,
            },
            Column {
                name: "v".to_owned(),
                data_type: DataType::Integer,
                nullable: true,
                primary_key: false,
                default: None,
            },
        ],
    };
    RowSchema {
        id: 1,
        pk: table.primary_key(),
        non_key: vec![1],
        table,
        indexes: Vec::new(),
        constraints: Vec::new(),
        referenced_by: Vec::new(),
    }
}

#[test]
fn a_row_key_is_the_id_then_the_encoded_primary_key() {
    let schema = schema();
    let pk = schema.encode_pk(&[Value::Real(1.0)]);
    let key = schema.row_key(&pk);
    assert_eq!(&key[..4], &1u32.to_be_bytes());
    assert_eq!(&key[4..], pk.as_slice());
}

#[test]
fn materialize_rebuilds_the_row_from_key_and_value() {
    let schema = schema();
    let pk = schema.encode_pk(&[Value::Real(2.5)]);
    let value = crate::row_codec::encode_row_value(&[Value::Integer(9)]);
    assert_eq!(
        schema.materialize(&pk, &value).unwrap(),
        vec![Value::Real(2.5), Value::Integer(9)]
    );
}

#[test]
fn a_key_with_bytes_after_the_primary_key_is_corrupt() {
    let schema = schema();
    let mut pk = schema.encode_pk(&[Value::Real(2.5)]);
    pk.push(0);
    let value = crate::row_codec::encode_row_value(&[Value::Null]);
    assert!(matches!(
        schema.materialize(&pk, &value),
        Err(RowError::Storage(roomdb_common::Error::Corrupt(_)))
    ));
}

#[test]
fn a_null_or_nan_primary_key_in_storage_is_corrupt() {
    let schema = schema();
    let value = crate::row_codec::encode_row_value(&[Value::Null]);
    let null_pk = schema.encode_pk(&[Value::Null]);
    assert!(matches!(
        schema.materialize(&null_pk, &value),
        Err(RowError::Storage(roomdb_common::Error::Corrupt(_)))
    ));
    let nan_pk = schema.encode_pk(&[Value::Real(f64::NAN)]);
    assert!(matches!(
        schema.materialize(&nan_pk, &value),
        Err(RowError::Storage(roomdb_common::Error::Corrupt(_)))
    ));
}

#[test]
fn a_key_argument_with_the_wrong_count_is_an_arity_error() {
    let schema = schema();
    assert!(matches!(
        schema.typed_key(&[Value::Real(1.0), Value::Real(2.0)]),
        Err(RowError::Sql(Error::ArityMismatch { .. }))
    ));
    assert!(matches!(
        schema.typed_row(&[Value::Real(1.0)]),
        Err(RowError::Sql(Error::ArityMismatch { .. }))
    ));
}

#[test]
fn a_checked_row_refuses_null_in_the_primary_key_but_typed_row_does_not() {
    let schema = schema();
    let row = vec![Value::Null, Value::Null];
    assert!(schema.typed_row(&row).is_ok());
    assert!(matches!(
        schema.checked_row(&row),
        Err(RowError::NotNull { .. })
    ));
}

#[test]
fn a_schema_loads_from_the_catalog_in_a_transaction() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, "db", 4096, 8).unwrap();
    let txn = tree.begin().unwrap();
    assert!(matches!(
        RowSchema::load(&mut tree, txn, "missing"),
        Err(RowError::Sql(Error::UnknownTable { .. }))
    ));
    tree.rollback(txn).unwrap();
}
