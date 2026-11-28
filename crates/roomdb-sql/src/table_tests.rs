use super::*;
use crate::ast::DataType;

fn column(name: &str, primary_key: bool) -> Column {
    Column {
        name: name.to_owned(),
        data_type: DataType::Integer,
        nullable: !primary_key,
        primary_key,
        default: None,
    }
}

#[test]
fn column_index_finds_by_exact_name() {
    let table = Table {
        name: "t".to_owned(),
        columns: vec![column("a", false), column("b", false)],
    };
    assert_eq!(table.column_index("a"), Some(0));
    assert_eq!(table.column_index("b"), Some(1));
    assert_eq!(table.column_index("A"), None, "names are case-sensitive");
    assert_eq!(table.column_index("c"), None);
}

#[test]
fn primary_key_lists_flagged_columns_in_declaration_order() {
    let table = Table {
        name: "t".to_owned(),
        columns: vec![column("a", true), column("b", false), column("c", true)],
    };
    assert_eq!(table.primary_key(), vec![0, 2]);
}

#[test]
fn primary_key_is_empty_without_a_flagged_column() {
    let table = Table {
        name: "t".to_owned(),
        columns: vec![column("a", false)],
    };
    assert!(table.primary_key().is_empty());
}
