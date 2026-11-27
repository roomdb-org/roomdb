use crate::ast::Expr;

/// One `WHEN ... THEN ...` pair of a `CASE` expression.
#[derive(Debug, Clone, PartialEq)]
pub struct CaseWhen {
    /// The condition, or for a simple CASE the value the operand is compared with.
    pub condition: Expr,
    /// The result when the condition holds.
    pub result: Expr,
}
