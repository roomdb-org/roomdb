//! Binder tests: names are resolved against a catalog, and the supported subset is type-checked.

mod common;

use common::one;
use proptest::prelude::*;
use roomdb_sql::ast::{AggregateFunc, DataType, JoinKind, ReferentialAction};
use roomdb_sql::bound::BoundForeignKey;
use roomdb_sql::bound::{
    BoundConstraint, BoundExpr, BoundExprKind, BoundLimit, BoundOrderByItem, BoundStatement,
};
use roomdb_sql::{Column, Error, InMemoryCatalog, Index, Table, bind};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn column(name: &str, data_type: DataType, nullable: bool, primary_key: bool) -> Column {
    Column {
        name: name.to_owned(),
        data_type,
        nullable,
        primary_key,
        default: None,
    }
}

/// `users(id INTEGER PK, name TEXT, age INTEGER, active BOOLEAN, score REAL)` and
/// `orders(id INTEGER PK, user_id INTEGER, amount INTEGER, note TEXT)`, with one index.
fn catalog() -> InMemoryCatalog {
    let mut catalog = InMemoryCatalog::new();
    catalog.add_table(Table {
        name: "users".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("name", DataType::Text, true, false),
            column("age", DataType::Integer, true, false),
            column("active", DataType::Boolean, true, false),
            column("score", DataType::Real, true, false),
        ],
    });
    catalog.add_table(Table {
        name: "orders".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("user_id", DataType::Integer, true, false),
            column("amount", DataType::Integer, true, false),
            column("note", DataType::Text, true, false),
        ],
    });
    catalog.add_table(Table {
        name: "tags".to_owned(),
        columns: vec![column("label", DataType::Text, true, false)],
    });
    catalog.add_index(Index {
        name: "users_name".to_owned(),
        table: "users".to_owned(),
        columns: vec!["name".to_owned()],
        unique: false,
    });
    catalog
}

fn bind_sql(sql: &str) -> Result<BoundStatement, Error> {
    bind(&one(sql), &catalog())
}

fn bind_ok(sql: &str) -> BoundStatement {
    bind_sql(sql).unwrap_or_else(|e| panic!("`{sql}` should bind: {e}"))
}

fn bind_err(sql: &str) -> Error {
    match bind_sql(sql) {
        Ok(statement) => panic!("`{sql}` should fail to bind, got {statement:?}"),
        Err(e) => e,
    }
}

fn col_ref(relation: usize, column: usize, data_type: DataType) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Column { relation, column },
        data_type,
    }
}

fn select_of(statement: BoundStatement) -> roomdb_sql::bound::BoundSelect {
    match statement {
        BoundStatement::Select(select) => *select,
        other => panic!("expected a SELECT, got {other:?}"),
    }
}

fn unknown_column(table: Option<&str>, name: &str) -> Error {
    Error::UnknownColumn {
        table: table.map(str::to_owned),
        name: name.to_owned(),
    }
}

fn unknown_table(name: &str) -> Error {
    Error::UnknownTable {
        name: name.to_owned(),
    }
}

fn mismatch(context: &str, expected: &str, found: &str) -> Error {
    Error::TypeMismatch {
        context: context.to_owned(),
        expected: expected.to_owned(),
        found: found.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// SELECT: successful binds
// ---------------------------------------------------------------------------

#[test]
fn select_with_where_and_join_binds_each_column_to_its_relation() {
    let select = select_of(bind_ok(
        "SELECT u.name, o.amount FROM users AS u JOIN orders AS o ON o.user_id = u.id \
         WHERE u.age >= 18 AND o.amount > 0",
    ));
    let from = select.from.expect("FROM clause");
    assert_eq!(from.base.qualifier, "u");
    assert_eq!(from.base.table.name, "users");
    assert_eq!(from.joins.len(), 1);
    let join = &from.joins[0];
    assert_eq!(join.kind, JoinKind::Inner);
    assert_eq!(join.relation.qualifier, "o");
    assert_eq!(join.on.data_type, DataType::Boolean);

    assert_eq!(select.projection.len(), 2);
    assert_eq!(select.projection[0].expr, col_ref(0, 1, DataType::Text));
    assert_eq!(select.projection[1].expr, col_ref(1, 2, DataType::Integer));
    assert_eq!(select.filter.expect("WHERE").data_type, DataType::Boolean);
}

#[test]
fn join_on_clause_resolves_both_sides_to_their_relations() {
    let select = select_of(bind_ok(
        "SELECT 1 FROM users u JOIN orders o ON o.user_id = u.id",
    ));
    let on = &select.from.expect("FROM").joins[0].on;
    let BoundExprKind::Binary { left, right, .. } = &on.kind else {
        panic!("ON should be a comparison, got {on:?}");
    };
    assert_eq!(**left, col_ref(1, 1, DataType::Integer));
    assert_eq!(**right, col_ref(0, 0, DataType::Integer));
}

#[test]
fn left_join_binds_with_its_kind() {
    let select = select_of(bind_ok(
        "SELECT u.name, o.note FROM users u LEFT JOIN orders o ON o.user_id = u.id",
    ));
    assert_eq!(select.from.expect("FROM").joins[0].kind, JoinKind::Left);
}

#[test]
fn select_without_from_binds_literals() {
    let select = select_of(bind_ok("SELECT 1 + 2"));
    assert!(select.from.is_none());
    assert_eq!(select.projection[0].expr.data_type, DataType::Integer);
}

#[test]
fn wildcard_expands_to_every_column_in_order() {
    let select = select_of(bind_ok("SELECT * FROM users"));
    let exprs: Vec<BoundExpr> = select
        .projection
        .into_iter()
        .map(|item| item.expr)
        .collect();
    assert_eq!(
        exprs,
        vec![
            col_ref(0, 0, DataType::Integer),
            col_ref(0, 1, DataType::Text),
            col_ref(0, 2, DataType::Integer),
            col_ref(0, 3, DataType::Boolean),
            col_ref(0, 4, DataType::Real),
        ]
    );
}

#[test]
fn qualified_wildcard_expands_only_its_relation() {
    let select = select_of(bind_ok(
        "SELECT o.* FROM users u JOIN orders o ON u.id = o.user_id",
    ));
    let exprs: Vec<BoundExpr> = select
        .projection
        .into_iter()
        .map(|item| item.expr)
        .collect();
    assert_eq!(exprs.len(), 4);
    assert!(
        exprs
            .iter()
            .all(|expr| matches!(expr.kind, BoundExprKind::Column { relation: 1, .. }))
    );
}

#[test]
fn alias_is_kept_on_the_output_item() {
    let select = select_of(bind_ok("SELECT age * 2 AS doubled FROM users"));
    assert_eq!(select.projection[0].alias.as_deref(), Some("doubled"));
}

#[test]
fn self_join_with_aliases_is_allowed() {
    let select = select_of(bind_ok(
        "SELECT a.id, b.id FROM users a JOIN users b ON a.id = b.id",
    ));
    assert_eq!(select.projection[0].expr, col_ref(0, 0, DataType::Integer));
    assert_eq!(select.projection[1].expr, col_ref(1, 0, DataType::Integer));
}

#[test]
fn unqualified_column_found_in_only_one_relation_resolves() {
    let select = select_of(bind_ok(
        "SELECT amount FROM users JOIN orders ON users.id = orders.user_id",
    ));
    assert_eq!(select.projection[0].expr, col_ref(1, 2, DataType::Integer));
}

// ---------------------------------------------------------------------------
// SELECT: name errors
// ---------------------------------------------------------------------------

#[test]
fn unknown_table_in_from_is_named() {
    assert_eq!(bind_err("SELECT * FROM nope"), unknown_table("nope"));
}

#[test]
fn unknown_table_in_join_is_named() {
    assert_eq!(
        bind_err("SELECT 1 FROM users JOIN nope ON users.id = nope.id"),
        unknown_table("nope")
    );
}

#[test]
fn table_names_are_case_sensitive_when_quoted() {
    // Unquoted names fold to lowercase, so `Users` would match. A quoted name keeps its case.
    assert_eq!(bind_err("SELECT * FROM \"Users\""), unknown_table("Users"));
}

#[test]
fn unknown_unqualified_column_is_named() {
    assert_eq!(
        bind_err("SELECT missing FROM users"),
        unknown_column(None, "missing")
    );
}

#[test]
fn unknown_column_without_from_is_named() {
    assert_eq!(bind_err("SELECT a"), unknown_column(None, "a"));
}

#[test]
fn unknown_column_under_a_qualifier_is_named_with_it() {
    assert_eq!(
        bind_err("SELECT u.missing FROM users u"),
        unknown_column(Some("u"), "missing")
    );
}

#[test]
fn qualifier_not_in_from_is_an_unknown_table() {
    assert_eq!(bind_err("SELECT x.id FROM users u"), unknown_table("x"));
}

#[test]
fn alias_hides_the_table_name_as_a_qualifier() {
    assert_eq!(
        bind_err("SELECT users.id FROM users u"),
        unknown_table("users")
    );
}

#[test]
fn unqualified_name_in_two_relations_is_ambiguous() {
    assert_eq!(
        bind_err("SELECT id FROM users JOIN orders ON users.id = orders.user_id"),
        Error::AmbiguousColumn {
            name: "id".to_owned()
        }
    );
}

#[test]
fn ambiguity_is_resolved_by_a_qualifier() {
    let select = select_of(bind_ok(
        "SELECT orders.id FROM users JOIN orders ON users.id = orders.user_id",
    ));
    assert_eq!(select.projection[0].expr, col_ref(1, 0, DataType::Integer));
}

#[test]
fn same_table_twice_without_alias_is_a_duplicate_relation() {
    assert_eq!(
        bind_err("SELECT 1 FROM users JOIN users ON users.id = users.id"),
        Error::DuplicateRelation {
            name: "users".to_owned()
        }
    );
}

#[test]
fn join_condition_cannot_see_a_later_relation() {
    // `p` is joined after the ON clause that names it.
    assert_eq!(
        bind_err(
            "SELECT 1 FROM users u JOIN orders o ON o.user_id = p.id JOIN users p ON p.id = o.user_id"
        ),
        unknown_table("p")
    );
}

#[test]
fn wildcard_under_an_unknown_qualifier_is_an_unknown_table() {
    assert_eq!(bind_err("SELECT x.* FROM users"), unknown_table("x"));
}

#[test]
fn wildcard_without_from_is_refused() {
    assert_eq!(
        bind_err("SELECT *"),
        Error::Unsupported {
            construct: "SELECT * without FROM".to_owned()
        }
    );
}

// ---------------------------------------------------------------------------
// SELECT: type checks
// ---------------------------------------------------------------------------

#[test]
fn comparison_of_text_with_integer_is_a_type_mismatch() {
    assert_eq!(
        bind_err("SELECT 1 FROM users WHERE name = 1"),
        mismatch("comparison =", "TEXT", "INTEGER")
    );
}

#[test]
fn comparison_of_boolean_with_integer_is_a_type_mismatch() {
    assert_eq!(
        bind_err("SELECT 1 FROM users WHERE active = 1"),
        mismatch("comparison =", "BOOLEAN", "INTEGER")
    );
}

#[test]
fn integer_as_a_where_predicate_is_a_type_mismatch() {
    assert_eq!(
        bind_err("SELECT 1 FROM users WHERE age"),
        mismatch("WHERE", "BOOLEAN", "INTEGER")
    );
}

#[test]
fn not_on_an_integer_is_a_type_mismatch() {
    assert_eq!(
        bind_err("SELECT 1 FROM users WHERE NOT age"),
        mismatch("NOT", "BOOLEAN", "INTEGER")
    );
}

#[test]
fn and_on_an_integer_is_a_type_mismatch() {
    assert_eq!(
        bind_err("SELECT 1 FROM users WHERE age AND active"),
        mismatch("AND", "BOOLEAN", "INTEGER")
    );
}

#[test]
fn join_condition_must_be_boolean() {
    assert_eq!(
        bind_err("SELECT 1 FROM users JOIN orders ON users.id"),
        mismatch("ON", "BOOLEAN", "INTEGER")
    );
}

#[test]
fn arithmetic_on_text_is_a_type_mismatch() {
    assert_eq!(
        bind_err("SELECT name + 1 FROM users"),
        mismatch("+", "INTEGER or REAL", "TEXT")
    );
}

#[test]
fn arithmetic_on_boolean_is_a_type_mismatch() {
    assert_eq!(
        bind_err("SELECT active * 2 FROM users"),
        mismatch("*", "INTEGER or REAL", "BOOLEAN")
    );
    assert_eq!(
        bind_err("SELECT -active FROM users"),
        mismatch("unary -", "INTEGER or REAL", "BOOLEAN")
    );
    assert_eq!(
        bind_err("SELECT +name FROM users"),
        mismatch("unary +", "INTEGER or REAL", "TEXT")
    );
}

#[test]
fn integer_arithmetic_binds_to_integer() {
    let select = select_of(bind_ok("SELECT age * 2 + 1, -age FROM users"));
    assert_eq!(select.projection[0].expr.data_type, DataType::Integer);
    assert_eq!(select.projection[1].expr.data_type, DataType::Integer);
}

#[test]
fn real_arithmetic_binds_to_real_when_either_side_is_real() {
    let cases = [
        "SELECT score * 2 FROM users",
        "SELECT 2 * score FROM users",
        "SELECT score + score FROM users",
        "SELECT score - 0.5 FROM users",
        "SELECT score / 4 FROM users",
        "SELECT age + 1.5 FROM users",
        "SELECT 1.5 + 2 FROM users",
        "SELECT NULL + 1.5 FROM users",
        "SELECT -score, +score FROM users",
    ];
    for sql in cases {
        let select = select_of(bind_ok(sql));
        for item in &select.projection {
            assert_eq!(item.expr.data_type, DataType::Real, "`{sql}`");
        }
    }
}

#[test]
fn integer_and_null_arithmetic_stays_integer() {
    let select = select_of(bind_ok("SELECT age / 3, +age, NULL + 1, -NULL FROM users"));
    let types: Vec<DataType> = select
        .projection
        .iter()
        .map(|item| item.expr.data_type)
        .collect();
    assert_eq!(
        types,
        vec![
            DataType::Integer,
            DataType::Integer,
            DataType::Integer,
            DataType::Null
        ]
    );
}

#[test]
fn division_by_zero_binds_because_it_is_a_runtime_error() {
    let select = select_of(bind_ok("SELECT score / 0, age / 0 FROM users"));
    assert_eq!(select.projection[0].expr.data_type, DataType::Real);
    assert_eq!(select.projection[1].expr.data_type, DataType::Integer);
}

#[test]
fn comparisons_of_compatible_types_are_boolean() {
    let cases = [
        "SELECT 1 FROM users WHERE age = 1.5",
        "SELECT 1 FROM users WHERE name = 'x'",
        "SELECT 1 FROM users WHERE active",
        "SELECT 1 FROM users WHERE NULL = age",
        "SELECT 1 FROM users WHERE age IS NOT NULL",
        "SELECT 1 FROM users WHERE name <> NULL AND active = TRUE",
    ];
    for sql in cases {
        let select = select_of(bind_ok(sql));
        assert_eq!(
            select.filter.expect("WHERE").data_type,
            DataType::Boolean,
            "`{sql}`"
        );
    }
}

#[test]
fn null_literal_takes_the_type_of_the_other_operand() {
    let select = select_of(bind_ok("SELECT NULL + 1, NULL + NULL"));
    assert_eq!(select.projection[0].expr.data_type, DataType::Integer);
    assert_eq!(select.projection[1].expr.data_type, DataType::Null);
}

// ---------------------------------------------------------------------------
// SELECT: constructs the executor does not support yet
// ---------------------------------------------------------------------------

#[test]
fn count_star_binds_to_one_group_over_the_whole_input() {
    let select = select_of(bind_ok("SELECT COUNT(*) FROM users"));
    let grouping = select
        .grouping
        .expect("an aggregate makes the query grouped");
    assert!(grouping.keys.is_empty());
    assert_eq!(grouping.aggregates.len(), 1);
    assert_eq!(grouping.aggregates[0].func, AggregateFunc::Count);
    assert!(grouping.aggregates[0].arg.is_none());
    assert!(grouping.having.is_none());
    // The one aggregate is the slot after the (absent) keys.
    assert_eq!(
        select.projection[0].expr.kind,
        BoundExprKind::Column {
            relation: 0,
            column: 0
        }
    );
    assert_eq!(select.projection[0].expr.data_type, DataType::Integer);
    assert_eq!(select.projection[0].name, "?column?");
}

#[test]
fn group_by_key_is_slot_zero_and_a_plain_key_in_the_list_reads_it() {
    let select = select_of(bind_ok("SELECT id, COUNT(*) FROM users GROUP BY id"));
    let grouping = select.grouping.expect("GROUP BY makes the query grouped");
    assert_eq!(grouping.keys.len(), 1);
    assert_eq!(
        select.projection[0].expr.kind,
        BoundExprKind::Column {
            relation: 0,
            column: 0
        }
    );
    assert_eq!(
        select.projection[1].expr.kind,
        BoundExprKind::Column {
            relation: 0,
            column: 1
        }
    );
    assert_eq!(select.projection[0].name, "id");
}

#[test]
fn ungrouped_column_in_a_grouped_select_is_refused_by_name() {
    assert_eq!(
        bind_err("SELECT name, COUNT(*) FROM users"),
        Error::NotGrouped {
            column: "users.name".to_owned()
        }
    );
    assert_eq!(
        bind_err("SELECT id FROM users GROUP BY id HAVING age > 1"),
        Error::NotGrouped {
            column: "users.age".to_owned()
        }
    );
}

// ---------------------------------------------------------------------------
// SELECT: ORDER BY and LIMIT
// ---------------------------------------------------------------------------

fn order_by_of(sql: &str) -> Vec<BoundOrderByItem> {
    select_of(bind_ok(sql)).order_by
}

fn limit_of(sql: &str) -> Option<BoundLimit> {
    select_of(bind_ok(sql)).limit
}

/// The message of an [`Error::InvalidLimit`], panicking on any other error.
fn invalid_limit(sql: &str) -> String {
    match bind_err(sql) {
        Error::InvalidLimit { message } => message,
        other => panic!("`{sql}` should be an invalid LIMIT, got {other:?}"),
    }
}

#[test]
fn order_by_a_column_binds_to_a_column_key() {
    let items = order_by_of("SELECT id FROM users ORDER BY age");
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].expr.kind,
        BoundExprKind::Column {
            relation: 0,
            column: 2
        }
    );
    assert_eq!(items[0].expr.data_type, DataType::Integer);
    assert!(!items[0].descending);
}

#[test]
fn order_by_an_expression_over_columns_binds_to_its_type() {
    let items = order_by_of("SELECT id FROM users ORDER BY age * 2 + 1, score / 2");
    assert_eq!(items[0].expr.data_type, DataType::Integer);
    assert_eq!(items[1].expr.data_type, DataType::Real);
}

#[test]
fn order_by_across_a_join_resolves_each_relation() {
    let items = order_by_of(
        "SELECT u.id FROM users u JOIN orders o ON u.id = o.user_id ORDER BY o.amount DESC",
    );
    assert_eq!(
        items[0].expr.kind,
        BoundExprKind::Column {
            relation: 1,
            column: 2
        }
    );
    assert!(items[0].descending);
}

#[test]
fn order_by_two_items_keeps_their_order_and_directions() {
    let items = order_by_of("SELECT id FROM users ORDER BY name DESC, id ASC, age");
    let keys: Vec<(usize, bool)> = items
        .iter()
        .map(|item| match &item.expr.kind {
            BoundExprKind::Column { column, .. } => (*column, item.descending),
            other => panic!("expected a column key, got {other:?}"),
        })
        .collect();
    assert_eq!(keys, vec![(1, true), (0, false), (2, false)]);
}

#[test]
fn order_by_unknown_column_is_an_unknown_column() {
    assert_eq!(
        bind_err("SELECT id FROM users ORDER BY nope"),
        Error::UnknownColumn {
            table: None,
            name: "nope".to_owned()
        }
    );
}

#[test]
fn order_by_aggregate_makes_the_select_grouped_and_shares_its_slot() {
    // `id` is not grouped, so the query is refused by name.
    assert_eq!(
        bind_err("SELECT id FROM users ORDER BY COUNT(*)"),
        Error::NotGrouped {
            column: "users.id".to_owned()
        }
    );
    let select = select_of(bind_ok("SELECT COUNT(*) FROM users ORDER BY COUNT(*) DESC"));
    assert_eq!(
        select.order_by[0].expr.kind,
        BoundExprKind::Column {
            relation: 0,
            column: 0
        }
    );
    assert!(select.order_by[0].descending);
    // The same aggregate in the list and in ORDER BY is one slot.
    assert_eq!(select.grouping.expect("grouped").aggregates.len(), 1);
}

#[test]
fn order_by_column_position_is_refused_by_name() {
    assert_eq!(
        bind_err("SELECT id FROM users ORDER BY 1"),
        Error::Unsupported {
            construct: "ORDER BY column position".to_owned()
        }
    );
}

#[test]
fn order_by_an_output_alias_is_refused_even_when_a_column_has_the_same_name() {
    // An unqualified name that matches an output alias must not fall through to a FROM column.
    let cases = [
        "SELECT age + 1 AS next FROM users ORDER BY next",
        "SELECT age AS id FROM users ORDER BY id",
        "SELECT age AS id FROM users ORDER BY \"id\"",
    ];
    for sql in cases {
        assert_eq!(
            bind_err(sql),
            Error::Unsupported {
                construct: "ORDER BY on a select alias".to_owned()
            },
            "`{sql}`"
        );
    }
}

#[test]
fn order_by_a_qualified_name_is_a_column_even_when_an_alias_matches() {
    let items = order_by_of("SELECT age AS id FROM users ORDER BY users.id");
    assert_eq!(
        items[0].expr.kind,
        BoundExprKind::Column {
            relation: 0,
            column: 0
        }
    );
}

#[test]
fn order_by_the_expression_of_an_aliased_item_binds_over_columns() {
    let items = order_by_of("SELECT age + 1 AS next FROM users ORDER BY age + 1");
    assert_eq!(items[0].expr.data_type, DataType::Integer);
}

#[test]
fn limit_binds_to_its_folded_count() {
    assert_eq!(
        limit_of("SELECT id FROM users LIMIT 10"),
        Some(BoundLimit { count: 10 })
    );
    assert_eq!(
        limit_of("SELECT id FROM users LIMIT 0"),
        Some(BoundLimit { count: 0 })
    );
    assert_eq!(
        limit_of("SELECT id FROM users LIMIT 1 + 1"),
        Some(BoundLimit { count: 2 })
    );
    assert_eq!(
        limit_of("SELECT id FROM users LIMIT 2 * 3 - 1"),
        Some(BoundLimit { count: 5 })
    );
    assert_eq!(
        limit_of("SELECT id FROM users LIMIT 10 / 3"),
        Some(BoundLimit { count: 3 })
    );
    assert_eq!(limit_of("SELECT id FROM users"), None);
}

#[test]
fn limit_that_is_negative_is_refused() {
    let message = invalid_limit("SELECT id FROM users LIMIT -1");
    assert!(message.contains("non-negative"), "{message}");
    invalid_limit("SELECT id FROM users LIMIT 2 - 3");
}

#[test]
fn limit_that_refers_to_a_column_is_refused() {
    assert_eq!(
        invalid_limit("SELECT id FROM users LIMIT age"),
        "LIMIT cannot refer to a column"
    );
    assert_eq!(
        invalid_limit("SELECT id FROM users LIMIT age + 1"),
        "LIMIT cannot refer to a column"
    );
}

#[test]
fn limit_with_an_unknown_column_is_an_unknown_column() {
    assert_eq!(
        bind_err("SELECT id FROM users LIMIT nope"),
        Error::UnknownColumn {
            table: None,
            name: "nope".to_owned()
        }
    );
}

#[test]
fn limit_of_real_is_a_type_mismatch() {
    assert_eq!(
        bind_err("SELECT id FROM users LIMIT 1.5"),
        mismatch("LIMIT", "INTEGER", "REAL")
    );
    assert_eq!(
        bind_err("SELECT id FROM users LIMIT 1 + 0.5"),
        mismatch("LIMIT", "INTEGER", "REAL")
    );
}

#[test]
fn limit_of_other_types_is_a_type_mismatch() {
    assert_eq!(
        bind_err("SELECT id FROM users LIMIT 'x'"),
        mismatch("LIMIT", "INTEGER", "TEXT")
    );
    assert_eq!(
        bind_err("SELECT id FROM users LIMIT TRUE"),
        mismatch("LIMIT", "INTEGER", "BOOLEAN")
    );
    assert_eq!(
        bind_err("SELECT id FROM users LIMIT NULL"),
        mismatch("LIMIT", "INTEGER", "NULL")
    );
}

#[test]
fn limit_whose_value_is_null_is_a_type_mismatch() {
    assert_eq!(
        bind_err("SELECT id FROM users LIMIT NULL + 1"),
        mismatch("LIMIT", "INTEGER", "NULL")
    );
}

#[test]
fn limit_division_by_zero_and_overflow_are_refused() {
    assert_eq!(
        invalid_limit("SELECT id FROM users LIMIT 1 / 0"),
        "division by zero in LIMIT"
    );
    assert_eq!(
        invalid_limit("SELECT id FROM users LIMIT 9223372036854775807 + 1"),
        "LIMIT overflows INTEGER"
    );
    assert_eq!(
        invalid_limit("SELECT id FROM users LIMIT -9223372036854775807 - 2"),
        "LIMIT overflows INTEGER"
    );
}

#[test]
fn modulo_of_integers_is_integer() {
    let select = select_of(bind_ok(
        "SELECT age % 3, age % 0, NULL % age, age % NULL, NULL % NULL, age * 2 % 3 FROM users",
    ));
    let types: Vec<DataType> = select
        .projection
        .iter()
        .map(|item| item.expr.data_type)
        .collect();
    assert_eq!(
        types,
        vec![
            DataType::Integer,
            DataType::Integer,
            DataType::Integer,
            DataType::Integer,
            DataType::Null,
            DataType::Integer
        ]
    );
}

#[test]
fn modulo_takes_integer_operands_only() {
    assert_eq!(
        bind_err("SELECT score % 2 FROM users"),
        mismatch("%", "INTEGER", "REAL")
    );
    assert_eq!(
        bind_err("SELECT age % 2.0 FROM users"),
        mismatch("%", "INTEGER", "REAL")
    );
    assert_eq!(
        bind_err("SELECT 7.5 % age FROM users"),
        mismatch("%", "INTEGER", "REAL")
    );
    assert_eq!(
        bind_err("SELECT name % 2 FROM users"),
        mismatch("%", "INTEGER", "TEXT")
    );
    assert_eq!(
        bind_err("SELECT age % TRUE FROM users"),
        mismatch("%", "INTEGER", "BOOLEAN")
    );
}

// ---------------------------------------------------------------------------
// INSERT
// ---------------------------------------------------------------------------

#[test]
fn insert_without_column_list_fills_every_column_in_table_order() {
    let BoundStatement::Insert(insert) =
        bind_ok("INSERT INTO users VALUES (1, 'a', 30, TRUE, 1.5)")
    else {
        panic!("expected INSERT");
    };
    assert_eq!(insert.columns, vec![0, 1, 2, 3, 4]);
    assert_eq!(insert.rows.len(), 1);
    assert_eq!(insert.rows[0].len(), 5);
}

#[test]
fn insert_with_column_list_maps_values_to_named_columns() {
    let BoundStatement::Insert(insert) =
        bind_ok("INSERT INTO users (name, id) VALUES ('a', 1), (NULL, 2)")
    else {
        panic!("expected INSERT");
    };
    assert_eq!(insert.columns, vec![1, 0]);
    assert_eq!(insert.rows.len(), 2);
}

#[test]
fn insert_of_integer_into_real_column_is_allowed() {
    assert!(bind_sql("INSERT INTO users (id, score) VALUES (1, 2)").is_ok());
}

#[test]
fn insert_with_too_few_values_is_an_arity_mismatch() {
    assert_eq!(
        bind_err("INSERT INTO users (id, name) VALUES (1)"),
        Error::ArityMismatch {
            context: "INSERT".to_owned(),
            expected: 2,
            found: 1
        }
    );
}

#[test]
fn insert_with_too_many_values_is_an_arity_mismatch() {
    assert_eq!(
        bind_err("INSERT INTO users (id, name) VALUES (1, 'a', 2)"),
        Error::ArityMismatch {
            context: "INSERT".to_owned(),
            expected: 2,
            found: 3
        }
    );
}

#[test]
fn insert_without_column_list_checks_arity_against_the_table() {
    assert_eq!(
        bind_err("INSERT INTO users VALUES (1, 'a')"),
        Error::ArityMismatch {
            context: "INSERT".to_owned(),
            expected: 5,
            found: 2
        }
    );
}

#[test]
fn insert_into_unknown_table_is_named() {
    assert_eq!(
        bind_err("INSERT INTO nope VALUES (1)"),
        unknown_table("nope")
    );
}

#[test]
fn insert_into_unknown_column_is_named() {
    assert_eq!(
        bind_err("INSERT INTO users (nope) VALUES (1)"),
        unknown_column(None, "nope")
    );
}

#[test]
fn insert_naming_a_column_twice_is_refused() {
    assert_eq!(
        bind_err("INSERT INTO users (id, id) VALUES (1, 2)"),
        Error::DuplicateColumn {
            name: "id".to_owned()
        }
    );
}

#[test]
fn insert_value_of_the_wrong_type_is_a_type_mismatch() {
    assert_eq!(
        bind_err("INSERT INTO users (id) VALUES ('x')"),
        mismatch("INSERT into column `id`", "INTEGER", "TEXT")
    );
}

#[test]
fn column_reference_in_values_has_no_row_to_read() {
    assert_eq!(
        bind_err("INSERT INTO users (id) VALUES (name)"),
        unknown_column(None, "name")
    );
}

// ---------------------------------------------------------------------------
// UPDATE and DELETE
// ---------------------------------------------------------------------------

#[test]
fn update_binds_assignments_and_filter_against_the_target() {
    let BoundStatement::Update(update) =
        bind_ok("UPDATE users SET age = age + 1, name = 'b' WHERE id = 1")
    else {
        panic!("expected UPDATE");
    };
    assert_eq!(update.table.name, "users");
    assert_eq!(update.assignments.len(), 2);
    assert_eq!(update.assignments[0].column, 2);
    assert_eq!(update.assignments[0].value.data_type, DataType::Integer);
    assert_eq!(update.assignments[1].column, 1);
    assert_eq!(update.filter.expect("WHERE").data_type, DataType::Boolean);
}

#[test]
fn update_of_unknown_column_is_named() {
    assert_eq!(
        bind_err("UPDATE users SET nope = 1"),
        unknown_column(None, "nope")
    );
}

#[test]
fn update_setting_a_column_twice_is_refused() {
    assert_eq!(
        bind_err("UPDATE users SET age = 1, age = 2"),
        Error::DuplicateColumn {
            name: "age".to_owned()
        }
    );
}

#[test]
fn update_value_of_the_wrong_type_is_a_type_mismatch() {
    assert_eq!(
        bind_err("UPDATE users SET age = 'x'"),
        mismatch("UPDATE of column `age`", "INTEGER", "TEXT")
    );
}

#[test]
fn update_where_must_be_boolean() {
    assert_eq!(
        bind_err("UPDATE users SET age = 1 WHERE age"),
        mismatch("WHERE", "BOOLEAN", "INTEGER")
    );
}

#[test]
fn update_of_unknown_table_is_named() {
    assert_eq!(bind_err("UPDATE nope SET a = 1"), unknown_table("nope"));
}

#[test]
fn delete_binds_its_filter_against_the_target() {
    let BoundStatement::Delete(delete) = bind_ok("DELETE FROM users WHERE age > 1") else {
        panic!("expected DELETE");
    };
    assert_eq!(delete.table.name, "users");
    let filter = delete.filter.expect("WHERE");
    assert_eq!(filter.data_type, DataType::Boolean);
}

#[test]
fn delete_from_unknown_table_is_named() {
    assert_eq!(bind_err("DELETE FROM nope"), unknown_table("nope"));
}

#[test]
fn delete_where_with_unknown_column_is_named() {
    assert_eq!(
        bind_err("DELETE FROM users WHERE nope = 1"),
        unknown_column(None, "nope")
    );
}

// ---------------------------------------------------------------------------
// CREATE TABLE
// ---------------------------------------------------------------------------

#[test]
fn create_table_with_primary_key_makes_the_key_not_null() {
    let BoundStatement::CreateTable(create) = bind_ok(
        "CREATE TABLE accounts (id INTEGER PRIMARY KEY, owner TEXT NOT NULL, balance INTEGER)",
    ) else {
        panic!("expected CREATE TABLE");
    };
    assert!(!create.already_exists);
    let table = &create.table;
    assert_eq!(table.name, "accounts");
    assert_eq!(
        table.columns[0],
        column("id", DataType::Integer, false, true)
    );
    assert_eq!(
        table.columns[1],
        column("owner", DataType::Text, false, false)
    );
    assert_eq!(
        table.columns[2],
        column("balance", DataType::Integer, true, false)
    );
    assert!(create.constraints.is_empty());
    assert!(create.implicit_indexes.is_empty());
}

#[test]
fn create_table_over_an_existing_name_is_refused() {
    assert_eq!(
        bind_err("CREATE TABLE users (a INTEGER)"),
        Error::TableExists {
            name: "users".to_owned()
        }
    );
}

#[test]
fn create_table_if_not_exists_over_an_existing_name_reports_it() {
    let BoundStatement::CreateTable(create) =
        bind_ok("CREATE TABLE IF NOT EXISTS users (a INTEGER)")
    else {
        panic!("expected CREATE TABLE");
    };
    assert!(create.already_exists);
}

#[test]
fn create_table_naming_a_column_twice_is_refused() {
    assert_eq!(
        bind_err("CREATE TABLE t (a INTEGER, a TEXT)"),
        Error::DuplicateColumn {
            name: "a".to_owned()
        }
    );
}

#[test]
fn create_table_with_two_primary_keys_is_an_invalid_definition() {
    assert!(matches!(
        bind_err("CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER, PRIMARY KEY (b))"),
        Error::InvalidDefinition { .. }
    ));
}

#[test]
fn create_table_constraint_on_unknown_column_is_named() {
    assert_eq!(
        bind_err("CREATE TABLE t (a INTEGER, UNIQUE (nope))"),
        unknown_column(None, "nope")
    );
}

#[test]
fn create_table_unique_resolves_its_columns_and_names_its_index() {
    let BoundStatement::CreateTable(create) =
        bind_ok("CREATE TABLE t (a INTEGER, b INTEGER, UNIQUE (b, a))")
    else {
        panic!("expected CREATE TABLE");
    };
    assert_eq!(
        create.constraints,
        vec![BoundConstraint::Unique {
            name: None,
            index: "t_b_a_key".to_owned(),
            columns: vec![1, 0],
        }]
    );
    assert_eq!(create.implicit_indexes.len(), 1);
    assert_eq!(create.implicit_indexes[0].name, "t_b_a_key");
    assert!(create.implicit_indexes[0].unique);
}

#[test]
fn foreign_key_to_unknown_table_is_named() {
    assert_eq!(
        bind_err("CREATE TABLE t (a INTEGER REFERENCES nope(id))"),
        unknown_table("nope")
    );
}

#[test]
fn foreign_key_without_column_list_references_the_parent_primary_key() {
    let BoundStatement::CreateTable(create) =
        bind_ok("CREATE TABLE child (uid INTEGER REFERENCES users)")
    else {
        panic!("expected CREATE TABLE");
    };
    assert_eq!(
        create.constraints,
        vec![BoundConstraint::ForeignKey(BoundForeignKey {
            name: None,
            columns: vec![0],
            ref_table: "users".to_owned(),
            ref_columns: vec![0],
            on_delete: ReferentialAction::NoAction,
            on_update: ReferentialAction::NoAction,
            index: "child_uid_fkey".to_owned(),
        })]
    );
    assert_eq!(create.implicit_indexes.len(), 1);
    assert_eq!(create.implicit_indexes[0].name, "child_uid_fkey");
    assert!(!create.implicit_indexes[0].unique);
}

#[test]
fn self_referencing_foreign_key_resolves_against_the_new_table() {
    let BoundStatement::CreateTable(create) = bind_ok(
        "CREATE TABLE nodes (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES nodes(id) ON DELETE CASCADE)",
    ) else {
        panic!("expected CREATE TABLE");
    };
    assert!(create.constraints.iter().any(|c| matches!(
        c,
        BoundConstraint::ForeignKey(fk)
            if fk.columns == vec![1]
                && fk.ref_table == "nodes"
                && fk.ref_columns == vec![0]
                && fk.on_delete == ReferentialAction::Cascade
    )));
}

#[test]
fn self_referencing_foreign_key_without_column_list_uses_the_new_primary_key() {
    let BoundStatement::CreateTable(create) =
        bind_ok("CREATE TABLE nodes (parent INTEGER REFERENCES nodes, id INTEGER PRIMARY KEY)")
    else {
        panic!("expected CREATE TABLE");
    };
    assert!(create.constraints.iter().any(|c| matches!(
        c,
        BoundConstraint::ForeignKey(fk) if fk.ref_columns == vec![1]
    )));
}

#[test]
fn foreign_key_without_column_list_to_a_keyless_table_is_an_invalid_definition() {
    assert!(matches!(
        bind_err("CREATE TABLE t (b TEXT REFERENCES tags)"),
        Error::InvalidDefinition { .. }
    ));
}

#[test]
fn foreign_key_to_a_column_that_is_not_a_key_is_refused_by_name() {
    assert!(matches!(
        bind_err("CREATE TABLE t (b TEXT REFERENCES tags(label))"),
        Error::ReferencedKeyMissing { ref table, ref ref_table, .. }
            if table == "t" && ref_table == "tags"
    ));
}

#[test]
fn foreign_key_to_a_unique_index_of_the_parent_binds() {
    let mut catalog = catalog();
    catalog.add_index(Index {
        name: "users_name_key".to_owned(),
        table: "users".to_owned(),
        columns: vec!["name".to_owned()],
        unique: true,
    });
    let statement = one("CREATE TABLE t (n TEXT REFERENCES users(name))");
    let BoundStatement::CreateTable(create) = bind(&statement, &catalog).unwrap() else {
        panic!("expected CREATE TABLE");
    };
    assert!(matches!(
        &create.constraints[0],
        BoundConstraint::ForeignKey(fk) if fk.ref_columns == vec![1] && fk.index == "t_n_fkey"
    ));
}

#[test]
fn foreign_key_to_a_non_unique_index_of_the_parent_is_refused() {
    // users_name is not unique, so it is no key of users.
    assert!(matches!(
        bind_err("CREATE TABLE t (n TEXT REFERENCES users(name))"),
        Error::ReferencedKeyMissing { .. }
    ));
}

#[test]
fn set_default_actions_bind() {
    let sql = "CREATE TABLE t (a INTEGER DEFAULT 1 REFERENCES users(id) ON DELETE SET DEFAULT ON UPDATE SET DEFAULT)";
    let BoundStatement::CreateTable(create) = bind_ok(sql) else {
        panic!("expected CREATE TABLE");
    };
    let Some(BoundConstraint::ForeignKey(foreign_key)) = create.constraints.first() else {
        panic!("expected a foreign key, got {:?}", create.constraints);
    };
    assert_eq!(foreign_key.on_delete, ReferentialAction::SetDefault);
    assert_eq!(foreign_key.on_update, ReferentialAction::SetDefault);
}

#[test]
fn a_composite_foreign_key_must_match_a_composite_key_as_a_set() {
    // users has only the primary key id, so a two-column reference has no key to match.
    assert!(matches!(
        bind_err(
            "CREATE TABLE t (a INTEGER, b INTEGER, FOREIGN KEY (a, b) REFERENCES users(id, age))"
        ),
        Error::ReferencedKeyMissing { .. }
    ));
}

#[test]
fn foreign_key_column_count_mismatch_is_an_invalid_definition() {
    assert!(matches!(
        bind_err("CREATE TABLE t (a INTEGER, b INTEGER, FOREIGN KEY (a, b) REFERENCES users(id))"),
        Error::InvalidDefinition { .. }
    ));
}

#[test]
fn foreign_key_column_of_another_type_is_a_type_mismatch() {
    assert_eq!(
        bind_err("CREATE TABLE t (n TEXT REFERENCES users(id))"),
        mismatch("foreign key column `n`", "INTEGER", "TEXT")
    );
}

#[test]
fn check_constraint_binds_against_the_new_table() {
    let BoundStatement::CreateTable(create) = bind_ok("CREATE TABLE t (a INTEGER CHECK (a > 0))")
    else {
        panic!("expected CREATE TABLE");
    };
    let [BoundConstraint::Check { expr, .. }] = create.constraints.as_slice() else {
        panic!("expected one CHECK, got {:?}", create.constraints);
    };
    assert_eq!(expr.data_type, DataType::Boolean);
}

#[test]
fn check_constraint_must_be_boolean() {
    assert_eq!(
        bind_err("CREATE TABLE t (a INTEGER CHECK (a + 1))"),
        mismatch("CHECK", "BOOLEAN", "INTEGER")
    );
}

#[test]
fn check_constraint_on_unknown_column_is_named() {
    assert_eq!(
        bind_err("CREATE TABLE t (a INTEGER CHECK (nope > 0))"),
        unknown_column(None, "nope")
    );
}

// ---------------------------------------------------------------------------
// DROP TABLE, CREATE INDEX, DROP INDEX
// ---------------------------------------------------------------------------

#[test]
fn drop_table_of_existing_table_binds() {
    let BoundStatement::DropTable(drop) = bind_ok("DROP TABLE users") else {
        panic!("expected DROP TABLE");
    };
    assert!(drop.exists);
    assert_eq!(drop.name, "users");
}

#[test]
fn drop_table_of_missing_table_is_named() {
    assert_eq!(bind_err("DROP TABLE nope"), unknown_table("nope"));
}

#[test]
fn drop_table_if_exists_of_missing_table_binds_as_a_no_op() {
    let BoundStatement::DropTable(drop) = bind_ok("DROP TABLE IF EXISTS nope") else {
        panic!("expected DROP TABLE");
    };
    assert!(!drop.exists);
}

#[test]
fn drop_index_of_existing_index_binds() {
    let BoundStatement::DropIndex(drop) = bind_ok("DROP INDEX users_name") else {
        panic!("expected DROP INDEX");
    };
    assert!(drop.exists);
}

#[test]
fn drop_index_of_missing_index_is_named() {
    assert_eq!(
        bind_err("DROP INDEX nope"),
        Error::UnknownIndex {
            name: "nope".to_owned()
        }
    );
}

#[test]
fn drop_index_if_exists_of_missing_index_binds_as_a_no_op() {
    let BoundStatement::DropIndex(drop) = bind_ok("DROP INDEX IF EXISTS nope") else {
        panic!("expected DROP INDEX");
    };
    assert!(!drop.exists);
}

#[test]
fn create_index_resolves_its_columns() {
    let BoundStatement::CreateIndex(create) =
        bind_ok("CREATE INDEX users_age ON users (age, name)")
    else {
        panic!("expected CREATE INDEX");
    };
    assert_eq!(create.columns, vec![2, 1]);
    assert_eq!(create.index.table, "users");
    assert!(!create.index.unique);
    assert!(!create.already_exists);
}

#[test]
fn create_index_over_an_existing_name_is_refused() {
    assert_eq!(
        bind_err("CREATE INDEX users_name ON users (age)"),
        Error::IndexExists {
            name: "users_name".to_owned()
        }
    );
}

#[test]
fn create_index_on_unknown_column_is_named() {
    assert_eq!(
        bind_err("CREATE INDEX i ON users (nope)"),
        unknown_column(None, "nope")
    );
}

#[test]
fn create_index_on_unknown_table_is_named() {
    assert_eq!(
        bind_err("CREATE INDEX i ON nope (a)"),
        unknown_table("nope")
    );
}

#[test]
fn transaction_control_passes_through_unchanged() {
    let statement = one("BEGIN");
    let bound = bind(&statement, &catalog()).expect("BEGIN binds");
    assert_eq!(bound, BoundStatement::Control(statement));
}

// ---------------------------------------------------------------------------
// Property: integer expressions bind to INTEGER, and comparisons of them to BOOLEAN
// ---------------------------------------------------------------------------

/// Random arithmetic over integer literals and the INTEGER column `age`, qualified or not.
fn integer_expr() -> impl Strategy<Value = String> {
    let leaf = prop_oneof![
        (0i64..1000).prop_map(|value| value.to_string()),
        Just("age".to_owned()),
        Just("users.age".to_owned()),
    ];
    leaf.prop_recursive(4, 24, 2, |inner| {
        (
            inner.clone(),
            prop_oneof![Just("+"), Just("-"), Just("*"), Just("/")],
            inner,
        )
            .prop_map(|(left, op, right)| format!("({left} {op} {right})"))
    })
}

proptest! {
    #[test]
    fn integer_expressions_bind_to_integer(expr in integer_expr()) {
        let sql = format!("SELECT {expr} FROM users");
        let bound = bind_sql(&sql);
        prop_assert!(bound.is_ok(), "`{}` should bind: {:?}", sql, bound);
        let BoundStatement::Select(select) = bound.unwrap() else {
            prop_assert!(false, "expected SELECT");
            unreachable!()
        };
        prop_assert_eq!(select.projection[0].expr.data_type, DataType::Integer);
    }

    #[test]
    fn comparisons_of_integer_expressions_bind_to_a_boolean_filter(
        left in integer_expr(),
        right in integer_expr(),
    ) {
        let sql = format!("SELECT id FROM users WHERE {left} < {right}");
        let bound = bind_sql(&sql);
        prop_assert!(bound.is_ok(), "`{}` should bind: {:?}", sql, bound);
        let BoundStatement::Select(select) = bound.unwrap() else {
            prop_assert!(false, "expected SELECT");
            unreachable!()
        };
        prop_assert_eq!(select.filter.expect("WHERE").data_type, DataType::Boolean);
    }
}
