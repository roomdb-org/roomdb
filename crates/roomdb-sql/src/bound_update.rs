use crate::bound_assignment::BoundAssignment;
use crate::bound_expr::BoundExpr;
use crate::table::Table;

/// A bound `UPDATE`. Its column references use relation 0, the target table.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundUpdate {
    /// The target table, as it was in the catalog.
    pub table: Table,
    /// The `SET` items, in source order.
    pub assignments: Vec<BoundAssignment>,
    /// The `WHERE` predicate, of type BOOLEAN or NULL.
    pub filter: Option<BoundExpr>,
}
