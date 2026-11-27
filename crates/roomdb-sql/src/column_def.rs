use crate::ast::DataType;

/// A column definition: a name and a type. Column constraints are listed on the table.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    /// Column name.
    pub name: String,
    /// Column type.
    pub data_type: DataType,
}
