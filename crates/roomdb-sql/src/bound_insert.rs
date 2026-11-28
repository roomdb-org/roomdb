use crate::bound_expr::BoundExpr;
use crate::table::Table;

/// A bound `INSERT ... VALUES`.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundInsert {
    /// The target table, as it was in the catalog.
    pub table: Table,
    /// For each value in a row, the position of the column it fills. Columns not listed take their
    /// DEFAULT, or NULL when they have none.
    pub columns: Vec<usize>,
    /// The rows. Each has one expression per entry of `columns`, in the same order.
    pub rows: Vec<Vec<BoundExpr>>,
}
