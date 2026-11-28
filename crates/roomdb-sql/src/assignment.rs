use crate::ast::Expr;

/// One `column = value` in an `UPDATE`.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    /// Column being set.
    pub column: String,
    /// New value.
    pub value: Expr,
}
