//! Model tests for joins. Random rows (with NULLs) go into three tables, and each join is checked
//! against a naive nested-loop reference built here over the same rows. Rows are compared as
//! sorted lists, so the check does not depend on the executor's row order.

mod common;

use std::collections::BTreeMap;

use common::run::query;
use proptest::prelude::*;
use roomdb_sql::Value;

/// One table: id to (k, v).
type Rows = BTreeMap<i64, (Option<i64>, Option<i64>)>;

/// A row of a model result: one value per output column.
type Out = Vec<Option<i64>>;

fn arb_rows() -> impl Strategy<Value = Rows> {
    prop::collection::btree_map(
        0i64..8,
        (
            proptest::option::of(-1i64..3),
            proptest::option::of(-3i64..4),
        ),
        0..7,
    )
}

fn literal(value: Option<i64>) -> String {
    value.map_or_else(|| "NULL".to_owned(), |value| value.to_string())
}

fn setup(tables: &[(&str, &Rows)]) -> String {
    let mut statements = Vec::new();
    for (name, rows) in tables {
        statements.push(format!(
            "CREATE TABLE {name} (id INTEGER PRIMARY KEY, k INTEGER, v INTEGER)"
        ));
        if !rows.is_empty() {
            let values: Vec<String> = rows
                .iter()
                .map(|(id, (k, v))| format!("({id}, {}, {})", literal(*k), literal(*v)))
                .collect();
            statements.push(format!("INSERT INTO {name} VALUES {}", values.join(", ")));
        }
    }
    statements.join("; ")
}

/// The executor's rows as model rows, sorted.
fn run(script: &str) -> Vec<Out> {
    let mut rows: Vec<Out> = query(script)
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|value| match value {
                    Value::Null => None,
                    Value::Integer(value) => Some(value),
                    other => panic!("unexpected value {other:?}"),
                })
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

/// A row of a table in the model, as (id, k, v), or all NULL for a padded row.
type Full = [Option<i64>; 3];

fn full(rows: &Rows) -> Vec<Full> {
    rows.iter()
        .map(|(id, (k, v))| [Some(*id), *k, *v])
        .collect()
}

/// SQL `=` on nullable integers: only two non-NULL equal values match.
fn equal(a: Option<i64>, b: Option<i64>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a == b)
}

/// SQL `<` on nullable integers.
fn less(a: Option<i64>, b: Option<i64>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a < b)
}

/// The naive join: every left row paired with every right row whose `on` holds. With `left`, a
/// left row with no match is kept once, with an all-NULL right row.
fn join<L: Clone>(
    lefts: &[L],
    rights: &[Full],
    left: bool,
    on: impl Fn(&L, &Full) -> bool,
) -> Vec<(L, Full)> {
    let mut out = Vec::new();
    for l in lefts {
        let mut matched = false;
        for r in rights {
            if on(l, r) {
                matched = true;
                out.push((l.clone(), *r));
            }
        }
        if !matched && left {
            out.push((l.clone(), [None; 3]));
        }
    }
    out
}

fn kind(left: bool) -> &'static str {
    if left { "LEFT JOIN" } else { "JOIN" }
}

proptest! {
    #[test]
    fn two_way_equi_join_matches_the_model(a in arb_rows(), b in arb_rows(), left in any::<bool>()) {
        let script = format!(
            "{}; SELECT a.id, a.v, b.id, b.v FROM a {} b ON a.k = b.k",
            setup(&[("a", &a), ("b", &b)]),
            kind(left),
        );
        let mut expected: Vec<Out> = join(&full(&a), &full(&b), left, |l, r| equal(l[1], r[1]))
            .into_iter()
            .map(|(l, r)| vec![l[0], l[2], r[0], r[2]])
            .collect();
        expected.sort();
        prop_assert_eq!(run(&script), expected);
    }

    #[test]
    fn non_equi_join_with_where_matches_the_model(a in arb_rows(), b in arb_rows(), left in any::<bool>()) {
        // The WHERE runs after the join, so on a LEFT join it can drop a padded row.
        let script = format!(
            "{}; SELECT a.id, b.id FROM a {} b ON a.k < b.v WHERE b.k IS NULL OR b.k <> 0",
            setup(&[("a", &a), ("b", &b)]),
            kind(left),
        );
        let mut expected: Vec<Out> = join(&full(&a), &full(&b), left, |l, r| less(l[1], r[2]))
            .into_iter()
            .filter(|(_, r)| r[1].is_none_or(|k| k != 0))
            .map(|(l, r)| vec![l[0], r[0]])
            .collect();
        expected.sort();
        prop_assert_eq!(run(&script), expected);
    }

    #[test]
    fn three_way_join_matches_the_model(
        a in arb_rows(),
        b in arb_rows(),
        c in arb_rows(),
        first_left in any::<bool>(),
        second_left in any::<bool>(),
    ) {
        // The second ON reads the base table and the first joined table.
        let script = format!(
            "{}; SELECT a.id, b.id, c.id, c.v FROM a {} b ON b.k = a.k {} c ON c.k = b.v OR c.v = a.v",
            setup(&[("a", &a), ("b", &b), ("c", &c)]),
            kind(first_left),
            kind(second_left),
        );
        let ab = join(&full(&a), &full(&b), first_left, |l, r| equal(r[1], l[1]));
        let mut expected: Vec<Out> = join(&ab, &full(&c), second_left, |(l, m), r| {
            equal(r[1], m[2]) || equal(r[2], l[2])
        })
        .into_iter()
        .map(|((l, m), r)| vec![l[0], m[0], r[0], r[2]])
        .collect();
        expected.sort();
        prop_assert_eq!(run(&script), expected);
    }

    #[test]
    fn grouped_left_join_matches_the_model(a in arb_rows(), b in arb_rows()) {
        let script = format!(
            "{}; SELECT a.k, COUNT(*), COUNT(b.id), SUM(b.v) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k",
            setup(&[("a", &a), ("b", &b)]),
        );
        let mut groups: BTreeMap<Option<i64>, (i64, i64, Option<i64>)> = BTreeMap::new();
        for (l, r) in join(&full(&a), &full(&b), true, |l, r| equal(l[1], r[1])) {
            let group = groups.entry(l[1]).or_insert((0, 0, None));
            group.0 += 1;
            if r[0].is_some() {
                group.1 += 1;
            }
            if let Some(v) = r[2] {
                group.2 = Some(group.2.unwrap_or(0) + v);
            }
        }
        let mut expected: Vec<Out> = groups
            .into_iter()
            .map(|(k, (count, count_b, sum))| vec![k, Some(count), Some(count_b), sum])
            .collect();
        expected.sort();
        prop_assert_eq!(run(&script), expected);
    }
}
