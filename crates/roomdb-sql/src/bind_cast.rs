//! Binding of CAST. The target and source types are INTEGER, REAL, TEXT, BOOLEAN and NULL. Other
//! types are refused by name, since their conversions are not defined yet.
//!
//! BLOB converts only to and from TEXT, and to itself. CAST between BLOB and INTEGER, REAL or
//! BOOLEAN is refused by name, as `CAST from BLOB to INTEGER` or `CAST from INTEGER to BLOB`.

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
        DataType::Blob => {}
        other => {
            return Err(unsupported(&format!("CAST from {}", type_name(other))));
        }
    }
    match target {
        DataType::Integer | DataType::Real | DataType::Text | DataType::Boolean => {}
        DataType::Blob => {}
        other => {
            return Err(unsupported(&format!("CAST to {}", type_name(other))));
        }
    }
    check_blob_pair(operand.data_type, target)?;
    Ok(BoundExpr {
        kind: BoundExprKind::Cast {
            expr: Box::new(operand),
        },
        data_type: target,
    })
}

/// Refuses a CAST between BLOB and a type other than TEXT, BLOB or NULL.
fn check_blob_pair(source: DataType, target: DataType) -> Result<()> {
    match (source, target) {
        (DataType::Blob, DataType::Text | DataType::Blob) => Ok(()),
        (DataType::Text | DataType::Null, DataType::Blob) => Ok(()),
        (DataType::Blob, _) | (_, DataType::Blob) => Err(unsupported(&format!(
            "CAST from {} to {}",
            type_name(source),
            type_name(target)
        ))),
        _ => Ok(()),
    }
}
