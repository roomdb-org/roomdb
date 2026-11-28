//! Unit tests for the entry point: dispatch, binding errors, and transaction control refusal.

use roomdb_sim::SimVfs;
use roomdb_storage::BTree;

use super::*;
use crate::ast::Statement;
use crate::error::Error;
use crate::parse;
use crate::result_set::ResultSet;

fn tree_on(vfs: &SimVfs) -> BTree<SimVfs> {
    BTree::create(vfs, "db", 4096, 16).unwrap()
}

fn statement(sql: &str) -> Statement {
    let mut statements = parse(sql).unwrap();
    assert_eq!(statements.len(), 1);
    statements.remove(0)
}

#[test]
fn transaction_control_is_refused() {
    let vfs = SimVfs::new();
    let mut tree = tree_on(&vfs);
    let txn = tree.begin().unwrap();
    assert!(matches!(
        execute(&mut tree, txn, &Statement::Commit),
        Err(ExecError::TransactionControl)
    ));
    tree.rollback(txn).unwrap();
}

#[test]
fn unknown_table_is_a_binder_error() {
    let vfs = SimVfs::new();
    let mut tree = tree_on(&vfs);
    let txn = tree.begin().unwrap();
    let err = execute(&mut tree, txn, &statement("SELECT a FROM missing")).unwrap_err();
    assert!(
        matches!(&err, ExecError::Bind(Error::UnknownTable { name }) if name == "missing"),
        "{err:?}"
    );
    assert!(!err.is_conflict());
    tree.rollback(txn).unwrap();
}

#[test]
fn create_then_select_an_empty_table() {
    let vfs = SimVfs::new();
    let mut tree = tree_on(&vfs);
    let txn = tree.begin().unwrap();
    let created = execute(
        &mut tree,
        txn,
        &statement("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)"),
    )
    .unwrap();
    assert_eq!(created, Output::Ddl);
    let selected = execute(&mut tree, txn, &statement("SELECT id, v FROM t")).unwrap();
    assert_eq!(
        selected,
        Output::Rows(ResultSet {
            columns: vec!["id".to_owned(), "v".to_owned()],
            rows: Vec::new(),
        })
    );
    tree.commit(txn).unwrap();
}
