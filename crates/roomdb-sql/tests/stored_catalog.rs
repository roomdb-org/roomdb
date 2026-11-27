//! The stored catalog through the public API: the binder reads definitions through a transaction,
//! and definitions survive a reopen and a crash.

use roomdb_sim::{CrashMode, SimVfs};
use roomdb_sql::bound::BoundStatement;
use roomdb_sql::{Error, StoredCatalog, bind, create_index, create_table, drop_table, parse};
use roomdb_storage::{BTree, TxnId};

const PATH: &str = "db";
const CACHE: usize = 8;

fn new_tree(vfs: &SimVfs) -> BTree<SimVfs> {
    BTree::create(vfs, PATH, 4096, CACHE).unwrap()
}

/// Binds one statement against the catalog as `txn` sees it.
fn bind_in(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> roomdb_sql::Result<BoundStatement> {
    let statement = parse(sql).unwrap().remove(0);
    let catalog = StoredCatalog::new(tree, txn);
    let bound = bind(&statement, &catalog);
    catalog.finish().expect("no storage error during bind");
    bound
}

/// Binds a DDL statement and applies it in `txn`, the way the executor will.
fn run_ddl(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) {
    match bind_in(tree, txn, sql).unwrap() {
        BoundStatement::CreateTable(create) => {
            // The binder sets `already_exists` only for IF NOT EXISTS on a table that is present.
            create_table(tree, txn, &create.table, create.already_exists).unwrap();
        }
        BoundStatement::CreateIndex(create) => {
            create_index(tree, txn, &create.index, false).unwrap();
        }
        BoundStatement::DropTable(drop) => {
            // The binder refuses a missing table unless IF EXISTS is given, so `true` is right
            // for both cases: a found table is dropped, and a missing one is a no-op.
            drop_table(tree, txn, &drop.name, true).unwrap();
        }
        other => panic!("not a DDL statement in this test: {other:?}"),
    }
}

const USERS: &str = "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)";
const BY_NAME: &str = "CREATE INDEX by_name ON users (name)";

#[test]
fn the_binder_reads_a_table_created_in_an_earlier_committed_transaction() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);

    let txn = tree.begin().unwrap();
    run_ddl(&mut tree, txn, USERS);
    run_ddl(&mut tree, txn, BY_NAME);
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert!(bind_in(&mut tree, txn, "SELECT name FROM users WHERE id = 1").is_ok());
    assert!(matches!(
        bind_in(&mut tree, txn, "SELECT missing FROM users"),
        Err(Error::UnknownColumn { .. })
    ));
    assert!(matches!(
        bind_in(&mut tree, txn, "SELECT * FROM nope"),
        Err(Error::UnknownTable { .. })
    ));
    assert!(matches!(
        bind_in(&mut tree, txn, USERS),
        Err(Error::TableExists { .. })
    ));
    tree.commit(txn).unwrap();
}

#[test]
fn create_if_not_exists_and_drop_run_through_the_binder_and_commit_or_roll_back() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);

    // A rolled-back create leaves no table.
    let txn = tree.begin().unwrap();
    run_ddl(&mut tree, txn, USERS);
    tree.rollback(txn).unwrap();
    let txn = tree.begin().unwrap();
    assert!(matches!(
        bind_in(&mut tree, txn, "SELECT name FROM users"),
        Err(Error::UnknownTable { .. })
    ));
    tree.commit(txn).unwrap();

    // A committed create, then IF NOT EXISTS with a different definition: a no-op that keeps the
    // original columns. The original has `name`, and the new definition has only `id`.
    let txn = tree.begin().unwrap();
    run_ddl(&mut tree, txn, USERS);
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    let bound = bind_in(
        &mut tree,
        txn,
        "CREATE TABLE IF NOT EXISTS users (id INTEGER)",
    )
    .unwrap();
    assert!(matches!(
        bound,
        BoundStatement::CreateTable(ref create) if create.already_exists
    ));
    run_ddl(
        &mut tree,
        txn,
        "CREATE TABLE IF NOT EXISTS users (id INTEGER)",
    );
    assert!(bind_in(&mut tree, txn, "SELECT name FROM users").is_ok());
    tree.commit(txn).unwrap();

    // A committed drop.
    let txn = tree.begin().unwrap();
    run_ddl(&mut tree, txn, "DROP TABLE users");
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert!(matches!(
        bind_in(&mut tree, txn, "SELECT name FROM users"),
        Err(Error::UnknownTable { .. })
    ));
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert!(matches!(
        bind_in(&mut tree, txn, "SELECT name FROM users"),
        Err(Error::UnknownTable { .. })
    ));
    tree.commit(txn).unwrap();
}

/// Creates the catalog used by the reopen and crash tests and commits it.
fn commit_catalog(tree: &mut BTree<SimVfs>) {
    let txn = tree.begin().unwrap();
    run_ddl(tree, txn, USERS);
    run_ddl(tree, txn, BY_NAME);
    tree.commit(txn).unwrap();
}

/// Checks that the catalog holds the table and index made by [`commit_catalog`], as a new
/// transaction sees them.
fn assert_catalog_present(tree: &mut BTree<SimVfs>) {
    let txn = tree.begin().unwrap();
    assert!(bind_in(tree, txn, "SELECT name FROM users WHERE id = 1").is_ok());
    let catalog = StoredCatalog::new(tree, txn);
    assert!(
        roomdb_sql::Catalog::index(&catalog, "by_name").is_some(),
        "the index survives"
    );
    catalog.finish().unwrap();
    tree.commit(txn).unwrap();
}

#[test]
fn a_committed_catalog_survives_a_crash_free_reopen() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    commit_catalog(&mut tree);
    drop(tree);

    let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
    assert_catalog_present(&mut tree);
}

#[test]
fn a_committed_catalog_survives_a_crash_in_every_crash_mode() {
    let modes = [
        CrashMode::DropUnsynced,
        CrashMode::KeepRandom(1),
        CrashMode::KeepRandom(2),
        CrashMode::Torn(3),
        CrashMode::Torn(4),
    ];
    for mode in modes {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        commit_catalog(&mut tree);
        tree.checkpoint().unwrap();

        drop(tree);
        vfs.crash(mode);
        let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
        assert_catalog_present(&mut tree);
    }
}

#[test]
fn an_uncommitted_create_is_gone_after_a_crash_and_a_committed_one_is_kept() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    commit_catalog(&mut tree);

    let txn = tree.begin().unwrap();
    run_ddl(
        &mut tree,
        txn,
        "CREATE TABLE orders (id INTEGER PRIMARY KEY)",
    );
    // No commit: the transaction is open when the power fails.
    drop(tree);
    vfs.crash(CrashMode::KeepRandom(7));

    let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
    assert_catalog_present(&mut tree);
    let txn = tree.begin().unwrap();
    assert!(matches!(
        bind_in(&mut tree, txn, "SELECT id FROM orders"),
        Err(Error::UnknownTable { .. })
    ));
    tree.commit(txn).unwrap();
}

#[test]
fn a_drop_that_committed_before_a_crash_stays_dropped() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    commit_catalog(&mut tree);

    let txn = tree.begin().unwrap();
    run_ddl(&mut tree, txn, "DROP TABLE users");
    tree.commit(txn).unwrap();

    drop(tree);
    vfs.crash(CrashMode::DropUnsynced);
    let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    assert!(matches!(
        bind_in(&mut tree, txn, "SELECT name FROM users"),
        Err(Error::UnknownTable { .. })
    ));
    let catalog = StoredCatalog::new(&mut tree, txn);
    assert!(roomdb_sql::Catalog::index(&catalog, "by_name").is_none());
    catalog.finish().unwrap();
    tree.commit(txn).unwrap();
}
