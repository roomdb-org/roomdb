//! Binding of CAST. The target and source types are INTEGER, REAL, TEXT, BOOLEAN and NULL. Other
//! types are refused by name, since their conversions are not defined yet.

use crate::ast::{DataType, Expr};
use crate::bind_expr::bind_expr;
use crate::bind_support::unsupported;
use crate::bind_types::type_name;
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::error::Result;
use crate::scope::Scope;

/// Binds `CAST(expr AS target)`.
pub(crate) fn bind_cast(scope: &Scope, expr: &Expr, target: DataType) -> Result<BoundExpr> {
    let operand = bind_expr(scope, expr)?;
    match operand.data_type {
        DataType::Integer
        | DataType::Real
        | DataType::Text
        | DataType::Boolean
        | DataType::Null => {}
        other => {
            return Err(unsupported(&format!("CAST from {}", type_name(other))));
        }
    }
    match target {
        DataType::Integer | DataType::Real | DataType::Text | DataType::Boolean => {}
        other => {
            return Err(unsupported(&format!("CAST to {}", type_name(other))));
        }
    }
    Ok(BoundExpr {
        kind: BoundExprKind::Cast {
            expr: Box::new(operand),
        },
        data_type: target,
    })
}
