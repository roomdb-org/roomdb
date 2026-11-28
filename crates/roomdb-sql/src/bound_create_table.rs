use crate::bound_constraint::BoundConstraint;
use crate::index::Index;
use crate::table::Table;

/// A bound `CREATE TABLE`. The binder checks the definition but does not change the catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundCreateTable {
    /// The table as it would be stored: columns with nullability and primary key flags set.
    pub table: Table,
    /// The UNIQUE, FOREIGN KEY and CHECK constraints, in source order, with UNIQUE constraints first.
    /// Column-level constraints are included, in the same order.
    pub constraints: Vec<BoundConstraint>,
    /// The indexes that the constraints need, created with the table: one unique index per UNIQUE
    /// constraint, and one index on the referencing columns of each foreign key that no other
    /// index of the statement already covers.
    pub implicit_indexes: Vec<Index>,
    /// The name is already in the catalog. Only possible with `IF NOT EXISTS`, where the statement
    /// does nothing.
    pub already_exists: bool,
}
