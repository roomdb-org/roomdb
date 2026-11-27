use crate::ast::Expr;

/// `DELETE FROM table [WHERE ...]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    /// Target table.
    pub table: String,
    /// The `WHERE` predicate.
    pub filter: Option<Expr>,
}
