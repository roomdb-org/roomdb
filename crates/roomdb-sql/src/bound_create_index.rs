use crate::index::Index;

/// A bound `CREATE INDEX`. The binder checks the definition but does not change the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundCreateIndex {
    /// The index as it would be stored.
    pub index: Index,
    /// Positions of the indexed columns in the table, in index order.
    pub columns: Vec<usize>,
    /// The name is already in the catalog. Only possible with `IF NOT EXISTS`, where the statement
    /// does nothing.
    pub already_exists: bool,
}
