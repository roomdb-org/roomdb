use crate::ast::{DataType, Expr};

/// A column definition: a name, a type and an optional DEFAULT. Column constraints are listed on
/// the table.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    /// Column name.
    pub name: String,
    /// Column type.
    pub data_type: DataType,
    /// The `DEFAULT` expression, if given. The binder requires a constant.
    pub default: Option<Expr>,
}
