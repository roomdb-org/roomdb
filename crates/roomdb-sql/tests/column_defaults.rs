//! Column DEFAULT: parsing, binding, storage in the catalog, and the values an INSERT takes for the
//! columns it does not name. The foreign key action SET DEFAULT is tested in `foreign_keys.rs`.

mod common;

use common::{error, expr, one, text};
use roomdb_sim::{CrashMode, SimVfs};
use roomdb_sql::ast::{Expr, Literal, Statement};
use roomdb_sql::{Error, ExecError, Output, RowError, Value, execute, parse};
use roomdb_storage::{BTree, TxnId};

const PATH: &str = "db";
const CACHE: usize = 16;

fn run(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Result<Output, ExecError> {
    let statement = parse(sql)
        .unwrap_or_else(|e| panic!("`{sql}` should parse: {e}"))
        .remove(0);
    execute(tree, txn, &statement)
}

fn ok(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Output {
    run(tree, txn, sql).unwrap_or_else(|e| panic!("`{sql}` should succeed: {e}"))
}

fn rows(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Vec<Vec<Value>> {
    match ok(tree, txn, sql) {
        Output::Rows(set) => set.rows,
        other => panic!("`{sql}` should return rows, got {other:?}"),
    }
}

/// The error of a CREATE TABLE that must fail to bind, on a fresh database.
fn create_error(sql: &str) -> Error {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, 4096, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    match run(&mut tree, txn, sql) {
        Err(ExecError::Bind(error)) => error,
        other => panic!("`{sql}` should fail to bind, got {other:?}"),
    }
}

fn defaults_of(sql: &str) -> Vec<Option<Expr>> {
    match one(sql) {
        Statement::CreateTable(create) => create.columns.into_iter().map(|c| c.default).collect(),
        other => panic!("expected CREATE TABLE, got {other:?}"),
    }
}

/// `t(id INTEGER PRIMARY KEY, n INTEGER DEFAULT -5, r REAL DEFAULT 2, s TEXT NOT NULL DEFAULT 'x',
/// b BOOLEAN DEFAULT TRUE, o BLOB DEFAULT X'0A', z INTEGER DEFAULT NULL, w INTEGER)`.
const DEFAULTED: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER DEFAULT -5, \
     r REAL DEFAULT 2, s TEXT NOT NULL DEFAULT 'x', b BOOLEAN DEFAULT TRUE, o BLOB DEFAULT X'0A', \
     z INTEGER DEFAULT NULL, w INTEGER)";

fn defaulted_row(id: i64) -> Vec<Value> {
    vec![
        Value::Integer(id),
        Value::Integer(-5),
        Value::Real(2.0),
        Value::Text("x".to_owned()),
        Value::Boolean(true),
        Value::Blob(vec![10]),
        Value::Null,
        Value::Null,
    ]
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

#[test]
fn default_is_lowered_with_the_column_and_other_options_stay_constraints() {
    let defaults = defaults_of(
        "CREATE TABLE t (a INTEGER NOT NULL DEFAULT -5, b TEXT, c TEXT DEFAULT 'x' UNIQUE)",
    );
    assert_eq!(defaults, vec![Some(expr("-5")), None, Some(text("x"))]);
    let Statement::CreateTable(create) = one("CREATE TABLE t (a INTEGER DEFAULT 1 NOT NULL)")
    else {
        panic!("expected CREATE TABLE");
    };
    assert_eq!(create.constraints.len(), 1, "{:?}", create.constraints);
    assert_eq!(
        defaults_of("CREATE TABLE t (a INTEGER DEFAULT 1 + 2)"),
        vec![Some(expr("1 + 2"))]
    );
    assert_eq!(
        defaults_of("CREATE TABLE t (a INTEGER DEFAULT NULL)"),
        vec![Some(Expr::Literal(Literal::Null))]
    );
}

#[test]
fn two_defaults_or_a_named_default_are_refused_by_name() {
    for (sql, construct) in [
        (
            "CREATE TABLE t (a INTEGER DEFAULT 1 DEFAULT 2)",
            "more than one DEFAULT",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT d DEFAULT 1)",
            "DEFAULT",
        ),
    ] {
        match error(sql) {
            Error::Unsupported { construct: found } => {
                assert!(found.contains(construct), "`{sql}`: {found}");
            }
            other => panic!("`{sql}` should be unsupported, got {other:?}"),
        }
    }
}

#[test]
fn default_values_and_the_default_keyword_in_values_stay_refused() {
    assert!(matches!(
        error("INSERT INTO t DEFAULT VALUES"),
        Error::Unsupported { .. }
    ));
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, 4096, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER DEFAULT 1)",
    );
    assert!(run(&mut tree, txn, "INSERT INTO t VALUES (1, DEFAULT)").is_err());
    assert!(rows(&mut tree, txn, "SELECT id FROM t").is_empty());
}

// ---------------------------------------------------------------------------
// Binding
// ---------------------------------------------------------------------------

#[test]
fn a_default_of_the_wrong_type_is_a_type_mismatch() {
    for sql in [
        "CREATE TABLE t (a INTEGER DEFAULT 'x')",
        "CREATE TABLE t (a INTEGER DEFAULT 1.5)",
        "CREATE TABLE t (a TEXT DEFAULT 1)",
        "CREATE TABLE t (a BOOLEAN DEFAULT 0)",
        "CREATE TABLE t (a BLOB DEFAULT 'x')",
    ] {
        match create_error(sql) {
            Error::TypeMismatch { context, .. } => {
                assert!(
                    context.contains("DEFAULT of column `a`"),
                    "`{sql}`: {context}"
                );
            }
            other => panic!("`{sql}` should be a type mismatch, got {other:?}"),
        }
    }
}

#[test]
fn a_not_null_or_primary_key_column_refuses_default_null() {
    for sql in [
        "CREATE TABLE t (a INTEGER NOT NULL DEFAULT NULL)",
        "CREATE TABLE t (a INTEGER DEFAULT NULL PRIMARY KEY)",
        "CREATE TABLE t (a INTEGER DEFAULT NULL, PRIMARY KEY (a))",
        "CREATE TABLE t (a INTEGER DEFAULT (CASE WHEN FALSE THEN 1 END) NOT NULL)",
    ] {
        match create_error(sql) {
            Error::InvalidDefinition { message } => {
                assert!(message.contains("DEFAULT NULL"), "`{sql}`: {message}");
            }
            other => panic!("`{sql}` should be an invalid definition, got {other:?}"),
        }
    }
}

#[test]
fn a_default_that_reads_a_column_is_refused_by_name() {
    for sql in [
        "CREATE TABLE t (a INTEGER, b INTEGER DEFAULT a)",
        "CREATE TABLE t (a INTEGER DEFAULT a + 1)",
    ] {
        match create_error(sql) {
            Error::Unsupported { construct } => {
                assert!(construct.contains("DEFAULT"), "`{sql}`: {construct}");
                assert!(construct.contains("not a constant"), "`{sql}`: {construct}");
            }
            other => panic!("`{sql}` should be unsupported, got {other:?}"),
        }
    }
    // A name that is no column of the table is unknown.
    assert!(matches!(
        create_error("CREATE TABLE t (a INTEGER DEFAULT nope)"),
        Error::UnknownColumn { .. }
    ));
    // The parser refuses an aggregate outside a SELECT list, so a DEFAULT never holds one.
    match error("CREATE TABLE t (a INTEGER DEFAULT count(*))") {
        Error::Unsupported { construct } => assert!(construct.contains("aggregate"), "{construct}"),
        other => panic!("an aggregate DEFAULT should be unsupported, got {other:?}"),
    }
}

#[test]
fn a_default_that_fails_to_evaluate_is_an_invalid_definition() {
    for sql in [
        "CREATE TABLE t (a INTEGER DEFAULT 1 / 0)",
        "CREATE TABLE t (a INTEGER DEFAULT 9223372036854775807 + 1)",
    ] {
        match create_error(sql) {
            Error::InvalidDefinition { message } => {
                assert!(
                    message.contains("DEFAULT of column `a`"),
                    "`{sql}`: {message}"
                );
            }
            other => panic!("`{sql}` should be an invalid definition, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// INSERT
// ---------------------------------------------------------------------------

#[test]
fn insert_fills_each_unnamed_column_with_its_default() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, 4096, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, DEFAULTED);
    ok(&mut tree, txn, "INSERT INTO t (id) VALUES (1), (2)");
    assert_eq!(
        rows(&mut tree, txn, "SELECT * FROM t ORDER BY id"),
        vec![defaulted_row(1), defaulted_row(2)]
    );
    // A named column takes its value, even NULL. The NOT NULL column s still refuses NULL.
    ok(
        &mut tree,
        txn,
        "INSERT INTO t (n, id, z) VALUES (NULL, 3, 7)",
    );
    let mut expected = defaulted_row(3);
    expected[1] = Value::Null;
    expected[6] = Value::Integer(7);
    assert_eq!(
        rows(&mut tree, txn, "SELECT * FROM t WHERE id = 3"),
        vec![expected]
    );
    let error = run(&mut tree, txn, "INSERT INTO t (id, s) VALUES (4, NULL)").unwrap_err();
    assert!(
        matches!(error, ExecError::Row(RowError::NotNull { .. })),
        "{error:?}"
    );
}

#[test]
fn a_constant_expression_default_is_folded_and_widened_to_the_column_type() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, 4096, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER DEFAULT 2 * 3 - 1, r REAL DEFAULT -(4), \
         m INTEGER DEFAULT -9223372036854775808, s TEXT DEFAULT CASE WHEN 1 < 2 THEN 'y' END)",
    );
    ok(&mut tree, txn, "INSERT INTO t (id) VALUES (1)");
    assert_eq!(
        rows(&mut tree, txn, "SELECT a, r, m, s FROM t"),
        vec![vec![
            Value::Integer(5),
            Value::Real(-4.0),
            Value::Integer(i64::MIN),
            Value::Text("y".to_owned()),
        ]]
    );
}

#[test]
fn a_not_null_column_without_a_default_must_be_named() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, 4096, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER NOT NULL, b INTEGER NOT NULL DEFAULT 0)",
    );
    let error = run(&mut tree, txn, "INSERT INTO t (id, b) VALUES (1, 1)").unwrap_err();
    assert!(
        matches!(error, ExecError::Row(RowError::NotNull { .. })),
        "{error:?}"
    );
    ok(&mut tree, txn, "INSERT INTO t (id, a) VALUES (1, 1)");
    assert_eq!(
        rows(&mut tree, txn, "SELECT a, b FROM t"),
        vec![vec![Value::Integer(1), Value::Integer(0)]]
    );
}

#[test]
fn a_default_primary_key_is_used_and_a_second_one_is_a_duplicate() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, 4096, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE t (id INTEGER PRIMARY KEY DEFAULT 7, v TEXT)",
    );
    ok(&mut tree, txn, "INSERT INTO t (v) VALUES ('a')");
    assert!(run(&mut tree, txn, "INSERT INTO t (v) VALUES ('b')").is_err());
    assert_eq!(
        rows(&mut tree, txn, "SELECT id, v FROM t"),
        vec![vec![Value::Integer(7), Value::Text("a".to_owned())]]
    );
}

#[test]
fn a_default_that_breaks_a_check_or_a_foreign_key_fails_the_insert() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, 4096, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER DEFAULT 1 REFERENCES p (id), \
         k INTEGER DEFAULT 0 CHECK (k > 0))",
    );
    let error = run(&mut tree, txn, "INSERT INTO c (id, k) VALUES (1, 1)").unwrap_err();
    assert!(
        matches!(
            error,
            ExecError::Row(RowError::ForeignKeyMissingParent { .. })
        ),
        "{error:?}"
    );
    ok(&mut tree, txn, "INSERT INTO p VALUES (1)");
    let error = run(&mut tree, txn, "INSERT INTO c (id) VALUES (1)").unwrap_err();
    assert!(
        matches!(error, ExecError::Row(RowError::CheckViolation { .. })),
        "{error:?}"
    );
    ok(&mut tree, txn, "INSERT INTO c (id, k) VALUES (1, 1)");
    assert_eq!(
        rows(&mut tree, txn, "SELECT id, pid, k FROM c"),
        vec![vec![
            Value::Integer(1),
            Value::Integer(1),
            Value::Integer(1)
        ]]
    );
}

#[test]
fn defaults_are_stored_in_the_catalog_and_survive_a_crash_and_reopen() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, 4096, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, DEFAULTED);
    tree.commit(txn).unwrap();
    drop(tree);
    vfs.crash(CrashMode::DropUnsynced);
    let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "INSERT INTO t (id) VALUES (1)");
    assert_eq!(
        rows(&mut tree, txn, "SELECT * FROM t"),
        vec![defaulted_row(1)]
    );
}

#[test]
fn a_timestamp_default_is_stored_and_used_after_a_crash_and_reopen() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, PATH, 4096, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, at TIMESTAMP DEFAULT TIMESTAMP '1969-12-31 23:59:59.5')",
    );
    tree.commit(txn).unwrap();
    drop(tree);
    vfs.crash(CrashMode::DropUnsynced);
    let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "INSERT INTO t (id) VALUES (1)");
    assert_eq!(
        rows(&mut tree, txn, "SELECT id, at FROM t"),
        vec![vec![Value::Integer(1), Value::Timestamp(-500_000)]]
    );
}

#[test]
fn a_timestamp_column_refuses_a_text_default() {
    let error =
        create_error("CREATE TABLE t (id INTEGER PRIMARY KEY, at TIMESTAMP DEFAULT '2020-01-01')");
    assert!(
        matches!(error, Error::TypeMismatch { .. }),
        "a TEXT default on a TIMESTAMP column should be a type mismatch, got {error:?}"
    );
}
