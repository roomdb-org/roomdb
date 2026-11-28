//! Binding of CAST. The source types are INTEGER, REAL, TEXT, BOOLEAN, BLOB, TIMESTAMP and NULL,
//! and the targets are the same without NULL. Other types are refused by name.
//!
//! BLOB converts only to and from TEXT, and to itself. CAST between BLOB and INTEGER, REAL or
//! BOOLEAN is refused by name, as `CAST from BLOB to INTEGER` or `CAST from INTEGER to BLOB`.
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
    // Every source type has some cast. Which pairs convert is checked below.
    let operand = bind_expr(scope, expr)?;
    match target {
        DataType::Integer | DataType::Real | DataType::Text | DataType::Boolean => {}
        DataType::Blob => {}
        DataType::Timestamp => {}
        other => {
            return Err(unsupported(&format!("CAST to {}", type_name(other))));
        }
    }
    check_blob_pair(operand.data_type, target)?;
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

/// Whether a cast pairs TIMESTAMP with INTEGER, REAL or BOOLEAN, which have no conversion.
fn timestamp_pair_without_conversion(from: DataType, to: DataType) -> bool {
    let no_conversion = |t| matches!(t, DataType::Integer | DataType::Real | DataType::Boolean);
    (from == DataType::Timestamp && no_conversion(to))
        || (to == DataType::Timestamp && no_conversion(from))
}
