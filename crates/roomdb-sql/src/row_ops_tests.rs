use super::*;
use crate::ast::DataType;
use crate::column::Column;
use crate::error::Error;
use crate::key_codec::encode_key_values;
use crate::table::Table;
use roomdb_sim::SimVfs;
use std::ops::Bound::{Excluded, Included, Unbounded};

const PATH: &str = "db";

fn new_tree(vfs: &SimVfs) -> BTree<SimVfs> {
    BTree::create(vfs, PATH, 4096, 16).unwrap()
}

fn column(name: &str, data_type: DataType, nullable: bool, primary_key: bool) -> Column {
    Column {
        name: name.to_owned(),
        data_type,
        nullable,
        primary_key,
        default: None,
    }
}

/// people(id INTEGER PRIMARY KEY, code TEXT NOT NULL, name TEXT, age INTEGER, score REAL,
/// active BOOLEAN, data BLOB)
fn people() -> Table {
    Table {
        name: "people".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("code", DataType::Text, false, false),
            column("name", DataType::Text, true, false),
            column("age", DataType::Integer, true, false),
            column("score", DataType::Real, true, false),
            column("active", DataType::Boolean, true, false),
            column("data", DataType::Blob, true, false),
        ],
    }
}

fn by_name() -> Index {
    Index {
        name: "by_name".to_owned(),
        table: "people".to_owned(),
        columns: vec!["name".to_owned()],
        unique: false,
    }
}

fn by_code() -> Index {
    Index {
        name: "by_code".to_owned(),
        table: "people".to_owned(),
        columns: vec!["code".to_owned()],
        unique: true,
    }
}

/// A person row with a code of `c<id>`, and the given name and age (NULL when None).
fn person(id: i64, name: Option<&str>, age: Option<i64>) -> Vec<Value> {
    vec![
        Value::Integer(id),
        Value::Text(format!("c{id}")),
        name.map_or(Value::Null, |n| Value::Text(n.to_owned())),
        age.map_or(Value::Null, Value::Integer),
        Value::Null,
        Value::Null,
        Value::Null,
    ]
}

fn int(id: i64) -> Vec<Value> {
    vec![Value::Integer(id)]
}

/// Creates `people` with the index `by_name`, and commits.
fn setup(tree: &mut BTree<SimVfs>) {
    let txn = tree.begin().unwrap();
    catalog_ops::create_table(tree, txn, &people(), false).unwrap();
    create_index(tree, txn, &by_name(), false).unwrap();
    tree.commit(txn).unwrap();
}

fn ids(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|row| match row[0] {
            Value::Integer(id) => id,
            ref other => panic!("id is {other:?}"),
        })
        .collect()
}

fn is_corrupt(error: &RowError) -> bool {
    matches!(error, RowError::Storage(roomdb_common::Error::Corrupt(_)))
}

/// Every key and value in the tree, as committed.
fn all_entries(tree: &mut BTree<SimVfs>) -> Vec<(Vec<u8>, Vec<u8>)> {
    tree.entries().unwrap()
}

/// The entries whose key starts with the id prefix `id`.
fn entries_under(tree: &mut BTree<SimVfs>, id: u32) -> Vec<Vec<u8>> {
    all_entries(tree)
        .into_iter()
        .map(|(key, _)| key)
        .filter(|key| key.starts_with(&id.to_be_bytes()))
        .collect()
}

#[test]
fn insert_get_and_scan_in_primary_key_order_within_one_transaction() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    for id in [3, 1, 2] {
        insert_row(&mut tree, txn, "people", &person(id, Some("ann"), Some(id))).unwrap();
    }
    assert_eq!(
        get_row(&mut tree, txn, "people", &int(2)).unwrap(),
        Some(person(2, Some("ann"), Some(2)))
    );
    assert_eq!(
        ids(&scan_table(&mut tree, txn, "people").unwrap()),
        vec![1, 2, 3]
    );
    tree.commit(txn).unwrap();
}

#[test]
fn the_same_rows_are_seen_after_a_commit() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, Some("bo"), None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(2, None, Some(7))).unwrap();
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert_eq!(
        scan_table(&mut tree, txn, "people").unwrap(),
        vec![person(1, Some("bo"), None), person(2, None, Some(7))]
    );
    tree.commit(txn).unwrap();
}

#[test]
fn a_missing_key_and_a_null_key_find_nothing() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    assert_eq!(get_row(&mut tree, txn, "people", &int(9)).unwrap(), None);
    assert_eq!(
        get_row(&mut tree, txn, "people", &[Value::Null]).unwrap(),
        None
    );
    assert!(!delete_row(&mut tree, txn, "people", &int(9)).unwrap());
    assert!(!update_row(&mut tree, txn, "people", &int(9), &person(9, None, None)).unwrap());
    tree.commit(txn).unwrap();
}

#[test]
fn a_duplicate_primary_key_is_refused_and_the_table_is_unchanged() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, Some("a"), None)).unwrap();
    let error = insert_row(&mut tree, txn, "people", &person(1, Some("b"), None)).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicatePrimaryKey { .. }),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert!(scan_table(&mut tree, txn, "people").unwrap().is_empty());
    tree.commit(txn).unwrap();
}

#[test]
fn null_in_a_not_null_or_primary_key_column_is_refused() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();

    let mut no_code = person(1, None, None);
    no_code[1] = Value::Null;
    assert!(matches!(
        insert_row(&mut tree, txn, "people", &no_code),
        Err(RowError::NotNull { ref column, .. }) if column == "code"
    ));

    let mut no_key = person(1, None, None);
    no_key[0] = Value::Null;
    assert!(matches!(
        insert_row(&mut tree, txn, "people", &no_key),
        Err(RowError::NotNull { ref column, .. }) if column == "id"
    ));
    tree.rollback(txn).unwrap();
}

#[test]
fn a_primary_key_column_is_not_null_even_if_the_catalog_says_nullable() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let table = Table {
        name: "odd".to_owned(),
        columns: vec![column("k", DataType::Integer, true, true)],
    };
    let txn = tree.begin().unwrap();
    catalog_ops::create_table(&mut tree, txn, &table, false).unwrap();
    assert!(matches!(
        insert_row(&mut tree, txn, "odd", &[Value::Null]),
        Err(RowError::NotNull { .. })
    ));
    tree.rollback(txn).unwrap();
}

#[test]
fn integer_widens_into_a_real_column_and_negative_zero_is_zero() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let table = Table {
        name: "scores".to_owned(),
        columns: vec![
            column("k", DataType::Real, false, true),
            column("v", DataType::Real, true, false),
        ],
    };
    let txn = tree.begin().unwrap();
    catalog_ops::create_table(&mut tree, txn, &table, false).unwrap();
    insert_row(
        &mut tree,
        txn,
        "scores",
        &[Value::Integer(3), Value::Integer(4)],
    )
    .unwrap();
    assert_eq!(
        get_row(&mut tree, txn, "scores", &[Value::Real(3.0)]).unwrap(),
        Some(vec![Value::Real(3.0), Value::Real(4.0)])
    );
    // -0.0 and 0.0 are the same primary key.
    insert_row(&mut tree, txn, "scores", &[Value::Real(0.0), Value::Null]).unwrap();
    let error =
        insert_row(&mut tree, txn, "scores", &[Value::Real(-0.0), Value::Null]).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicatePrimaryKey { .. }),
        "{error:?}"
    );
    let zero = get_row(&mut tree, txn, "scores", &[Value::Real(-0.0)])
        .unwrap()
        .unwrap();
    assert_eq!(zero[0].clone(), Value::Real(0.0));
    assert_eq!(zero[0].data_type(), DataType::Real);
    tree.rollback(txn).unwrap();
}

#[test]
fn nan_is_refused_and_a_type_or_arity_mismatch_is_refused() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();

    let mut nan_row = person(1, None, None);
    nan_row[4] = Value::Real(f64::NAN);
    assert!(matches!(
        insert_row(&mut tree, txn, "people", &nan_row),
        Err(RowError::InvalidValue { .. })
    ));

    let mut wrong_type = person(1, None, None);
    wrong_type[3] = Value::Text("old".to_owned());
    assert!(matches!(
        insert_row(&mut tree, txn, "people", &wrong_type),
        Err(RowError::Sql(Error::TypeMismatch { .. }))
    ));

    assert!(matches!(
        insert_row(&mut tree, txn, "people", &int(1)),
        Err(RowError::Sql(Error::ArityMismatch { .. }))
    ));
    tree.rollback(txn).unwrap();
}

#[test]
fn a_unique_index_refuses_a_second_value_but_allows_several_nulls() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    create_index(&mut tree, txn, &by_code(), false).unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();

    // The code of person 1 is "c1". Another row with the same code is refused.
    let mut same_code = person(2, None, None);
    same_code[1] = Value::Text("c1".to_owned());
    let error = insert_row(&mut tree, txn, "people", &same_code).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicateUnique { ref index } if index == "by_code"),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();

    // The unique index is on code, which is NOT NULL, so NULLs are tested on a nullable unique
    // column instead, in the next table.
    let nullable_unique = Index {
        name: "by_name_unique".to_owned(),
        table: "people".to_owned(),
        columns: vec!["name".to_owned()],
        unique: true,
    };
    let txn = tree.begin().unwrap();
    create_index(&mut tree, txn, &nullable_unique, false).unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(2, None, None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(3, Some("x"), None)).unwrap();
    let error = insert_row(&mut tree, txn, "people", &person(4, Some("x"), None)).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicateUnique { .. }),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn update_of_a_unique_value_to_its_own_value_is_allowed_and_to_another_is_refused() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    create_index(&mut tree, txn, &by_code(), false).unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(2, None, None)).unwrap();

    // Keeping the same code is not a duplicate of the row's own entry.
    assert!(
        update_row(
            &mut tree,
            txn,
            "people",
            &int(1),
            &person(1, Some("z"), None)
        )
        .unwrap()
    );
    let mut take_code = person(1, None, None);
    take_code[1] = Value::Text("c2".to_owned());
    let error = update_row(&mut tree, txn, "people", &int(1), &take_code).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicateUnique { .. }),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn index_entries_follow_insert_update_and_delete() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let index_id = {
        let txn = tree.begin().unwrap();
        let id = catalog_ops::load_index(&mut tree, txn, "by_name")
            .unwrap()
            .unwrap()
            .id;
        tree.commit(txn).unwrap();
        id
    };

    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, Some("bo"), None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(2, Some("al"), None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(3, Some("bo"), None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(4, None, None)).unwrap();
    tree.commit(txn).unwrap();
    assert_eq!(
        entries_under(&mut tree, index_id).len(),
        4,
        "NULL is indexed too"
    );

    let txn = tree.begin().unwrap();
    // Changing the indexed column moves the entry.
    assert!(
        update_row(
            &mut tree,
            txn,
            "people",
            &int(2),
            &person(2, Some("cy"), None)
        )
        .unwrap()
    );
    // Changing a non-indexed column does not change the index.
    assert!(
        update_row(
            &mut tree,
            txn,
            "people",
            &int(1),
            &person(1, Some("bo"), Some(40))
        )
        .unwrap()
    );
    assert!(delete_row(&mut tree, txn, "people", &int(3)).unwrap());
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    let by_name_rows =
        index_scan(&mut tree, txn, "people", "by_name", Unbounded, Unbounded).unwrap();
    assert_eq!(
        ids(&by_name_rows),
        vec![4, 1, 2],
        "NULL first, then bo, then cy"
    );
    assert_eq!(
        index_scan(
            &mut tree,
            txn,
            "people",
            "by_name",
            Included(&[Value::Text("bo".to_owned())]),
            Included(&[Value::Text("bo".to_owned())])
        )
        .unwrap(),
        vec![person(1, Some("bo"), Some(40))]
    );
    tree.commit(txn).unwrap();
    assert_eq!(
        entries_under(&mut tree, index_id).len(),
        3,
        "no stale entry is left"
    );
}

#[test]
fn updating_the_primary_key_moves_the_row_and_its_index_entry() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, Some("ann"), None)).unwrap();
    assert!(
        update_row(
            &mut tree,
            txn,
            "people",
            &int(1),
            &person(7, Some("ann"), None)
        )
        .unwrap()
    );
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert_eq!(get_row(&mut tree, txn, "people", &int(1)).unwrap(), None);
    assert_eq!(
        get_row(&mut tree, txn, "people", &int(7)).unwrap(),
        Some(person(7, Some("ann"), None))
    );
    let rows = index_scan(&mut tree, txn, "people", "by_name", Unbounded, Unbounded).unwrap();
    assert_eq!(ids(&rows), vec![7]);
    tree.commit(txn).unwrap();
}

#[test]
fn updating_a_primary_key_onto_an_existing_one_is_refused() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(2, None, None)).unwrap();
    let error = update_row(&mut tree, txn, "people", &int(1), &person(2, None, None)).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicatePrimaryKey { .. }),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn index_scan_bounds_include_exclude_and_prefixes() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    let names = [
        None,
        Some("a"),
        Some("ab"),
        Some("b"),
        Some("b\0x"),
        Some("c"),
    ];
    for (i, name) in names.iter().enumerate() {
        insert_row(&mut tree, txn, "people", &person(i as i64, *name, None)).unwrap();
    }
    let text = |s: &str| vec![Value::Text(s.to_owned())];
    let scan = |tree: &mut BTree<SimVfs>, lo: Bound<&[Value]>, hi: Bound<&[Value]>| {
        ids(&index_scan(tree, txn, "people", "by_name", lo, hi).unwrap())
    };
    // NULL (id 0) sorts first, so an unbounded start includes it.
    assert_eq!(
        scan(&mut tree, Unbounded, Unbounded),
        vec![0, 1, 2, 3, 4, 5]
    );
    assert_eq!(
        scan(&mut tree, Excluded(&text("a")), Unbounded),
        vec![2, 3, 4, 5]
    );
    assert_eq!(
        scan(&mut tree, Included(&text("a")), Excluded(&text("b"))),
        vec![1, 2]
    );
    // A value's encoding is complete, so "b" matches only "b", not "b\0x".
    assert_eq!(
        scan(&mut tree, Included(&text("b")), Included(&text("b"))),
        vec![3]
    );
    assert_eq!(
        scan(&mut tree, Included(&text("b")), Unbounded),
        vec![3, 4, 5]
    );
    assert_eq!(
        scan(&mut tree, Unbounded, Included(&[Value::Null])),
        vec![0]
    );
    assert_eq!(
        scan(&mut tree, Included(&text("z")), Unbounded),
        Vec::<i64>::new()
    );
    // A bound with more values than the index has columns is refused.
    let too_many = [Value::Null, Value::Null];
    assert!(matches!(
        index_scan(
            &mut tree,
            txn,
            "people",
            "by_name",
            Included(&too_many),
            Unbounded
        ),
        Err(RowError::Sql(Error::ArityMismatch { .. }))
    ));
    assert!(matches!(
        index_scan(&mut tree, txn, "people", "missing", Unbounded, Unbounded),
        Err(RowError::Sql(Error::UnknownIndex { .. }))
    ));
    tree.rollback(txn).unwrap();
}

#[test]
fn rollback_leaves_neither_the_row_nor_any_index_entry() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let before = all_entries(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, Some("bo"), None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(2, Some("bo"), None)).unwrap();
    update_row(
        &mut tree,
        txn,
        "people",
        &int(1),
        &person(1, Some("al"), None),
    )
    .unwrap();
    delete_row(&mut tree, txn, "people", &int(2)).unwrap();
    tree.rollback(txn).unwrap();
    assert_eq!(all_entries(&mut tree), before);
}

#[test]
fn a_snapshot_does_not_see_a_later_write_and_a_newer_one_does() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let early = tree.begin_snapshot().unwrap();
    let writer = tree.begin().unwrap();
    insert_row(&mut tree, writer, "people", &person(1, Some("bo"), None)).unwrap();
    tree.commit(writer).unwrap();

    let late = tree.begin_snapshot().unwrap();
    assert!(scan_table(&mut tree, early, "people").unwrap().is_empty());
    assert!(
        index_scan(&mut tree, early, "people", "by_name", Unbounded, Unbounded)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        ids(&scan_table(&mut tree, late, "people").unwrap()),
        vec![1]
    );
    assert_eq!(
        ids(&index_scan(&mut tree, late, "people", "by_name", Unbounded, Unbounded).unwrap()),
        vec![1]
    );
    tree.commit(early).unwrap();
    tree.commit(late).unwrap();
}

#[test]
fn drop_table_removes_every_row_and_index_entry_and_a_new_table_starts_empty() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    for id in 1..=3 {
        insert_row(&mut tree, txn, "people", &person(id, Some("x"), None)).unwrap();
    }
    tree.commit(txn).unwrap();
    let old_table_id = {
        let txn = tree.begin().unwrap();
        let id = catalog_ops::load_table(&mut tree, txn, "people")
            .unwrap()
            .unwrap()
            .id;
        tree.commit(txn).unwrap();
        id
    };
    let old_index_id = {
        let txn = tree.begin().unwrap();
        let id = catalog_ops::load_index(&mut tree, txn, "by_name")
            .unwrap()
            .unwrap()
            .id;
        tree.commit(txn).unwrap();
        id
    };
    assert_eq!(entries_under(&mut tree, old_table_id).len(), 3);
    assert_eq!(entries_under(&mut tree, old_index_id).len(), 3);

    let txn = tree.begin().unwrap();
    assert!(catalog_ops::drop_table(&mut tree, txn, "people", false).unwrap());
    tree.commit(txn).unwrap();
    assert!(
        entries_under(&mut tree, old_table_id).is_empty(),
        "rows removed"
    );
    assert!(
        entries_under(&mut tree, old_index_id).is_empty(),
        "index entries removed"
    );

    // The same name, created again, starts empty, and the old rows are not visible through it.
    let txn = tree.begin().unwrap();
    catalog_ops::create_table(&mut tree, txn, &people(), false).unwrap();
    create_index(&mut tree, txn, &by_name(), false).unwrap();
    tree.commit(txn).unwrap();
    let txn = tree.begin().unwrap();
    assert!(scan_table(&mut tree, txn, "people").unwrap().is_empty());
    assert!(
        index_scan(&mut tree, txn, "people", "by_name", Unbounded, Unbounded)
            .unwrap()
            .is_empty()
    );
    tree.commit(txn).unwrap();
}

#[test]
fn drop_index_removes_its_entries_and_keeps_the_rows() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, Some("x"), None)).unwrap();
    tree.commit(txn).unwrap();
    let index_id = {
        let txn = tree.begin().unwrap();
        let id = catalog_ops::load_index(&mut tree, txn, "by_name")
            .unwrap()
            .unwrap()
            .id;
        tree.commit(txn).unwrap();
        id
    };

    let txn = tree.begin().unwrap();
    assert!(catalog_ops::drop_index(&mut tree, txn, "by_name", false).unwrap());
    tree.commit(txn).unwrap();
    assert!(entries_under(&mut tree, index_id).is_empty());
    let txn = tree.begin().unwrap();
    assert_eq!(ids(&scan_table(&mut tree, txn, "people").unwrap()), vec![1]);
    tree.commit(txn).unwrap();
}

#[test]
fn a_rolled_back_drop_table_keeps_the_rows() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, Some("x"), None)).unwrap();
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    catalog_ops::drop_table(&mut tree, txn, "people", false).unwrap();
    tree.rollback(txn).unwrap();
    let txn = tree.begin().unwrap();
    assert_eq!(ids(&scan_table(&mut tree, txn, "people").unwrap()), vec![1]);
    tree.commit(txn).unwrap();
}

#[test]
fn create_index_fills_existing_rows_and_refuses_existing_duplicates() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    catalog_ops::create_table(&mut tree, txn, &people(), false).unwrap();
    insert_row(&mut tree, txn, "people", &person(1, Some("b"), None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(2, Some("a"), None)).unwrap();
    create_index(&mut tree, txn, &by_name(), false).unwrap();
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert_eq!(
        ids(&index_scan(&mut tree, txn, "people", "by_name", Unbounded, Unbounded).unwrap()),
        vec![2, 1]
    );
    tree.commit(txn).unwrap();

    // A unique index over values that repeat is refused, and the caller rolls back.
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(3, Some("a"), None)).unwrap();
    tree.commit(txn).unwrap();
    let txn = tree.begin().unwrap();
    let unique = Index {
        name: "uniq_name".to_owned(),
        table: "people".to_owned(),
        columns: vec!["name".to_owned()],
        unique: true,
    };
    let error = create_index(&mut tree, txn, &unique, false).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicateUnique { .. }),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();
    let txn = tree.begin().unwrap();
    assert!(
        catalog_ops::load_index(&mut tree, txn, "uniq_name")
            .unwrap()
            .is_none()
    );
    tree.commit(txn).unwrap();
}

#[test]
fn an_index_on_a_timestamp_column_scans_in_time_order() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let table = Table {
        name: "events".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("at", DataType::Timestamp, true, false),
        ],
    };
    let txn = tree.begin().unwrap();
    catalog_ops::create_table(&mut tree, txn, &table, false).unwrap();
    // Before the epoch, after it, NULL, and the range ends, inserted out of order.
    let stamps = [
        (1, Value::Timestamp(86_400_000_000)),
        (2, Value::Timestamp(-1)),
        (3, Value::Null),
        (4, Value::Timestamp(crate::timestamp::TIMESTAMP_MAX)),
        (5, Value::Timestamp(crate::timestamp::TIMESTAMP_MIN)),
        (6, Value::Timestamp(0)),
    ];
    for (id, at) in &stamps {
        insert_row(&mut tree, txn, "events", &[Value::Integer(*id), at.clone()]).unwrap();
    }
    let index = Index {
        name: "by_at".to_owned(),
        table: "events".to_owned(),
        columns: vec!["at".to_owned()],
        unique: false,
    };
    create_index(&mut tree, txn, &index, false).unwrap();
    let ids: Vec<Value> = index_scan(&mut tree, txn, "events", "by_at", Unbounded, Unbounded)
        .unwrap()
        .into_iter()
        .map(|row| row[0].clone())
        .collect();
    assert_eq!(
        ids,
        int(3)
            .into_iter()
            .chain([5, 2, 6, 1, 4].map(Value::Integer))
            .collect::<Vec<_>>()
    );
    let after_epoch = [Value::Timestamp(0)];
    let rows = index_scan(
        &mut tree,
        txn,
        "events",
        "by_at",
        Included(&after_epoch[..]),
        Unbounded,
    )
    .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        get_row(&mut tree, txn, "events", &int(2)).unwrap(),
        Some(vec![Value::Integer(2), Value::Timestamp(-1)])
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn a_table_without_a_primary_key_is_refused_and_a_timestamp_key_is_stored() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let no_key = Table {
        name: "nokey".to_owned(),
        columns: vec![column("a", DataType::Integer, true, false)],
    };
    let stamped = Table {
        name: "stamped".to_owned(),
        columns: vec![
            column("at", DataType::Timestamp, false, true),
            column("n", DataType::Integer, true, false),
        ],
    };
    let txn = tree.begin().unwrap();
    catalog_ops::create_table(&mut tree, txn, &no_key, false).unwrap();
    catalog_ops::create_table(&mut tree, txn, &stamped, false).unwrap();
    assert!(matches!(
        insert_row(&mut tree, txn, "nokey", &[Value::Integer(1)]),
        Err(RowError::Sql(Error::Unsupported { .. }))
    ));
    for micros in [5, -5, 0] {
        insert_row(
            &mut tree,
            txn,
            "stamped",
            &[Value::Timestamp(micros), Value::Integer(micros)],
        )
        .unwrap();
    }
    assert!(matches!(
        insert_row(
            &mut tree,
            txn,
            "stamped",
            &[Value::Timestamp(5), Value::Null]
        ),
        Err(RowError::DuplicatePrimaryKey { .. })
    ));
    // A TIMESTAMP outside the years 0001 to 9999 is refused at both ends.
    for micros in [
        crate::timestamp::TIMESTAMP_MIN - 1,
        crate::timestamp::TIMESTAMP_MAX + 1,
    ] {
        assert!(matches!(
            insert_row(
                &mut tree,
                txn,
                "stamped",
                &[Value::Timestamp(micros), Value::Null]
            ),
            Err(RowError::InvalidValue { .. })
        ));
    }
    insert_row(
        &mut tree,
        txn,
        "stamped",
        &[
            Value::Timestamp(crate::timestamp::TIMESTAMP_MAX),
            Value::Null,
        ],
    )
    .unwrap();
    // A TIMESTAMP column does not take an INTEGER, though both are i64 inside.
    assert!(matches!(
        insert_row(&mut tree, txn, "stamped", &[Value::Integer(7), Value::Null]),
        Err(RowError::Sql(Error::TypeMismatch { .. }))
    ));
    let keys: Vec<Value> = scan_table(&mut tree, txn, "stamped")
        .unwrap()
        .into_iter()
        .map(|row| row[0].clone())
        .collect();
    assert_eq!(
        keys,
        [-5, 0, 5, crate::timestamp::TIMESTAMP_MAX].map(Value::Timestamp)
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn a_unique_text_index_holds_a_value_and_its_extensions_together() {
    // Text keys are self-delimiting, so "a" is not a prefix of "ab" or "a\0" in the index, and a
    // unique check on "a" does not see those entries.
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    let unique = Index {
        name: "uniq_name".to_owned(),
        table: "people".to_owned(),
        columns: vec!["name".to_owned()],
        unique: true,
    };
    create_index(&mut tree, txn, &unique, false).unwrap();
    for (id, name) in [(1, "a"), (2, "ab"), (3, "a\0"), (4, "a\0b")] {
        insert_row(&mut tree, txn, "people", &person(id, Some(name), None)).unwrap();
    }
    let error = insert_row(&mut tree, txn, "people", &person(5, Some("ab"), None)).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicateUnique { .. }),
        "{error:?}"
    );
    let rows = index_scan(&mut tree, txn, "people", "uniq_name", Unbounded, Unbounded).unwrap();
    // Byte order: "a" < "a\0" < "a\0b" < "ab".
    assert_eq!(ids(&rows), vec![1, 3, 4, 2]);
    tree.rollback(txn).unwrap();
}

#[test]
fn a_key_longer_than_the_tree_allows_is_named_and_nothing_is_written() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    // The longest key at 4 KiB pages is 512 bytes. A 600-byte name makes an index key that is too
    // long, so the whole row is refused before anything is written.
    let long = "n".repeat(600);
    let error = insert_row(&mut tree, txn, "people", &person(1, Some(&long), None)).unwrap_err();
    assert!(
        matches!(error, RowError::KeyTooLarge { len, max } if len > max),
        "{error:?}"
    );
    assert!(
        get_row(&mut tree, txn, "people", &int(1))
            .unwrap()
            .is_none()
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn a_stored_row_that_does_not_decode_is_corrupt() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let schema_id = {
        let txn = tree.begin().unwrap();
        let id = catalog_ops::load_table(&mut tree, txn, "people")
            .unwrap()
            .unwrap()
            .id;
        tree.commit(txn).unwrap();
        id
    };
    let txn = tree.begin().unwrap();
    let key = {
        let mut key = schema_id.to_be_bytes().to_vec();
        key.extend(encode_key_values(&[Value::Integer(1)]));
        key
    };
    tree.put(txn, &key, &[0xAB]).unwrap();
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert!(is_corrupt(
        &get_row(&mut tree, txn, "people", &int(1)).unwrap_err()
    ));
    assert!(is_corrupt(
        &scan_table(&mut tree, txn, "people").unwrap_err()
    ));
    tree.rollback(txn).unwrap();
}

#[test]
fn an_index_entry_without_its_row_is_corrupt() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, Some("x"), None)).unwrap();
    tree.commit(txn).unwrap();

    let schema_id = {
        let txn = tree.begin().unwrap();
        let id = catalog_ops::load_table(&mut tree, txn, "people")
            .unwrap()
            .unwrap()
            .id;
        tree.commit(txn).unwrap();
        id
    };
    let txn = tree.begin().unwrap();
    let mut row_key = schema_id.to_be_bytes().to_vec();
    row_key.extend(encode_key_values(&[Value::Integer(1)]));
    assert!(tree.delete(txn, &row_key).unwrap());
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert!(is_corrupt(
        &index_scan(&mut tree, txn, "people", "by_name", Unbounded, Unbounded).unwrap_err()
    ));
    tree.rollback(txn).unwrap();
}

#[test]
fn a_reserved_key_is_refused_by_the_write_path() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    let mut writes = RowWrites::new();
    writes.put(vec![0xFF, b't', b'x'], Vec::new());
    assert!(matches!(
        writes.apply(&mut tree, txn),
        Err(RowError::ReservedKey)
    ));
    tree.rollback(txn).unwrap();
}

#[test]
fn a_row_key_never_starts_with_the_catalog_byte_for_any_primary_key_value() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    for id in [i64::MIN, -1, 0, i64::MAX] {
        insert_row(
            &mut tree,
            txn,
            "people",
            &person(id, Some("\u{ff}\0"), None),
        )
        .unwrap();
    }
    tree.commit(txn).unwrap();
    // Catalog rows start with the catalog byte and a tag. Every other key is a row or an index entry,
    // and it starts with an id, never with the catalog byte.
    for (key, _) in all_entries(&mut tree) {
        if key.first() == Some(&crate::catalog_key::CATALOG_PREFIX) {
            assert!(
                matches!(key.get(1), Some(b't' | b'i' | b'n')),
                "catalog key {key:?}"
            );
        } else {
            assert_ne!(key.first(), Some(&crate::catalog_key::CATALOG_PREFIX));
        }
    }
}

#[test]
fn the_row_codec_refuses_a_damaged_value_on_scan_not_as_a_default() {
    // A row whose stored tag does not match the column is refused. The row is never read with a
    // default value.
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, Some("x"), None)).unwrap();
    tree.commit(txn).unwrap();
    let schema_id = {
        let txn = tree.begin().unwrap();
        let id = catalog_ops::load_table(&mut tree, txn, "people")
            .unwrap()
            .unwrap()
            .id;
        tree.commit(txn).unwrap();
        id
    };
    let txn = tree.begin().unwrap();
    let mut row_key = schema_id.to_be_bytes().to_vec();
    row_key.extend(encode_key_values(&[Value::Integer(1)]));
    // Version 1, then a TEXT tag for the first non-key column, which is the NOT NULL `code`. Its
    // tag is right, but the length runs past the end of the row.
    tree.put(txn, &row_key, &[1, 3, 0, 0, 0, 9]).unwrap();
    tree.commit(txn).unwrap();
    let txn = tree.begin().unwrap();
    assert!(is_corrupt(
        &scan_table(&mut tree, txn, "people").unwrap_err()
    ));
    tree.rollback(txn).unwrap();
}

/// `people` with `by_name` from `setup`, and the UNIQUE index `by_code` on `code`, committed.
fn setup_with_unique_code(tree: &mut BTree<SimVfs>) {
    setup(tree);
    let txn = tree.begin().unwrap();
    create_index(tree, txn, &by_code(), false).unwrap();
    tree.commit(txn).unwrap();
}

fn code_ids(tree: &mut BTree<SimVfs>, txn: TxnId) -> Vec<i64> {
    ids(&index_scan(tree, txn, "people", "by_code", Unbounded, Unbounded).unwrap())
}

fn with_code(id: i64, code: &str) -> Vec<Value> {
    let mut row = person(id, None, None);
    row[1] = Value::Text(code.to_owned());
    row
}

#[test]
fn a_later_insert_of_a_committed_unique_value_is_refused_and_writes_nothing() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup_with_unique_code(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();
    tree.commit(txn).unwrap();
    let before = all_entries(&mut tree);

    let txn = tree.begin().unwrap();
    let error = insert_row(&mut tree, txn, "people", &with_code(2, "c1")).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicateUnique { ref index } if index == "by_code"),
        "{error:?}"
    );
    assert!(!error.is_conflict());
    tree.rollback(txn).unwrap();
    assert_eq!(all_entries(&mut tree), before, "nothing was written");
}

#[test]
fn changing_the_primary_key_and_keeping_the_unique_value_moves_the_entry() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup_with_unique_code(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();
    tree.commit(txn).unwrap();
    let before = all_entries(&mut tree).len();

    // The code stays "c1" and the primary key changes from 1 to 5. The entry must now name row 5.
    let txn = tree.begin().unwrap();
    assert!(update_row(&mut tree, txn, "people", &int(1), &with_code(5, "c1")).unwrap());
    assert_eq!(
        code_ids(&mut tree, txn),
        vec![5],
        "the entry names the new key"
    );
    tree.commit(txn).unwrap();
    assert_eq!(
        all_entries(&mut tree).len(),
        before,
        "one row, no stale entry"
    );

    let txn = tree.begin().unwrap();
    assert_eq!(get_row(&mut tree, txn, "people", &int(1)).unwrap(), None);
    let error = insert_row(&mut tree, txn, "people", &with_code(7, "c1")).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicateUnique { .. }),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn a_unique_value_moves_between_rows_across_transactions() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup_with_unique_code(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(2, None, None)).unwrap();
    tree.commit(txn).unwrap();

    // Row 1 gives up "c1" for "c9", which frees "c1" for row 2 to take in a later transaction.
    let txn = tree.begin().unwrap();
    assert!(update_row(&mut tree, txn, "people", &int(1), &with_code(1, "c9")).unwrap());
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    // Row 2 cannot take "c9", which row 1 holds.
    let error = update_row(&mut tree, txn, "people", &int(2), &with_code(2, "c9")).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicateUnique { .. }),
        "{error:?}"
    );
    assert!(update_row(&mut tree, txn, "people", &int(2), &with_code(2, "c1")).unwrap());
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert_eq!(
        code_ids(&mut tree, txn),
        vec![2, 1],
        "codes c1 (row 2) and c9 (row 1) in order"
    );
    tree.commit(txn).unwrap();
}

#[test]
fn deleting_a_row_frees_its_unique_value_for_a_later_transaction() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup_with_unique_code(&mut tree);
    let baseline = all_entries(&mut tree).len();
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert!(delete_row(&mut tree, txn, "people", &int(1)).unwrap());
    tree.commit(txn).unwrap();
    assert_eq!(
        all_entries(&mut tree).len(),
        baseline,
        "no entry is left behind"
    );

    // Row 2 takes the value that row 1 gave up.
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &with_code(2, "c1")).unwrap();
    tree.commit(txn).unwrap();
}

#[test]
fn deleting_a_row_with_a_null_unique_value_removes_its_entry() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let nullable_unique = Index {
        name: "by_name_unique".to_owned(),
        table: "people".to_owned(),
        columns: vec!["name".to_owned()],
        unique: true,
    };
    let txn = tree.begin().unwrap();
    create_index(&mut tree, txn, &nullable_unique, false).unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();
    insert_row(&mut tree, txn, "people", &person(2, None, None)).unwrap();
    tree.commit(txn).unwrap();
    let before = all_entries(&mut tree).len();

    // Row 1 has a NULL in the unique column, so its entry is keyed with the primary key. The delete
    // must rebuild that key to remove it: the row, by_name and by_name_unique entries all go.
    let txn = tree.begin().unwrap();
    assert!(delete_row(&mut tree, txn, "people", &int(1)).unwrap());
    tree.commit(txn).unwrap();
    assert_eq!(
        all_entries(&mut tree).len(),
        before - 3,
        "row 1's three keys are gone"
    );

    let txn = tree.begin().unwrap();
    let rows = index_scan(
        &mut tree,
        txn,
        "people",
        "by_name_unique",
        Unbounded,
        Unbounded,
    )
    .unwrap();
    assert_eq!(ids(&rows), vec![2]);
    tree.commit(txn).unwrap();
}

#[test]
fn a_composite_unique_index_refuses_only_an_equal_pair() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let table = Table {
        name: "pairs".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("a", DataType::Integer, false, false),
            column("b", DataType::Text, false, false),
        ],
    };
    let pair = |id: i64, a: i64, b: &str| {
        vec![
            Value::Integer(id),
            Value::Integer(a),
            Value::Text(b.to_owned()),
        ]
    };
    let txn = tree.begin().unwrap();
    catalog_ops::create_table(&mut tree, txn, &table, false).unwrap();
    create_index(
        &mut tree,
        txn,
        &Index {
            name: "by_ab".to_owned(),
            table: "pairs".to_owned(),
            columns: vec!["a".to_owned(), "b".to_owned()],
            unique: true,
        },
        false,
    )
    .unwrap();
    insert_row(&mut tree, txn, "pairs", &pair(1, 1, "x")).unwrap();
    insert_row(&mut tree, txn, "pairs", &pair(2, 1, "y")).unwrap();
    insert_row(&mut tree, txn, "pairs", &pair(3, 2, "x")).unwrap();
    let error = insert_row(&mut tree, txn, "pairs", &pair(4, 1, "x")).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicateUnique { .. }),
        "{error:?}"
    );
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    let rows = index_scan(&mut tree, txn, "pairs", "by_ab", Unbounded, Unbounded).unwrap();
    assert_eq!(ids(&rows), vec![1, 2, 3]);
    tree.commit(txn).unwrap();
}

#[test]
fn index_scan_returns_the_same_rows_in_the_same_order_for_a_unique_and_a_non_unique_index() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let table = Table {
        name: "t".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("c", DataType::Integer, true, false),
        ],
    };
    let index = |name: &str, unique: bool| Index {
        name: name.to_owned(),
        table: "t".to_owned(),
        columns: vec!["c".to_owned()],
        unique,
    };
    let txn = tree.begin().unwrap();
    catalog_ops::create_table(&mut tree, txn, &table, false).unwrap();
    create_index(&mut tree, txn, &index("uniq", true), false).unwrap();
    create_index(&mut tree, txn, &index("plain", false), false).unwrap();
    // Distinct values for the unique index, with NULLs that take the NULL layout.
    let data = [
        (1, Some(5)),
        (2, None),
        (3, Some(2)),
        (4, None),
        (5, Some(9)),
    ];
    for (id, c) in data {
        let c = c.map_or(Value::Null, Value::Integer);
        insert_row(&mut tree, txn, "t", &[Value::Integer(id), c]).unwrap();
    }
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    let uniq = index_scan(&mut tree, txn, "t", "uniq", Unbounded, Unbounded).unwrap();
    let plain = index_scan(&mut tree, txn, "t", "plain", Unbounded, Unbounded).unwrap();
    assert_eq!(uniq, plain, "same rows in the same order");
    assert_eq!(
        ids(&uniq),
        vec![2, 4, 3, 1, 5],
        "NULLs first by id, then by value"
    );
    let five = [Value::Integer(5)];
    let bounded = index_scan(
        &mut tree,
        txn,
        "t",
        "uniq",
        Included(&five),
        Included(&five),
    )
    .unwrap();
    assert_eq!(ids(&bounded), vec![1]);
    tree.commit(txn).unwrap();
}

#[test]
fn a_rolled_back_unique_insert_leaves_no_entry() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup_with_unique_code(&mut tree);
    let before = all_entries(&mut tree);

    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();
    tree.rollback(txn).unwrap();
    assert_eq!(all_entries(&mut tree), before, "no row and no entry");

    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();
    tree.commit(txn).unwrap();
}

#[test]
fn a_unique_index_created_over_existing_duplicates_is_refused_and_leaves_no_entry() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "people", &person(1, None, None)).unwrap();
    insert_row(&mut tree, txn, "people", &with_code(2, "c1")).unwrap();
    tree.commit(txn).unwrap();
    let before = all_entries(&mut tree);

    let txn = tree.begin().unwrap();
    let error = create_index(&mut tree, txn, &by_code(), false).unwrap_err();
    assert!(
        matches!(error, RowError::DuplicateUnique { .. }),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();
    assert_eq!(
        all_entries(&mut tree),
        before,
        "the catalog row and every entry roll back"
    );
}
