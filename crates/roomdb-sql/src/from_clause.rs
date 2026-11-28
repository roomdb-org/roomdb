use crate::join::Join;
use crate::table_ref::TableRef;

/// A `FROM` clause: one base table and any joins, left to right.
#[derive(Debug, Clone, PartialEq)]
pub struct FromClause {
    /// The first table.
    pub table: TableRef,
    /// Joins, applied in order.
    pub joins: Vec<Join>,
}
