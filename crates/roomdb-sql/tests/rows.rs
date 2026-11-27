//! The row layer through the public API: a model test against a BTreeMap, crashes, snapshots,
//! concurrent transactions, and DROP through the catalog.

use std::collections::BTreeMap;
use std::ops::Bound::{Included, Unbounded};

use proptest::prelude::*;
use roomdb_sim::{CrashMode, SimVfs};
use roomdb_sql::ast::DataType;
use roomdb_sql::{
    Column, Index, RowError, Table, Value, create_index, create_table, delete_row, drop_table,
    get_row, index_scan, insert_row, scan_table, update_row,
};
use roomdb_storage::{BTree, Isolation, TxnId};

const PATH: &str = "db";
const CACHE: usize = 16;

fn new_tree(vfs: &SimVfs) -> BTree<SimVfs> {
    BTree::create(vfs, PATH, 4096, CACHE).unwrap()
}

fn column(name: &str, data_type: DataType, nullable: bool, primary_key: bool) -> Column {
    Column {
        name: name.to_owned(),
        data_type,
        nullable,
        primary_key,
    }
}

/// t(id INTEGER PRIMARY KEY, k INTEGER, v TEXT), with the index `by_k` on k.
fn model_table() -> Table {
    Table {
        name: "t".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("k", DataType::Integer, true, false),
            column("v", DataType::Text, true, false),
        ],
    }
}

fn by_k() -> Index {
    Index {
        name: "by_k".to_owned(),
        table: "t".to_owned(),
        columns: vec!["k".to_owned()],
        unique: false,
    }
}

fn opt_int(v: Option<i64>) -> Value {
    v.map_or(Value::Null, Value::Integer)
}

fn opt_text(v: &Option<String>) -> Value {
    v.as_ref().map_or(Value::Null, |s| Value::Text(s.clone()))
}

fn row(id: i64, k: Option<i64>, v: &Option<String>) -> Vec<Value> {
    vec![Value::Integer(id), opt_int(k), opt_text(v)]
}

fn setup_model(tree: &mut BTree<SimVfs>) {
    let txn = tree.begin().unwrap();
    create_table(tree, txn, &model_table(), false).unwrap();
    create_index(tree, txn, &by_k(), false).unwrap();
    tree.commit(txn).unwrap();
}

fn ids(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r[0] {
            Value::Integer(id) => id,
            ref other => panic!("id is {other:?}"),
        })
        .collect()
}

/// Entries in the whole tree, committed. Catalog rows are included.
fn entry_count(tree: &mut BTree<SimVfs>) -> usize {
    tree.entries().unwrap().len()
}

/// Every key in the tree that is not a catalog key.
fn non_catalog_keys(tree: &mut BTree<SimVfs>) -> Vec<Vec<u8>> {
    tree.entries()
        .unwrap()
        .into_iter()
        .map(|(key, _)| key)
        .filter(|key| key.first() != Some(&0xFF))
        .collect()
}

type Model = BTreeMap<i64, (Option<i64>, Option<String>)>;

#[derive(Debug, Clone)]
enum Op {
    Insert(i64, Option<i64>, Option<String>),
    Update(i64, i64, Option<i64>, Option<String>),
    Delete(i64),
}

fn arb_op() -> impl Strategy<Value = Op> {
    let id = 0i64..6;
    let k = proptest::option::of(-2i64..3);
    let v = proptest::option::of("[ab]{0,2}");
    prop_oneof![
        (id.clone(), k.clone(), v.clone()).prop_map(|(i, k, v)| Op::Insert(i, k, v)),
        (id.clone(), id.clone(), k, v).prop_map(|(i, j, k, v)| Op::Update(i, j, k, v)),
        id.prop_map(Op::Delete),
    ]
}

fn arb_step() -> impl Strategy<Value = (Op, bool)> {
    (arb_op(), any::<bool>())
}

/// The index order of the model: by k with NULL first, then by id.
fn index_order(model: &Model) -> Vec<i64> {
    let mut entries: Vec<(i64, Option<i64>)> = model.iter().map(|(&id, &(k, _))| (id, k)).collect();
    entries.sort_by(|a, b| opt_int(a.1).key_order(&opt_int(b.1)).then(a.0.cmp(&b.0)));
    entries.into_iter().map(|(id, _)| id).collect()
}

/// Checks the table against the model: the primary scan, the full index scan, a bounded index
/// scan, and that the tree holds exactly one row entry and one index entry per model row.
fn check_against_model(
    tree: &mut BTree<SimVfs>,
    model: &Model,
    baseline: usize,
    probe: Option<i64>,
) {
    let txn = tree.begin().unwrap();
    let scanned = scan_table(tree, txn, "t").unwrap();
    let expected: Vec<Vec<Value>> = model
        .iter()
        .map(|(&id, &(k, ref v))| row(id, k, v))
        .collect();
    assert_eq!(scanned, expected, "primary scan");

    let all = index_scan(tree, txn, "t", "by_k", Unbounded, Unbounded).unwrap();
    let expected_index: Vec<i64> = index_order(model);
    assert_eq!(ids(&all), expected_index, "full index scan");

    if let Some(k) = probe {
        let bound = [Value::Integer(k)];
        let found = index_scan(tree, txn, "t", "by_k", Included(&bound), Included(&bound)).unwrap();
        let mut want: Vec<i64> = model
            .iter()
            .filter(|(_, (mk, _))| *mk == Some(k))
            .map(|(&id, _)| id)
            .collect();
        want.sort_unstable();
        let mut got = ids(&found);
        got.sort_unstable();
        assert_eq!(got, want, "bounded index scan on k = {k}");
    }
    tree.commit(txn).unwrap();

    assert_eq!(
        entry_count(tree),
        baseline + 2 * model.len(),
        "one row entry and one index entry per row, and nothing stale"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Random inserts, updates and deletes, each in a transaction that commits or rolls back. A
    /// refused statement is followed by a commit or a rollback as well, and must have written
    /// nothing. After each step the scans and the entry count match a BTreeMap model.
    #[test]
    fn random_statements_match_a_model_and_rollbacks_leave_no_trace(
        steps in proptest::collection::vec(arb_step(), 1..30),
    ) {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        setup_model(&mut tree);
        let baseline = entry_count(&mut tree);
        let mut model: Model = BTreeMap::new();

        for (op, commit) in steps {
            let txn = tree.begin().unwrap();
            let mut next = model.clone();
            match op.clone() {
                Op::Insert(id, k, v) => {
                    let result = insert_row(&mut tree, txn, "t", &row(id, k, &v));
                    if model.contains_key(&id) {
                        prop_assert!(matches!(result, Err(RowError::DuplicatePrimaryKey { .. })), "{result:?}");
                    } else {
                        prop_assert!(result.is_ok(), "{result:?}");
                        next.insert(id, (k, v));
                    }
                }
                Op::Update(old, new, k, v) => {
                    let result = update_row(&mut tree, txn, "t", &[Value::Integer(old)], &row(new, k, &v));
                    if !model.contains_key(&old) {
                        prop_assert_eq!(result.unwrap(), false);
                    } else if new != old && model.contains_key(&new) {
                        prop_assert!(matches!(result, Err(RowError::DuplicatePrimaryKey { .. })), "{result:?}");
                    } else {
                        prop_assert_eq!(result.unwrap(), true);
                        next.remove(&old);
                        next.insert(new, (k, v));
                    }
                }
                Op::Delete(id) => {
                    let result = delete_row(&mut tree, txn, "t", &[Value::Integer(id)]).unwrap();
                    prop_assert_eq!(result, model.contains_key(&id));
                    next.remove(&id);
                }
            }
            if commit {
                tree.commit(txn).unwrap();
                model = next;
            } else {
                tree.rollback(txn).unwrap();
            }
            let probe = model.values().next().and_then(|(k, _)| *k);
            check_against_model(&mut tree, &model, baseline, probe);
        }
    }
}

#[test]
fn a_committed_row_and_its_entries_survive_a_crash_together_and_uncommitted_work_does_not() {
    let modes = [
        CrashMode::DropUnsynced,
        CrashMode::KeepRandom(1),
        CrashMode::KeepRandom(2),
        CrashMode::Torn(3),
    ];
    // Each mode runs with and without a checkpoint after the commit. A checkpoint moves the committed
    // pages into the data file, so the reopen then reads them from there, not only from the log.
    for (mode, checkpoint) in modes.into_iter().flat_map(|m| [(m, false), (m, true)]) {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        setup_model(&mut tree);
        let txn = tree.begin().unwrap();
        insert_row(&mut tree, txn, "t", &row(1, Some(5), &Some("a".to_owned()))).unwrap();
        insert_row(&mut tree, txn, "t", &row(2, Some(5), &None)).unwrap();
        insert_row(&mut tree, txn, "t", &row(3, None, &Some("c".to_owned()))).unwrap();
        tree.commit(txn).unwrap();
        if checkpoint {
            tree.checkpoint().unwrap();
        }
        let committed = entry_count(&mut tree);

        // Work in flight when the power fails: an insert, an update and a delete.
        let txn = tree.begin().unwrap();
        insert_row(&mut tree, txn, "t", &row(4, Some(9), &None)).unwrap();
        update_row(
            &mut tree,
            txn,
            "t",
            &[Value::Integer(1)],
            &row(1, Some(7), &None),
        )
        .unwrap();
        delete_row(&mut tree, txn, "t", &[Value::Integer(2)]).unwrap();

        drop(tree);
        vfs.crash(mode);
        let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();

        let txn = tree.begin().unwrap();
        assert_eq!(
            scan_table(&mut tree, txn, "t").unwrap(),
            vec![
                row(1, Some(5), &Some("a".to_owned())),
                row(2, Some(5), &None),
                row(3, None, &Some("c".to_owned())),
            ],
            "mode {mode:?}"
        );
        assert_eq!(
            ids(&index_scan(&mut tree, txn, "t", "by_k", Unbounded, Unbounded).unwrap()),
            vec![3, 1, 2],
            "mode {mode:?}: NULL first, then 5, 5"
        );
        tree.commit(txn).unwrap();
        assert_eq!(entry_count(&mut tree), committed, "mode {mode:?}");
    }
}

#[test]
fn a_snapshot_taken_before_a_write_does_not_see_it_and_a_later_one_does() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup_model(&mut tree);
    let before = tree.begin_snapshot().unwrap();

    let writer = tree.begin().unwrap();
    insert_row(&mut tree, writer, "t", &row(1, Some(1), &None)).unwrap();
    tree.commit(writer).unwrap();

    let after = tree.begin_snapshot().unwrap();
    assert!(
        get_row(&mut tree, before, "t", &[Value::Integer(1)])
            .unwrap()
            .is_none()
    );
    assert!(
        index_scan(&mut tree, before, "t", "by_k", Unbounded, Unbounded)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        get_row(&mut tree, after, "t", &[Value::Integer(1)]).unwrap(),
        Some(row(1, Some(1), &None))
    );
    assert_eq!(
        ids(&index_scan(&mut tree, after, "t", "by_k", Unbounded, Unbounded).unwrap()),
        vec![1]
    );
    tree.commit(before).unwrap();
    tree.commit(after).unwrap();
}

#[test]
fn drop_table_through_the_catalog_leaves_only_catalog_keys() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup_model(&mut tree);
    let txn = tree.begin().unwrap();
    for id in 0..5 {
        insert_row(&mut tree, txn, "t", &row(id, Some(id % 2), &None)).unwrap();
    }
    tree.commit(txn).unwrap();
    assert!(!non_catalog_keys(&mut tree).is_empty());

    let txn = tree.begin().unwrap();
    assert!(drop_table(&mut tree, txn, "t", false).unwrap());
    tree.commit(txn).unwrap();
    assert!(
        non_catalog_keys(&mut tree).is_empty(),
        "no row or index key remains after DROP TABLE"
    );

    // Recreated under the same name: empty, and the old rows are not visible.
    setup_model(&mut tree);
    let txn = tree.begin().unwrap();
    assert!(scan_table(&mut tree, txn, "t").unwrap().is_empty());
    tree.commit(txn).unwrap();
}

#[test]
fn an_index_is_dropped_with_its_entries_through_the_catalog() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup_model(&mut tree);
    let txn = tree.begin().unwrap();
    insert_row(&mut tree, txn, "t", &row(1, Some(1), &None)).unwrap();
    tree.commit(txn).unwrap();

    let txn = tree.begin().unwrap();
    assert!(roomdb_sql::drop_index(&mut tree, txn, "by_k", false).unwrap());
    tree.commit(txn).unwrap();
    // Only the table row and the row data remain.
    let keys = non_catalog_keys(&mut tree);
    assert_eq!(keys.len(), 1, "one row key: {keys:?}");
}

/// Two serializable transactions insert the same unique value under different primary keys. The
/// second insert reads the index prefix before the first commits, so the two form a dependency
/// cycle. Returns the number of rows the table holds at the end. `rollback_second_first` picks the
/// order: the second transaction is rolled back before the first commits, or after.
fn serializable_race(rollback_second_first: bool) -> usize {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let accounts = Table {
        name: "accounts".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("code", DataType::Text, false, false),
        ],
    };
    let setup = tree.begin().unwrap();
    create_table(&mut tree, setup, &accounts, false).unwrap();
    create_index(
        &mut tree,
        setup,
        &Index {
            name: "by_code".to_owned(),
            table: "accounts".to_owned(),
            columns: vec!["code".to_owned()],
            unique: true,
        },
        false,
    )
    .unwrap();
    tree.commit(setup).unwrap();

    let code = |id: i64| vec![Value::Integer(id), Value::Text("same".to_owned())];
    let first = tree.begin().unwrap();
    let second = tree.begin().unwrap();
    insert_row(&mut tree, first, "accounts", &code(1)).unwrap();
    // The second insert reads the index prefix before the first commits. It sees no entry, since the
    // first is not committed, and it closes a dependency cycle, so it is refused with a conflict in
    // either order.
    let second_insert = insert_row(&mut tree, second, "accounts", &code(2));
    assert!(second_insert.unwrap_err().is_conflict());
    let first_committed = if rollback_second_first {
        tree.rollback(second).unwrap();
        tree.commit(first).unwrap();
        true
    } else {
        // The second transaction is still open, so the first commit closes the cycle and fails.
        // A failed commit ends the first transaction.
        let first_commit = tree.commit(first);
        assert!(
            matches!(first_commit, Err(roomdb_common::Error::Conflict(_))),
            "{first_commit:?}"
        );
        tree.rollback(second).unwrap();
        false
    };

    let check = tree.begin().unwrap();
    let rows = index_scan(
        &mut tree, check, "accounts", "by_code", Unbounded, Unbounded,
    )
    .unwrap();
    assert!(rows.len() <= 1, "two rows with one unique value");
    assert_eq!(
        rows.len() == 1,
        first_committed,
        "the table holds what committed"
    );
    tree.commit(check).unwrap();
    rows.len()
}

#[test]
fn serializable_race_with_the_second_rolled_back_first_commits_the_first_only() {
    assert_eq!(serializable_race(true), 1);
}

#[test]
fn serializable_race_with_the_second_open_at_the_first_commit_refuses_both() {
    // The first commit closes the cycle and fails, so neither transaction commits. Both are
    // retryable conflicts, and no duplicate is committed.
    assert_eq!(serializable_race(false), 0);
}

#[test]
fn two_snapshot_transactions_cannot_both_insert_one_primary_key() {
    // The primary key is one key, so the write lock and the first-committer check catch it even
    // without a range read.
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    setup_model(&mut tree);
    let first = tree.begin_with(Isolation::Snapshot).unwrap();
    let second = tree.begin_with(Isolation::Snapshot).unwrap();
    insert_row(&mut tree, first, "t", &row(1, Some(1), &None)).unwrap();
    let refused = insert_row(&mut tree, second, "t", &row(1, Some(2), &None));
    assert!(refused.unwrap_err().is_conflict());
    tree.rollback(second).unwrap();
    tree.commit(first).unwrap();

    let check = tree.begin().unwrap();
    assert_eq!(
        scan_table(&mut tree, check, "t").unwrap(),
        vec![row(1, Some(1), &None)]
    );
    tree.commit(check).unwrap();
}

/// Known gap: snapshot and read-committed transactions do not record their range reads, so two of
/// them can each see no duplicate and both commit. This test records the gap; it should fail once
/// UNIQUE holds at every isolation level, and then it should be changed.
#[test]
fn known_gap_two_snapshot_transactions_can_both_commit_one_unique_value() {
    for level in [Isolation::Snapshot, Isolation::ReadCommitted] {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        let accounts = Table {
            name: "accounts".to_owned(),
            columns: vec![
                column("id", DataType::Integer, false, true),
                column("code", DataType::Text, false, false),
            ],
        };
        let setup = tree.begin().unwrap();
        create_table(&mut tree, setup, &accounts, false).unwrap();
        create_index(
            &mut tree,
            setup,
            &Index {
                name: "by_code".to_owned(),
                table: "accounts".to_owned(),
                columns: vec!["code".to_owned()],
                unique: true,
            },
            false,
        )
        .unwrap();
        tree.commit(setup).unwrap();

        let code = |id: i64| vec![Value::Integer(id), Value::Text("same".to_owned())];
        let first: TxnId = tree.begin_with(level).unwrap();
        let second: TxnId = tree.begin_with(level).unwrap();
        insert_row(&mut tree, first, "accounts", &code(1)).unwrap();
        insert_row(&mut tree, second, "accounts", &code(2)).unwrap();
        tree.commit(first).unwrap();
        let both = tree.commit(second);
        assert!(both.is_ok(), "{level:?}: the gap is that this commits");

        let check = tree.begin().unwrap();
        let rows = index_scan(
            &mut tree, check, "accounts", "by_code", Unbounded, Unbounded,
        )
        .unwrap();
        assert_eq!(
            ids(&rows),
            vec![1, 2],
            "{level:?}: a duplicate is in the table"
        );
        tree.commit(check).unwrap();
    }
}

#[test]
fn a_bounded_scan_on_a_two_column_index_uses_leading_values_only() {
    let vfs = SimVfs::new();
    let mut tree = new_tree(&vfs);
    let table = Table {
        name: "pairs".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("a", DataType::Integer, true, false),
            column("b", DataType::Text, true, false),
        ],
    };
    let txn = tree.begin().unwrap();
    create_table(&mut tree, txn, &table, false).unwrap();
    create_index(
        &mut tree,
        txn,
        &Index {
            name: "by_ab".to_owned(),
            table: "pairs".to_owned(),
            columns: vec!["a".to_owned(), "b".to_owned()],
            unique: false,
        },
        false,
    )
    .unwrap();
    let data = [(1, 1, "x"), (2, 1, "y"), (3, 2, "x"), (4, 1, "z")];
    for (id, a, b) in data {
        insert_row(
            &mut tree,
            txn,
            "pairs",
            &[
                Value::Integer(id),
                Value::Integer(a),
                Value::Text(b.to_owned()),
            ],
        )
        .unwrap();
    }
    let one = [Value::Integer(1)];
    let rows = index_scan(
        &mut tree,
        txn,
        "pairs",
        "by_ab",
        Included(&one),
        Included(&one),
    )
    .unwrap();
    assert_eq!(
        ids(&rows),
        vec![1, 2, 4],
        "every row with a = 1, in b order"
    );
    tree.commit(txn).unwrap();
}
