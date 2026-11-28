use crate::ast::DataType;
use crate::value::Value;

/// A column of a table in the catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    /// Column name.
    pub name: String,
    /// Column type.
    pub data_type: DataType,
    /// Whether NULL is allowed. A primary key column is not nullable.
    pub nullable: bool,
    /// Whether the column is part of the primary key.
    pub primary_key: bool,
    /// The value an INSERT gives the column when it is not named, and that ON DELETE or ON UPDATE
    /// SET DEFAULT writes. `None` means NULL. A stored default already has the column's type.
    pub default: Option<Value>,
}

// A REAL default is always finite: the binder folds it with the evaluator, which refuses a
// non-finite result, and the catalog codec refuses a stored NaN or infinity. So equality is
// reflexive, and a table of columns can be compared as `Eq`.
impl Eq for Column {}
