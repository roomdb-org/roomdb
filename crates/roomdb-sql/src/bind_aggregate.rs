//! Binding of an aggregate call. The call binds to a [`BoundExprKind::Aggregate`] node. Whether the
//! SELECT may use it, and where its slot sits, is decided by the grouping step.

use crate::ast::{AggregateFunc, DataType, Expr};
use crate::bind_expr::bind_expr;
use crate::bind_support::unsupported;
use crate::bind_types::require_numeric;
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::error::Result;
use crate::has_aggregate::refuse_aggregate;
use crate::scope::Scope;

/// Binds an aggregate call. `arg` is `None` only for `COUNT(*)`.
///
/// The result type is INTEGER for COUNT, REAL for AVG, the argument's type for MIN and MAX, and for
/// SUM REAL when the argument is REAL and INTEGER otherwise. SUM and AVG take INTEGER or REAL.
pub(crate) fn bind_aggregate(
    scope: &Scope,
    func: AggregateFunc,
    arg: Option<&Expr>,
    distinct: bool,
) -> Result<BoundExpr> {
    let name = aggregate_name(func);
    let arg = match arg {
        None if func == AggregateFunc::Count => None,
        None => return Err(unsupported(&format!("{name}(*)"))),
        Some(arg) => {
            let bound = bind_expr(scope, arg)?;
            refuse_aggregate(&bound, &format!("the argument of {name}"))?;
            if matches!(func, AggregateFunc::Sum | AggregateFunc::Avg) {
                require_numeric(&bound, name)?;
            }
            Some(bound)
        }
    };
    let data_type = match func {
        AggregateFunc::Count => DataType::Integer,
        AggregateFunc::Avg => DataType::Real,
        AggregateFunc::Sum => match arg.as_ref().map(|arg| arg.data_type) {
            Some(DataType::Real) => DataType::Real,
            _ => DataType::Integer,
        },
        AggregateFunc::Min | AggregateFunc::Max => {
            arg.as_ref().map_or(DataType::Integer, |arg| arg.data_type)
        }
    };
    Ok(BoundExpr {
        kind: BoundExprKind::Aggregate {
            func,
            arg: arg.map(Box::new),
            distinct,
        },
        data_type,
    })
}

/// The SQL name of an aggregate function.
pub(crate) fn aggregate_name(func: AggregateFunc) -> &'static str {
    match func {
        AggregateFunc::Count => "COUNT",
        AggregateFunc::Sum => "SUM",
        AggregateFunc::Avg => "AVG",
        AggregateFunc::Min => "MIN",
        AggregateFunc::Max => "MAX",
    }
}
