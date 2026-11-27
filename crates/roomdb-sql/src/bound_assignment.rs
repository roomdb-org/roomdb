use crate::bound_expr::BoundExpr;

/// One bound `SET` item of an `UPDATE`.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundAssignment {
    /// Position of the column being set in its table.
    pub column: usize,
    /// The new value. Its type can be stored in the column.
    pub value: BoundExpr,
}
