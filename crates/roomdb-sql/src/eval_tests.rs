//! Unit tests for the evaluator: NULL propagation, three-valued logic, comparisons across types,
//! and integer and REAL arithmetic including its errors.

use super::*;
use crate::ast::DataType;

fn lit(literal: Literal, data_type: DataType) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Literal(literal),
        data_type,
    }
}

fn int(value: i64) -> BoundExpr {
    lit(Literal::Integer(value), DataType::Integer)
}

fn real(value: f64) -> BoundExpr {
    lit(Literal::Real(value), DataType::Real)
}

fn boolean(value: bool) -> BoundExpr {
    lit(Literal::Boolean(value), DataType::Boolean)
}

fn text(value: &str) -> BoundExpr {
    lit(Literal::Text(value.to_owned()), DataType::Text)
}

fn blob(value: &[u8]) -> BoundExpr {
    lit(Literal::Blob(value.to_vec()), DataType::Blob)
}

fn null() -> BoundExpr {
    lit(Literal::Null, DataType::Null)
}

fn bin(op: BinaryOp, left: BoundExpr, right: BoundExpr) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
        },
        data_type: DataType::Null,
    }
}

fn not(expr: BoundExpr) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Unary {
            op: UnaryOp::Not,
            expr: Box::new(expr),
        },
        data_type: DataType::Boolean,
    }
}

fn neg(expr: BoundExpr) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(expr),
        },
        data_type: DataType::Null,
    }
}

fn is_null(expr: BoundExpr, negated: bool) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::IsNull {
            expr: Box::new(expr),
            negated,
        },
        data_type: DataType::Boolean,
    }
}

fn column(position: usize) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Column {
            relation: 0,
            column: position,
        },
        data_type: DataType::Null,
    }
}

/// Evaluates an expression with no column references.
fn value(expr: &BoundExpr) -> Result<Value, EvalError> {
    eval(expr, &[])
}

fn ok(expr: &BoundExpr) -> Value {
    value(expr).unwrap_or_else(|e| panic!("should evaluate, got {e}"))
}

fn as_real(value: &Value) -> f64 {
    match value {
        Value::Real(r) => *r,
        other => panic!("expected REAL, got {other:?}"),
    }
}

#[test]
fn literals_evaluate_to_their_values() {
    assert_eq!(ok(&int(7)), Value::Integer(7));
    assert_eq!(ok(&real(1.5)), Value::Real(1.5));
    assert_eq!(ok(&text("a")), Value::Text("a".to_owned()));
    assert_eq!(ok(&blob(&[1, 2])), Value::Blob(vec![1, 2]));
    assert_eq!(ok(&boolean(true)), Value::Boolean(true));
    assert_eq!(ok(&null()), Value::Null);
}

#[test]
fn null_operand_makes_every_arithmetic_operator_null() {
    for op in [BinaryOp::Add, BinaryOp::Sub, BinaryOp::Mul, BinaryOp::Div] {
        assert_eq!(ok(&bin(op, null(), int(2))), Value::Null, "{op:?} left");
        assert_eq!(ok(&bin(op, int(2), null())), Value::Null, "{op:?} right");
        assert_eq!(ok(&bin(op, real(2.0), null())), Value::Null, "{op:?} REAL");
        assert_eq!(ok(&bin(op, null(), null())), Value::Null, "{op:?} both");
    }
    assert_eq!(ok(&neg(null())), Value::Null);
}

#[test]
fn null_operand_makes_every_comparison_null() {
    let ops = [
        BinaryOp::Eq,
        BinaryOp::NotEq,
        BinaryOp::Lt,
        BinaryOp::LtEq,
        BinaryOp::Gt,
        BinaryOp::GtEq,
    ];
    for op in ops {
        assert_eq!(ok(&bin(op, null(), int(1))), Value::Null, "{op:?} left");
        assert_eq!(ok(&bin(op, text("a"), null())), Value::Null, "{op:?} right");
        assert_eq!(
            ok(&bin(op, boolean(true), null())),
            Value::Null,
            "{op:?} bool"
        );
        assert_eq!(ok(&bin(op, blob(&[]), null())), Value::Null, "{op:?} blob");
    }
}

#[test]
fn and_follows_the_three_valued_truth_table() {
    let t = || boolean(true);
    let f = || boolean(false);
    let u = null;
    let cases = [
        (t(), t(), Value::Boolean(true)),
        (t(), f(), Value::Boolean(false)),
        (t(), u(), Value::Null),
        (f(), t(), Value::Boolean(false)),
        (f(), f(), Value::Boolean(false)),
        (f(), u(), Value::Boolean(false)),
        (u(), t(), Value::Null),
        (u(), f(), Value::Boolean(false)),
        (u(), u(), Value::Null),
    ];
    for (left, right, expected) in cases {
        assert_eq!(ok(&bin(BinaryOp::And, left, right)), expected);
    }
}

#[test]
fn or_follows_the_three_valued_truth_table() {
    let t = || boolean(true);
    let f = || boolean(false);
    let u = null;
    let cases = [
        (t(), t(), Value::Boolean(true)),
        (t(), f(), Value::Boolean(true)),
        (t(), u(), Value::Boolean(true)),
        (f(), t(), Value::Boolean(true)),
        (f(), f(), Value::Boolean(false)),
        (f(), u(), Value::Null),
        (u(), t(), Value::Boolean(true)),
        (u(), f(), Value::Null),
        (u(), u(), Value::Null),
    ];
    for (left, right, expected) in cases {
        assert_eq!(ok(&bin(BinaryOp::Or, left, right)), expected);
    }
}

#[test]
fn not_is_three_valued() {
    assert_eq!(ok(&not(boolean(true))), Value::Boolean(false));
    assert_eq!(ok(&not(boolean(false))), Value::Boolean(true));
    assert_eq!(ok(&not(null())), Value::Null);
}

#[test]
fn is_null_is_never_null() {
    assert_eq!(ok(&is_null(null(), false)), Value::Boolean(true));
    assert_eq!(ok(&is_null(null(), true)), Value::Boolean(false));
    assert_eq!(ok(&is_null(int(0), false)), Value::Boolean(false));
    assert_eq!(ok(&is_null(int(0), true)), Value::Boolean(true));
}

#[test]
fn only_true_keeps_a_row() {
    assert!(is_true(&Value::Boolean(true)));
    assert!(!is_true(&Value::Boolean(false)));
    assert!(!is_true(&Value::Null));
    assert!(!is_true(&Value::Integer(1)));
}

#[test]
fn integer_and_integer_comparisons() {
    assert_eq!(ok(&bin(BinaryOp::Eq, int(2), int(2))), Value::Boolean(true));
    assert_eq!(
        ok(&bin(BinaryOp::NotEq, int(2), int(3))),
        Value::Boolean(true)
    );
    assert_eq!(ok(&bin(BinaryOp::Lt, int(2), int(3))), Value::Boolean(true));
    assert_eq!(
        ok(&bin(BinaryOp::LtEq, int(3), int(3))),
        Value::Boolean(true)
    );
    assert_eq!(
        ok(&bin(BinaryOp::Gt, int(2), int(3))),
        Value::Boolean(false)
    );
    assert_eq!(
        ok(&bin(BinaryOp::GtEq, int(2), int(3))),
        Value::Boolean(false)
    );
}

#[test]
fn integer_and_real_compare_as_real() {
    assert_eq!(
        ok(&bin(BinaryOp::Eq, int(2), real(2.0))),
        Value::Boolean(true)
    );
    assert_eq!(
        ok(&bin(BinaryOp::Lt, int(2), real(2.5))),
        Value::Boolean(true)
    );
    assert_eq!(
        ok(&bin(BinaryOp::Gt, real(2.5), int(2))),
        Value::Boolean(true)
    );
    assert_eq!(
        ok(&bin(BinaryOp::LtEq, real(1.5), int(1))),
        Value::Boolean(false)
    );
}

#[test]
fn real_comparison_treats_negative_zero_as_zero() {
    assert_eq!(
        ok(&bin(BinaryOp::Eq, real(-0.0), real(0.0))),
        Value::Boolean(true)
    );
    assert_eq!(
        ok(&bin(BinaryOp::Eq, real(-0.0), int(0))),
        Value::Boolean(true)
    );
}

#[test]
fn every_comparison_over_each_numeric_pair() {
    // Order of the six operators: =, <>, <, <=, >, >=.
    let greater = [false, true, false, false, true, true];
    let equal = [true, false, false, true, false, true];
    let ops = [
        BinaryOp::Eq,
        BinaryOp::NotEq,
        BinaryOp::Lt,
        BinaryOp::LtEq,
        BinaryOp::Gt,
        BinaryOp::GtEq,
    ];
    let cases: [(BoundExpr, BoundExpr, [bool; 6]); 8] = [
        (int(7), int(2), greater),
        (int(7), real(2.0), greater),
        (real(7.0), int(2), greater),
        (real(7.0), real(2.0), greater),
        (int(2), int(2), equal),
        (int(2), real(2.0), equal),
        (real(2.0), int(2), equal),
        (real(2.0), real(2.0), equal),
    ];
    for (left, right, expected) in cases {
        for (op, want) in ops.into_iter().zip(expected) {
            assert_eq!(
                ok(&bin(op, left.clone(), right.clone())),
                Value::Boolean(want),
                "{op:?} on {left:?} and {right:?}"
            );
        }
    }
}

#[test]
fn every_arithmetic_operator_over_each_numeric_pair() {
    // 7 and 2: the sum, the difference, the product and the quotient. The quotient of two
    // INTEGERs is truncated. Any REAL operand makes every result REAL, and the quotient is exact.
    let integers = [
        Value::Integer(9),
        Value::Integer(5),
        Value::Integer(14),
        Value::Integer(3),
    ];
    let reals = [
        Value::Real(9.0),
        Value::Real(5.0),
        Value::Real(14.0),
        Value::Real(3.5),
    ];
    let ops = [BinaryOp::Add, BinaryOp::Sub, BinaryOp::Mul, BinaryOp::Div];
    let cases: [(BoundExpr, BoundExpr, [Value; 4]); 4] = [
        (int(7), int(2), integers),
        (int(7), real(2.0), reals.clone()),
        (real(7.0), int(2), reals.clone()),
        (real(7.0), real(2.0), reals),
    ];
    for (left, right, expected) in cases {
        for (op, want) in ops.into_iter().zip(expected) {
            assert_eq!(
                ok(&bin(op, left.clone(), right.clone())),
                want,
                "{op:?} on {left:?} and {right:?}"
            );
        }
    }
}

#[test]
fn text_compares_bytewise() {
    // Bytewise, so uppercase letters sort before lowercase.
    assert_eq!(
        ok(&bin(BinaryOp::Lt, text("B"), text("a"))),
        Value::Boolean(true)
    );
    assert_eq!(
        ok(&bin(BinaryOp::Lt, text("ab"), text("abc"))),
        Value::Boolean(true)
    );
    assert_eq!(
        ok(&bin(BinaryOp::Eq, text("x"), text("x"))),
        Value::Boolean(true)
    );
}

#[test]
fn blob_compares_bytewise() {
    assert_eq!(
        ok(&bin(BinaryOp::Lt, blob(&[0x01]), blob(&[0x00, 0xff]))),
        Value::Boolean(false)
    );
    assert_eq!(
        ok(&bin(BinaryOp::Lt, blob(&[0x00, 0xff]), blob(&[0x01]))),
        Value::Boolean(true)
    );
}

#[test]
fn boolean_puts_false_before_true() {
    assert_eq!(
        ok(&bin(BinaryOp::Lt, boolean(false), boolean(true))),
        Value::Boolean(true)
    );
    assert_eq!(
        ok(&bin(BinaryOp::Gt, boolean(true), boolean(false))),
        Value::Boolean(true)
    );
    assert_eq!(
        ok(&bin(BinaryOp::Eq, boolean(true), boolean(true))),
        Value::Boolean(true)
    );
}

#[test]
fn mismatched_operand_types_are_a_type_error() {
    let err = value(&bin(BinaryOp::Eq, text("1"), int(1))).unwrap_err();
    assert!(matches!(err, EvalError::TypeMismatch { .. }), "{err:?}");
}

#[test]
fn integer_addition_subtraction_and_multiplication() {
    assert_eq!(ok(&bin(BinaryOp::Add, int(2), int(3))), Value::Integer(5));
    assert_eq!(ok(&bin(BinaryOp::Sub, int(2), int(3))), Value::Integer(-1));
    assert_eq!(
        ok(&bin(BinaryOp::Mul, int(-4), int(3))),
        Value::Integer(-12)
    );
}

#[test]
fn integer_overflow_is_an_error() {
    let add = value(&bin(BinaryOp::Add, int(i64::MAX), int(1))).unwrap_err();
    assert_eq!(add, EvalError::IntegerOverflow { operator: "+" });
    let sub = value(&bin(BinaryOp::Sub, int(i64::MIN), int(1))).unwrap_err();
    assert_eq!(sub, EvalError::IntegerOverflow { operator: "-" });
    let mul = value(&bin(BinaryOp::Mul, int(i64::MAX), int(2))).unwrap_err();
    assert_eq!(mul, EvalError::IntegerOverflow { operator: "*" });
    let negate = value(&neg(int(i64::MIN))).unwrap_err();
    assert_eq!(negate, EvalError::IntegerOverflow { operator: "-" });
    let div = value(&bin(BinaryOp::Div, int(i64::MIN), int(-1))).unwrap_err();
    assert_eq!(div, EvalError::IntegerOverflow { operator: "/" });
}

#[test]
fn integer_division_by_zero_is_an_error() {
    assert_eq!(
        value(&bin(BinaryOp::Div, int(1), int(0))).unwrap_err(),
        EvalError::DivisionByZero
    );
}

#[test]
fn real_division_by_zero_is_an_error() {
    assert_eq!(
        value(&bin(BinaryOp::Div, real(1.0), real(0.0))).unwrap_err(),
        EvalError::DivisionByZero
    );
    assert_eq!(
        value(&bin(BinaryOp::Div, real(0.0), real(0.0))).unwrap_err(),
        EvalError::DivisionByZero
    );
    assert_eq!(
        value(&bin(BinaryOp::Div, int(1), real(-0.0))).unwrap_err(),
        EvalError::DivisionByZero
    );
}

#[test]
fn integer_division_truncates_toward_zero() {
    assert_eq!(ok(&bin(BinaryOp::Div, int(7), int(2))), Value::Integer(3));
    assert_eq!(ok(&bin(BinaryOp::Div, int(-7), int(2))), Value::Integer(-3));
    assert_eq!(ok(&bin(BinaryOp::Div, int(7), int(-2))), Value::Integer(-3));
    assert_eq!(ok(&bin(BinaryOp::Div, int(-7), int(-2))), Value::Integer(3));
    assert_eq!(ok(&bin(BinaryOp::Div, int(1), int(2))), Value::Integer(0));
}

#[test]
fn real_division_keeps_the_fraction() {
    assert_eq!(
        ok(&bin(BinaryOp::Div, real(7.0), real(2.0))),
        Value::Real(3.5)
    );
    assert_eq!(ok(&bin(BinaryOp::Div, int(7), real(2.0))), Value::Real(3.5));
}

#[test]
fn mixed_arithmetic_is_real() {
    assert_eq!(ok(&bin(BinaryOp::Add, int(1), real(2.5))), Value::Real(3.5));
    assert_eq!(ok(&bin(BinaryOp::Mul, real(0.5), int(4))), Value::Real(2.0));
}

#[test]
fn real_overflow_to_infinity_is_an_error() {
    let err = value(&bin(BinaryOp::Mul, real(1e308), real(10.0))).unwrap_err();
    assert_eq!(err, EvalError::RealNotFinite { operator: "*" });
}

#[test]
fn real_nan_result_is_an_error() {
    // Infinity minus infinity is NaN. The operands are literals, which the binder accepts.
    let nan = bin(BinaryOp::Sub, real(f64::INFINITY), real(f64::INFINITY));
    let err = value(&nan).unwrap_err();
    assert_eq!(err, EvalError::RealNotFinite { operator: "-" });
}

#[test]
fn negative_zero_result_is_stored_as_positive_zero() {
    let result = ok(&bin(BinaryOp::Mul, real(0.0), real(-1.0)));
    assert!(as_real(&result).is_sign_positive(), "{result:?}");
    let negated = ok(&neg(real(0.0)));
    assert!(as_real(&negated).is_sign_positive(), "{negated:?}");
}

#[test]
fn unary_minus_and_plus() {
    assert_eq!(ok(&neg(int(5))), Value::Integer(-5));
    assert_eq!(ok(&neg(real(2.5))), Value::Real(-2.5));
    assert_eq!(
        ok(&BoundExpr {
            kind: BoundExprKind::Unary {
                op: UnaryOp::Plus,
                expr: Box::new(int(3)),
            },
            data_type: DataType::Integer,
        }),
        Value::Integer(3)
    );
}

#[test]
fn modulo_sign_follows_the_dividend() {
    let rem = |a, b| ok(&bin(BinaryOp::Mod, int(a), int(b)));
    assert_eq!(rem(7, 3), Value::Integer(1));
    assert_eq!(rem(7, -3), Value::Integer(1));
    assert_eq!(rem(-7, 3), Value::Integer(-1));
    assert_eq!(rem(-7, -3), Value::Integer(-1));
    assert_eq!(rem(6, 3), Value::Integer(0));
    assert_eq!(rem(-6, 3), Value::Integer(0));
    assert_eq!(rem(2, 5), Value::Integer(2));
    assert_eq!(rem(0, -5), Value::Integer(0));
}

#[test]
fn modulo_at_the_integer_limits() {
    let rem = |a, b| ok(&bin(BinaryOp::Mod, int(a), int(b)));
    // MIN / -1 overflows, but MIN % -1 has the result 0.
    assert_eq!(rem(i64::MIN, -1), Value::Integer(0));
    assert_eq!(rem(i64::MIN, 1), Value::Integer(0));
    assert_eq!(rem(i64::MIN, i64::MAX), Value::Integer(-1));
    assert_eq!(rem(i64::MAX, i64::MIN), Value::Integer(i64::MAX));
    assert_eq!(rem(i64::MIN, i64::MIN), Value::Integer(0));
    assert_eq!(rem(i64::MIN, 10), Value::Integer(-8));
}

#[test]
fn modulo_by_zero_is_division_by_zero() {
    for dividend in [0, 1, -1, i64::MIN, i64::MAX] {
        assert_eq!(
            value(&bin(BinaryOp::Mod, int(dividend), int(0))).unwrap_err(),
            EvalError::DivisionByZero,
            "{dividend} % 0"
        );
    }
}

#[test]
fn modulo_with_null_is_null_before_the_zero_test() {
    let rem = |a, b| ok(&bin(BinaryOp::Mod, a, b));
    assert_eq!(rem(null(), int(0)), Value::Null);
    assert_eq!(rem(null(), int(3)), Value::Null);
    assert_eq!(rem(int(3), null()), Value::Null);
    assert_eq!(rem(int(0), null()), Value::Null);
    assert_eq!(rem(null(), null()), Value::Null);
}

#[test]
fn modulo_refuses_a_real_operand() {
    // The binder refuses these. Evaluated unbound, they are a type mismatch, never a REAL result.
    for (left, right) in [
        (real(7.0), int(2)),
        (int(7), real(2.0)),
        (real(7.0), real(2.0)),
        (int(7), real(0.0)),
    ] {
        assert_eq!(
            value(&bin(BinaryOp::Mod, left, right)).unwrap_err(),
            EvalError::TypeMismatch { operator: "%" }
        );
    }
}

proptest::proptest! {
    #[test]
    fn modulo_matches_truncated_remainder(
        a in proptest::prelude::any::<i64>(),
        b in proptest::prelude::any::<i64>(),
    ) {
        let got = value(&bin(BinaryOp::Mod, int(a), int(b)));
        if b == 0 {
            proptest::prop_assert_eq!(got, Err(EvalError::DivisionByZero));
        } else {
            // The reference works in i128, where MIN % -1 does not overflow: a - b * trunc(a / b).
            let (a, b) = (i128::from(a), i128::from(b));
            let reference = a - b * (a / b);
            proptest::prop_assert!(reference.abs() < b.abs());
            proptest::prop_assert!(reference == 0 || (reference < 0) == (a < 0));
            let reference = i64::try_from(reference).unwrap();
            proptest::prop_assert_eq!(got, Ok(Value::Integer(reference)));
        }
    }

    #[test]
    fn modulo_matches_on_small_operands(a in -20i64..=20, b in -6i64..=6) {
        // Small ranges hit zero divisors, exact multiples and negative signs often.
        let got = value(&bin(BinaryOp::Mod, int(a), int(b)));
        if b == 0 {
            proptest::prop_assert_eq!(got, Err(EvalError::DivisionByZero));
        } else {
            proptest::prop_assert_eq!(got, Ok(Value::Integer(a - b * (a / b))));
        }
    }
}

#[test]
fn column_reads_the_row() {
    let row = vec![Value::Integer(10), Value::Text("x".to_owned())];
    assert_eq!(eval(&column(1), &row), Ok(Value::Text("x".to_owned())));
    assert_eq!(
        eval(&column(5), &row),
        Err(EvalError::MissingColumn { column: 5 })
    );
}
