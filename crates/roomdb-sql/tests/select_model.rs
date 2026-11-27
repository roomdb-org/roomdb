//! Model tests for the grouped and DISTINCT paths. Random rows (with NULLs) go into one table, and
//! each query is checked against a model built with a BTreeMap or a BTreeSet over the same rows. The
//! model orders NULL first, as the key order does, so the expected rows come out in the same order.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::run::{int, query};
use proptest::prelude::*;
use roomdb_sql::Value;

type Rows = BTreeMap<i64, (Option<i64>, Option<i64>)>;

/// One group of the model: the counts and the aggregates over v.
#[derive(Debug, Default)]
struct Group {
    count: i64,
    count_v: i64,
    sum: Option<i64>,
    min: Option<i64>,
    max: Option<i64>,
}

fn arb_rows() -> impl Strategy<Value = Rows> {
    prop::collection::btree_map(
        0i64..12,
        (
            proptest::option::of(-2i64..3),
            proptest::option::of(-5i64..6),
        ),
        0..16,
    )
}

fn literal(value: Option<i64>) -> String {
    value.map_or_else(|| "NULL".to_owned(), |value| value.to_string())
}

fn sql_value(value: Option<i64>) -> Value {
    value.map_or(Value::Null, Value::Integer)
}

/// The statements that create the table and insert the rows, in id order.
fn setup(rows: &Rows) -> String {
    let mut statements =
        vec!["CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, v INTEGER)".to_owned()];
    if !rows.is_empty() {
        let values: Vec<String> = rows
            .iter()
            .map(|(id, (k, v))| format!("({id}, {}, {})", literal(*k), literal(*v)))
            .collect();
        statements.push(format!("INSERT INTO t VALUES {}", values.join(", ")));
    }
    statements.join("; ")
}

fn groups(rows: &Rows) -> BTreeMap<Option<i64>, Group> {
    let mut groups: BTreeMap<Option<i64>, Group> = BTreeMap::new();
    for (k, v) in rows.values() {
        let group = groups.entry(*k).or_default();
        group.count += 1;
        if let Some(v) = v {
            group.count_v += 1;
            group.sum = Some(group.sum.unwrap_or(0) + v);
            group.min = Some(group.min.map_or(*v, |min| min.min(*v)));
            group.max = Some(group.max.map_or(*v, |max| max.max(*v)));
        }
    }
    groups
}

fn group_row(key: Option<i64>, group: &Group) -> Vec<Value> {
    vec![
        sql_value(key),
        int(group.count),
        int(group.count_v),
        sql_value(group.sum),
        sql_value(group.min),
        sql_value(group.max),
    ]
}

proptest! {
    #[test]
    fn grouped_counts_and_sums_match_a_btreemap_model(rows in arb_rows()) {
        let expected: Vec<Vec<Value>> = groups(&rows)
            .iter()
            .map(|(key, group)| group_row(*key, group))
            .collect();
        let got = query(&format!(
            "{}; SELECT k, COUNT(*), COUNT(v), SUM(v), MIN(v), MAX(v) FROM t GROUP BY k",
            setup(&rows)
        ));
        prop_assert_eq!(got, expected);
    }

    #[test]
    fn having_keeps_the_groups_the_model_keeps(rows in arb_rows(), minimum in 0i64..4) {
        let expected: Vec<Vec<Value>> = groups(&rows)
            .iter()
            .filter(|(_, group)| group.count > minimum)
            .map(|(key, group)| vec![sql_value(*key), int(group.count)])
            .collect();
        let got = query(&format!(
            "{}; SELECT k, COUNT(*) FROM t GROUP BY k HAVING COUNT(*) > {minimum}",
            setup(&rows)
        ));
        prop_assert_eq!(got, expected);
    }

    #[test]
    fn distinct_keeps_the_first_row_of_each_value_in_key_order(rows in arb_rows()) {
        // The rows are inserted in id order, and each (k, v) pair is kept at its first id.
        let mut seen = BTreeSet::new();
        let mut expected = Vec::new();
        for (k, v) in rows.values() {
            if seen.insert((*k, *v)) {
                expected.push(vec![sql_value(*k), sql_value(*v)]);
            }
        }
        let got = query(&format!("{}; SELECT DISTINCT k, v FROM t", setup(&rows)));
        prop_assert_eq!(got, expected);
    }

    #[test]
    fn distinct_order_by_then_offset_and_limit_match_a_set_model(
        rows in arb_rows(),
        descending in any::<bool>(),
        offset in 0usize..5,
        limit in 0usize..5,
    ) {
        let keys: BTreeSet<Option<i64>> = rows.values().map(|(k, _)| *k).collect();
        let mut ordered: Vec<Option<i64>> = keys.into_iter().collect();
        if descending {
            ordered.reverse();
        }
        let expected: Vec<Vec<Value>> = ordered
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|key| vec![sql_value(key)])
            .collect();
        let direction = if descending { "DESC" } else { "ASC" };
        let got = query(&format!(
            "{}; SELECT DISTINCT k FROM t ORDER BY k {direction} LIMIT {limit} OFFSET {offset}",
            setup(&rows)
        ));
        prop_assert_eq!(got, expected);
    }
}
