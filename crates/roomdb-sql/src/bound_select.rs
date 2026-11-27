use crate::bound_expr::BoundExpr;
use crate::bound_from::BoundFrom;
use crate::bound_limit::BoundLimit;
use crate::bound_order_by_item::BoundOrderByItem;
use crate::bound_select_item::BoundSelectItem;

/// A bound `SELECT`. GROUP BY, aggregates, DISTINCT, OFFSET and HAVING are still refused.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelect {
    /// The FROM clause, absent for `SELECT` without a table.
    pub from: Option<BoundFrom>,
    /// Output columns, in order.
    pub projection: Vec<BoundSelectItem>,
    /// The `WHERE` predicate, of type BOOLEAN or NULL.
    pub filter: Option<BoundExpr>,
    /// The `ORDER BY` items, in order. Empty when there is no ordering.
    pub order_by: Vec<BoundOrderByItem>,
    /// The `LIMIT`, or `None` when there is no limit.
    pub limit: Option<BoundLimit>,
}
