use crate::bound_constraint::BoundConstraint;
use crate::table::Table;

/// A bound `CREATE TABLE`. The binder checks the definition but does not change the catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundCreateTable {
    /// The table as it would be stored: columns with nullability and primary key flags set.
    pub table: Table,
    /// The table constraints, in source order. Column-level constraints come first, in column
    /// order.
    pub constraints: Vec<BoundConstraint>,
    /// The name is already in the catalog. Only possible with `IF NOT EXISTS`, where the statement
    /// does nothing.
    pub already_exists: bool,
}
