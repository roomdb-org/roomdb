//! Whether evaluating an expression can fail at run time.
//!
//! A predicate that cannot fail can be evaluated on fewer rows, or on other rows, without changing
//! the result or the errors of a statement. A predicate that can fail cannot: removing the rows
//! that another predicate would have failed on would lose that error. So the answer here is
//! conservative. `false` is a promise that no row can make the evaluation fail, and `true` only
//! means the analysis could not show that.
//!
//! The failures of `eval.rs` are integer overflow, division by zero, a REAL result that is not
//! finite, and a CAST that cannot convert its value. Arithmetic can have each of them, so any
//! arithmetic can fail. Comparisons, AND, OR, NOT, IS NULL, IN and CASE cannot, as long as their
//! operands have comparable types, which the binder checks. A CAST cannot fail when it does not
//! change the type of its value, or when it is a constant that evaluates without error: a constant
//! has the same value on every row, so one evaluation that succeeds shows it total. A TIMESTAMP
//! literal is such a CAST of its text.

use crate::access_path::is_constant;
use crate::ast::{BinaryOp, DataType, UnaryOp};
use crate::bind_types::common_type;
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::eval::eval;

/// Whether none of `exprs` can fail on any row. This is the gate of key narrowing and predicate
/// pushdown: a statement reads fewer rows, or other rows, only when every WHERE and every ON of it
/// passes. The statement's errors are then the ones a full scan raises. See `access_path.rs` and
/// `predicate_pushdown.rs`.
pub(crate) fn none_can_fail<'a>(exprs: impl IntoIterator<Item = &'a BoundExpr>) -> bool {
    exprs.into_iter().all(|expr| !can_fail(expr))
}

/// Whether `expr` can fail on some row. See the module docs.
pub(crate) fn can_fail(expr: &BoundExpr) -> bool {
    match &expr.kind {
        BoundExprKind::Column { .. } | BoundExprKind::Literal(_) => false,
        BoundExprKind::Unary { op, expr: operand } => match op {
            UnaryOp::Not | UnaryOp::Plus => can_fail(operand),
            // Negating the smallest INTEGER overflows. REAL and NULL never fail.
            UnaryOp::Neg => {
                !matches!(operand.data_type, DataType::Real | DataType::Null) || can_fail(operand)
            }
        },
        BoundExprKind::Binary { op, left, right } => match op {
            BinaryOp::And | BinaryOp::Or => can_fail(left) || can_fail(right),
            BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq => {
                common_type(left.data_type, right.data_type).is_none()
                    || can_fail(left)
                    || can_fail(right)
            }
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => true,
        },
        BoundExprKind::IsNull { expr: operand, .. } => can_fail(operand),
        BoundExprKind::In {
            expr: tested, list, ..
        } => {
            can_fail(tested)
                || list.iter().any(|item| {
                    common_type(tested.data_type, item.data_type).is_none() || can_fail(item)
                })
        }
        BoundExprKind::Case {
            branches,
            else_result,
        } => {
            branches
                .iter()
                .any(|when| can_fail(&when.condition) || can_fail(&when.result))
                || else_result.as_deref().is_some_and(can_fail)
        }
        BoundExprKind::Cast { expr: operand } => {
            // A CAST to the type the value already has is the identity, and NULL casts to NULL.
            let total = operand.data_type == DataType::Null || operand.data_type == expr.data_type;
            // A constant has one value on every row. If its evaluation succeeds once, it succeeds
            // on every row, so the CAST cannot fail. A constant that fails stays fallible.
            (!total || can_fail(operand)) && !evaluates_without_error(expr)
        }
        BoundExprKind::Aggregate { .. } => true,
    }
}

/// Whether `expr` is a constant (see `access_path::is_constant`) that evaluates without error.
fn evaluates_without_error(expr: &BoundExpr) -> bool {
    is_constant(expr) && eval(expr, &[]).is_ok()
}

#[cfg(test)]
#[path = "can_fail_tests.rs"]
mod tests;
