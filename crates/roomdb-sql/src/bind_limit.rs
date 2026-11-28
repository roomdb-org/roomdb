//! Binding of LIMIT. The count is a constant expression, folded to its value here.

use crate::ast::{BinaryOp, DataType, Expr, Literal, UnaryOp};
use crate::bind_expr::bind_expr;
use crate::bind_types::mismatch;
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::bound_limit::BoundLimit;
use crate::error::{Error, Result};
use crate::scope::Scope;

/// Binds an optional `LIMIT` count. It must be an INTEGER expression with no column references,
/// and its value must not be negative.
pub(crate) fn bind_limit(scope: &Scope, limit: Option<&Expr>) -> Result<Option<BoundLimit>> {
    let count = bind_count(scope, "LIMIT", invalid_limit, limit)?;
    Ok(count.map(|count| BoundLimit { count }))
}

/// Binds an optional row count, which is a `LIMIT` or an `OFFSET`. `clause` names it in the
/// messages, and `invalid` builds the error for a value that is not a usable count.
pub(crate) fn bind_count(
    scope: &Scope,
    clause: &str,
    invalid: fn(String) -> Error,
    count: Option<&Expr>,
) -> Result<Option<u64>> {
    let Some(count) = count else {
        return Ok(None);
    };
    let bound = bind_expr(scope, count)?;
    if has_column(&bound) {
        return Err(invalid(format!("{clause} cannot refer to a column")));
    }
    if bound.data_type != DataType::Integer {
        return Err(mismatch(clause, DataType::Integer, bound.data_type));
    }
    let Some(value) = fold(&bound, clause, invalid)? else {
        return Err(mismatch(clause, DataType::Integer, DataType::Null));
    };
    let count = u64::try_from(value).map_err(|_| {
        invalid(format!(
            "{clause} must be a non-negative integer, got {value}"
        ))
    })?;
    Ok(Some(count))
}

fn invalid_limit(message: String) -> Error {
    Error::InvalidLimit { message }
}

/// Whether the expression reads a column anywhere in its tree. An aggregate is never a constant, so
/// it counts as reading one.
pub(crate) fn has_column(expr: &BoundExpr) -> bool {
    match &expr.kind {
        BoundExprKind::Column { .. } | BoundExprKind::Aggregate { .. } => true,
        BoundExprKind::Literal(_) => false,
        BoundExprKind::Unary { expr, .. }
        | BoundExprKind::IsNull { expr, .. }
        | BoundExprKind::Cast { expr } => has_column(expr),
        BoundExprKind::Binary { left, right, .. } => has_column(left) || has_column(right),
        BoundExprKind::In { expr, list, .. } => has_column(expr) || list.iter().any(has_column),
        BoundExprKind::Case {
            branches,
            else_result,
        } => {
            branches
                .iter()
                .any(|when| has_column(&when.condition) || has_column(&when.result))
                || else_result.as_deref().is_some_and(has_column)
        }
    }
}

/// Folds a constant INTEGER expression. `None` means the value is NULL. Overflow and division by
/// zero are errors here, because a count is evaluated once, when it is bound.
fn fold(expr: &BoundExpr, clause: &str, invalid: fn(String) -> Error) -> Result<Option<i64>> {
    match &expr.kind {
        BoundExprKind::Literal(Literal::Integer(value)) => Ok(Some(*value)),
        BoundExprKind::Literal(Literal::Null) => Ok(None),
        BoundExprKind::Unary {
            op: UnaryOp::Plus,
            expr,
        } => fold(expr, clause, invalid),
        BoundExprKind::Unary {
            op: UnaryOp::Neg,
            expr,
        } => match fold(expr, clause, invalid)? {
            Some(value) => value
                .checked_neg()
                .map(Some)
                .ok_or_else(|| invalid(format!("{clause} overflows INTEGER"))),
            None => Ok(None),
        },
        BoundExprKind::Binary { op, left, right } => {
            let (Some(left), Some(right)) =
                (fold(left, clause, invalid)?, fold(right, clause, invalid)?)
            else {
                return Ok(None);
            };
            arithmetic(*op, left, right, clause, invalid).map(Some)
        }
        _ => Err(invalid(format!(
            "{clause} must be a constant integer expression"
        ))),
    }
}

fn arithmetic(
    op: BinaryOp,
    left: i64,
    right: i64,
    clause: &str,
    invalid: fn(String) -> Error,
) -> Result<i64> {
    let result = match op {
        BinaryOp::Add => left.checked_add(right),
        BinaryOp::Sub => left.checked_sub(right),
        BinaryOp::Mul => left.checked_mul(right),
        BinaryOp::Div => {
            if right == 0 {
                return Err(invalid(format!("division by zero in {clause}")));
            }
            left.checked_div(right)
        }
        _ => {
            return Err(invalid(format!(
                "{clause} must be a constant integer expression"
            )));
        }
    };
    result.ok_or_else(|| invalid(format!("{clause} overflows INTEGER")))
}
