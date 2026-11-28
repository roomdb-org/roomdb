use super::*;
use crate::ast::DataType;
use crate::column::Column;
use crate::key_codec::encode_key_values;
use crate::value::Value;
use proptest::prelude::*;

const TYPES: [DataType; 6] = [
    DataType::Integer,
    DataType::Real,
    DataType::Text,
    DataType::Blob,
    DataType::Boolean,
    DataType::Timestamp,
];

/// A non-NULL value of the stored type `data_type`.
fn non_null(data_type: DataType) -> BoxedStrategy<Value> {
    match data_type {
        DataType::Integer => any::<i64>().prop_map(Value::Integer).boxed(),
        DataType::Real => any::<f64>()
            .prop_filter("not NaN", |v| !v.is_nan())
            .prop_map(Value::Real)
            .boxed(),
        DataType::Text => ".{0,4}".prop_map(Value::Text).boxed(),
        DataType::Blob => proptest::collection::vec(prop_oneof![Just(0u8), any::<u8>()], 0..4)
            .prop_map(Value::Blob)
            .boxed(),
        DataType::Boolean => any::<bool>().prop_map(Value::Boolean).boxed(),
        DataType::Timestamp => (crate::timestamp::TIMESTAMP_MIN..=crate::timestamp::TIMESTAMP_MAX)
            .prop_map(Value::Timestamp)
            .boxed(),
        DataType::Null => Just(Value::Null).boxed(),
    }
}

/// A unique index over `types`, with one nullable column per type and the columns at the
/// positions of the row.
fn index_over(types: &[DataType]) -> RowIndex {
    RowIndex {
        id: 7,
        name: "by_test".to_owned(),
        unique: true,
        columns: types
            .iter()
            .enumerate()
            .map(|(i, &data_type)| Column {
                name: format!("c{i}"),
                data_type,
                nullable: true,
                primary_key: false,
                default: None,
            })
            .collect(),
        positions: (0..types.len()).collect(),
    }
}

/// Column types of length 1 to 3, a row with no NULL, and a row with at least one NULL.
fn arb_case() -> impl Strategy<Value = (Vec<DataType>, Vec<Value>, Vec<Value>)> {
    proptest::collection::vec(proptest::sample::select(TYPES.to_vec()), 1..=3).prop_flat_map(
        |types| {
            let full: Vec<BoxedStrategy<Value>> = types.iter().map(|&t| non_null(t)).collect();
            let nullable: Vec<BoxedStrategy<Value>> = types
                .iter()
                .map(|&t| prop_oneof![1 => Just(Value::Null), 3 => non_null(t)].boxed())
                .collect();
            (
                Just(types),
                full,
                nullable.prop_filter("at least one NULL", |row| row.iter().any(Value::is_null)),
            )
        },
    )
}

proptest! {
    /// A unique entry with no NULL is keyed by its values alone. An entry with a NULL is keyed by its
    /// values and then the primary key. Neither key may be a prefix of the other, whatever the
    /// types and values, so a prefix scan of one never reaches the other.
    #[test]
    fn a_unique_key_without_null_and_a_key_with_null_are_never_prefixes_of_one_another(
        (types, full, holed) in arb_case(),
        pk in any::<i64>(),
    ) {
        let index = index_over(&types);
        let pk_bytes = encode_key_values(&[Value::Integer(pk)]);
        let (full_key, full_value) = index.entry(&full, &pk_bytes);
        let (holed_key, holed_value) = index.entry(&holed, &pk_bytes);

        prop_assert!(!full_key.starts_with(&holed_key), "{full_key:?} starts with {holed_key:?}");
        prop_assert!(!holed_key.starts_with(&full_key), "{holed_key:?} starts with {full_key:?}");
        prop_assert_eq!(full_value, pk_bytes.clone());
        prop_assert!(holed_value.is_empty());
        prop_assert!(holed_key.ends_with(&pk_bytes));
    }
}

#[test]
fn a_unique_entry_without_null_is_keyed_by_its_value_and_holds_the_primary_key_as_its_value() {
    let index = index_over(&[DataType::Text]);
    let row = [Value::Text("x".to_owned())];
    let pk = encode_key_values(&[Value::Integer(9)]);
    let (key, value) = index.entry(&row, &pk);
    assert_eq!(key, index.prefix(&row));
    assert_eq!(value, pk);
}

#[test]
fn a_unique_entry_with_null_keeps_the_primary_key_in_its_key() {
    let index = index_over(&[DataType::Text, DataType::Integer]);
    let row = [Value::Text("x".to_owned()), Value::Null];
    let pk = encode_key_values(&[Value::Integer(9)]);
    let (key, value) = index.entry(&row, &pk);
    let mut expected = index.prefix(&row);
    expected.extend_from_slice(&pk);
    assert_eq!(key, expected);
    assert!(value.is_empty());
}

#[test]
fn a_non_unique_entry_keeps_the_primary_key_in_its_key_even_without_null() {
    let mut index = index_over(&[DataType::Text]);
    index.unique = false;
    let row = [Value::Text("x".to_owned())];
    let pk = encode_key_values(&[Value::Integer(9)]);
    let (key, value) = index.entry(&row, &pk);
    let mut expected = index.prefix(&row);
    expected.extend_from_slice(&pk);
    assert_eq!(key, expected);
    assert!(value.is_empty());
}

#[test]
fn pk_of_entry_reads_the_value_for_the_unique_layout_and_the_tail_otherwise() {
    let index = index_over(&[DataType::Text]);
    let values = [Value::Text("x".to_owned())];
    let pk = encode_key_values(&[Value::Integer(9)]);
    assert_eq!(index.pk_of_entry(&values, &[], &pk).unwrap(), pk);

    let nulls = [Value::Null];
    assert_eq!(index.pk_of_entry(&nulls, &pk, &[]).unwrap(), pk);
}

#[test]
fn pk_of_entry_refuses_a_layout_that_does_not_match_its_values() {
    let index = index_over(&[DataType::Text]);
    let values = [Value::Text("x".to_owned())];
    let pk = encode_key_values(&[Value::Integer(9)]);
    // A unique non-NULL entry with a key tail, or with an empty value.
    assert!(index.pk_of_entry(&values, &pk, &pk).is_err());
    assert!(index.pk_of_entry(&values, &[], &[]).is_err());
    // A NULL entry with a value, or with no primary key in its key.
    let nulls = [Value::Null];
    assert!(index.pk_of_entry(&nulls, &pk, &pk).is_err());
    assert!(index.pk_of_entry(&nulls, &[], &[]).is_err());
}
