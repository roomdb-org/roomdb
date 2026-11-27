use crate::ast::DataType;

/// A column of a table in the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    /// Column name.
    pub name: String,
    /// Column type.
    pub data_type: DataType,
    /// Whether NULL is allowed. A primary key column is not nullable.
    pub nullable: bool,
    /// Whether the column is part of the primary key.
    pub primary_key: bool,
}
