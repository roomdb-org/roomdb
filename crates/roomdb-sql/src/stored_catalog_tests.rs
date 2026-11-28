use super::*;
use crate::ast::DataType;
use crate::catalog_key::table_key;
use crate::catalog_ops::{create_index, create_table, drop_index, drop_table};
use crate::column::Column;
use roomdb_sim::SimVfs;
use roomdb_storage::Isolation;

const PATH: &str = "db";

fn new_tree(vfs: &SimVfs) -> BTree<SimVfs> {
    BTree::create(vfs, PATH, 4096, 8).unwrap()
}

fn users() -> Table {
    Table {
        name: "users".to_owned(),
        columns: vec![Column {
            name: "id".to_owned(),
            data_type: DataType::Integer,
            nullable: false,
            primary_key: true,
            default: None,
        }],
    }
}

fn by_name() -> Index {
    Index {
        name: "by_name".to_owned(),
        table: "users".to_owned(),
        columns: vec!["id".to_owned()],
        unique: true,
    }
}

/// The table `users` as the catalog sees it through `txn`, or `None`.
fn table_seen_by(tree: &mut BTree<SimVfs>, txn: TxnId) -> Option<Table> {
    let catalog = StoredCatalog::new(tree, txn);
    let found = catalog.table("users");
    catalog.finish().unwrap();
    found
}

fn index_seen_by(tree: &mut BTree<SimVfs>, txn: TxnId) -> Option<Index> {
    let catalog = StoredCatalog::new(tree, txn);
    let found = catalog.index("by_name");
    catalog.finish().unwrap();
    found
}

#[test]
fn a_transaction_sees_its_own_create_and_the_committed_catalog_after_commit() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    create_index(&mut tree, txn, &by_name(), false).unwrap();
    assert_eq!(table_seen_by(&mut tree, txn), Some(users()));
    assert_eq!(index_seen_by(&mut tree, txn), Some(by_name()));
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert_eq!(table_seen_by(&mut tree, txn), Some(users()));
    assert_eq!(index_seen_by(&mut tree, txn), Some(by_name()));
    assert_eq!(
        StoredCatalog::new(&mut tree, txn).table("missing"),
        None,
        "an unknown name is a clean None"
    );
    tree.commit(txn).unwrap();
}

#[test]
fn a_rolled_back_create_is_not_visible_through_the_catalog() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    tree.rollback(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert_eq!(table_seen_by(&mut tree, txn), None);
    tree.commit(txn).unwrap();
}

#[test]
fn a_snapshot_taken_before_a_create_does_not_see_it_and_one_after_does() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let before = tree.begin_snapshot().unwrap();

    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    tree.commit(txn).unwrap();

    let after = tree.begin_snapshot().unwrap();
    assert_eq!(table_seen_by(&mut tree, before), None);
    assert_eq!(table_seen_by(&mut tree, after), Some(users()));
    tree.commit(before).unwrap();
    tree.commit(after).unwrap();
}

#[test]
fn a_drop_is_visible_only_to_snapshots_taken_after_it() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    create_index(&mut tree, txn, &by_name(), false).unwrap();
    tree.commit(txn).unwrap();

    let old = tree.begin_snapshot().unwrap();
    let txn = tree.begin().unwrap();
    drop_index(&mut tree, txn, "by_name", false).unwrap();
    drop_table(&mut tree, txn, "users", false).unwrap();
    tree.commit(txn).unwrap();
    let new = tree.begin_snapshot().unwrap();

    assert_eq!(table_seen_by(&mut tree, old), Some(users()));
    assert_eq!(index_seen_by(&mut tree, old), Some(by_name()));
    assert_eq!(table_seen_by(&mut tree, new), None);
    assert_eq!(index_seen_by(&mut tree, new), None);
    tree.commit(old).unwrap();
    tree.commit(new).unwrap();
}

#[test]
fn a_snapshot_taken_before_an_index_create_does_not_see_the_index() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    tree.commit(txn).unwrap();

    let before = tree.begin_snapshot().unwrap();
    let txn = tree.begin().unwrap();
    create_index(&mut tree, txn, &by_name(), false).unwrap();
    tree.commit(txn).unwrap();
    let after = tree.begin_snapshot().unwrap();

    assert_eq!(index_seen_by(&mut tree, before), None);
    assert_eq!(index_seen_by(&mut tree, after), Some(by_name()));
    assert_eq!(table_seen_by(&mut tree, before), Some(users()));
    tree.commit(before).unwrap();
    tree.commit(after).unwrap();
}

#[test]
fn a_read_committed_transaction_sees_a_commit_made_after_it_began() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let reader = tree.begin_with(Isolation::ReadCommitted).unwrap();
    assert_eq!(table_seen_by(&mut tree, reader), None);

    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &users(), false).unwrap();
    tree.commit(txn).unwrap();

    assert_eq!(table_seen_by(&mut tree, reader), Some(users()));
    tree.commit(reader).unwrap();
}

#[test]
fn a_damaged_row_is_kept_as_the_first_error_and_reported_by_finish() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    tree.put(txn, &table_key("users"), &[0x00]).unwrap();
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    let catalog = StoredCatalog::new(&mut tree, txn);
    assert_eq!(
        catalog.table("users"),
        None,
        "a damaged row is not a missing name"
    );
    assert_eq!(catalog.index("by_name"), None);
    let error = catalog.finish().unwrap_err();
    assert!(
        matches!(
            error,
            CatalogError::Storage(roomdb_common::Error::Corrupt(_))
        ),
        "the first error is the damaged row, got {error:?}"
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn finish_is_ok_when_every_lookup_succeeded() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    let catalog = StoredCatalog::new(&mut tree, txn);
    assert_eq!(catalog.txn(), txn);
    assert_eq!(catalog.table("nothing"), None);
    catalog.finish().unwrap();
    tree.commit(txn).unwrap();
}
