use crate::bound_constraint::BoundConstraint;
use crate::table::Table;

/// A table row as stored: the table, its id, the names of its indexes, its constraints, and the
/// tables whose foreign keys reference it.
///
/// The id is the prefix of every row key of the table. It is assigned once, at `CREATE TABLE`,
/// and a committed id is never reused.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StoredTable {
    /// The table id.
    pub(crate) id: u32,
    /// The table definition.
    pub(crate) table: Table,
    /// The names of the indexes on the table, in creation order.
    pub(crate) index_names: Vec<String>,
    /// The UNIQUE, FOREIGN KEY and CHECK constraints of the table, in the order they were declared.
    pub(crate) constraints: Vec<BoundConstraint>,
    /// The tables that have a foreign key referencing this table. The table itself is listed when
    /// one of its own foreign keys references it. Each name appears once.
    pub(crate) referenced_by: Vec<String>,
}
