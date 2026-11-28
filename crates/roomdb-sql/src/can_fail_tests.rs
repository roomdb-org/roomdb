use super::*;
use crate::ast::{AggregateFunc, Literal};
use crate::bound_when::BoundWhen;

fn column(column: usize, data_type: DataType) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Column {
            relation: 0,
            column,
        },
        data_type,
    }
}

fn int(i: i64) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Literal(Literal::Integer(i)),
        data_type: DataType::Integer,
    }
}

fn binary(op: BinaryOp, left: BoundExpr, right: BoundExpr, data_type: DataType) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
        },
        data_type,
    }
}

fn cast(operand: BoundExpr, data_type: DataType) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Cast {
            expr: Box::new(operand),
        },
        data_type,
    }
}

#[test]
fn columns_and_literals_cannot_fail() {
    assert!(!can_fail(&column(0, DataType::Integer)));
    assert!(!can_fail(&int(1)));
}

#[test]
fn every_arithmetic_operator_can_fail() {
    for op in [
        BinaryOp::Add,
        BinaryOp::Sub,
        BinaryOp::Mul,
        BinaryOp::Div,
        BinaryOp::Mod,
    ] {
        let expr = binary(op, int(1), int(1), DataType::Integer);
        assert!(can_fail(&expr), "{op:?}");
    }
}

#[test]
fn comparisons_and_boolean_connectives_of_total_operands_cannot_fail() {
    let compare = binary(
        BinaryOp::Lt,
        column(0, DataType::Integer),
        int(3),
        DataType::Boolean,
    );
    assert!(!can_fail(&compare));
    let either = binary(
        BinaryOp::Or,
        compare.clone(),
        binary(
            BinaryOp::Eq,
            column(1, DataType::Text),
            column(1, DataType::Text),
            DataType::Boolean,
        ),
        DataType::Boolean,
    );
    assert!(!can_fail(&either));
}

#[test]
fn a_comparison_of_incomparable_types_can_fail() {
    let expr = binary(
        BinaryOp::Eq,
        column(0, DataType::Integer),
        column(1, DataType::Text),
        DataType::Boolean,
    );
    assert!(can_fail(&expr));
}

#[test]
fn a_failing_operand_makes_the_whole_predicate_fail() {
    let arithmetic = binary(BinaryOp::Div, int(1), int(0), DataType::Integer);
    let compare = binary(BinaryOp::Eq, arithmetic, int(1), DataType::Boolean);
    assert!(can_fail(&compare));
    let and = binary(
        BinaryOp::And,
        column(0, DataType::Boolean),
        compare,
        DataType::Boolean,
    );
    assert!(can_fail(&and));
}

#[test]
fn negation_fails_only_for_integers() {
    let neg = |operand: BoundExpr| BoundExpr {
        kind: BoundExprKind::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(operand),
        },
        data_type: DataType::Integer,
    };
    assert!(can_fail(&neg(column(0, DataType::Integer))));
    let real = BoundExpr {
        kind: BoundExprKind::Literal(Literal::Real(1.5)),
        data_type: DataType::Real,
    };
    assert!(!can_fail(&BoundExpr {
        kind: BoundExprKind::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(real),
        },
        data_type: DataType::Real,
    }));
}

#[test]
fn in_and_is_null_follow_their_operands() {
    let in_list = BoundExpr {
        kind: BoundExprKind::In {
            expr: Box::new(column(0, DataType::Integer)),
            list: vec![int(1), int(2)],
            negated: false,
        },
        data_type: DataType::Boolean,
    };
    assert!(!can_fail(&in_list));
    let in_with_division = BoundExpr {
        kind: BoundExprKind::In {
            expr: Box::new(column(0, DataType::Integer)),
            list: vec![binary(BinaryOp::Div, int(1), int(0), DataType::Integer)],
            negated: true,
        },
        data_type: DataType::Boolean,
    };
    assert!(can_fail(&in_with_division));
    let is_null = BoundExpr {
        kind: BoundExprKind::IsNull {
            expr: Box::new(column(0, DataType::Integer)),
            negated: true,
        },
        data_type: DataType::Boolean,
    };
    assert!(!can_fail(&is_null));
}

#[test]
fn case_fails_when_any_of_its_parts_can() {
    let total = BoundExpr {
        kind: BoundExprKind::Case {
            branches: vec![BoundWhen {
                condition: column(0, DataType::Boolean),
                result: int(1),
            }],
            else_result: Some(Box::new(int(2))),
        },
        data_type: DataType::Integer,
    };
    assert!(!can_fail(&total));
    let partial = BoundExpr {
        kind: BoundExprKind::Case {
            branches: vec![BoundWhen {
                condition: column(0, DataType::Boolean),
                result: binary(BinaryOp::Mod, int(1), int(0), DataType::Integer),
            }],
            else_result: None,
        },
        data_type: DataType::Integer,
    };
    assert!(can_fail(&partial));
}

#[test]
fn a_cast_to_the_same_type_and_a_cast_of_null_cannot_fail() {
    assert!(!can_fail(&cast(column(0, DataType::Text), DataType::Text)));
    assert!(!can_fail(&cast(
        BoundExpr {
            kind: BoundExprKind::Literal(Literal::Null),
            data_type: DataType::Null,
        },
        DataType::Integer,
    )));
}

fn text(s: &str) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Literal(Literal::Text(s.to_owned())),
        data_type: DataType::Text,
    }
}

#[test]
fn a_cast_of_a_column_that_changes_the_type_can_fail() {
    assert!(can_fail(&cast(
        column(0, DataType::Text),
        DataType::Integer
    )));
    assert!(can_fail(&cast(
        column(0, DataType::Timestamp),
        DataType::Text
    )));
    assert!(can_fail(&cast(
        column(0, DataType::Text),
        DataType::Timestamp
    )));
}

#[test]
fn a_constant_cast_that_fails_can_fail() {
    assert!(can_fail(&cast(text("x"), DataType::Integer)));
    assert!(can_fail(&cast(text("x"), DataType::Timestamp)));
}

#[test]
fn a_constant_cast_that_evaluates_cannot_fail() {
    assert!(!can_fail(&cast(text("5"), DataType::Integer)));
    assert!(!can_fail(&cast(int(1), DataType::Text)));
    assert!(!can_fail(&cast(text("2024-01-15"), DataType::Timestamp)));
    assert!(!can_fail(&cast(
        cast(text("2024-01-15"), DataType::Timestamp),
        DataType::Text
    )));
}

#[test]
fn an_aggregate_is_not_known_to_be_total() {
    let aggregate = BoundExpr {
        kind: BoundExprKind::Aggregate {
            func: AggregateFunc::Count,
            arg: None,
            distinct: false,
        },
        data_type: DataType::Integer,
    };
    assert!(can_fail(&aggregate));
}

#[test]
fn none_can_fail_needs_every_expression_to_be_total() {
    let total = binary(
        BinaryOp::Eq,
        column(0, DataType::Integer),
        int(1),
        DataType::Boolean,
    );
    let fallible = binary(
        BinaryOp::Add,
        column(0, DataType::Integer),
        int(1),
        DataType::Integer,
    );
    assert!(none_can_fail([&total]));
    assert!(none_can_fail(std::iter::empty::<&BoundExpr>()));
    assert!(!none_can_fail([&total, &fallible]));
    assert!(!none_can_fail([&fallible, &total]));
}
