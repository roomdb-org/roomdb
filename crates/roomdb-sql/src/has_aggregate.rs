//! Whether a bound expression contains an aggregate call, and the refusal for one in a place that
//! allows none.

use crate::bind_support::unsupported;
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::error::Result;

/// Whether the expression contains an aggregate call anywhere in its tree.
pub(crate) fn contains_aggregate(expr: &BoundExpr) -> bool {
    match &expr.kind {
        BoundExprKind::Aggregate { .. } => true,
        BoundExprKind::Column { .. } | BoundExprKind::Literal(_) => false,
        BoundExprKind::Unary { expr, .. }
        | BoundExprKind::IsNull { expr, .. }
        | BoundExprKind::Cast { expr } => contains_aggregate(expr),
        BoundExprKind::Binary { left, right, .. } => {
            contains_aggregate(left) || contains_aggregate(right)
        }
        BoundExprKind::In { expr, list, .. } => {
            contains_aggregate(expr) || list.iter().any(contains_aggregate)
        }
        BoundExprKind::Case {
            branches,
            else_result,
        } => {
            branches
                .iter()
                .any(|when| contains_aggregate(&when.condition) || contains_aggregate(&when.result))
                || else_result.as_deref().is_some_and(contains_aggregate)
        }
    }
}

/// Refuses an expression that contains an aggregate. `clause` names the place, such as `WHERE`.
pub(crate) fn refuse_aggregate(expr: &BoundExpr, clause: &str) -> Result<()> {
    if contains_aggregate(expr) {
        return Err(unsupported(&format!("aggregate function in {clause}")));
    }
    Ok(())
}
