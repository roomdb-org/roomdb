use crate::bound_expr::BoundExpr;

/// One bound output column of a `SELECT`. Wildcards are expanded into one item per column.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelectItem {
    /// The expression.
    pub expr: BoundExpr,
    /// The output name given with `AS`, if any.
    pub alias: Option<String>,
}
