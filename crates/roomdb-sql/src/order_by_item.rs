use crate::ast::Expr;

/// One `ORDER BY` item.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderByItem {
    /// The sort key.
    pub expr: Expr,
    /// `DESC` was given. `ASC` and no keyword both give `false`.
    pub descending: bool,
}
