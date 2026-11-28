//! Binding of IN and BETWEEN.
//!
//! IN keeps its own node, so the executor applies the list rule in one place. BETWEEN is lowered to
//! comparisons: `x BETWEEN a AND b` is `x >= a AND x <= b`, and `NOT BETWEEN` is `x < a OR x > b`.
//! The three-valued logic of AND and OR gives the same result as the standard definition.

use crate::ast::{BinaryOp, DataType, Expr};
use crate::bind_expr::{binary_node, bind_expr, check_comparable};
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::error::Result;
use crate::scope::Scope;

/// Binds `expr IN (list)`. Each list item must have a type comparable with the tested expression.
pub(crate) fn bind_in(
    scope: &Scope,
    expr: &Expr,
    list: &[Expr],
    negated: bool,
) -> Result<BoundExpr> {
    let tested = bind_expr(scope, expr)?;
    let mut items = Vec::with_capacity(list.len());
    for item in list {
        let item = bind_expr(scope, item)?;
        check_comparable(&tested, &item, "IN")?;
        items.push(item);
    }
    Ok(BoundExpr {
        kind: BoundExprKind::In {
            expr: Box::new(tested),
            list: items,
            negated,
        },
        data_type: DataType::Boolean,
    })
}

/// Binds `expr [NOT] BETWEEN low AND high` as a conjunction (or, for NOT, a disjunction) of two
/// comparisons. The tested expression is bound once and copied into each comparison.
pub(crate) fn bind_between(
    scope: &Scope,
    expr: &Expr,
    low: &Expr,
    high: &Expr,
    negated: bool,
) -> Result<BoundExpr> {
    let tested = bind_expr(scope, expr)?;
    let low = bind_expr(scope, low)?;
    let high = bind_expr(scope, high)?;
    check_comparable(&tested, &low, "BETWEEN")?;
    check_comparable(&tested, &high, "BETWEEN")?;
    let (lower_op, upper_op, joiner) = if negated {
        (BinaryOp::Lt, BinaryOp::Gt, BinaryOp::Or)
    } else {
        (BinaryOp::GtEq, BinaryOp::LtEq, BinaryOp::And)
    };
    let lower = binary_node(lower_op, tested.clone(), low, DataType::Boolean);
    let upper = binary_node(upper_op, tested, high, DataType::Boolean);
    Ok(binary_node(joiner, lower, upper, DataType::Boolean))
}
