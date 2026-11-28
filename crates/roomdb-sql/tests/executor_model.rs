//! A model test for the executor: random single-table statements run against a BTreeMap that holds
//! the same rows. Each step runs in its own transaction, and the transaction is committed whether
//! the statement succeeded or not. A statement that fails must have written nothing, so the table
//! check after it catches any partial write. After every step the whole table, read with SELECT,
//! must equal the model in primary key order, and a SELECT with ORDER BY and LIMIT must equal the
//! model's sorted, cut rows.
//!
//! The model uses statement-end semantics. A primary key or UNIQUE value is checked against the
//! state the statement leaves, not against each row as it is written. So a multi-row UPDATE can
//! shift keys in either direction, and it fails only when its final state has a duplicate.
//!
//! The table has a primary key, a UNIQUE index on v and a non-unique index on k, so the model also
//! predicts which statements fail on a duplicate.

use std::collections::BTreeMap;

use proptest::prelude::*;
use roomdb_sim::SimVfs;
use roomdb_sql::{ExecError, Output, Value, execute, parse};
use roomdb_storage::BTree;

type Model = BTreeMap<i64, (Option<i64>, Option<String>)>;

/// One row as an INSERT gives it: primary key, k and v.
type Row = (i64, Option<i64>, Option<String>);

#[derive(Debug, Clone)]
enum Step {
    Insert(i64, Option<i64>, Option<String>),
    SetK(i64, Option<i64>),
    MoveId(i64, i64),
    DeleteId(i64),
    DeleteKBelow(i64),
    DeleteNotKAtLeast(i64),
    SetV(i64, Option<String>),
    MoveAndTag(i64, i64),
    /// UPDATE t SET id = id + delta, on every row.
    ShiftId(i64),
    /// UPDATE t SET v = v WHERE k < bound, on the matching rows.
    SetVBelow(i64, Option<String>),
    /// INSERT INTO t VALUES (row), (row): one statement with two rows.
    InsertPair(Row, Row),
    SelectTop {
        descending: bool,
        limit: u8,
    },
}

fn arb_row() -> impl Strategy<Value = Row> {
    (
        0i64..6,
        proptest::option::of(-2i64..3),
        proptest::option::of("[ab]{0,2}"),
    )
}

fn arb_step() -> impl Strategy<Value = Step> {
    let id = 0i64..6;
    let k = proptest::option::of(-2i64..3);
    let v = proptest::option::of("[ab]{0,2}");
    let v2 = proptest::option::of("[ab]{0,2}");
    prop_oneof![
        (id.clone(), k.clone(), v).prop_map(|(i, k, v)| Step::Insert(i, k, v)),
        (id.clone(), k.clone()).prop_map(|(i, k)| Step::SetK(i, k)),
        (id.clone(), id.clone()).prop_map(|(from, to)| Step::MoveId(from, to)),
        (id.clone(), v2.clone()).prop_map(|(i, v)| Step::SetV(i, v)),
        (id.clone(), id.clone()).prop_map(|(from, to)| Step::MoveAndTag(from, to)),
        id.prop_map(Step::DeleteId),
        (-2i64..3).prop_map(Step::DeleteKBelow),
        (-2i64..3).prop_map(Step::DeleteNotKAtLeast),
        (-2i64..3).prop_map(Step::ShiftId),
        (-2i64..3, v2).prop_map(|(bound, v)| Step::SetVBelow(bound, v)),
        (arb_row(), arb_row()).prop_map(|(a, b)| Step::InsertPair(a, b)),
        (any::<bool>(), 0u8..8)
            .prop_map(|(descending, limit)| Step::SelectTop { descending, limit }),
    ]
}

fn sql_int(value: Option<i64>) -> String {
    value.map_or_else(|| "NULL".to_owned(), |v| v.to_string())
}

fn sql_text(value: &Option<String>) -> String {
    value
        .as_ref()
        .map_or_else(|| "NULL".to_owned(), |v| format!("'{v}'"))
}

fn value_int(value: Option<i64>) -> Value {
    value.map_or(Value::Null, Value::Integer)
}

fn value_text(value: &Option<String>) -> Value {
    value.clone().map_or(Value::Null, Value::Text)
}

fn row_of(id: i64, entry: &(Option<i64>, Option<String>)) -> Vec<Value> {
    vec![Value::Integer(id), value_int(entry.0), value_text(&entry.1)]
}

/// Runs one statement in its own transaction and commits, whether the statement succeeded or not.
/// A refused statement must leave nothing behind, so committing it here lets the table check
/// after the step see any write that a failed statement left.
fn run(tree: &mut BTree<SimVfs>, sql: &str) -> Result<Output, ExecError> {
    let txn = tree.begin().unwrap();
    let statement = parse(sql).unwrap().remove(0);
    let result = execute(tree, txn, &statement);
    tree.commit(txn).unwrap();
    result
}

fn table_rows(tree: &mut BTree<SimVfs>) -> Vec<Vec<Value>> {
    match run(tree, "SELECT id, k, v FROM t").unwrap() {
        Output::Rows(set) => set.rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

/// The model's answer to `SELECT id, k, v FROM t ORDER BY k [DESC] LIMIT n`. NULL sorts first in
/// ascending order and last in descending order. Ties keep primary key order.
fn model_top(model: &Model, descending: bool, limit: usize) -> Vec<Vec<Value>> {
    let mut entries: Vec<(i64, Option<i64>, Option<String>)> = model
        .iter()
        .map(|(&id, (k, v))| (id, *k, v.clone()))
        .collect();
    if descending {
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    } else {
        entries.sort_by_key(|entry| entry.1);
    }
    entries
        .into_iter()
        .take(limit)
        .map(|(id, k, v)| row_of(id, &(k, v)))
        .collect()
}

/// Whether the model holds a row with this non-NULL unique value other than `except_id`.
fn unique_taken(model: &Model, v: &Option<String>, except_id: Option<i64>) -> bool {
    v.is_some()
        && model
            .iter()
            .any(|(&id, (_, other))| other == v && Some(id) != except_id)
}

fn apply(model: &mut Model, step: &Step) -> Result<Output, ()> {
    match step {
        Step::Insert(id, k, v) => {
            if model.contains_key(id) || unique_taken(model, v, None) {
                return Err(());
            }
            model.insert(*id, (*k, v.clone()));
            Ok(Output::Affected(1))
        }
        Step::SetK(id, k) => match model.get_mut(id) {
            Some(entry) => {
                entry.0 = *k;
                Ok(Output::Affected(1))
            }
            None => Ok(Output::Affected(0)),
        },
        Step::MoveId(from, to) => {
            if !model.contains_key(from) {
                return Ok(Output::Affected(0));
            }
            if from != to && model.contains_key(to) {
                return Err(());
            }
            if from != to {
                let entry = model.remove(from).unwrap();
                model.insert(*to, entry);
            }
            Ok(Output::Affected(1))
        }
        Step::DeleteId(id) => {
            let removed = model.remove(id).is_some();
            Ok(Output::Affected(u64::from(removed)))
        }
        // NOT (k >= bound) is TRUE exactly when k < bound, and NULL keeps the row.
        Step::DeleteKBelow(bound) | Step::DeleteNotKAtLeast(bound) => {
            let doomed: Vec<i64> = model
                .iter()
                .filter(|(_, (k, _))| k.is_some_and(|k| k < *bound))
                .map(|(&id, _)| id)
                .collect();
            for id in &doomed {
                model.remove(id);
            }
            Ok(Output::Affected(doomed.len() as u64))
        }
        Step::SetV(id, v) => {
            if !model.contains_key(id) {
                return Ok(Output::Affected(0));
            }
            if unique_taken(model, v, Some(*id)) {
                return Err(());
            }
            if let Some(entry) = model.get_mut(id) {
                entry.1 = v.clone();
            }
            Ok(Output::Affected(1))
        }
        // SET id = to, k = id reads the old id, so k gets `from`.
        Step::MoveAndTag(from, to) => {
            if !model.contains_key(from) {
                return Ok(Output::Affected(0));
            }
            if from != to && model.contains_key(to) {
                return Err(());
            }
            if let Some((_, v)) = model.remove(from) {
                model.insert(*to, (Some(*from), v));
            }
            Ok(Output::Affected(1))
        }
        // Every key moves by the same delta, so the final keys are distinct. The statement always
        // succeeds, and the shift can go either way.
        Step::ShiftId(delta) => {
            let shifted: Model = model
                .iter()
                .map(|(&id, entry)| (id + delta, entry.clone()))
                .collect();
            let affected = shifted.len() as u64;
            *model = shifted;
            Ok(Output::Affected(affected))
        }
        // Every matched row gets the same v. Two matched rows with a value duplicate each other in
        // the final state, and one matched row with a value must not meet another row with it.
        Step::SetVBelow(bound, v) => {
            let matched: Vec<i64> = model
                .iter()
                .filter(|(_, (k, _))| k.is_some_and(|k| k < *bound))
                .map(|(&id, _)| id)
                .collect();
            if matched.is_empty() {
                return Ok(Output::Affected(0));
            }
            if v.is_some() && (matched.len() > 1 || unique_taken(model, v, Some(matched[0]))) {
                return Err(());
            }
            for id in &matched {
                if let Some(entry) = model.get_mut(id) {
                    entry.1 = v.clone();
                }
            }
            Ok(Output::Affected(matched.len() as u64))
        }
        // Both rows are checked against the table as it is before the statement, and against each
        // other. Either one clashing refuses the whole statement.
        Step::InsertPair(a, b) => {
            let clash = a.0 == b.0
                || model.contains_key(&a.0)
                || model.contains_key(&b.0)
                || unique_taken(model, &a.2, None)
                || unique_taken(model, &b.2, None)
                || (a.2.is_some() && a.2 == b.2);
            if clash {
                return Err(());
            }
            model.insert(a.0, (a.1, a.2.clone()));
            model.insert(b.0, (b.1, b.2.clone()));
            Ok(Output::Affected(2))
        }
        Step::SelectTop { .. } => Ok(Output::Ddl),
    }
}

fn sql_for(step: &Step) -> String {
    match step {
        Step::Insert(id, k, v) => format!(
            "INSERT INTO t VALUES ({id}, {}, {})",
            sql_int(*k),
            sql_text(v)
        ),
        Step::SetK(id, k) => format!("UPDATE t SET k = {} WHERE id = {id}", sql_int(*k)),
        Step::MoveId(from, to) => format!("UPDATE t SET id = {to} WHERE id = {from}"),
        Step::DeleteId(id) => format!("DELETE FROM t WHERE id = {id}"),
        Step::DeleteKBelow(bound) => format!("DELETE FROM t WHERE k < {bound}"),
        Step::DeleteNotKAtLeast(bound) => format!("DELETE FROM t WHERE NOT (k >= {bound})"),
        Step::SetV(id, v) => format!("UPDATE t SET v = {} WHERE id = {id}", sql_text(v)),
        Step::MoveAndTag(from, to) => {
            format!("UPDATE t SET id = {to}, k = id WHERE id = {from}")
        }
        Step::ShiftId(delta) => {
            if *delta < 0 {
                format!("UPDATE t SET id = id - {}", -delta)
            } else {
                format!("UPDATE t SET id = id + {delta}")
            }
        }
        Step::SetVBelow(bound, v) => format!("UPDATE t SET v = {} WHERE k < {bound}", sql_text(v)),
        Step::InsertPair(a, b) => format!(
            "INSERT INTO t VALUES ({}, {}, {}), ({}, {}, {})",
            a.0,
            sql_int(a.1),
            sql_text(&a.2),
            b.0,
            sql_int(b.1),
            sql_text(&b.2)
        ),
        Step::SelectTop { descending, limit } => format!(
            "SELECT id, k, v FROM t ORDER BY k{} LIMIT {limit}",
            if *descending { " DESC" } else { "" }
        ),
    }
}

fn setup() -> (SimVfs, BTree<SimVfs>) {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, "db", 4096, 16).unwrap();
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, v TEXT)",
        "CREATE INDEX by_k ON t (k)",
        "CREATE UNIQUE INDEX by_v ON t (v)",
    ] {
        run(&mut tree, sql).unwrap();
    }
    (vfs, tree)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn executor_matches_the_model_after_every_step(
        steps in proptest::collection::vec(arb_step(), 1..40)
    ) {
        let (_vfs, mut tree) = setup();
        let mut model = Model::new();
        for step in &steps {
            let sql = sql_for(step);
            let expected = apply(&mut model, step);
            let got = run(&mut tree, &sql);

            match (&expected, &got) {
                (Err(()), Err(_)) => {}
                (Ok(Output::Ddl), Ok(Output::Rows(set))) => {
                    if let Step::SelectTop { descending, limit } = step {
                        let want = model_top(&model, *descending, usize::from(*limit));
                        prop_assert_eq!(&set.rows, &want, "after {:?}", steps);
                    }
                }
                (Ok(want), Ok(got)) => {
                    prop_assert_eq!(got, want, "`{}` after {:?}", sql, steps);
                }
                _ => prop_assert!(false, "`{sql}`: model {expected:?}, executor {got:?}"),
            }

            let rows = table_rows(&mut tree);
            let want: Vec<Vec<Value>> = model.iter().map(|(&id, entry)| row_of(id, entry)).collect();
            prop_assert_eq!(rows, want, "table after `{}` in {:?}", sql, steps);
        }
    }
}
