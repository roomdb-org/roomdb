//! Helpers for the execution tests. A script runs in one transaction on a fresh simulated database.

#![allow(dead_code)]

use roomdb_sim::SimVfs;
use roomdb_sql::{ExecError, Output, Value, execute, parse};
use roomdb_storage::BTree;

/// A fresh simulated database and its tree.
pub fn tree() -> (SimVfs, BTree<SimVfs>) {
    let vfs = SimVfs::new();
    let tree = BTree::create(&vfs, "db", 4096, 16).unwrap();
    (vfs, tree)
}

/// Runs each statement of `script` in one transaction, and returns each statement's result. The
/// transaction commits when every statement succeeded, and rolls back otherwise.
pub fn run(script: &str) -> Vec<Result<Output, ExecError>> {
    let (_vfs, mut tree) = tree();
    let txn = tree.begin().unwrap();
    let statements = parse(script).unwrap_or_else(|e| panic!("`{script}` should parse: {e}"));
    let results: Vec<_> = statements
        .iter()
        .map(|statement| execute(&mut tree, txn, statement))
        .collect();
    if results.iter().all(Result::is_ok) {
        tree.commit(txn).unwrap();
    } else {
        tree.rollback(txn).unwrap();
    }
    results
}

/// The rows of a SELECT output. Panics on any other output.
pub fn rows_of(output: &Output) -> Vec<Vec<Value>> {
    match output {
        Output::Rows(set) => set.rows.clone(),
        other => panic!("expected rows, got {other:?}"),
    }
}

/// The rows of the last statement of `script`. Every statement must succeed.
pub fn query(script: &str) -> Vec<Vec<Value>> {
    let results = run(script);
    for (index, result) in results.iter().enumerate() {
        assert!(
            result.is_ok(),
            "statement {index} of `{script}` should succeed: {result:?}"
        );
    }
    rows_of(
        results
            .last()
            .expect("a script with a statement")
            .as_ref()
            .unwrap(),
    )
}

/// The error of the last statement of `script`. The statements before it must succeed.
pub fn query_error(script: &str) -> ExecError {
    let mut results = run(script);
    let last = results.pop().expect("a script with a statement");
    for (index, result) in results.iter().enumerate() {
        assert!(
            result.is_ok(),
            "statement {index} of `{script}` should succeed: {result:?}"
        );
    }
    match last {
        Err(error) => error,
        Ok(output) => panic!("`{script}` should fail, got {output:?}"),
    }
}

/// The value of `SELECT expr`, which must give one row of one column.
pub fn scalar(expr: &str) -> Value {
    let rows = query(&format!("SELECT {expr}"));
    assert_eq!(rows.len(), 1, "`{expr}` should give one row");
    assert_eq!(rows[0].len(), 1, "`{expr}` should give one column");
    rows[0][0].clone()
}

pub fn int(value: i64) -> Value {
    Value::Integer(value)
}

pub fn real(value: f64) -> Value {
    Value::Real(value)
}

pub fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

pub fn boolean(value: bool) -> Value {
    Value::Boolean(value)
}

pub fn null() -> Value {
    Value::Null
}
