//! Binding of CASE.
//!
//! The result type is one type after widening: INTEGER and REAL widen to REAL, NULL takes the other
//! type, and any other mix is a type mismatch. A simple CASE is rewritten into searched form, with
//! each WHEN value compared to the operand.

use crate::ast::{BinaryOp, CaseWhen, DataType, Expr};
use crate::bind_expr::{binary_node, bind_expr, check_comparable};
use crate::bind_types::{mismatch, require_boolean};
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::bound_when::BoundWhen;
use crate::error::Result;
use crate::scope::Scope;

/// Binds a CASE. `operand` is the operand of a simple CASE, and `branches` and `else_result` are
/// its WHEN pairs and ELSE result.
pub(crate) fn bind_case(
    scope: &Scope,
    operand: Option<&Expr>,
    branches: &[CaseWhen],
    else_result: Option<&Expr>,
) -> Result<BoundExpr> {
    let operand = operand
        .map(|operand| bind_expr(scope, operand))
        .transpose()?;
    let mut bound_branches = Vec::with_capacity(branches.len());
    let mut result_types = Vec::with_capacity(branches.len() + 1);
    for when in branches {
        let condition = bind_expr(scope, &when.condition)?;
        let condition = match &operand {
            None => {
                require_boolean(&condition, "CASE WHEN")?;
                condition
            }
            Some(operand) => {
                check_comparable(operand, &condition, "=")?;
                binary_node(BinaryOp::Eq, operand.clone(), condition, DataType::Boolean)
            }
        };
        let result = bind_expr(scope, &when.result)?;
        result_types.push(result.data_type);
        bound_branches.push(BoundWhen { condition, result });
    }
    let else_result = else_result
        .map(|else_result| bind_expr(scope, else_result))
        .transpose()?;
    if let Some(else_result) = &else_result {
        result_types.push(else_result.data_type);
    }
    let data_type = result_type(&result_types)?;
    Ok(BoundExpr {
        kind: BoundExprKind::Case {
            branches: bound_branches,
            else_result: else_result.map(Box::new),
        },
        data_type,
    })
}

/// The one type that every result widens to. NULL fits any type, and an all-NULL CASE is NULL.
fn result_type(types: &[DataType]) -> Result<DataType> {
    let mut found = DataType::Null;
    for &data_type in types {
        found = match (found, data_type) {
            (a, b) if a == b => a,
            (DataType::Null, b) => b,
            (a, DataType::Null) => a,
            (DataType::Integer, DataType::Real) | (DataType::Real, DataType::Integer) => {
                DataType::Real
            }
            (a, b) => return Err(mismatch("CASE", a, b)),
        };
    }
    Ok(found)
}
