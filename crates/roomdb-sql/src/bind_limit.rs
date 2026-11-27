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
    let Some(limit) = limit else {
        return Ok(None);
    };
    let bound = bind_expr(scope, limit)?;
    if has_column(&bound) {
        return Err(invalid("LIMIT cannot refer to a column"));
    }
    if bound.data_type != DataType::Integer {
        return Err(mismatch("LIMIT", DataType::Integer, bound.data_type));
    }
    let Some(value) = fold(&bound)? else {
        return Err(mismatch("LIMIT", DataType::Integer, DataType::Null));
    };
    let count = u64::try_from(value).map_err(|_| {
        invalid(&format!(
            "LIMIT must be a non-negative integer, got {value}"
        ))
    })?;
    Ok(Some(BoundLimit { count }))
}

fn invalid(message: &str) -> Error {
    Error::InvalidLimit {
        message: message.to_owned(),
    }
}

/// Whether the expression reads a column anywhere in its tree.
fn has_column(expr: &BoundExpr) -> bool {
    match &expr.kind {
        BoundExprKind::Column { .. } => true,
        BoundExprKind::Literal(_) => false,
        BoundExprKind::Unary { expr, .. } | BoundExprKind::IsNull { expr, .. } => has_column(expr),
        BoundExprKind::Binary { left, right, .. } => has_column(left) || has_column(right),
    }
}

/// Folds a constant INTEGER expression. `None` means the value is NULL. Overflow and division by
/// zero are errors here, because a LIMIT is evaluated once, when it is bound.
fn fold(expr: &BoundExpr) -> Result<Option<i64>> {
    match &expr.kind {
        BoundExprKind::Literal(Literal::Integer(value)) => Ok(Some(*value)),
        BoundExprKind::Literal(Literal::Null) => Ok(None),
        BoundExprKind::Unary {
            op: UnaryOp::Plus,
            expr,
        } => fold(expr),
        BoundExprKind::Unary {
            op: UnaryOp::Neg,
            expr,
        } => match fold(expr)? {
            Some(value) => value
                .checked_neg()
                .map(Some)
                .ok_or_else(|| invalid("LIMIT overflows INTEGER")),
            None => Ok(None),
        },
        BoundExprKind::Binary { op, left, right } => {
            let (Some(left), Some(right)) = (fold(left)?, fold(right)?) else {
                return Ok(None);
            };
            arithmetic(*op, left, right).map(Some)
        }
        _ => Err(invalid("LIMIT must be a constant integer expression")),
    }
}

fn arithmetic(op: BinaryOp, left: i64, right: i64) -> Result<i64> {
    let result = match op {
        BinaryOp::Add => left.checked_add(right),
        BinaryOp::Sub => left.checked_sub(right),
        BinaryOp::Mul => left.checked_mul(right),
        BinaryOp::Div => {
            if right == 0 {
                return Err(invalid("division by zero in LIMIT"));
            }
            left.checked_div(right)
        }
        _ => return Err(invalid("LIMIT must be a constant integer expression")),
    };
    result.ok_or_else(|| invalid("LIMIT overflows INTEGER"))
}
