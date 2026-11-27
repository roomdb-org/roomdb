use crate::bound_expr::BoundExpr;

/// One bound `ORDER BY` item: a sort key over the FROM relations, and its direction.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundOrderByItem {
    /// The sort key. It has no aggregates, and it refers only to columns in scope.
    pub expr: BoundExpr,
    /// `DESC` was given. `ASC` and no keyword both give `false`.
    pub descending: bool,
}
