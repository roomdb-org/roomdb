//! Constant folding: the folded form of each constant shape, the shapes it leaves alone, and that a
//! failing constant still fails where it did before.

use super::*;
use crate::ast::{AggregateFunc, BinaryOp, DataType, UnaryOp};
use crate::exec_error::ExecError;
use crate::execute::{bind_statement, execute_with};
use crate::output::Output;
use crate::result_set::ResultSet;
use crate::table_reads::TableReads;
use roomdb_sim::SimVfs;
use roomdb_storage::BTree;

fn expr(kind: BoundExprKind, data_type: DataType) -> BoundExpr {
    BoundExpr { kind, data_type }
}

fn lit(literal: Literal, data_type: DataType) -> BoundExpr {
    expr(BoundExprKind::Literal(literal), data_type)
}

fn int(i: i64) -> BoundExpr {
    lit(Literal::Integer(i), DataType::Integer)
}

fn null(data_type: DataType) -> BoundExpr {
    lit(Literal::Null, data_type)
}

fn text(s: &str) -> BoundExpr {
    lit(Literal::Text(s.to_owned()), DataType::Text)
}

fn column(column: usize, data_type: DataType) -> BoundExpr {
    expr(
        BoundExprKind::Column {
            relation: 0,
            column,
        },
        data_type,
    )
}

fn binary(op: BinaryOp, left: BoundExpr, right: BoundExpr, data_type: DataType) -> BoundExpr {
    expr(
        BoundExprKind::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
        },
        data_type,
    )
}

fn not(operand: BoundExpr) -> BoundExpr {
    expr(
        BoundExprKind::Unary {
            op: UnaryOp::Not,
            expr: Box::new(operand),
        },
        DataType::Boolean,
    )
}

fn cast(operand: BoundExpr, data_type: DataType) -> BoundExpr {
    expr(
        BoundExprKind::Cast {
            expr: Box::new(operand),
        },
        data_type,
    )
}

/// The literal the folded expression is, with its type.
fn folded_literal(expr_in: &BoundExpr) -> (Literal, DataType) {
    let folded = fold_expr(expr_in);
    match folded.kind {
        BoundExprKind::Literal(literal) => (literal, folded.data_type),
        other => panic!("expected a literal, got {other:?}"),
    }
}

#[test]
fn arithmetic_over_literals_folds_to_its_value() {
    // 1 + 2 * 3
    let sum = binary(
        BinaryOp::Add,
        int(1),
        binary(BinaryOp::Mul, int(2), int(3), DataType::Integer),
        DataType::Integer,
    );
    assert_eq!(
        folded_literal(&sum),
        (Literal::Integer(7), DataType::Integer)
    );
}

#[test]
fn a_real_result_folds_to_the_same_bits() {
    // 1.5 * 2
    let real = binary(
        BinaryOp::Mul,
        lit(Literal::Real(1.5), DataType::Real),
        int(2),
        DataType::Real,
    );
    assert_eq!(folded_literal(&real), (Literal::Real(3.0), DataType::Real));
}

#[test]
fn not_of_a_literal_folds() {
    assert_eq!(
        folded_literal(&not(lit(Literal::Boolean(true), DataType::Boolean))),
        (Literal::Boolean(false), DataType::Boolean)
    );
}

#[test]
fn a_cast_of_a_text_literal_folds_to_the_converted_value() {
    assert_eq!(
        folded_literal(&cast(text("5"), DataType::Integer)),
        (Literal::Integer(5), DataType::Integer)
    );
}

#[test]
fn a_cast_of_null_folds_to_null_and_keeps_its_type() {
    assert_eq!(
        folded_literal(&cast(null(DataType::Null), DataType::Integer)),
        (Literal::Null, DataType::Integer)
    );
}

#[test]
fn a_null_test_and_an_in_list_over_literals_fold() {
    let is_null = expr(
        BoundExprKind::IsNull {
            expr: Box::new(null(DataType::Null)),
            negated: false,
        },
        DataType::Boolean,
    );
    assert_eq!(
        folded_literal(&is_null),
        (Literal::Boolean(true), DataType::Boolean)
    );
    // NULL IN (1, 2) is NULL, not FALSE.
    let in_list = expr(
        BoundExprKind::In {
            expr: Box::new(null(DataType::Integer)),
            list: vec![int(1), int(2)],
            negated: false,
        },
        DataType::Boolean,
    );
    assert_eq!(folded_literal(&in_list), (Literal::Null, DataType::Boolean));
}

#[test]
fn a_case_over_literals_folds_to_the_taken_result() {
    // CASE WHEN FALSE THEN 1 ELSE 2 END
    let case = expr(
        BoundExprKind::Case {
            branches: vec![BoundWhen {
                condition: lit(Literal::Boolean(false), DataType::Boolean),
                result: int(1),
            }],
            else_result: Some(Box::new(int(2))),
        },
        DataType::Integer,
    );
    assert_eq!(
        folded_literal(&case),
        (Literal::Integer(2), DataType::Integer)
    );
}

#[test]
fn a_case_folds_past_a_failing_branch_that_is_not_taken() {
    // CASE WHEN TRUE THEN 1 ELSE 1 / 0 END: the ELSE is never evaluated, so the CASE is 1.
    let failing = binary(BinaryOp::Div, int(1), int(0), DataType::Integer);
    let case = expr(
        BoundExprKind::Case {
            branches: vec![BoundWhen {
                condition: lit(Literal::Boolean(true), DataType::Boolean),
                result: int(1),
            }],
            else_result: Some(Box::new(failing)),
        },
        DataType::Integer,
    );
    assert_eq!(
        folded_literal(&case),
        (Literal::Integer(1), DataType::Integer)
    );
}

#[test]
fn a_constant_that_fails_is_left_as_it_is_and_its_siblings_still_fold() {
    // (1 / 0) + (2 * 3): the division fails, so it stays, and the product folds.
    let division = binary(BinaryOp::Div, int(1), int(0), DataType::Integer);
    let sum = binary(
        BinaryOp::Add,
        division.clone(),
        binary(BinaryOp::Mul, int(2), int(3), DataType::Integer),
        DataType::Integer,
    );
    let folded = fold_expr(&sum);
    let BoundExprKind::Binary { left, right, .. } = folded.kind else {
        panic!("the sum must stay a sum");
    };
    assert_eq!(*left, division);
    assert_eq!(*right, int(6));
}

#[test]
fn a_constant_inside_a_column_expression_folds_and_the_column_stays() {
    // t.c = 1 + 2
    let filter = binary(
        BinaryOp::Eq,
        column(0, DataType::Integer),
        binary(BinaryOp::Add, int(1), int(2), DataType::Integer),
        DataType::Boolean,
    );
    assert_eq!(
        fold_expr(&filter),
        binary(
            BinaryOp::Eq,
            column(0, DataType::Integer),
            int(3),
            DataType::Boolean
        )
    );
}

#[test]
fn a_timestamp_constant_is_left_unfolded() {
    let timestamp = cast(text("2024-01-02"), DataType::Timestamp);
    assert_eq!(fold_expr(&timestamp), timestamp);
}

#[test]
fn an_aggregate_keeps_its_shape_and_folds_its_argument() {
    let aggregate = expr(
        BoundExprKind::Aggregate {
            func: AggregateFunc::Sum,
            arg: Some(Box::new(binary(
                BinaryOp::Add,
                column(0, DataType::Integer),
                binary(BinaryOp::Add, int(1), int(1), DataType::Integer),
                DataType::Integer,
            ))),
            distinct: false,
        },
        DataType::Integer,
    );
    let folded = fold_expr(&aggregate);
    let BoundExprKind::Aggregate { func, arg, .. } = folded.kind else {
        panic!("the aggregate must stay an aggregate");
    };
    assert_eq!(func, AggregateFunc::Sum);
    assert_eq!(
        *arg.expect("argument"),
        binary(
            BinaryOp::Add,
            column(0, DataType::Integer),
            int(2),
            DataType::Integer
        )
    );
}

/// A tree with the table `t (id INTEGER PRIMARY KEY, a INTEGER)`, then `sql` bound and folded.
fn folded_select(sql: &str) -> BoundSelect {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, "db", 4096, 64).unwrap();
    let txn = tree.begin().unwrap();
    let ddl = crate::parse("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)")
        .unwrap()
        .remove(0);
    execute_with(&mut tree, txn, &ddl, &mut TableReads::new()).unwrap();
    let statement = crate::parse(sql).unwrap().remove(0);
    let bound = bind_statement(&mut tree, txn, &statement).unwrap();
    tree.rollback(txn).unwrap();
    match fold_statement(bound) {
        BoundStatement::Select(select) => *select,
        other => panic!("expected a SELECT, got {other:?}"),
    }
}

#[test]
fn a_statement_folds_its_where_and_its_select_list() {
    let select = folded_select("SELECT a + (1 + 1) FROM t WHERE id = 2 * 3");
    let filter = select.filter.expect("a WHERE");
    assert_eq!(
        filter,
        binary(
            BinaryOp::Eq,
            column(0, DataType::Integer),
            int(6),
            DataType::Boolean
        )
    );
    assert_eq!(
        select.projection[0].expr,
        binary(
            BinaryOp::Add,
            column(1, DataType::Integer),
            int(2),
            DataType::Integer
        )
    );
}

#[test]
fn a_failing_constant_still_fails_on_the_first_row_that_reaches_it() {
    let vfs = SimVfs::new();
    let mut tree = BTree::create(&vfs, "db", 4096, 64).unwrap();
    let txn = tree.begin().unwrap();
    for sql in [
        "CREATE TABLE empty_t (id INTEGER PRIMARY KEY)",
        "CREATE TABLE full_t (id INTEGER PRIMARY KEY)",
        "INSERT INTO full_t VALUES (1), (2)",
    ] {
        let statement = crate::parse(sql).unwrap().remove(0);
        execute_with(&mut tree, txn, &statement, &mut TableReads::new()).unwrap();
    }
    // No row reaches the constant, so the query succeeds, as it did before folding.
    let empty = crate::parse("SELECT id FROM empty_t WHERE id = 1 / 0")
        .unwrap()
        .remove(0);
    for reads in [TableReads::new(), TableReads::unoptimized()] {
        let mut reads = reads;
        let output = execute_with(&mut tree, txn, &empty, &mut reads).unwrap();
        assert_eq!(
            output,
            Output::Rows(ResultSet {
                columns: vec!["id".to_owned()],
                rows: Vec::new(),
            })
        );
    }
    // Every row reaches it, so the first row fails.
    let full = crate::parse("SELECT id FROM full_t WHERE id = 1 / 0")
        .unwrap()
        .remove(0);
    for mut reads in [TableReads::new(), TableReads::unoptimized()] {
        let error = execute_with(&mut tree, txn, &full, &mut reads).unwrap_err();
        assert!(
            matches!(error, ExecError::Eval(_)),
            "expected a run-time error, got {error:?}"
        );
    }
    tree.rollback(txn).unwrap();
}

#[test]
fn literal_of_keeps_every_value_with_a_literal_form() {
    assert_eq!(literal_of(Value::Null), Some(Literal::Null));
    assert_eq!(literal_of(Value::Integer(-4)), Some(Literal::Integer(-4)));
    assert_eq!(literal_of(Value::Real(0.5)), Some(Literal::Real(0.5)));
    assert_eq!(
        literal_of(Value::Text("a".to_owned())),
        Some(Literal::Text("a".to_owned()))
    );
    assert_eq!(
        literal_of(Value::Blob(vec![1])),
        Some(Literal::Blob(vec![1]))
    );
    assert_eq!(
        literal_of(Value::Boolean(false)),
        Some(Literal::Boolean(false))
    );
    assert_eq!(literal_of(Value::Timestamp(0)), None);
}
