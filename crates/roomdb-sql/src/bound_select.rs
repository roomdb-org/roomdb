use crate::bound_expr::BoundExpr;
use crate::bound_from::BoundFrom;
use crate::bound_select_item::BoundSelectItem;

/// A bound `SELECT` without GROUP BY, ORDER BY or LIMIT. The binder refuses those for now.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelect {
    /// The FROM clause, absent for `SELECT` without a table.
    pub from: Option<BoundFrom>,
    /// Output columns, in order.
    pub projection: Vec<BoundSelectItem>,
    /// The `WHERE` predicate, of type BOOLEAN or NULL.
    pub filter: Option<BoundExpr>,
}
