use super::*;
use crate::ast::DataType;
use proptest::prelude::*;

const ALL_TYPES: [DataType; 7] = [
    DataType::Integer,
    DataType::Real,
    DataType::Text,
    DataType::Blob,
    DataType::Boolean,
    DataType::Timestamp,
    DataType::Null,
];

fn is_corrupt(error: &CatalogError) -> bool {
    matches!(
        error,
        CatalogError::Storage(roomdb_common::Error::Corrupt(_))
    )
}

/// One column for every type, and every nullable and primary key combination.
fn every_column_shape() -> Table {
    let mut columns = Vec::new();
    for (i, data_type) in ALL_TYPES.into_iter().enumerate() {
        for nullable in [false, true] {
            for primary_key in [false, true] {
                columns.push(Column {
                    name: format!("c{i}_{nullable}_{primary_key}"),
                    data_type,
                    nullable,
                    primary_key,
                });
            }
        }
    }
    Table {
        name: "every_shape".to_owned(),
        columns,
    }
}

fn table_row(table: &Table) -> Vec<u8> {
    encode_table_row(table, &[])
}

#[test]
fn table_round_trips_for_every_type_nullability_and_key_flag() {
    let table = every_column_shape();
    let names = vec!["ix_a".to_owned(), "ix_b".to_owned()];
    let bytes = encode_table_row(&table, &names);
    let (decoded, decoded_names) = decode_table_row("every_shape", &bytes).unwrap();
    assert_eq!(decoded, table);
    assert_eq!(decoded_names, names);
}

#[test]
fn table_with_no_columns_and_no_indexes_round_trips() {
    let table = Table {
        name: "empty".to_owned(),
        columns: Vec::new(),
    };
    let (decoded, names) = decode_table_row("empty", &table_row(&table)).unwrap();
    assert_eq!(decoded, table);
    assert!(names.is_empty());
}

#[test]
fn each_data_type_round_trips_on_its_own() {
    for data_type in ALL_TYPES {
        let table = Table {
            name: "t".to_owned(),
            columns: vec![Column {
                name: "c".to_owned(),
                data_type,
                nullable: true,
                primary_key: false,
            }],
        };
        let (decoded, _) = decode_table_row("t", &table_row(&table)).unwrap();
        assert_eq!(decoded.columns[0].data_type, data_type);
    }
}

#[test]
fn unicode_names_round_trip() {
    let table = Table {
        name: "表 ñ 🦀".to_owned(),
        columns: vec![Column {
            name: "列".to_owned(),
            data_type: DataType::Text,
            nullable: true,
            primary_key: false,
        }],
    };
    let (decoded, _) = decode_table_row("表 ñ 🦀", &table_row(&table)).unwrap();
    assert_eq!(decoded, table);
}

#[test]
fn index_round_trips_for_unique_and_not_unique_and_several_columns() {
    for unique in [false, true] {
        let index = Index {
            name: "ix".to_owned(),
            table: "t".to_owned(),
            columns: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
            unique,
        };
        let decoded = decode_index_row("ix", &encode_index_row(&index)).unwrap();
        assert_eq!(decoded, index);
    }
}

#[test]
fn index_with_no_columns_round_trips() {
    let index = Index {
        name: "ix".to_owned(),
        table: "t".to_owned(),
        columns: Vec::new(),
        unique: false,
    };
    assert_eq!(
        decode_index_row("ix", &encode_index_row(&index)).unwrap(),
        index
    );
}

#[test]
fn a_row_decoded_under_another_name_is_corrupt() {
    let table = every_column_shape();
    let bytes = table_row(&table);
    assert!(is_corrupt(&decode_table_row("other", &bytes).unwrap_err()));

    let index = Index {
        name: "ix".to_owned(),
        table: "t".to_owned(),
        columns: Vec::new(),
        unique: false,
    };
    assert!(is_corrupt(
        &decode_index_row("other", &encode_index_row(&index)).unwrap_err()
    ));
}

#[test]
fn a_table_row_decoded_as_an_index_and_the_reverse_are_corrupt() {
    let table_bytes = table_row(&every_column_shape());
    let index_bytes = encode_index_row(&Index {
        name: "every_shape".to_owned(),
        table: "t".to_owned(),
        columns: Vec::new(),
        unique: false,
    });
    assert!(is_corrupt(
        &decode_index_row("every_shape", &table_bytes).unwrap_err()
    ));
    assert!(is_corrupt(
        &decode_table_row("every_shape", &index_bytes).unwrap_err()
    ));
}

#[test]
fn a_wrong_format_version_is_corrupt() {
    let mut bytes = table_row(&every_column_shape());
    bytes[0] = FORMAT_VERSION + 1;
    assert!(is_corrupt(
        &decode_table_row("every_shape", &bytes).unwrap_err()
    ));
}

#[test]
fn an_unknown_data_type_code_is_corrupt() {
    let table = Table {
        name: "t".to_owned(),
        columns: vec![Column {
            name: "c".to_owned(),
            data_type: DataType::Integer,
            nullable: true,
            primary_key: false,
        }],
    };
    let mut bytes = table_row(&table);
    // The type code follows the version and kind bytes, the table name (length and one byte),
    // the column count, and the column name (length and one byte).
    let code_at = 2 + (4 + 1) + 4 + (4 + 1);
    assert_eq!(bytes[code_at], 0, "Integer has code 0");
    bytes[code_at] = 200;
    assert!(is_corrupt(&decode_table_row("t", &bytes).unwrap_err()));
}

#[test]
fn an_unknown_column_flag_bit_is_corrupt() {
    let table = Table {
        name: "t".to_owned(),
        columns: vec![Column {
            name: "c".to_owned(),
            data_type: DataType::Integer,
            nullable: true,
            primary_key: false,
        }],
    };
    let mut bytes = table_row(&table);
    let flags_at = 2 + (4 + 1) + 4 + (4 + 1) + 1;
    assert_eq!(bytes[flags_at], 0b01, "nullable column has flag 0b01");
    bytes[flags_at] |= 0b100;
    assert!(is_corrupt(&decode_table_row("t", &bytes).unwrap_err()));
}

#[test]
fn a_unique_flag_other_than_zero_or_one_is_corrupt() {
    let index = Index {
        name: "ix".to_owned(),
        table: "t".to_owned(),
        columns: Vec::new(),
        unique: true,
    };
    let mut bytes = encode_index_row(&index);
    let last = bytes.len() - 1;
    bytes[last] = 2;
    assert!(is_corrupt(&decode_index_row("ix", &bytes).unwrap_err()));
}

#[test]
fn trailing_bytes_after_a_row_are_corrupt() {
    let mut table_bytes = table_row(&every_column_shape());
    table_bytes.push(0);
    assert!(is_corrupt(
        &decode_table_row("every_shape", &table_bytes).unwrap_err()
    ));

    let mut index_bytes = encode_index_row(&Index {
        name: "ix".to_owned(),
        table: "t".to_owned(),
        columns: Vec::new(),
        unique: false,
    });
    index_bytes.push(0);
    assert!(is_corrupt(
        &decode_index_row("ix", &index_bytes).unwrap_err()
    ));
}

#[test]
fn every_truncation_of_a_row_is_corrupt_and_never_panics() {
    let table_bytes = encode_table_row(&every_column_shape(), &["ix".to_owned()]);
    for cut in 0..table_bytes.len() {
        assert!(
            is_corrupt(&decode_table_row("every_shape", &table_bytes[..cut]).unwrap_err()),
            "cut at {cut} must be corrupt"
        );
    }

    let index_bytes = encode_index_row(&Index {
        name: "ix".to_owned(),
        table: "t".to_owned(),
        columns: vec!["a".to_owned()],
        unique: true,
    });
    for cut in 0..index_bytes.len() {
        assert!(
            is_corrupt(&decode_index_row("ix", &index_bytes[..cut]).unwrap_err()),
            "cut at {cut} must be corrupt"
        );
    }
}

fn arb_data_type() -> impl Strategy<Value = DataType> {
    prop::sample::select(ALL_TYPES.to_vec())
}

fn arb_column() -> impl Strategy<Value = Column> {
    ("\\PC{0,12}", arb_data_type(), any::<bool>(), any::<bool>()).prop_map(
        |(name, data_type, nullable, primary_key)| Column {
            name,
            data_type,
            nullable,
            primary_key,
        },
    )
}

proptest! {
    #[test]
    fn random_tables_round_trip(
        name in "\\PC{0,16}",
        columns in prop::collection::vec(arb_column(), 0..8),
        index_names in prop::collection::vec("\\PC{0,8}", 0..4),
    ) {
        let table = Table { name: name.clone(), columns };
        let bytes = encode_table_row(&table, &index_names);
        let (decoded, names) = decode_table_row(&name, &bytes).unwrap();
        prop_assert_eq!(decoded, table);
        prop_assert_eq!(names, index_names);
    }

    #[test]
    fn random_indexes_round_trip(
        name in "\\PC{0,16}",
        table in "\\PC{0,16}",
        columns in prop::collection::vec("\\PC{0,8}", 0..6),
        unique in any::<bool>(),
    ) {
        let index = Index { name: name.clone(), table, columns, unique };
        let decoded = decode_index_row(&name, &encode_index_row(&index)).unwrap();
        prop_assert_eq!(decoded, index);
    }
}
