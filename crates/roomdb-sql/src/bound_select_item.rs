use crate::bound_expr::BoundExpr;

/// One bound output column of a `SELECT`. Wildcards are expanded into one item per column.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelectItem {
    /// The expression. In a grouped SELECT it is over the group row.
    pub expr: BoundExpr,
    /// The output name given with `AS`, if any.
    pub alias: Option<String>,
    /// The output column name: the alias, else the column's own name, else `?column?`.
    pub name: String,
}
