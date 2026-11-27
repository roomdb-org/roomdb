use crate::table::Table;

/// A table as it appears in a FROM clause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundRelation {
    /// The name that qualifies this relation's columns: the alias if one was given, otherwise the
    /// table name.
    pub qualifier: String,
    /// The table, as it was in the catalog when the statement was bound.
    pub table: Table,
}
