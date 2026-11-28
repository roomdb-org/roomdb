//! Evaluation of bound expressions over one row, with SQL's three-valued logic.
//!
//! A row is the values of the base relation in column order. An expression with no column
//! reference is evaluated over an empty row.
//!
//! NULL is a value of every type. A comparison or arithmetic operation with a NULL operand is NULL,
//! NOT NULL is NULL, and AND and OR follow the standard truth tables. Only TRUE keeps a row, so a
//! condition is read through [`is_true`], which accepts TRUE alone.
//!
//! Both operands of AND and OR are always evaluated, so a run-time error on either side is reported
//! even when the other side already decides the result.
//!
//! INTEGER and REAL compare as REAL. INTEGER arithmetic is checked and truncates toward zero.
//! Division by zero is an error for both types. A REAL result that is infinite or NaN is an error.
//! A REAL zero result is stored as +0.0, so that -0.0 and +0.0 are one value everywhere.

use std::cmp::Ordering;

use crate::ast::{BinaryOp, Literal, UnaryOp};
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::eval_case::eval_case;
use crate::eval_cast::cast_value;
use crate::eval_error::EvalError;
use crate::value::Value;

/// Evaluates `expr` over `row`.
///
/// # Errors
///
/// - [`EvalError::IntegerOverflow`] when INTEGER arithmetic leaves the range of i64.
/// - [`EvalError::DivisionByZero`] when the right operand of `/` is zero.
/// - [`EvalError::RealNotFinite`] when a REAL result is infinite or NaN.
/// - [`EvalError::MissingColumn`] and [`EvalError::TypeMismatch`] when the expression does not
///   match the row. A bound expression does not produce these.
pub(crate) fn eval(expr: &BoundExpr, row: &[Value]) -> Result<Value, EvalError> {
    match &expr.kind {
        BoundExprKind::Column { column, .. } => row
            .get(*column)
            .cloned()
            .ok_or(EvalError::MissingColumn { column: *column }),
        BoundExprKind::Literal(literal) => Ok(literal_value(literal)),
        BoundExprKind::Unary { op, expr } => {
            let value = eval(expr, row)?;
            unary(*op, &value)
        }
        BoundExprKind::Binary { op, left, right } => {
            let left = eval(left, row)?;
            let right = eval(right, row)?;
            binary(*op, &left, &right)
        }
        BoundExprKind::IsNull { expr, negated } => {
            let value = eval(expr, row)?;
            Ok(Value::Boolean(value.is_null() != *negated))
        }
        BoundExprKind::In {
            expr: tested,
            list,
            negated,
        } => {
            // Every item is evaluated, as both operands of AND and OR are.
            let value = eval(tested, row)?;
            let items = list
                .iter()
                .map(|item| eval(item, row))
                .collect::<Result<Vec<_>, _>>()?;
            in_list(&value, &items, *negated)
        }
        BoundExprKind::Case {
            branches,
            else_result,
        } => eval_case(branches, else_result.as_deref(), expr.data_type, row),
        BoundExprKind::Cast { expr: operand } => {
            let value = eval(operand, row)?;
            cast_value(&value, expr.data_type)
        }
        BoundExprKind::Aggregate { .. } => Err(EvalError::Unsupported {
            operator: "aggregate",
        }),
    }
}

/// `value IN (items)` under three-valued logic. TRUE when some item equals the value. Otherwise NULL
/// when the value or some item is NULL, since the comparison with that NULL is unknown. Otherwise
/// FALSE. `NOT IN` negates TRUE and FALSE, and NULL stays NULL.
fn in_list(value: &Value, items: &[Value], negated: bool) -> Result<Value, EvalError> {
    let mut found = false;
    let mut unknown = value.is_null();
    for item in items {
        if value.is_null() || item.is_null() {
            unknown = true;
        } else if order(value, item)? == Some(Ordering::Equal) {
            found = true;
        }
    }
    Ok(if found {
        Value::Boolean(!negated)
    } else if unknown {
        Value::Null
    } else {
        Value::Boolean(negated)
    })
}

/// Whether a condition value keeps a row. Only TRUE does. NULL and FALSE both drop the row.
pub(crate) fn is_true(value: &Value) -> bool {
    matches!(value, Value::Boolean(true))
}

fn literal_value(literal: &Literal) -> Value {
    match literal {
        Literal::Integer(i) => Value::Integer(*i),
        Literal::Real(r) => Value::Real(*r),
        Literal::Text(s) => Value::Text(s.clone()),
        Literal::Blob(b) => Value::Blob(b.clone()),
        Literal::Boolean(b) => Value::Boolean(*b),
        Literal::Null => Value::Null,
    }
}

fn unary(op: UnaryOp, value: &Value) -> Result<Value, EvalError> {
    match op {
        UnaryOp::Not => Ok(match truth(value, "NOT")? {
            Some(b) => Value::Boolean(!b),
            None => Value::Null,
        }),
        UnaryOp::Plus => match value {
            Value::Integer(_) | Value::Real(_) | Value::Null => Ok(value.clone()),
            _ => Err(EvalError::TypeMismatch { operator: "+" }),
        },
        UnaryOp::Neg => match value {
            Value::Integer(i) => i
                .checked_neg()
                .map(Value::Integer)
                .ok_or(EvalError::IntegerOverflow { operator: "-" }),
            Value::Real(r) => Ok(Value::Real(normal_real(-*r))),
            Value::Null => Ok(Value::Null),
            _ => Err(EvalError::TypeMismatch { operator: "-" }),
        },
    }
}

fn binary(op: BinaryOp, left: &Value, right: &Value) -> Result<Value, EvalError> {
    match op {
        BinaryOp::And => logic_and(left, right),
        BinaryOp::Or => logic_or(left, right),
        BinaryOp::Eq => comparison(left, right, Ordering::is_eq),
        BinaryOp::NotEq => comparison(left, right, Ordering::is_ne),
        BinaryOp::Lt => comparison(left, right, Ordering::is_lt),
        BinaryOp::LtEq => comparison(left, right, Ordering::is_le),
        BinaryOp::Gt => comparison(left, right, Ordering::is_gt),
        BinaryOp::GtEq => comparison(left, right, Ordering::is_ge),
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
            arithmetic(op, left, right)
        }
    }
}

/// The truth value of an operand: `Some` of a boolean, or `None` for NULL.
fn truth(value: &Value, operator: &'static str) -> Result<Option<bool>, EvalError> {
    match value {
        Value::Boolean(b) => Ok(Some(*b)),
        Value::Null => Ok(None),
        _ => Err(EvalError::TypeMismatch { operator }),
    }
}

fn logic_and(left: &Value, right: &Value) -> Result<Value, EvalError> {
    let left = truth(left, "AND")?;
    let right = truth(right, "AND")?;
    Ok(match (left, right) {
        (Some(false), _) | (_, Some(false)) => Value::Boolean(false),
        (Some(true), Some(true)) => Value::Boolean(true),
        _ => Value::Null,
    })
}

fn logic_or(left: &Value, right: &Value) -> Result<Value, EvalError> {
    let left = truth(left, "OR")?;
    let right = truth(right, "OR")?;
    Ok(match (left, right) {
        (Some(true), _) | (_, Some(true)) => Value::Boolean(true),
        (Some(false), Some(false)) => Value::Boolean(false),
        _ => Value::Null,
    })
}

/// Compares two operands. `holds` picks the outcome from the ordering. A NULL on either side gives
/// NULL, and so does an operand pair that does not order, which only a NaN can be.
fn comparison(
    left: &Value,
    right: &Value,
    holds: fn(Ordering) -> bool,
) -> Result<Value, EvalError> {
    if left.is_null() || right.is_null() {
        return Ok(Value::Null);
    }
    Ok(match order(left, right)? {
        Some(ordering) => Value::Boolean(holds(ordering)),
        None => Value::Null,
    })
}

/// The order of two non-NULL values. INTEGER and REAL compare as REAL. TEXT and BLOB compare
/// bytewise, BOOLEAN puts false before true, and TIMESTAMP compares in time order.
fn order(left: &Value, right: &Value) -> Result<Option<Ordering>, EvalError> {
    Ok(match (left, right) {
        (Value::Integer(a), Value::Integer(b)) => Some(a.cmp(b)),
        (Value::Integer(a), Value::Real(b)) => (*a as f64).partial_cmp(b),
        (Value::Real(a), Value::Integer(b)) => a.partial_cmp(&(*b as f64)),
        (Value::Real(a), Value::Real(b)) => a.partial_cmp(b),
        (Value::Text(a), Value::Text(b)) => Some(a.cmp(b)),
        (Value::Blob(a), Value::Blob(b)) => Some(a.cmp(b)),
        (Value::Boolean(a), Value::Boolean(b)) => Some(a.cmp(b)),
        (Value::Timestamp(a), Value::Timestamp(b)) => Some(a.cmp(b)),
        _ => {
            return Err(EvalError::TypeMismatch {
                operator: "comparison",
            });
        }
    })
}

fn arithmetic(op: BinaryOp, left: &Value, right: &Value) -> Result<Value, EvalError> {
    if left.is_null() || right.is_null() {
        return Ok(Value::Null);
    }
    match (left, right) {
        (Value::Integer(a), Value::Integer(b)) => integer(op, *a, *b).map(Value::Integer),
        _ => {
            let operator = symbol(op);
            real(op, as_real(left, operator)?, as_real(right, operator)?)
        }
    }
}

fn integer(op: BinaryOp, a: i64, b: i64) -> Result<i64, EvalError> {
    let operator = symbol(op);
    let result = match op {
        BinaryOp::Add => a.checked_add(b),
        BinaryOp::Sub => a.checked_sub(b),
        BinaryOp::Mul => a.checked_mul(b),
        BinaryOp::Div => {
            if b == 0 {
                return Err(EvalError::DivisionByZero);
            }
            // Rust's integer division truncates toward zero. MIN / -1 has no result in i64.
            a.checked_div(b)
        }
        BinaryOp::Mod => {
            if b == 0 {
                return Err(EvalError::DivisionByZero);
            }
            // Rust's `%` truncates, so the sign follows the dividend. MIN % -1 is 0, which
            // wrapping_rem gives where checked_rem would report overflow.
            Some(a.wrapping_rem(b))
        }
        _ => return Err(EvalError::Unsupported { operator }),
    };
    result.ok_or(EvalError::IntegerOverflow { operator })
}

fn real(op: BinaryOp, a: f64, b: f64) -> Result<Value, EvalError> {
    let operator = symbol(op);
    let result = match op {
        BinaryOp::Add => a + b,
        BinaryOp::Sub => a - b,
        BinaryOp::Mul => a * b,
        BinaryOp::Div => {
            if b == 0.0 {
                return Err(EvalError::DivisionByZero);
            }
            a / b
        }
        // `%` takes INTEGER operands only, and the binder refuses a REAL one.
        BinaryOp::Mod => return Err(EvalError::TypeMismatch { operator }),
        _ => return Err(EvalError::Unsupported { operator }),
    };
    if !result.is_finite() {
        return Err(EvalError::RealNotFinite { operator });
    }
    Ok(Value::Real(normal_real(result)))
}

fn as_real(value: &Value, operator: &'static str) -> Result<f64, EvalError> {
    match value {
        Value::Integer(i) => Ok(*i as f64),
        Value::Real(r) => Ok(*r),
        _ => Err(EvalError::TypeMismatch { operator }),
    }
}

/// Turns -0.0 into +0.0, so the two are one value.
pub(crate) fn normal_real(value: f64) -> f64 {
    if value == 0.0 { 0.0 } else { value }
}

fn symbol(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Eq => "=",
        BinaryOp::NotEq => "<>",
        BinaryOp::Lt => "<",
        BinaryOp::LtEq => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::GtEq => ">=",
        BinaryOp::And => "AND",
        BinaryOp::Or => "OR",
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Mod => "%",
    }
}

#[cfg(test)]
#[path = "eval_tests.rs"]
mod tests;
