use crate::assignment::Assignment;
use crate::ast::Expr;

/// `UPDATE table SET ... [WHERE ...]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    /// Target table.
    pub table: String,
    /// Assignments, in source order.
    pub assignments: Vec<Assignment>,
    /// The `WHERE` predicate.
    pub filter: Option<Expr>,
}
