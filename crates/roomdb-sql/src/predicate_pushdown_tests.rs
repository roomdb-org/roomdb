//! Predicate pushdown and constant folding through `execute_with`: where each conjunct is pushed, the
//! refusals (LEFT JOIN padding, a left-side ON conjunct, a predicate that can fail), and a model test
//! that the optimized executor gives the same rows, or the same error, as the unoptimized one.

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;
use roomdb_sim::SimVfs;
use roomdb_storage::BTree;

use crate::execute::execute_with;
use crate::output::Output;
use crate::table_reads::TableReads;
use crate::value::Value;

/// `a`, `b` and `c`, each `(id, x, y)`: the primary key, then two nullable INTEGER columns.
type Rows = Vec<(i64, Option<i64>, Option<i64>)>;

fn literal(value: Option<i64>) -> String {
    value.map_or_else(|| "NULL".to_owned(), |value| value.to_string())
}

/// A database with tables `a`, `b` and `c`, each with an index on `x`, holding the given rows.
fn load(a: &Rows, b: &Rows, c: &Rows) -> (SimVfs, BTree<SimVfs>) {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, "db", 4096, 64).unwrap();
    let mut script = String::new();
    for (name, rows) in [("a", a), ("b", b), ("c", c)] {
        script.push_str(&format!(
            "CREATE TABLE {name} (id INTEGER PRIMARY KEY, x INTEGER, y INTEGER); \
             CREATE INDEX {name}_x ON {name} (x); "
        ));
        if !rows.is_empty() {
            let values: Vec<String> = rows
                .iter()
                .map(|(id, x, y)| format!("({id}, {}, {})", literal(*x), literal(*y)))
                .collect();
            script.push_str(&format!(
                "INSERT INTO {name} VALUES {}; ",
                values.join(", ")
            ));
        }
    }
    let txn = tree.begin().unwrap();
    for statement in crate::parse(&script).unwrap() {
        execute_with(&mut tree, txn, &statement, &mut TableReads::new())
            .unwrap_or_else(|e| panic!("setup {statement:?}: {e:?}"));
    }
    tree.commit(txn).unwrap();
    (vfs, tree)
}

/// Runs `sql` in a transaction that is rolled back, with `reads`. The rows, or the error as text.
fn outcome(
    tree: &mut BTree<SimVfs>,
    sql: &str,
    reads: &mut TableReads,
) -> Result<Vec<Vec<Value>>, String> {
    let statement = crate::parse(sql).unwrap().remove(0);
    let txn = tree.begin().unwrap();
    let result = execute_with(tree, txn, &statement, reads);
    tree.rollback(txn).unwrap();
    match result {
        Ok(Output::Rows(rows)) => Ok(rows.rows),
        Ok(other) => panic!("{sql}: expected rows, got {other:?}"),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// The `(before, after)` counts of each pushed filter that ran on `table`.
fn pushed_on(reads: &TableReads, table: &str) -> Vec<(usize, usize)> {
    reads
        .pushed()
        .iter()
        .filter(|(name, _, _)| name == table)
        .map(|(_, before, after)| (*before, *after))
        .collect()
}

/// Runs `sql` with the optimized reads and returns the rows and the reads, after checking that the
/// unoptimized executor gives the same rows.
fn optimized(tree: &mut BTree<SimVfs>, sql: &str) -> (Vec<Vec<Value>>, TableReads) {
    let mut reads = TableReads::new();
    let rows = outcome(tree, sql, &mut reads).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let plain = outcome(tree, sql, &mut TableReads::unoptimized()).unwrap();
    assert_eq!(rows, plain, "{sql}");
    (rows, reads)
}

/// `a`, `b` and `c` for the targeted tests. `b.x` is the id of an `a` row and `c.x` the id of a `b`
/// row. `b.y` is a tag, 100 to 500, and `a.y` is 10 to 50.
fn fixture() -> (SimVfs, BTree<SimVfs>) {
    load(
        &vec![
            (1, Some(5), Some(10)),
            (2, Some(0), Some(20)),
            (3, None, Some(30)),
            (4, Some(3), Some(40)),
            (5, Some(3), Some(50)),
        ],
        &vec![
            (1, Some(1), Some(100)),
            (2, Some(2), Some(200)),
            (3, Some(2), Some(300)),
            (4, Some(4), Some(400)),
            (5, Some(9), Some(500)),
        ],
        &vec![
            (1, Some(1), Some(7)),
            (2, Some(4), Some(8)),
            (3, Some(4), Some(9)),
        ],
    )
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

#[test]
fn an_inner_join_pushes_a_where_conjunct_into_the_joined_table() {
    let (_vfs, mut tree) = fixture();
    let (rows, reads) = optimized(
        &mut tree,
        "SELECT a.id, b.id FROM a JOIN b ON b.x = a.id WHERE b.y <> 200",
    );
    // b.y <> 200 keeps four of the five b rows before the join.
    assert_eq!(pushed_on(&reads, "b"), vec![(5, 4)]);
    assert_eq!(
        rows,
        vec![
            vec![int(1), int(1)],
            vec![int(2), int(3)],
            vec![int(4), int(4)]
        ]
    );
}

#[test]
fn a_left_join_does_not_push_a_where_conjunct_into_the_padded_relation() {
    let (_vfs, mut tree) = fixture();
    // `b.id IS NULL` keeps the a rows that match no b. Pushing it into b's read would pad rows that
    // the query drops, so b's read keeps every row.
    let (rows, reads) = optimized(
        &mut tree,
        "SELECT a.id FROM a LEFT JOIN b ON b.x = a.id WHERE b.id IS NULL ORDER BY a.id",
    );
    assert_eq!(pushed_on(&reads, "b"), vec![(5, 5)]);
    assert_eq!(rows, vec![vec![int(3)], vec![int(5)]]);
}

#[test]
fn a_left_join_pushes_its_own_on_conjunct_into_the_right_table() {
    let (_vfs, mut tree) = fixture();
    let (rows, reads) = optimized(
        &mut tree,
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.x = a.id AND b.y <> 200",
    );
    assert_eq!(pushed_on(&reads, "b"), vec![(5, 4)]);
    // a2 keeps only b3, and a3 and a5 are padded as before.
    assert_eq!(
        rows,
        vec![
            vec![int(1), int(1)],
            vec![int(2), int(3)],
            vec![int(3), Value::Null],
            vec![int(4), int(4)],
            vec![int(5), Value::Null],
        ]
    );
}

#[test]
fn a_left_join_does_not_push_an_on_conjunct_on_the_left_side() {
    let (_vfs, mut tree) = fixture();
    // a3 matches no b, so it is padded. Pushing `a.y <> 30` into a's read would drop it.
    let (rows, reads) = optimized(
        &mut tree,
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.x = a.id AND a.y <> 30 ORDER BY a.id, b.id",
    );
    assert_eq!(pushed_on(&reads, "a"), vec![(5, 5)]);
    assert!(rows.contains(&vec![int(3), Value::Null]), "{rows:?}");
}

#[test]
fn a_later_join_on_conjunct_is_not_pushed_into_an_earlier_left_table() {
    let (_vfs, mut tree) = fixture();
    // The ON of c refers to b, which the LEFT JOIN of b pads. Pushing `b.y <> 200` into b's read
    // would change which b rows pad, so b keeps every row.
    let (_rows, reads) = optimized(
        &mut tree,
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.x = a.id \
         LEFT JOIN c ON c.x = b.id AND b.y <> 200",
    );
    assert_eq!(pushed_on(&reads, "b"), vec![(5, 5)]);
}

#[test]
fn an_inner_join_pushes_an_on_conjunct_on_an_earlier_relation() {
    let (_vfs, mut tree) = fixture();
    let (rows, reads) = optimized(
        &mut tree,
        "SELECT a.id, b.id FROM a JOIN b ON b.x = a.id AND a.y <> 30",
    );
    assert_eq!(pushed_on(&reads, "a"), vec![(5, 4)]);
    assert!(!rows.iter().any(|row| row[0] == int(3)));
}

#[test]
fn a_predicate_that_can_fail_disables_pushdown() {
    let (_vfs, mut tree) = fixture();
    // a.y / 2 can never fail, but the division is not known to be total, so nothing is pushed.
    let (_rows, reads) = optimized(
        &mut tree,
        "SELECT a.id, b.id FROM a JOIN b ON b.x = a.id WHERE b.y <> 200 AND a.y / 2 > 0",
    );
    assert_eq!(pushed_on(&reads, "b"), vec![(5, 5)]);
}

#[test]
fn an_error_that_a_pushed_filter_would_hide_is_still_raised() {
    let (_vfs, mut tree) = fixture();
    // a2 has x = 0, so `a.y / a.x` fails on every row that a2 joins. The b rows of a2 all fail
    // `b.y = 999`, so a pushed filter would remove them and hide the error. The old executor raises
    // it, and so must the new one.
    let sql = "SELECT a.id, b.id FROM a JOIN b ON b.x = a.id WHERE b.y = 999 AND a.y / a.x = 1";
    let mut reads = TableReads::new();
    let optimized_error = outcome(&mut tree, sql, &mut reads).unwrap_err();
    let plain_error = outcome(&mut tree, sql, &mut TableReads::unoptimized()).unwrap_err();
    assert_eq!(optimized_error, plain_error);
    assert!(
        optimized_error.contains("DivisionByZero"),
        "{optimized_error}"
    );
    assert_eq!(pushed_on(&reads, "b"), vec![(5, 5)]);
}

#[test]
fn a_folded_constant_can_be_pushed() {
    let (_vfs, mut tree) = fixture();
    // 100 + 100 folds to 200 before the statement runs, so the filter is pushed like `b.y <> 200`.
    let (rows, reads) = optimized(
        &mut tree,
        "SELECT a.id, b.id FROM a JOIN b ON b.x = a.id WHERE b.y <> 100 + 100",
    );
    assert_eq!(pushed_on(&reads, "b"), vec![(5, 4)]);
    assert_eq!(rows.len(), 3);
}

#[test]
fn a_run_time_error_in_a_constant_is_not_folded_and_still_fails() {
    let (_vfs, mut tree) = fixture();
    let sql = "SELECT a.id, b.id FROM a JOIN b ON b.x = a.id WHERE b.y <> 1 / 0";
    let mut reads = TableReads::new();
    let error = outcome(&mut tree, sql, &mut reads).unwrap_err();
    assert_eq!(
        error,
        outcome(&mut tree, sql, &mut TableReads::unoptimized()).unwrap_err()
    );
    assert!(error.contains("DivisionByZero"), "{error}");
    // The gate refused, so the b read is unchanged.
    assert_eq!(pushed_on(&reads, "b"), vec![(5, 5)]);
}

/// A value over the relations `rels` (0 is a, 1 is b, 2 is c), as SQL. A total value cannot fail:
/// it is a column, a literal that folds to a value, or NULL, with no arithmetic on a column. Half
/// the queries use total values, so that pushdown is exercised, and the rest can fail.
fn arb_value(rels: Vec<usize>, total: bool) -> BoxedStrategy<String> {
    let column = (prop::sample::select(rels), prop_oneof!["x", "y", "id"])
        .prop_map(|(relation, column)| format!("{}.{column}", ["a", "b", "c"][relation]));
    if total {
        return prop_oneof![
            3 => column,
            2 => (-2i64..4).prop_map(|i| i.to_string()),
            1 => Just("NULL".to_owned()),
            1 => Just("(1 + 2)".to_owned()),
            1 => Just("CAST('7' AS INTEGER)".to_owned()),
        ]
        .boxed();
    }
    let literal = prop_oneof![
        (-2i64..4).prop_map(|i| i.to_string()),
        Just("NULL".to_owned()),
        Just("(1 + 2)".to_owned()),
        Just("(1 / 0)".to_owned()),
        Just("(9223372036854775807 + 1)".to_owned()),
        Just("CAST('7' AS INTEGER)".to_owned()),
        Just("CAST('x' AS INTEGER)".to_owned()),
    ];
    prop_oneof![
        4 => column,
        3 => literal,
    ]
    .prop_recursive(2, 12, 2, |inner| {
        prop_oneof![
            (inner.clone(), inner.clone()).prop_map(|(l, r)| format!("({l} + {r})")),
            (inner.clone(), inner).prop_map(|(l, r)| format!("({l} / {r})")),
        ]
    })
    .boxed()
}

fn arb_predicate(rels: Vec<usize>, total: bool) -> BoxedStrategy<String> {
    let atom = prop_oneof![
        (
            arb_value(rels.clone(), total),
            prop_oneof!["=", "<>", "<", "<=", ">", ">="],
            arb_value(rels.clone(), total),
        )
            .prop_map(|(l, op, r)| format!("({l} {op} {r})")),
        (arb_value(rels.clone(), total), any::<bool>())
            .prop_map(|(v, negated)| format!("({v} IS {}NULL)", if negated { "NOT " } else { "" })),
        (
            arb_value(rels.clone(), total),
            arb_value(rels.clone(), total),
            arb_value(rels, total)
        )
            .prop_map(|(v, a, b)| format!("({v} IN ({a}, {b}))")),
    ];
    atom.prop_recursive(2, 12, 2, |inner| {
        prop_oneof![
            inner.clone().prop_map(|p| format!("(NOT {p})")),
            (inner.clone(), inner.clone()).prop_map(|(l, r)| format!("({l} AND {r})")),
            (inner.clone(), inner).prop_map(|(l, r)| format!("({l} OR {r})")),
        ]
    })
    .boxed()
}

/// One conjunct: usually over one relation, sometimes over several, all within `max` (the highest
/// relation an ON may name, or 2 for WHERE).
fn arb_conjunct(max: usize, total: bool) -> BoxedStrategy<String> {
    let all: Vec<usize> = (0..=max).collect();
    prop_oneof![
        3 => (prop::sample::select(all.clone()))
            .prop_flat_map(move |r| arb_predicate(vec![r], total)),
        1 => arb_predicate(all, total),
    ]
    .boxed()
}

fn arb_rows() -> impl Strategy<Value = Rows> {
    prop::collection::btree_map(
        0i64..6,
        (
            proptest::option::of(-1i64..4),
            proptest::option::of(-1i64..4),
        ),
        0..6,
    )
    .prop_map(|rows| rows.into_iter().map(|(id, (x, y))| (id, x, y)).collect())
}

fn arb_join() -> impl Strategy<Value = &'static str> {
    prop_oneof![Just("JOIN"), Just("LEFT JOIN")]
}

fn arb_query() -> impl Strategy<Value = String> {
    any::<bool>().prop_flat_map(|total| {
        (
            arb_join(),
            prop::collection::vec(arb_conjunct(1, total), 0..=2),
            arb_join(),
            prop::collection::vec(arb_conjunct(2, total), 0..=2),
            prop::collection::vec(arb_conjunct(2, total), 0..=3),
            // An optional `x IS NULL` on one relation: the padded rows of a LEFT JOIN pass it, so it
            // is the shape that pushdown into a padded relation would get wrong.
            proptest::option::weighted(0.7, 0usize..3),
        )
            .prop_map(|(join1, on1, join2, on2, mut wher, null_test)| {
                // Each join starts with an equality on its keys, so rows really match, and then
                // has the random conjuncts. An ON with nothing else is still a valid condition.
                let mut on1 = on1;
                on1.insert(0, "b.x = a.id".to_owned());
                let mut on2 = on2;
                on2.insert(0, "c.x = b.id".to_owned());
                if let Some(relation) = null_test {
                    wher.push(format!("({}.x IS NULL)", ["a", "b", "c"][relation]));
                }
                let filter = if wher.is_empty() {
                    "TRUE".to_owned()
                } else {
                    wher.join(" AND ")
                };
                format!(
                    "SELECT a.id, b.id, c.id FROM a {join1} b ON {} {join2} c ON {} WHERE {filter}",
                    on1.join(" AND "),
                    on2.join(" AND "),
                )
            })
    })
}

/// The generator must reach pushdown, or the model test below proves nothing about it: a good share
/// of the generated queries must push a filter that removes rows.
#[test]
fn the_generated_queries_reach_pushdown() {
    let mut runner = TestRunner::deterministic();
    let rows = arb_rows();
    let query = arb_query();
    let mut pushing = 0;
    for _ in 0..200 {
        let a = rows.new_tree(&mut runner).unwrap().current();
        let b = rows.new_tree(&mut runner).unwrap().current();
        let c = rows.new_tree(&mut runner).unwrap().current();
        let sql = query.new_tree(&mut runner).unwrap().current();
        let (_vfs, mut tree) = load(&a, &b, &c);
        let mut reads = TableReads::new();
        let _ = outcome(&mut tree, &sql, &mut reads);
        if reads
            .pushed()
            .iter()
            .any(|(_, before, after)| after < before)
        {
            pushing += 1;
        }
    }
    assert!(
        pushing >= 40,
        "only {pushing} of 200 generated queries pushed a filter"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    /// For random tables (with NULLs, zeros and empty tables) and random INNER and LEFT joins with
    /// random conjuncts, the optimized executor gives the same rows in the same order, or the same
    /// error, as the unoptimized one. Failing constants, overflow, and CASTs that fail are among the
    /// predicates, so the errors are compared too.
    #[test]
    fn the_optimized_executor_matches_the_unoptimized_one(
        a in arb_rows(),
        b in arb_rows(),
        c in arb_rows(),
        sql in arb_query(),
    ) {
        let (_vfs, mut tree) = load(&a, &b, &c);
        let optimized = outcome(&mut tree, &sql, &mut TableReads::new());
        let plain = outcome(&mut tree, &sql, &mut TableReads::unoptimized());
        prop_assert_eq!(optimized, plain, "{}", sql);
    }
}
