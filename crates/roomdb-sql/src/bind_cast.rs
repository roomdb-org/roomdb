//! Binding of CAST. The target and source types are INTEGER, REAL, TEXT, BOOLEAN and NULL. Other
//! types are refused by name, since their conversions are not defined yet.
//!
//! TIMESTAMP converts to and from TEXT and to itself, and NULL converts to it. Between TIMESTAMP
//! and INTEGER, REAL or BOOLEAN there is no conversion, and those casts are refused by name.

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
        DataType::Timestamp => {}
        other => {
            return Err(unsupported(&format!("CAST from {}", type_name(other))));
        }
    }
    match target {
        DataType::Integer | DataType::Real | DataType::Text | DataType::Boolean => {}
        DataType::Timestamp => {}
        other => {
            return Err(unsupported(&format!("CAST to {}", type_name(other))));
        }
    }
    if timestamp_pair_without_conversion(operand.data_type, target) {
        return Err(unsupported(&format!(
            "CAST from {} to {}",
            type_name(operand.data_type),
            type_name(target)
        )));
    }
    Ok(BoundExpr {
        kind: BoundExprKind::Cast {
            expr: Box::new(operand),
        },
        data_type: target,
    })
}

/// Whether a cast pairs TIMESTAMP with INTEGER, REAL or BOOLEAN, which have no conversion.
fn timestamp_pair_without_conversion(from: DataType, to: DataType) -> bool {
    let no_conversion = |t| matches!(t, DataType::Integer | DataType::Real | DataType::Boolean);
    (from == DataType::Timestamp && no_conversion(to))
        || (to == DataType::Timestamp && no_conversion(from))
}
