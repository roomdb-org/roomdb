use crate::bound_expr::BoundExpr;
use crate::bound_from::BoundFrom;
use crate::bound_grouping::BoundGrouping;
use crate::bound_limit::BoundLimit;
use crate::bound_offset::BoundOffset;
use crate::bound_order_by_item::BoundOrderByItem;
use crate::bound_select_item::BoundSelectItem;

/// A bound `SELECT`.
///
/// When `grouping` is set, the select list and ORDER BY are bound over the group row, not over the
/// FROM relations. HAVING is inside `grouping`, and it is bound over the group row too. See
/// [`BoundGrouping`].
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelect {
    /// The FROM clause, absent for `SELECT` without a table.
    pub from: Option<BoundFrom>,
    /// Output columns, in order.
    pub projection: Vec<BoundSelectItem>,
    /// The `WHERE` predicate, of type BOOLEAN or NULL. It is applied to input rows, before grouping.
    pub filter: Option<BoundExpr>,
    /// The grouping, or `None` for a query with no GROUP BY and no aggregate.
    pub grouping: Option<BoundGrouping>,
    /// `DISTINCT` was given.
    pub distinct: bool,
    /// The `ORDER BY` items, in order. Empty when there is no ordering.
    pub order_by: Vec<BoundOrderByItem>,
    /// The `OFFSET`, or `None` when there is none.
    pub offset: Option<BoundOffset>,
    /// The `LIMIT`, or `None` when there is no limit.
    pub limit: Option<BoundLimit>,
}
