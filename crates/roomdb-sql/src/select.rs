use crate::ast::Expr;
use crate::ast::SelectItem;
use crate::from_clause::FromClause;
use crate::order_by_item::OrderByItem;

/// A `SELECT` with its ordering and limit.
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// `DISTINCT` was given.
    pub distinct: bool,
    /// Output items, in order.
    pub projection: Vec<SelectItem>,
    /// The `FROM` clause, absent for `SELECT` without a table.
    pub from: Option<FromClause>,
    /// The `WHERE` predicate.
    pub filter: Option<Expr>,
    /// The `GROUP BY` expressions.
    pub group_by: Vec<Expr>,
    /// The `HAVING` predicate.
    pub having: Option<Expr>,
    /// The `ORDER BY` items.
    pub order_by: Vec<OrderByItem>,
    /// The `OFFSET` count, as written. The binder checks it.
    pub offset: Option<Expr>,
    /// The `LIMIT` count, as written. The binder checks it.
    pub limit: Option<Expr>,
}
