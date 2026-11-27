use crate::table::Table;

/// A table row as stored: the table, its id, and the names of its indexes.
///
/// The id is the prefix of every row key of the table. It is assigned once, at `CREATE TABLE`,
/// and a committed id is never reused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredTable {
    /// The table id.
    pub(crate) id: u32,
    /// The table definition.
    pub(crate) table: Table,
    /// The names of the indexes on the table, in creation order.
    pub(crate) index_names: Vec<String>,
}
