use crate::bound_expr::BoundExpr;

/// One bound `WHEN ... THEN ...` pair of a CASE. A simple CASE is rewritten here into a searched
/// condition, so the executor sees only conditions.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundWhen {
    /// The condition, of type BOOLEAN or NULL.
    pub condition: BoundExpr,
    /// The result when the condition is TRUE.
    pub result: BoundExpr,
}
