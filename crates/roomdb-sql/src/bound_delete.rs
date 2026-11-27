use crate::bound_expr::BoundExpr;
use crate::table::Table;

/// A bound `DELETE`. Its column references use relation 0, the target table.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundDelete {
    /// The target table, as it was in the catalog.
    pub table: Table,
    /// The `WHERE` predicate, of type BOOLEAN or NULL.
    pub filter: Option<BoundExpr>,
}
