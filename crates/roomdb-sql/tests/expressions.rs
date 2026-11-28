//! Expressions, aggregates, joins, GROUP BY, ORDER BY and LIMIT.

mod common;

use common::{bin, col, expr, int, qcol, select, text};
use roomdb_sql::ast::{
    AggregateFunc, BinaryOp, Expr, JoinKind, Literal, OrderByItem, SelectItem, UnaryOp,
};

fn agg(func: AggregateFunc, arg: Option<Expr>, distinct: bool) -> Expr {
    Expr::Aggregate {
        func,
        arg: arg.map(Box::new),
        distinct,
    }
}

// ---------------------------------------------------------------------------
// Comparison, boolean and arithmetic operators
// ---------------------------------------------------------------------------

#[test]
fn every_comparison_operator_maps_to_its_variant() {
    let cases = [
        ("a = 1", BinaryOp::Eq),
        ("a <> 1", BinaryOp::NotEq),
        ("a != 1", BinaryOp::NotEq),
        ("a < 1", BinaryOp::Lt),
        ("a <= 1", BinaryOp::LtEq),
        ("a > 1", BinaryOp::Gt),
        ("a >= 1", BinaryOp::GtEq),
    ];
    for (text, op) in cases {
        assert_eq!(expr(text), bin(op, col("a"), int(1)), "`{text}`");
    }
}

#[test]
fn and_binds_tighter_than_or_and_not_binds_to_its_comparison() {
    // a = 1 OR b = 2 AND NOT c = 3  is  (a = 1) OR ((b = 2) AND (NOT (c = 3)))
    let filter = select("SELECT x FROM t WHERE a = 1 OR b = 2 AND NOT c = 3")
        .filter
        .expect("WHERE clause");
    assert_eq!(
        filter,
        bin(
            BinaryOp::Or,
            bin(BinaryOp::Eq, col("a"), int(1)),
            bin(
                BinaryOp::And,
                bin(BinaryOp::Eq, col("b"), int(2)),
                Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(bin(BinaryOp::Eq, col("c"), int(3))),
                },
            ),
        )
    );
}

#[test]
fn multiplication_binds_tighter_than_addition() {
    // a + b * c  is  a + (b * c)
    assert_eq!(
        expr("a + b * c"),
        bin(
            BinaryOp::Add,
            col("a"),
            bin(BinaryOp::Mul, col("b"), col("c")),
        )
    );
}

#[test]
fn parentheses_override_precedence() {
    // (a + b) * c is not a + (b * c)
    assert_eq!(
        expr("(a + b) * c"),
        bin(
            BinaryOp::Mul,
            bin(BinaryOp::Add, col("a"), col("b")),
            col("c"),
        )
    );
}

#[test]
fn subtraction_and_division_are_left_associative() {
    assert_eq!(
        expr("a - b - c"),
        bin(
            BinaryOp::Sub,
            bin(BinaryOp::Sub, col("a"), col("b")),
            col("c")
        )
    );
    assert_eq!(
        expr("a / b % c"),
        bin(
            BinaryOp::Mod,
            bin(BinaryOp::Div, col("a"), col("b")),
            col("c")
        )
    );
}

#[test]
fn every_arithmetic_operator_maps_to_its_variant() {
    assert_eq!(expr("a + 1"), bin(BinaryOp::Add, col("a"), int(1)));
    assert_eq!(expr("a - 1"), bin(BinaryOp::Sub, col("a"), int(1)));
    assert_eq!(expr("a * 1"), bin(BinaryOp::Mul, col("a"), int(1)));
    assert_eq!(expr("a / 1"), bin(BinaryOp::Div, col("a"), int(1)));
    assert_eq!(expr("a % 1"), bin(BinaryOp::Mod, col("a"), int(1)));
}

#[test]
fn unary_minus_and_plus_are_prefix_operators() {
    assert_eq!(
        expr("-a"),
        Expr::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(col("a")),
        }
    );
    assert_eq!(
        expr("+a"),
        Expr::Unary {
            op: UnaryOp::Plus,
            expr: Box::new(col("a")),
        }
    );
}

#[test]
fn is_null_and_is_not_null_in_a_conjunction() {
    assert_eq!(
        select("SELECT x FROM t WHERE a IS NULL AND b IS NOT NULL")
            .filter
            .expect("WHERE clause"),
        bin(
            BinaryOp::And,
            Expr::IsNull {
                expr: Box::new(col("a")),
                negated: false,
            },
            Expr::IsNull {
                expr: Box::new(col("b")),
                negated: true,
            },
        )
    );
}

#[test]
fn qualified_column_inside_an_expression() {
    assert_eq!(expr("t.a + 1"), bin(BinaryOp::Add, qcol("t", "a"), int(1)));
}

// ---------------------------------------------------------------------------
// Literals
// ---------------------------------------------------------------------------

#[test]
fn every_literal_kind_lowers() {
    assert_eq!(expr("42"), int(42));
    assert_eq!(expr("2.5"), Expr::Literal(Literal::Real(2.5)));
    assert_eq!(expr("1e3"), Expr::Literal(Literal::Real(1000.0)));
    assert_eq!(expr("'it''s'"), text("it's"));
    assert_eq!(expr("TRUE"), Expr::Literal(Literal::Boolean(true)));
    assert_eq!(expr("FALSE"), Expr::Literal(Literal::Boolean(false)));
    assert_eq!(expr("NULL"), Expr::Literal(Literal::Null));
    assert_eq!(
        expr("X'0aFF'"),
        Expr::Literal(Literal::Blob(vec![0x0a, 0xff]))
    );
    assert_eq!(expr("X''"), Expr::Literal(Literal::Blob(vec![])));
}

#[test]
fn smallest_integer_is_written_as_a_negated_literal() {
    assert_eq!(
        expr("-9223372036854775808"),
        int(i64::MIN),
        "i64::MIN is the one literal whose positive form overflows"
    );
}

#[test]
fn projection_items_keep_their_expressions() {
    let items = select("SELECT 1, 'x', a + 1 AS b").projection;
    assert_eq!(
        items,
        vec![
            SelectItem::Expr {
                expr: int(1),
                alias: None,
            },
            SelectItem::Expr {
                expr: text("x"),
                alias: None,
            },
            SelectItem::Expr {
                expr: bin(BinaryOp::Add, col("a"), int(1)),
                alias: Some("b".into()),
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// Aggregates
// ---------------------------------------------------------------------------

#[test]
fn count_star_has_no_argument() {
    assert_eq!(expr("COUNT(*)"), agg(AggregateFunc::Count, None, false));
}

#[test]
fn each_aggregate_function_lowers_with_its_argument() {
    assert_eq!(
        expr("COUNT(a)"),
        agg(AggregateFunc::Count, Some(col("a")), false)
    );
    assert_eq!(
        expr("SUM(a)"),
        agg(AggregateFunc::Sum, Some(col("a")), false)
    );
    assert_eq!(
        expr("AVG(a)"),
        agg(AggregateFunc::Avg, Some(col("a")), false)
    );
    assert_eq!(
        expr("MIN(a)"),
        agg(AggregateFunc::Min, Some(col("a")), false)
    );
    assert_eq!(
        expr("MAX(a)"),
        agg(AggregateFunc::Max, Some(col("a")), false)
    );
}

#[test]
fn aggregate_names_are_case_insensitive() {
    assert_eq!(
        expr("sum(a)"),
        agg(AggregateFunc::Sum, Some(col("a")), false)
    );
}

#[test]
fn count_distinct_sets_the_distinct_flag() {
    assert_eq!(
        expr("COUNT(DISTINCT a)"),
        agg(AggregateFunc::Count, Some(col("a")), true)
    );
}

#[test]
fn aggregate_inside_an_arithmetic_expression() {
    assert_eq!(
        expr("SUM(a) + 1"),
        bin(
            BinaryOp::Add,
            agg(AggregateFunc::Sum, Some(col("a")), false),
            int(1),
        )
    );
}

// ---------------------------------------------------------------------------
// Joins
// ---------------------------------------------------------------------------

#[test]
fn inner_join_with_on() {
    let from = select("SELECT u.name, o.total FROM users u JOIN orders o ON o.user_id = u.id")
        .from
        .expect("FROM clause");
    assert_eq!(from.joins.len(), 1);
    assert_eq!(from.joins[0].kind, JoinKind::Inner);
    assert_eq!(from.joins[0].table.name, "orders");
    assert_eq!(from.joins[0].table.alias.as_deref(), Some("o"));
    assert_eq!(
        from.joins[0].on,
        bin(BinaryOp::Eq, qcol("o", "user_id"), qcol("u", "id"))
    );
}

#[test]
fn explicit_inner_join_is_the_same_as_join() {
    let plain = select("SELECT 1 FROM a JOIN b ON a.x = b.x").from;
    let explicit = select("SELECT 1 FROM a INNER JOIN b ON a.x = b.x").from;
    assert_eq!(plain, explicit);
}

#[test]
fn left_join_and_left_outer_join_with_on() {
    let left = select("SELECT 1 FROM a LEFT JOIN b ON a.x = b.x")
        .from
        .expect("FROM");
    assert_eq!(left.joins[0].kind, JoinKind::Left);
    let outer = select("SELECT 1 FROM a LEFT OUTER JOIN b ON a.x = b.x")
        .from
        .expect("FROM");
    assert_eq!(outer.joins[0].kind, JoinKind::Left);
    assert_eq!(left.joins[0].on, outer.joins[0].on);
}

// ---------------------------------------------------------------------------
// GROUP BY, ORDER BY, LIMIT
// ---------------------------------------------------------------------------

#[test]
fn group_by_lists_its_expressions() {
    let select = select("SELECT dept, COUNT(*) FROM emp GROUP BY dept, a + 1");
    assert_eq!(
        select.group_by,
        vec![col("dept"), bin(BinaryOp::Add, col("a"), int(1))]
    );
}

#[test]
fn order_by_asc_and_desc_and_default() {
    let select = select("SELECT a FROM t ORDER BY a ASC, b DESC, c");
    assert_eq!(
        select.order_by,
        vec![
            OrderByItem {
                expr: col("a"),
                descending: false,
            },
            OrderByItem {
                expr: col("b"),
                descending: true,
            },
            OrderByItem {
                expr: col("c"),
                descending: false,
            },
        ]
    );
}

#[test]
fn order_by_may_name_an_aggregate() {
    let select = select("SELECT a FROM t GROUP BY a ORDER BY COUNT(*) DESC");
    assert_eq!(
        select.order_by,
        vec![OrderByItem {
            expr: agg(AggregateFunc::Count, None, false),
            descending: true,
        }]
    );
}

#[test]
fn limit_keeps_its_count() {
    assert_eq!(select("SELECT a FROM t LIMIT 10").limit, Some(int(10)));
    assert_eq!(select("SELECT a FROM t LIMIT 0").limit, Some(int(0)));
    assert_eq!(select("SELECT a FROM t").limit, None);
}

#[test]
fn limit_is_kept_as_an_expression_for_the_binder_to_check() {
    // The parser keeps any expression. Negative, real, column and arithmetic counts all parse,
    // and the binder decides which of them are usable.
    assert_eq!(
        select("SELECT a FROM t LIMIT -1").limit,
        Some(Expr::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(int(1)),
        })
    );
    assert_eq!(
        select("SELECT a FROM t LIMIT 1.5").limit,
        Some(Expr::Literal(Literal::Real(1.5)))
    );
    assert_eq!(select("SELECT a FROM t LIMIT a").limit, Some(col("a")));
    assert_eq!(
        select("SELECT a FROM t LIMIT 1 + 1").limit,
        Some(bin(BinaryOp::Add, int(1), int(1)))
    );
}
