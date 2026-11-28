use super::*;
use crate::ast::DataType;
use crate::catalog_key::table_key;
use crate::column::Column;
use roomdb_sim::SimVfs;

const PATH: &str = "db";

fn new_tree(vfs: &SimVfs) -> BTree<SimVfs> {
    BTree::create(vfs, PATH, 4096, 8).unwrap()
}

fn users() -> Table {
    Table {
        name: "users".to_owned(),
        columns: vec![
            Column {
                name: "id".to_owned(),
                data_type: DataType::Integer,
                nullable: false,
                primary_key: true,
                default: None,
            },
            Column {
                name: "name".to_owned(),
                data_type: DataType::Text,
                nullable: true,
                primary_key: false,
                default: None,
            },
        ],
    }
}

fn name_index(name: &str) -> Index {
    Index {
        name: name.to_owned(),
        table: "users".to_owned(),
        columns: vec!["name".to_owned()],
        unique: false,
    }
}

fn is_sql(error: &CatalogError, expected: &Error) -> bool {
    match error {
        CatalogError::Sql(actual) => actual == expected,
        _ => false,
    }
}

fn is_corrupt(error: &CatalogError) -> bool {
    matches!(
        error,
        CatalogError::Storage(roomdb_common::Error::Corrupt(_))
    )
}

/// The definition and index names of table `name`, as `txn` sees it.
fn table_of(tree: &mut BTree<SimVfs>, txn: TxnId, name: &str) -> (Table, Vec<String>) {
    let stored = load_table(tree, txn, name).unwrap().unwrap();
    (stored.table, stored.index_names)
}

/// Creates `users` with an index `by_name` and commits.
fn create_users_with_index(tree: &mut BTree<SimVfs>) {
    let txn = tree.begin().unwrap();
    assert!(create_table(tree, txn, &users(), false).unwrap());
    assert!(create_index(tree, txn, &name_index("by_name"), false).unwrap());
    tree.commit(txn).unwrap();
}

#[test]
fn create_writes_the_row_and_a_second_create_is_refused() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    assert!(create_table(&mut tree, txn, &users(), false).unwrap());
    let error = create_table(&mut tree, txn, &users(), false).unwrap_err();
    assert!(is_sql(
        &error,
        &Error::TableExists {
            name: "users".to_owned()
        }
    ));
    tree.commit(txn).unwrap();
}

#[test]
fn if_not_exists_is_a_no_op_that_keeps_the_original_definition() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    let other = Table {
        name: "users".to_owned(),
        columns: Vec::new(),
    };
    assert!(!create_table(&mut tree, txn, &other, true).unwrap());
    let (stored, _) = table_of(&mut tree, txn, "users");
    assert_eq!(stored, users());
    tree.commit(txn).unwrap();
}

#[test]
fn drop_of_a_missing_table_is_refused_and_if_exists_is_a_no_op() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    let error = drop_table(&mut tree, txn, "nope", false).unwrap_err();
    assert!(is_sql(
        &error,
        &Error::UnknownTable {
            name: "nope".to_owned()
        }
    ));
    assert!(!drop_table(&mut tree, txn, "nope", true).unwrap());
    tree.commit(txn).unwrap();
}

#[test]
fn drop_removes_the_table_and_its_indexes_and_a_recreated_table_does_not_inherit_them() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    create_users_with_index(&mut tree);

    let txn = tree.begin().unwrap();
    assert!(drop_table(&mut tree, txn, "users", false).unwrap());
    assert!(load_table(&mut tree, txn, "users").unwrap().is_none());
    assert!(load_index(&mut tree, txn, "by_name").unwrap().is_none());
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    assert!(load_index(&mut tree, txn, "by_name").unwrap().is_none());
    let (_, index_names) = table_of(&mut tree, txn, "users");
    assert!(index_names.is_empty());
    tree.commit(txn).unwrap();
}

#[test]
fn create_index_needs_its_table_and_its_columns() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();

    let error = create_index(&mut tree, txn, &name_index("by_name"), false).unwrap_err();
    assert!(is_sql(
        &error,
        &Error::UnknownTable {
            name: "users".to_owned()
        }
    ));

    create_table(&mut tree, txn, &users(), false).unwrap();
    let bad_column = Index {
        columns: vec!["missing".to_owned()],
        ..name_index("bad")
    };
    let error = create_index(&mut tree, txn, &bad_column, false).unwrap_err();
    assert!(is_sql(
        &error,
        &Error::UnknownColumn {
            table: Some("users".to_owned()),
            name: "missing".to_owned()
        }
    ));
    tree.commit(txn).unwrap();
}

#[test]
fn duplicate_index_is_refused_and_if_not_exists_is_a_no_op() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    create_users_with_index(&mut tree);

    let txn = tree.begin().unwrap();
    let error = create_index(&mut tree, txn, &name_index("by_name"), false).unwrap_err();
    assert!(is_sql(
        &error,
        &Error::IndexExists {
            name: "by_name".to_owned()
        }
    ));
    assert!(!create_index(&mut tree, txn, &name_index("by_name"), true).unwrap());
    let (_, index_names) = table_of(&mut tree, txn, "users");
    assert_eq!(
        index_names,
        vec!["by_name".to_owned()],
        "no second entry is listed"
    );
    tree.commit(txn).unwrap();
}

#[test]
fn drop_index_updates_the_table_and_missing_drops_are_handled() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    create_users_with_index(&mut tree);

    let txn = tree.begin().unwrap();
    assert!(drop_index(&mut tree, txn, "by_name", false).unwrap());
    assert!(load_index(&mut tree, txn, "by_name").unwrap().is_none());
    let (_, index_names) = table_of(&mut tree, txn, "users");
    assert!(index_names.is_empty());

    let error = drop_index(&mut tree, txn, "by_name", false).unwrap_err();
    assert!(is_sql(
        &error,
        &Error::UnknownIndex {
            name: "by_name".to_owned()
        }
    ));
    assert!(!drop_index(&mut tree, txn, "by_name", true).unwrap());
    tree.commit(txn).unwrap();
}

#[test]
fn rollback_of_a_create_leaves_no_table() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    tree.rollback(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert!(load_table(&mut tree, txn, "users").unwrap().is_none());
    tree.commit(txn).unwrap();
}

#[test]
fn rollback_of_a_drop_restores_the_table_and_its_index() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    create_users_with_index(&mut tree);

    let txn = tree.begin().unwrap();
    drop_table(&mut tree, txn, "users", false).unwrap();
    tree.rollback(txn).unwrap();

    let txn = tree.begin().unwrap();
    let (table, index_names) = table_of(&mut tree, txn, "users");
    assert_eq!(table, users());
    assert_eq!(index_names, vec!["by_name".to_owned()]);
    assert_eq!(
        load_index(&mut tree, txn, "by_name")
            .unwrap()
            .unwrap()
            .index,
        name_index("by_name")
    );
    tree.commit(txn).unwrap();
}

#[test]
fn rollback_of_an_index_drop_restores_the_index_entry() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    create_users_with_index(&mut tree);

    let txn = tree.begin().unwrap();
    drop_index(&mut tree, txn, "by_name", false).unwrap();
    tree.rollback(txn).unwrap();

    let txn = tree.begin().unwrap();
    let (_, index_names) = table_of(&mut tree, txn, "users");
    assert_eq!(index_names, vec!["by_name".to_owned()]);
    assert!(load_index(&mut tree, txn, "by_name").unwrap().is_some());
    tree.commit(txn).unwrap();
}

#[test]
fn a_concurrent_create_of_the_same_table_conflicts_instead_of_waiting() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let first = tree.begin().unwrap();
    let second = tree.begin().unwrap();
    create_table(&mut tree, first, &users(), false).unwrap();

    // The first transaction's write is not visible to the second, but its key is locked.
    assert!(load_table(&mut tree, second, "users").unwrap().is_none());
    let error = create_table(&mut tree, second, &users(), false).unwrap_err();
    assert!(error.is_conflict(), "got {error:?}");

    tree.rollback(second).unwrap();
    tree.commit(first).unwrap();
}

#[test]
fn a_create_index_and_a_drop_table_on_the_same_table_conflict() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    create_users_with_index(&mut tree);

    let index_txn = tree.begin().unwrap();
    create_index(&mut tree, index_txn, &name_index("by_id"), false).unwrap();

    let drop_txn = tree.begin().unwrap();
    let error = drop_table(&mut tree, drop_txn, "users", false).unwrap_err();
    assert!(error.is_conflict(), "got {error:?}");

    tree.rollback(drop_txn).unwrap();
    tree.commit(index_txn).unwrap();
}

#[test]
fn a_name_longer_than_a_key_can_hold_is_a_storage_error() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    let long = Table {
        name: "x".repeat(4096),
        columns: Vec::new(),
    };
    let error = create_table(&mut tree, txn, &long, false).unwrap_err();
    assert!(matches!(
        error,
        CatalogError::Storage(roomdb_common::Error::KeyTooLarge { .. })
    ));
    tree.rollback(txn).unwrap();
}

#[test]
fn a_damaged_table_row_is_reported_not_treated_as_missing() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    tree.put(txn, &table_key("users"), &[0xab, 0xcd]).unwrap();
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert!(is_corrupt(
        &load_table(&mut tree, txn, "users").unwrap_err()
    ));
    let error = create_table(&mut tree, txn, &users(), false).unwrap_err();
    assert!(
        is_corrupt(&error),
        "a create must not overwrite a damaged row"
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn drop_table_reports_an_index_row_it_cannot_find() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    create_users_with_index(&mut tree);

    let txn = tree.begin().unwrap();
    let index_key = crate::catalog_key::index_key("by_name");
    assert!(tree.delete(txn, &index_key).unwrap());
    let error = drop_table(&mut tree, txn, "users", false).unwrap_err();
    assert!(is_corrupt(&error), "got {error:?}");
    tree.rollback(txn).unwrap();
}

#[test]
fn table_and_index_ids_come_from_one_counter_and_a_dropped_id_is_not_handed_out_again() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    create_users_with_index(&mut tree);

    let txn = tree.begin().unwrap();
    let users_id = load_table(&mut tree, txn, "users").unwrap().unwrap().id;
    let index_id = load_index(&mut tree, txn, "by_name").unwrap().unwrap().id;
    assert_eq!((users_id, index_id), (1, 2));
    assert!(drop_table(&mut tree, txn, "users", false).unwrap());
    create_table(&mut tree, txn, &users(), false).unwrap();
    let recreated = load_table(&mut tree, txn, "users").unwrap().unwrap().id;
    assert_eq!(recreated, 3, "a dropped id is not handed out again");
    tree.commit(txn).unwrap();
}

#[test]
fn ids_stop_before_the_first_one_whose_key_would_start_with_0x01() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    let last = 0x00FF_FFFF_u32;
    tree.put(txn, &crate::catalog_key::counter_key(), &last.to_be_bytes())
        .unwrap();
    assert_eq!(allocate_id(&mut tree, txn).unwrap(), last);
    assert_eq!(
        id_prefix(last)[0],
        0x00,
        "the last usable id starts its keys with 0x00"
    );
    assert!(matches!(
        allocate_id(&mut tree, txn),
        Err(CatalogError::IdsExhausted)
    ));
    tree.rollback(txn).unwrap();
}

#[test]
fn a_rolled_back_create_does_not_consume_the_counter() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    tree.rollback(txn).unwrap();

    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    let id = load_table(&mut tree, txn, "users").unwrap().unwrap().id;
    assert_eq!(
        id, 1,
        "the rolled back id is handed out again, since it was never committed"
    );
    tree.commit(txn).unwrap();
}

#[test]
fn list_tables_and_list_indexes_return_the_names_in_order() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    let orders = Table {
        name: "orders".to_owned(),
        ..users()
    };
    create_table(&mut tree, txn, &orders, false).unwrap();
    create_index(&mut tree, txn, &name_index("by_name"), false).unwrap();
    create_index(&mut tree, txn, &name_index("by_b"), false).unwrap();
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert_eq!(
        list_tables(&mut tree, txn).unwrap(),
        vec!["orders".to_owned(), "users".to_owned()]
    );
    assert_eq!(
        list_indexes(&mut tree, txn).unwrap(),
        vec!["by_b".to_owned(), "by_name".to_owned()]
    );
    tree.commit(txn).unwrap();
}

#[test]
fn a_counter_that_is_not_four_bytes_is_corrupt() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    tree.put(txn, &crate::catalog_key::counter_key(), &[1, 2])
        .unwrap();
    let error = create_table(&mut tree, txn, &users(), false).unwrap_err();
    assert!(is_corrupt(&error), "got {error:?}");
    tree.rollback(txn).unwrap();
}
