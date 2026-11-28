use super::*;
use crate::ast::DataType;
use crate::column::Column;

fn table(name: &str) -> Table {
    Table {
        name: name.to_owned(),
        columns: vec![Column {
            name: "id".to_owned(),
            data_type: DataType::Integer,
            nullable: false,
            primary_key: true,
            default: None,
        }],
    }
}

fn index(name: &str, table: &str) -> Index {
    Index {
        name: name.to_owned(),
        table: table.to_owned(),
        columns: vec!["id".to_owned()],
        unique: false,
    }
}

#[test]
fn lookups_return_what_was_added_and_nothing_else() {
    let mut catalog = InMemoryCatalog::new();
    catalog.add_table(table("users"));
    catalog.add_index(index("users_id", "users"));

    assert_eq!(catalog.table("users"), Some(table("users")));
    assert_eq!(catalog.index("users_id"), Some(index("users_id", "users")));
    assert_eq!(catalog.table("orders"), None);
    assert_eq!(catalog.index("orders_id"), None);
}

#[test]
fn lookups_are_case_sensitive() {
    let mut catalog = InMemoryCatalog::new();
    catalog.add_table(table("users"));
    assert_eq!(catalog.table("Users"), None);
    assert_eq!(catalog.table("USERS"), None);
}

#[test]
fn adding_an_existing_name_replaces_the_entry() {
    let mut catalog = InMemoryCatalog::new();
    catalog.add_table(table("users"));
    let mut replacement = table("users");
    replacement.columns[0].nullable = true;
    catalog.add_table(replacement.clone());
    assert_eq!(catalog.table("users"), Some(replacement));
}
