//! FOREIGN KEY, CHECK and UNIQUE table constraints through the executor. Each check runs at the end
//! of the statement that writes the rows, so a statement that breaks a constraint is rolled back to
//! its start, and the transaction stays usable. The tests cover the actions (NO ACTION, RESTRICT,
//! CASCADE, SET NULL, SET DEFAULT), the statement-end rule for keys that change and come back, self references,
//! the refusals at CREATE TABLE and DROP, and a crash and reopen.

use roomdb_sim::{CrashMode, SimVfs};
use roomdb_sql::bound::BoundStatement;
use roomdb_sql::{CatalogError, Error, ExecError, Output, RowError, Value, bind, execute, parse};
use roomdb_storage::{BTree, TxnId};

const PATH: &str = "db";
const CACHE: usize = 16;

fn int(value: i64) -> Value {
    Value::Integer(value)
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn new_tree(vfs: &SimVfs) -> BTree<SimVfs> {
    BTree::create(vfs, PATH, 4096, CACHE).unwrap()
}

/// Parses and runs one statement in `txn`.
fn run(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Result<Output, ExecError> {
    let statement = parse(sql)
        .unwrap_or_else(|e| panic!("`{sql}` should parse: {e}"))
        .remove(0);
    execute(tree, txn, &statement)
}

/// Runs one statement that must succeed, and returns its output.
fn ok(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Output {
    run(tree, txn, sql).unwrap_or_else(|e| panic!("`{sql}` should succeed: {e}"))
}

/// Runs one statement that must fail, and returns the error.
fn refused(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> ExecError {
    match run(tree, txn, sql) {
        Ok(output) => panic!("`{sql}` should fail, got {output:?}"),
        Err(error) => error,
    }
}

/// The rows that a SELECT of `sql` returns.
fn rows(tree: &mut BTree<SimVfs>, txn: TxnId, sql: &str) -> Vec<Vec<Value>> {
    match ok(tree, txn, sql) {
        Output::Rows(set) => set.rows,
        other => panic!("`{sql}` should return rows, got {other:?}"),
    }
}

/// Parent `p` with keys 1 and 2, and child `c` whose `pid` references `p.id` with the given
/// actions. The statements run in one transaction, which commits.
fn parent_and_child(on_delete: &str, on_update: &str) -> (SimVfs, BTree<SimVfs>) {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT)",
    );
    ok(
        &mut tree,
        txn,
        &format!(
            "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p (id) ON DELETE {on_delete} ON UPDATE {on_update})"
        ),
    );
    ok(&mut tree, txn, "INSERT INTO p VALUES (1, 'a'), (2, 'b')");
    ok(
        &mut tree,
        txn,
        "INSERT INTO c VALUES (10, 1), (11, 1), (12, 2)",
    );
    tree.commit(txn).unwrap();
    (vfs, tree)
}

fn is_missing_parent(error: &ExecError) -> bool {
    matches!(
        error,
        ExecError::Row(RowError::ForeignKeyMissingParent { .. })
    )
}

fn is_still_referenced(error: &ExecError) -> bool {
    matches!(
        error,
        ExecError::Row(RowError::ForeignKeyStillReferenced { .. })
    )
}

// ---------------------------------------------------------------------------
// Insert into a child
// ---------------------------------------------------------------------------

#[test]
fn insert_into_a_child_with_no_parent_is_refused_and_writes_nothing() {
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "NO ACTION");
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "INSERT INTO c VALUES (20, 99)");
    assert!(is_missing_parent(&error), "{error:?}");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM c").len(), 3);
    // The transaction stays usable.
    ok(&mut tree, txn, "INSERT INTO c VALUES (20, 2)");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM c").len(), 4);
}

#[test]
fn a_null_foreign_key_is_allowed() {
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "NO ACTION");
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "INSERT INTO c VALUES (20, NULL)");
    assert_eq!(
        rows(&mut tree, txn, "SELECT pid FROM c WHERE id = 20"),
        vec![vec![Value::Null]]
    );
}

#[test]
fn a_multi_row_insert_that_breaks_a_foreign_key_writes_none_of_its_rows() {
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "NO ACTION");
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "INSERT INTO c VALUES (20, 1), (21, 99)");
    assert!(is_missing_parent(&error), "{error:?}");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM c").len(), 3);
}

#[test]
fn a_self_referencing_insert_may_reference_a_row_later_in_the_same_statement() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE e (id INTEGER PRIMARY KEY, mgr INTEGER REFERENCES e (id))",
    );
    ok(&mut tree, txn, "INSERT INTO e VALUES (2, 1), (1, NULL)");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM e").len(), 2);
    // A reference to a row that does not exist at the end of the statement is refused.
    let error = refused(&mut tree, txn, "INSERT INTO e VALUES (3, 4)");
    assert!(is_missing_parent(&error), "{error:?}");
}

// ---------------------------------------------------------------------------
// Delete of a parent
// ---------------------------------------------------------------------------

#[test]
fn no_action_refuses_a_delete_that_leaves_a_child_dangling() {
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "NO ACTION");
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    assert!(is_still_referenced(&error), "{error:?}");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM p").len(), 2);
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM c").len(), 3);
}

#[test]
fn restrict_refuses_a_delete_that_leaves_a_child_dangling() {
    let (_vfs, mut tree) = parent_and_child("RESTRICT", "RESTRICT");
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    assert!(is_still_referenced(&error), "{error:?}");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM p").len(), 2);
}

#[test]
fn no_action_allows_a_delete_of_a_parent_with_no_child() {
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "NO ACTION");
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "INSERT INTO p VALUES (3, 'c')");
    assert_eq!(
        ok(&mut tree, txn, "DELETE FROM p WHERE id = 3"),
        Output::Affected(1)
    );
}

#[test]
fn cascade_deletes_the_children_in_the_same_statement() {
    let (_vfs, mut tree) = parent_and_child("CASCADE", "CASCADE");
    let txn = tree.begin().unwrap();
    assert_eq!(
        ok(&mut tree, txn, "DELETE FROM p WHERE id = 1"),
        Output::Affected(1)
    );
    assert_eq!(
        rows(&mut tree, txn, "SELECT id FROM c ORDER BY id"),
        vec![vec![int(12)]]
    );
}

#[test]
fn set_null_sets_the_referencing_column_to_null() {
    let (_vfs, mut tree) = parent_and_child("SET NULL", "SET NULL");
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    assert_eq!(
        rows(&mut tree, txn, "SELECT id, pid FROM c ORDER BY id"),
        vec![
            vec![int(10), Value::Null],
            vec![int(11), Value::Null],
            vec![int(12), int(2)],
        ]
    );
}

#[test]
fn set_null_into_a_not_null_column_is_refused_and_nothing_changes() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER NOT NULL REFERENCES p (id) ON DELETE SET NULL)",
    );
    ok(&mut tree, txn, "INSERT INTO p VALUES (1), (2)");
    ok(&mut tree, txn, "INSERT INTO c VALUES (10, 1), (11, 2)");
    let error = refused(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    assert!(
        matches!(error, ExecError::Row(RowError::NotNull { .. })),
        "{error:?}"
    );
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM p").len(), 2);
    assert_eq!(
        rows(&mut tree, txn, "SELECT pid FROM c WHERE id = 10"),
        vec![vec![int(1)]]
    );
}

// ---------------------------------------------------------------------------
// Update of a referenced key
// ---------------------------------------------------------------------------

#[test]
fn update_cascade_moves_the_children_to_the_new_key() {
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "CASCADE");
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "UPDATE p SET id = 5 WHERE id = 1");
    assert_eq!(
        rows(&mut tree, txn, "SELECT id, pid FROM c ORDER BY id"),
        vec![
            vec![int(10), int(5)],
            vec![int(11), int(5)],
            vec![int(12), int(2)],
        ]
    );
}

#[test]
fn update_of_a_referenced_key_is_refused_under_no_action() {
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "NO ACTION");
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "UPDATE p SET id = 5 WHERE id = 1");
    assert!(is_still_referenced(&error), "{error:?}");
    assert_eq!(
        rows(&mut tree, txn, "SELECT id FROM p ORDER BY id"),
        vec![vec![int(1)], vec![int(2)]]
    );
}

#[test]
fn update_set_null_clears_the_children_of_a_changed_key() {
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "SET NULL");
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "UPDATE p SET id = 5 WHERE id = 1");
    assert_eq!(
        rows(&mut tree, txn, "SELECT pid FROM c WHERE id = 10"),
        vec![vec![Value::Null]]
    );
}

#[test]
fn a_key_that_changes_and_comes_back_in_one_statement_is_allowed() {
    // The statement swaps keys 1 and 2. Both keys are present at the end, so NO ACTION holds.
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "NO ACTION");
    let txn = tree.begin().unwrap();
    assert_eq!(
        ok(&mut tree, txn, "UPDATE p SET id = 3 - id"),
        Output::Affected(2)
    );
    assert_eq!(
        rows(&mut tree, txn, "SELECT id FROM p ORDER BY id"),
        vec![vec![int(1)], vec![int(2)]]
    );
}

#[test]
fn a_swap_under_update_cascade_moves_each_child_with_its_own_parent() {
    // Rows 1 ('a') and 2 ('b') swap keys. The children of 'a' follow it to key 2, and the children
    // of 'b' follow it to key 1. The statement-end rule does not decide where they go.
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "CASCADE");
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "UPDATE p SET id = 3 - id");
    assert_eq!(
        rows(&mut tree, txn, "SELECT name FROM p WHERE id = 2"),
        vec![vec![text("a")]]
    );
    assert_eq!(
        rows(&mut tree, txn, "SELECT id, pid FROM c ORDER BY id"),
        vec![
            vec![int(10), int(2)],
            vec![int(11), int(2)],
            vec![int(12), int(1)],
        ]
    );
}

#[test]
fn a_child_moved_to_a_missing_parent_is_refused() {
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "NO ACTION");
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "UPDATE c SET pid = 99 WHERE id = 10");
    assert!(is_missing_parent(&error), "{error:?}");
    assert_eq!(
        rows(&mut tree, txn, "SELECT pid FROM c WHERE id = 10"),
        vec![vec![int(1)]]
    );
}

// ---------------------------------------------------------------------------
// Self reference
// ---------------------------------------------------------------------------

#[test]
fn self_referencing_cascade_deletes_the_whole_chain_below_a_row() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE e (id INTEGER PRIMARY KEY, mgr INTEGER REFERENCES e (id) ON DELETE CASCADE)",
    );
    ok(
        &mut tree,
        txn,
        "INSERT INTO e VALUES (1, NULL), (2, 1), (3, 2), (4, NULL)",
    );
    ok(&mut tree, txn, "DELETE FROM e WHERE id = 1");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM e"), vec![vec![int(4)]]);
}

// ---------------------------------------------------------------------------
// CHECK
// ---------------------------------------------------------------------------

#[test]
fn check_passes_on_null_and_fails_on_false_on_insert_and_update() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, qty INTEGER CHECK (qty > 0))",
    );
    ok(&mut tree, txn, "INSERT INTO t VALUES (1, NULL), (2, 5)");
    let error = refused(&mut tree, txn, "INSERT INTO t VALUES (3, 0)");
    assert!(
        matches!(error, ExecError::Row(RowError::CheckViolation { .. })),
        "{error:?}"
    );
    let error = refused(&mut tree, txn, "UPDATE t SET qty = -1 WHERE id = 2");
    assert!(
        matches!(error, ExecError::Row(RowError::CheckViolation { .. })),
        "{error:?}"
    );
    assert_eq!(
        rows(&mut tree, txn, "SELECT id, qty FROM t ORDER BY id"),
        vec![vec![int(1), Value::Null], vec![int(2), int(5)]]
    );
    // NULL passes on update too.
    ok(&mut tree, txn, "UPDATE t SET qty = NULL WHERE id = 2");
}

#[test]
fn a_named_check_is_reported_by_its_name() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, qty INTEGER, CONSTRAINT positive CHECK (qty > 0))",
    );
    let error = refused(&mut tree, txn, "INSERT INTO t VALUES (1, 0)");
    assert!(error.to_string().contains("positive"), "{error}");
}

#[test]
fn a_named_foreign_key_is_reported_by_its_name() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER, CONSTRAINT owner FOREIGN KEY (pid) REFERENCES p (id))",
    );
    let error = refused(&mut tree, txn, "INSERT INTO c VALUES (1, 9)");
    assert!(error.to_string().contains("owner"), "{error}");
}

// ---------------------------------------------------------------------------
// UNIQUE as a table constraint
// ---------------------------------------------------------------------------

#[test]
fn a_table_unique_constraint_is_enforced_by_its_index_and_allows_repeated_nulls() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE u (id INTEGER PRIMARY KEY, code TEXT, UNIQUE (code))",
    );
    ok(
        &mut tree,
        txn,
        "INSERT INTO u VALUES (1, 'x'), (2, NULL), (3, NULL)",
    );
    let error = refused(&mut tree, txn, "INSERT INTO u VALUES (4, 'x')");
    assert!(error.to_string().contains("unique index"), "{error}");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM u").len(), 3);
}

#[test]
fn the_index_of_a_unique_constraint_cannot_be_dropped() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE u (id INTEGER PRIMARY KEY, code TEXT, UNIQUE (code))",
    );
    let error = refused(&mut tree, txn, "DROP INDEX u_code_key");
    assert!(
        matches!(
            error,
            ExecError::Catalog(CatalogError::Sql(Error::IndexInUse { .. }))
        ),
        "{error:?}"
    );
}

// ---------------------------------------------------------------------------
// Refusals at CREATE TABLE and DROP
// ---------------------------------------------------------------------------

#[test]
fn a_foreign_key_to_a_column_that_is_not_unique_is_refused_by_name() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT)",
    );
    let error = refused(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, n TEXT REFERENCES p (name))",
    );
    assert!(
        matches!(error, ExecError::Bind(Error::ReferencedKeyMissing { .. })),
        "{error:?}"
    );
    assert!(
        run(&mut tree, txn, "SELECT id FROM c").is_err(),
        "the table must not exist"
    );
}

#[test]
fn a_check_may_name_only_its_own_columns() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    let error = refused(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, CHECK (p.id > 0))",
    );
    assert!(
        matches!(
            error,
            ExecError::Bind(Error::UnknownTable { .. } | Error::UnknownColumn { .. })
        ),
        "{error:?}"
    );
}

#[test]
fn a_check_with_a_subquery_is_refused_at_parse() {
    let error = parse("CREATE TABLE t (a INTEGER CHECK (a IN (SELECT id FROM p)))").unwrap_err();
    assert!(error.to_string().contains("not supported"), "{error}");
}

#[test]
fn a_foreign_key_to_a_missing_table_is_refused_by_name() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    let error = refused(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES nope (id))",
    );
    assert!(
        matches!(error, ExecError::Bind(Error::UnknownTable { ref name }) if name == "nope"),
        "{error:?}"
    );
}

#[test]
fn a_check_nested_deeper_than_the_parser_allows_is_refused_by_name() {
    // A left-nested chain of 300 levels. The parser refuses it by name before it lowers the
    // chain, so no deep recursion runs.
    let expr = vec!["a"; 1]
        .into_iter()
        .chain(vec!["1"; 299])
        .collect::<Vec<_>>()
        .join(" + ");
    let sql = format!("CREATE TABLE t (a INTEGER, CHECK ({expr} > 0))");
    match parse(&sql) {
        Err(Error::Unsupported { construct }) => {
            assert!(construct.contains("nested deeper"), "{construct}");
        }
        other => panic!("a 300-level CHECK should be refused by name, got {other:?}"),
    }
}

#[test]
fn a_referenced_table_cannot_be_dropped_until_its_referencing_table_is() {
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "NO ACTION");
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "DROP TABLE p");
    assert!(
        matches!(error, ExecError::Catalog(CatalogError::Sql(Error::TableReferenced { ref name, ref by })) if name == "p" && by == "c"),
        "{error:?}"
    );
    ok(&mut tree, txn, "DROP TABLE c");
    ok(&mut tree, txn, "DROP TABLE p");
}

#[test]
fn a_self_referencing_table_can_be_dropped() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE e (id INTEGER PRIMARY KEY, mgr INTEGER REFERENCES e (id))",
    );
    ok(&mut tree, txn, "DROP TABLE e");
}

#[test]
fn the_index_of_a_foreign_key_cannot_be_dropped() {
    let (_vfs, mut tree) = parent_and_child("NO ACTION", "NO ACTION");
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "DROP INDEX c_pid_fkey");
    assert!(
        matches!(
            error,
            ExecError::Catalog(CatalogError::Sql(Error::IndexInUse { .. }))
        ),
        "{error:?}"
    );
}

#[test]
fn a_unique_index_that_a_foreign_key_references_cannot_be_dropped() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE p (id INTEGER PRIMARY KEY, code TEXT)",
    );
    ok(&mut tree, txn, "CREATE UNIQUE INDEX p_code ON p (code)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, code TEXT REFERENCES p (code))",
    );
    let error = refused(&mut tree, txn, "DROP INDEX p_code");
    assert!(
        matches!(
            error,
            ExecError::Catalog(CatalogError::Sql(Error::IndexInUse { .. }))
        ),
        "{error:?}"
    );
}

// ---------------------------------------------------------------------------
// SET DEFAULT
// ---------------------------------------------------------------------------

/// Parent `p` with keys 0, 1 and 2, and child `c` whose `pid` has `DEFAULT {default}` and
/// references `p.id` with the given actions. Children 10 and 11 reference 1, and 12 references 2.
fn set_default_tables(default: &str, on_delete: &str, on_update: &str) -> (SimVfs, BTree<SimVfs>) {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        &format!(
            "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER DEFAULT {default} REFERENCES p (id) ON DELETE {on_delete} ON UPDATE {on_update})"
        ),
    );
    ok(&mut tree, txn, "INSERT INTO p VALUES (0), (1), (2)");
    ok(
        &mut tree,
        txn,
        "INSERT INTO c VALUES (10, 1), (11, 1), (12, 2)",
    );
    tree.commit(txn).unwrap();
    (vfs, tree)
}

fn child_rows(tree: &mut BTree<SimVfs>, txn: TxnId) -> Vec<Vec<Value>> {
    rows(tree, txn, "SELECT id, pid FROM c ORDER BY id")
}

#[test]
fn delete_set_default_gives_the_children_the_column_default() {
    let (_vfs, mut tree) = set_default_tables("0", "SET DEFAULT", "NO ACTION");
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    assert_eq!(
        child_rows(&mut tree, txn),
        vec![
            vec![int(10), int(0)],
            vec![int(11), int(0)],
            vec![int(12), int(2)],
        ]
    );
}

#[test]
fn update_set_default_gives_the_children_of_a_changed_key_the_default() {
    let (_vfs, mut tree) = set_default_tables("0", "NO ACTION", "SET DEFAULT");
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "UPDATE p SET id = 7 WHERE id = 2");
    assert_eq!(
        child_rows(&mut tree, txn),
        vec![
            vec![int(10), int(1)],
            vec![int(11), int(1)],
            vec![int(12), int(0)],
        ]
    );
    // A row of p whose key does not change leaves its children alone.
    ok(&mut tree, txn, "UPDATE p SET id = id WHERE id = 1");
    assert_eq!(child_rows(&mut tree, txn)[0], vec![int(10), int(1)]);
}

#[test]
fn set_default_on_a_column_with_no_default_sets_null() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p (id) ON DELETE SET DEFAULT ON UPDATE SET DEFAULT)",
    );
    ok(&mut tree, txn, "INSERT INTO p VALUES (1), (2)");
    ok(&mut tree, txn, "INSERT INTO c VALUES (10, 1), (11, 2)");
    ok(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    ok(&mut tree, txn, "UPDATE p SET id = 5 WHERE id = 2");
    assert_eq!(
        child_rows(&mut tree, txn),
        vec![vec![int(10), Value::Null], vec![int(11), Value::Null]]
    );
}

#[test]
fn a_default_that_references_a_missing_parent_fails_and_rolls_back() {
    // The default 9 is no key of p. The children set to it would dangle.
    let (_vfs, mut tree) = set_default_tables("9", "SET DEFAULT", "SET DEFAULT");
    let txn = tree.begin().unwrap();
    for sql in [
        "DELETE FROM p WHERE id = 1",
        "UPDATE p SET id = 7 WHERE id = 1",
    ] {
        let error = refused(&mut tree, txn, sql);
        assert!(is_missing_parent(&error), "`{sql}`: {error:?}");
        assert_eq!(
            rows(&mut tree, txn, "SELECT id FROM p ORDER BY id"),
            vec![vec![int(0)], vec![int(1)], vec![int(2)]]
        );
        assert_eq!(
            child_rows(&mut tree, txn),
            vec![
                vec![int(10), int(1)],
                vec![int(11), int(1)],
                vec![int(12), int(2)],
            ]
        );
    }
    // A parent with no children is no reason to check the default.
    ok(&mut tree, txn, "DELETE FROM p WHERE id = 0");
    // Once the default's key exists, the same delete succeeds.
    ok(&mut tree, txn, "INSERT INTO p VALUES (9)");
    ok(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    assert_eq!(child_rows(&mut tree, txn)[0], vec![int(10), int(9)]);
    tree.commit(txn).unwrap();
}

#[test]
fn a_default_equal_to_the_deleted_key_still_references_it_and_fails() {
    let (_vfs, mut tree) = set_default_tables("1", "SET DEFAULT", "SET DEFAULT");
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    assert!(is_missing_parent(&error), "{error:?}");
    let error = refused(&mut tree, txn, "UPDATE p SET id = 7 WHERE id = 1");
    assert!(is_missing_parent(&error), "{error:?}");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM p").len(), 3);
    assert_eq!(child_rows(&mut tree, txn)[1], vec![int(11), int(1)]);
    // Deleting the default's key along with another parent fails the same way.
    let error = refused(&mut tree, txn, "DELETE FROM p WHERE id >= 1");
    assert!(is_missing_parent(&error), "{error:?}");
    // A key that changes and comes back in one statement is present at its end.
    ok(&mut tree, txn, "UPDATE p SET id = 3 - id WHERE id >= 1");
    assert_eq!(
        rows(&mut tree, txn, "SELECT id FROM p ORDER BY id"),
        vec![vec![int(0)], vec![int(1)], vec![int(2)]]
    );
    assert_eq!(
        child_rows(&mut tree, txn),
        vec![
            vec![int(10), int(1)],
            vec![int(11), int(1)],
            vec![int(12), int(1)],
        ]
    );
}

#[test]
fn a_default_on_another_key_deleted_in_the_same_statement_fails() {
    // Deleting 1 and 2 sets the children of 1 to 2, which the statement also deletes.
    let (_vfs, mut tree) = set_default_tables("2", "SET DEFAULT", "NO ACTION");
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "DELETE FROM p WHERE id >= 1");
    assert!(is_missing_parent(&error), "{error:?}");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM p").len(), 3);
}

#[test]
fn set_default_into_a_not_null_column_with_no_default_is_refused() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER NOT NULL REFERENCES p (id) ON DELETE SET DEFAULT)",
    );
    ok(&mut tree, txn, "INSERT INTO p VALUES (1)");
    ok(&mut tree, txn, "INSERT INTO c VALUES (10, 1)");
    let error = refused(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    assert!(
        matches!(error, ExecError::Row(RowError::NotNull { .. })),
        "{error:?}"
    );
    assert_eq!(child_rows(&mut tree, txn), vec![vec![int(10), int(1)]]);
}

#[test]
fn set_default_that_duplicates_a_unique_value_is_refused() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER UNIQUE DEFAULT 0 REFERENCES p (id) ON DELETE SET DEFAULT)",
    );
    ok(&mut tree, txn, "INSERT INTO p VALUES (0), (1), (2)");
    ok(&mut tree, txn, "INSERT INTO c VALUES (10, 1), (11, 2)");
    // One child may take the default.
    ok(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    let error = refused(&mut tree, txn, "DELETE FROM p WHERE id = 2");
    assert!(
        matches!(error, ExecError::Row(RowError::DuplicateUnique { .. })),
        "{error:?}"
    );
    assert_eq!(
        child_rows(&mut tree, txn),
        vec![vec![int(10), int(0)], vec![int(11), int(2)]]
    );
}

#[test]
fn set_default_that_breaks_a_check_is_refused() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER DEFAULT 0 REFERENCES p (id) ON UPDATE SET DEFAULT, CHECK (pid > 0))",
    );
    ok(&mut tree, txn, "INSERT INTO p VALUES (0), (1)");
    ok(&mut tree, txn, "INSERT INTO c VALUES (10, 1)");
    let error = refused(&mut tree, txn, "UPDATE p SET id = 4 WHERE id = 1");
    assert!(
        matches!(error, ExecError::Row(RowError::CheckViolation { .. })),
        "{error:?}"
    );
    assert_eq!(child_rows(&mut tree, txn), vec![vec![int(10), int(1)]]);
}

#[test]
fn set_default_on_a_two_column_foreign_key_sets_each_column_default() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE p (a INTEGER, b TEXT, PRIMARY KEY (a, b))",
    );
    // x has a default and y has none, so the default key is (0, NULL), which a NULL satisfies.
    // u and v both have defaults, so their default key (0, 'z') must exist.
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, x INTEGER DEFAULT 0, y TEXT, u INTEGER DEFAULT 0, v TEXT DEFAULT 'z', \
         FOREIGN KEY (x, y) REFERENCES p (a, b) ON DELETE SET DEFAULT, \
         FOREIGN KEY (u, v) REFERENCES p (a, b) ON DELETE SET DEFAULT)",
    );
    ok(
        &mut tree,
        txn,
        "INSERT INTO p VALUES (0, 'z'), (1, 'k'), (2, 'k')",
    );
    ok(
        &mut tree,
        txn,
        "INSERT INTO c VALUES (10, 1, 'k', 2, 'k'), (11, 2, 'k', 1, 'k')",
    );
    ok(&mut tree, txn, "DELETE FROM p WHERE a = 1");
    assert_eq!(
        rows(&mut tree, txn, "SELECT id, x, y, u, v FROM c ORDER BY id"),
        vec![
            vec![int(10), int(0), Value::Null, int(2), text("k")],
            vec![int(11), int(2), text("k"), int(0), text("z")],
        ]
    );
    // Without (0, 'z'), the default of (u, v) dangles.
    let error = refused(&mut tree, txn, "DELETE FROM p WHERE a <> 2");
    assert!(is_missing_parent(&error), "{error:?}");
    assert_eq!(rows(&mut tree, txn, "SELECT a FROM p").len(), 2);
}

#[test]
fn set_default_runs_after_a_cascade_delete_from_a_grandparent() {
    // Deleting g cascades to p, and deleting p sets the children in c to their default.
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE g (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE p (id INTEGER PRIMARY KEY, gid INTEGER REFERENCES g (id) ON DELETE CASCADE)",
    );
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER DEFAULT 0 REFERENCES p (id) ON DELETE SET DEFAULT)",
    );
    ok(&mut tree, txn, "INSERT INTO g VALUES (1), (2)");
    ok(
        &mut tree,
        txn,
        "INSERT INTO p VALUES (0, 2), (5, 1), (6, 1)",
    );
    ok(
        &mut tree,
        txn,
        "INSERT INTO c VALUES (10, 5), (11, 6), (12, 0)",
    );
    ok(&mut tree, txn, "DELETE FROM g WHERE id = 1");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM p"), vec![vec![int(0)]]);
    assert_eq!(
        child_rows(&mut tree, txn),
        vec![
            vec![int(10), int(0)],
            vec![int(11), int(0)],
            vec![int(12), int(0)],
        ]
    );
    // Deleting g 2 removes p 0, the default itself, so the statement fails as a whole.
    let error = refused(&mut tree, txn, "DELETE FROM g WHERE id = 2");
    assert!(is_missing_parent(&error), "{error:?}");
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM g").len(), 1);
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM p").len(), 1);
}

#[test]
fn a_set_default_write_feeds_the_next_cascade() {
    // c.pid is a unique key that d references with ON UPDATE CASCADE. Re-keying p sets c.pid to
    // its default, and d follows c to the new value.
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER UNIQUE DEFAULT 0 REFERENCES p (id) ON UPDATE SET DEFAULT)",
    );
    ok(
        &mut tree,
        txn,
        "CREATE TABLE d (id INTEGER PRIMARY KEY, cpid INTEGER REFERENCES c (pid) ON UPDATE CASCADE)",
    );
    ok(&mut tree, txn, "INSERT INTO p VALUES (0), (1)");
    ok(&mut tree, txn, "INSERT INTO c VALUES (10, 1)");
    ok(&mut tree, txn, "INSERT INTO d VALUES (20, 1)");
    ok(&mut tree, txn, "UPDATE p SET id = 8 WHERE id = 1");
    assert_eq!(child_rows(&mut tree, txn), vec![vec![int(10), int(0)]]);
    assert_eq!(
        rows(&mut tree, txn, "SELECT id, cpid FROM d"),
        vec![vec![int(20), int(0)]]
    );
}

#[test]
fn set_default_survives_a_crash_and_reopen() {
    let (vfs, tree) = set_default_tables("0", "SET DEFAULT", "SET DEFAULT");
    drop(tree);
    vfs.crash(CrashMode::DropUnsynced);
    let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    ok(&mut tree, txn, "UPDATE p SET id = 3 WHERE id = 2");
    ok(&mut tree, txn, "INSERT INTO c (id) VALUES (13)");
    assert_eq!(
        child_rows(&mut tree, txn),
        vec![
            vec![int(10), int(0)],
            vec![int(11), int(0)],
            vec![int(12), int(0)],
            vec![int(13), int(0)],
        ]
    );
}

// ---------------------------------------------------------------------------
// Failed statements and reopen
// ---------------------------------------------------------------------------

#[test]
fn a_failed_cascade_leaves_every_earlier_change_of_the_statement_undone() {
    // Deleting parent 1 sets its children to NULL, but child 10 is NOT NULL, so the statement fails
    // after the first parent row's children were changed. Nothing of the statement may remain.
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p (id) ON DELETE SET NULL, tag INTEGER NOT NULL)",
    );
    ok(&mut tree, txn, "INSERT INTO p VALUES (1), (2)");
    ok(
        &mut tree,
        txn,
        "INSERT INTO c VALUES (10, 1, 0), (11, 2, 0)",
    );
    ok(
        &mut tree,
        txn,
        "CREATE TABLE d (id INTEGER PRIMARY KEY, pid INTEGER NOT NULL REFERENCES p (id) ON DELETE SET NULL)",
    );
    ok(&mut tree, txn, "INSERT INTO d VALUES (20, 2)");
    let error = refused(&mut tree, txn, "DELETE FROM p WHERE id = 2");
    assert!(
        matches!(error, ExecError::Row(RowError::NotNull { .. })),
        "{error:?}"
    );
    assert_eq!(
        rows(&mut tree, txn, "SELECT pid FROM c ORDER BY id"),
        vec![vec![int(1)], vec![int(2)]]
    );
    assert_eq!(rows(&mut tree, txn, "SELECT id FROM p").len(), 2);
    ok(&mut tree, txn, "INSERT INTO c VALUES (12, 1, 0)");
}

#[test]
fn constraints_survive_a_crash_and_reopen() {
    let (vfs, tree) = parent_and_child("CASCADE", "NO ACTION");
    drop(tree);
    vfs.crash(CrashMode::DropUnsynced);
    let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "INSERT INTO c VALUES (30, 99)");
    assert!(is_missing_parent(&error), "{error:?}");
    let error = refused(&mut tree, txn, "UPDATE p SET id = 7 WHERE id = 2");
    assert!(is_still_referenced(&error), "{error:?}");
    ok(&mut tree, txn, "DELETE FROM p WHERE id = 1");
    assert_eq!(
        rows(&mut tree, txn, "SELECT id FROM c"),
        vec![vec![int(12)]]
    );
}

#[test]
fn a_reopened_database_still_refuses_a_drop_of_a_referenced_table() {
    let (vfs, tree) = parent_and_child("NO ACTION", "NO ACTION");
    drop(tree);
    vfs.crash(CrashMode::DropUnsynced);
    let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "DROP TABLE p");
    assert!(
        matches!(
            error,
            ExecError::Catalog(CatalogError::Sql(Error::TableReferenced { .. }))
        ),
        "{error:?}"
    );
}

/// Binds a statement against a catalog, to check that a table's bound form names the constraint.
#[test]
fn a_bound_create_table_carries_its_foreign_key_index_name() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(&mut tree, txn, "CREATE TABLE p (id INTEGER PRIMARY KEY)");
    ok(
        &mut tree,
        txn,
        "CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p (id))",
    );
    let statement = parse("CREATE TABLE d (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p (id))")
        .unwrap()
        .remove(0);
    let catalog = roomdb_sql::StoredCatalog::new(&mut tree, txn);
    let bound = bind(&statement, &catalog).unwrap();
    catalog.finish().unwrap();
    let BoundStatement::CreateTable(create) = bound else {
        panic!("expected CREATE TABLE");
    };
    assert_eq!(create.implicit_indexes[0].name, "d_pid_fkey");
}

#[test]
fn a_check_with_in_case_and_cast_is_stored_and_enforced_after_reopen() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, CHECK (CASE WHEN a IN (1, 2) THEN FALSE ELSE TRUE END))",
    );
    ok(&mut tree, txn, "INSERT INTO t VALUES (1, 3)");
    tree.commit(txn).unwrap();
    drop(tree);

    let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    let error = refused(&mut tree, txn, "INSERT INTO t VALUES (2, 2)");
    assert!(
        matches!(error, ExecError::Row(RowError::CheckViolation { .. })),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();
}

#[test]
fn timestamp_keys_foreign_keys_and_checks_are_stored_and_enforced_after_reopen() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let txn = tree.begin().unwrap();
    ok(
        &mut tree,
        txn,
        "CREATE TABLE days (day TIMESTAMP PRIMARY KEY, CHECK (day >= TIMESTAMP '2000-01-01'))",
    );
    ok(
        &mut tree,
        txn,
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, day TIMESTAMP REFERENCES days (day))",
    );
    ok(
        &mut tree,
        txn,
        "INSERT INTO days VALUES (TIMESTAMP '2024-02-29'), (TIMESTAMP '2000-01-01')",
    );
    ok(
        &mut tree,
        txn,
        "INSERT INTO notes VALUES (1, TIMESTAMP '2024-02-29')",
    );
    tree.commit(txn).unwrap();
    drop(tree);

    let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
    let txn = tree.begin().unwrap();
    assert_eq!(
        rows(&mut tree, txn, "SELECT day FROM days ORDER BY day"),
        vec![
            vec![Value::Timestamp(946_684_800_000_000)],
            vec![Value::Timestamp(1_709_164_800_000_000)],
        ]
    );
    let error = refused(
        &mut tree,
        txn,
        "INSERT INTO days VALUES (TIMESTAMP '1999-12-31 23:59:59.999999')",
    );
    assert!(
        matches!(error, ExecError::Row(RowError::CheckViolation { .. })),
        "{error:?}"
    );
    let error = refused(
        &mut tree,
        txn,
        "INSERT INTO notes VALUES (2, TIMESTAMP '2024-02-28')",
    );
    assert!(
        matches!(
            error,
            ExecError::Row(RowError::ForeignKeyMissingParent { .. })
        ),
        "{error:?}"
    );
    let error = refused(
        &mut tree,
        txn,
        "DELETE FROM days WHERE day > TIMESTAMP '2001-01-01'",
    );
    assert!(
        matches!(
            error,
            ExecError::Row(RowError::ForeignKeyStillReferenced { .. })
        ),
        "{error:?}"
    );
    tree.rollback(txn).unwrap();
}
