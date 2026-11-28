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
        default: None,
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

/// The UNIQUE index on v, which the model test adds on top of `setup_model`.
fn by_v() -> Index {
    Index {
        name: "by_v".to_owned(),
        table: "t".to_owned(),
        columns: vec!["v".to_owned()],
        unique: true,
    }
}

/// `setup_model`, then the unique index `by_v`, committed.
fn setup_model_with_unique_v(tree: &mut BTree<SimVfs>) {
    setup_model(tree);
    let txn = tree.begin().unwrap();
    create_index(tree, txn, &by_v(), false).unwrap();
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

/// The index order of `by_v`: by v with NULL first, then by id.
fn unique_order(model: &Model) -> Vec<i64> {
    let mut entries: Vec<(i64, Option<String>)> =
        model.iter().map(|(&id, (_, v))| (id, v.clone())).collect();
    entries.sort_by(|a, b| {
        opt_text(&a.1)
            .key_order(&opt_text(&b.1))
            .then(a.0.cmp(&b.0))
    });
    entries.into_iter().map(|(id, _)| id).collect()
}

/// Checks the table against the model: the primary scan, the full scan of each index, a bounded
/// scan of `by_k`, and that the tree holds exactly one row entry and one entry per index for each
/// model row, with nothing stale.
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

    let unique = index_scan(tree, txn, "t", "by_v", Unbounded, Unbounded).unwrap();
    assert_eq!(ids(&unique), unique_order(model), "full unique index scan");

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
        baseline + 3 * model.len(),
        "one row entry and one entry per index (by_k and by_v) per row, and nothing stale"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Random inserts, updates and deletes, each in a transaction that commits or rolls back. A
    /// refused statement is followed by a commit or a rollback as well, and must have written
    /// nothing. The table has the non-unique index `by_k` and the UNIQUE index `by_v`, whose values
    /// collide often. After each step the scans and the entry count match a BTreeMap model.
    #[test]
    fn random_statements_match_a_model_and_rollbacks_leave_no_trace(
        steps in proptest::collection::vec(arb_step(), 1..30),
    ) {
        let vfs = SimVfs::new();
        let mut tree = new_tree(&vfs);
        setup_model_with_unique_v(&mut tree);
        let baseline = entry_count(&mut tree);
        let mut model: Model = BTreeMap::new();

        for (op, commit) in steps {
            let txn = tree.begin().unwrap();
            let mut next = model.clone();
            match op.clone() {
                Op::Insert(id, k, v) => {
                    let result = insert_row(&mut tree, txn, "t", &row(id, k, &v));
                    // The primary key is checked before the unique value, as in insert_row.
                    let unique_taken = v.is_some() && model.values().any(|(_, mv)| *mv == v);
                    if model.contains_key(&id) {
                        prop_assert!(matches!(result, Err(RowError::DuplicatePrimaryKey { .. })), "{result:?}");
                    } else if unique_taken {
                        prop_assert!(matches!(result, Err(RowError::DuplicateUnique { ref index }) if index == "by_v"), "{result:?}");
                    } else {
                        prop_assert!(result.is_ok(), "{result:?}");
                        next.insert(id, (k, v));
                    }
                }
                Op::Update(old, new, k, v) => {
                    let result = update_row(&mut tree, txn, "t", &[Value::Integer(old)], &row(new, k, &v));
                    // The primary key is checked first, then the unique value against every other row.
                    let unique_taken = v.is_some()
                        && model.iter().any(|(&id, (_, mv))| id != old && *mv == v);
                    if !model.contains_key(&old) {
                        prop_assert_eq!(result.unwrap(), false);
                    } else if new != old && model.contains_key(&new) {
                        prop_assert!(matches!(result, Err(RowError::DuplicatePrimaryKey { .. })), "{result:?}");
                    } else if unique_taken {
                        prop_assert!(matches!(result, Err(RowError::DuplicateUnique { ref index }) if index == "by_v"), "{result:?}");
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
/// unique value is the index key, so the second insert finds the key held by the first and is
/// refused with a conflict before it writes anything. Returns the number of rows the table holds at
/// the end. `rollback_second_first` picks the order: the second transaction is rolled back before
/// the first commits, or after.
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
    // The second insert is refused on the key lock, before anything is written. The second transaction
    // is still open at the first commit, but it holds no write, so it closes no dependency cycle and
    // the first commit succeeds. Before the unique value was the key, the second insert read a range,
    // and the first commit then failed with a cycle, so neither committed.
    let second_insert = insert_row(&mut tree, second, "accounts", &code(2));
    assert!(second_insert.unwrap_err().is_conflict());
    if rollback_second_first {
        tree.rollback(second).unwrap();
        tree.commit(first).unwrap();
    } else {
        tree.commit(first).unwrap();
        tree.rollback(second).unwrap();
    }

    let check = tree.begin().unwrap();
    let rows = index_scan(
        &mut tree, check, "accounts", "by_code", Unbounded, Unbounded,
    )
    .unwrap();
    assert_eq!(ids(&rows), vec![1], "exactly the first insert is committed");
    tree.commit(check).unwrap();
    rows.len()
}

#[test]
fn serializable_race_with_the_second_rolled_back_first_commits_the_first_only() {
    assert_eq!(serializable_race(true), 1);
}

#[test]
fn serializable_race_with_the_second_open_at_the_first_commit_commits_the_first_only() {
    // The second transaction is still open when the first commits, and the first commit succeeds.
    assert_eq!(serializable_race(false), 1);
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

/// The isolation levels UNIQUE must hold at.
const LEVELS: [Isolation; 3] = [
    Isolation::Serializable,
    Isolation::Snapshot,
    Isolation::ReadCommitted,
];

/// A tree with `accounts(id PRIMARY KEY, code TEXT NOT NULL)` and the UNIQUE index `by_code` on
/// `code`, committed.
fn accounts_tree(vfs: &SimVfs) -> BTree<SimVfs> {
    let mut tree = new_tree(vfs);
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
    tree
}

/// A row of `accounts` whose code is the shared unique value `same`.
fn same_code(id: i64) -> Vec<Value> {
    vec![Value::Integer(id), Value::Text("same".to_owned())]
}

/// The ids of the rows of `accounts` in the `by_code` order, as `txn` sees them.
fn accounts_ids(tree: &mut BTree<SimVfs>, txn: TxnId) -> Vec<i64> {
    let rows = index_scan(tree, txn, "accounts", "by_code", Unbounded, Unbounded).unwrap();
    ids(&rows)
}

#[test]
fn two_open_transactions_cannot_both_insert_one_unique_value_at_any_level() {
    // The first insert holds the key. The second finds no committed entry, so it is the write to the
    // held key that is refused, with Conflict, and nothing of the second is written.
    for level in LEVELS {
        let vfs = SimVfs::new();
        let mut tree = accounts_tree(&vfs);
        let first: TxnId = tree.begin_with(level).unwrap();
        let second: TxnId = tree.begin_with(level).unwrap();
        insert_row(&mut tree, first, "accounts", &same_code(1)).unwrap();
        let refused = insert_row(&mut tree, second, "accounts", &same_code(2));
        assert!(refused.unwrap_err().is_conflict(), "{level:?}");
        tree.rollback(second).unwrap();
        tree.commit(first).unwrap();

        let check = tree.begin().unwrap();
        assert_eq!(accounts_ids(&mut tree, check), vec![1], "{level:?}");
        tree.commit(check).unwrap();
    }
}

#[test]
fn a_transaction_that_begins_after_the_commit_is_refused_with_duplicate_unique_at_any_level() {
    for level in LEVELS {
        let vfs = SimVfs::new();
        let mut tree = accounts_tree(&vfs);
        let first: TxnId = tree.begin_with(level).unwrap();
        insert_row(&mut tree, first, "accounts", &same_code(1)).unwrap();
        tree.commit(first).unwrap();

        let second: TxnId = tree.begin_with(level).unwrap();
        let refused = insert_row(&mut tree, second, "accounts", &same_code(2));
        assert!(
            matches!(refused, Err(RowError::DuplicateUnique { ref index }) if index == "by_code"),
            "{level:?}: {refused:?}"
        );
        tree.rollback(second).unwrap();

        let check = tree.begin().unwrap();
        assert_eq!(accounts_ids(&mut tree, check), vec![1], "{level:?}");
        tree.commit(check).unwrap();
    }
}

#[test]
fn a_transaction_that_began_before_the_commit_is_refused_per_level() {
    // The commit happens after the second transaction began. A snapshot or serializable transaction
    // does not see the new entry, so its write fails the first-committer check with Conflict. A read
    // committed transaction reads the newest committed entry, so its unique check refuses the value.
    for level in LEVELS {
        let vfs = SimVfs::new();
        let mut tree = accounts_tree(&vfs);
        let first: TxnId = tree.begin_with(level).unwrap();
        let second: TxnId = tree.begin_with(level).unwrap();
        insert_row(&mut tree, first, "accounts", &same_code(1)).unwrap();
        tree.commit(first).unwrap();

        let refused = insert_row(&mut tree, second, "accounts", &same_code(2));
        if level == Isolation::ReadCommitted {
            assert!(
                matches!(refused, Err(RowError::DuplicateUnique { .. })),
                "{refused:?}"
            );
        } else {
            assert!(refused.unwrap_err().is_conflict(), "{level:?}");
        }
        tree.rollback(second).unwrap();

        let check = tree.begin().unwrap();
        assert_eq!(accounts_ids(&mut tree, check), vec![1], "{level:?}");
        tree.commit(check).unwrap();
    }
}

#[test]
fn a_committed_unique_value_survives_a_crash_and_still_refuses_a_duplicate() {
    let modes = [
        CrashMode::DropUnsynced,
        CrashMode::KeepRandom(1),
        CrashMode::Torn(3),
    ];
    for (mode, checkpoint) in modes.into_iter().flat_map(|m| [(m, false), (m, true)]) {
        let vfs = SimVfs::new();
        let mut tree = accounts_tree(&vfs);
        let txn = tree.begin().unwrap();
        insert_row(&mut tree, txn, "accounts", &same_code(1)).unwrap();
        tree.commit(txn).unwrap();
        if checkpoint {
            tree.checkpoint().unwrap();
        }

        // Work in flight when the power fails: another value, which must not survive.
        let txn = tree.begin().unwrap();
        insert_row(
            &mut tree,
            txn,
            "accounts",
            &[Value::Integer(2), Value::Text("other".to_owned())],
        )
        .unwrap();
        drop(tree);
        vfs.crash(mode);

        let mut tree = BTree::open(&vfs, PATH, CACHE).unwrap();
        let txn = tree.begin().unwrap();
        assert_eq!(accounts_ids(&mut tree, txn), vec![1], "mode {mode:?}");
        let refused = insert_row(&mut tree, txn, "accounts", &same_code(3));
        assert!(
            matches!(refused, Err(RowError::DuplicateUnique { .. })),
            "mode {mode:?} checkpoint {checkpoint}: {refused:?}"
        );
        tree.rollback(txn).unwrap();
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
