//! Binding of ORDER BY items.

use crate::ast::{Expr, Literal, OrderByItem};
use crate::bind_expr::bind_expr;
use crate::bind_support::unsupported;
use crate::bound_order_by_item::BoundOrderByItem;
use crate::bound_select_item::BoundSelectItem;
use crate::error::Result;
use crate::scope::Scope;

/// Binds the ORDER BY items against the FROM relations. Each key is an expression over those
/// relations, so it may not name an output column by its alias.
pub(crate) fn bind_order_by(
    scope: &Scope,
    projection: &[BoundSelectItem],
    items: &[OrderByItem],
) -> Result<Vec<BoundOrderByItem>> {
    items
        .iter()
        .map(|item| {
            refuse_output_reference(projection, &item.expr)?;
            Ok(BoundOrderByItem {
                expr: bind_expr(scope, &item.expr)?,
                descending: item.descending,
            })
        })
        .collect()
}

/// Refuses the two ways an ORDER BY key can mean something other than a FROM expression.
///
/// A bare integer is a column position in standard SQL, so it is not bound as a constant. A bare
/// name that matches an output alias is refused even when a FROM column has the same name, so the
/// key never silently sorts by the wrong column.
fn refuse_output_reference(projection: &[BoundSelectItem], key: &Expr) -> Result<()> {
    match key {
        Expr::Literal(Literal::Integer(_)) => Err(unsupported("ORDER BY column position")),
        Expr::Column { table: None, name }
            if projection
                .iter()
                .any(|item| item.alias.as_deref() == Some(name.as_str())) =>
        {
            Err(unsupported("ORDER BY on a select alias"))
        }
        _ => Ok(()),
    }
}
