//! The rows a SELECT returns, with the name of each output column.

use crate::value::Value;

/// The result of a SELECT: one name per output column, and the rows in output order.
#[derive(Debug, Clone, PartialEq)]
pub struct ResultSet {
    /// The output column names. An item with an alias has the alias. An item that is a plain
    /// column has that column's name. Any other item without an alias is named `?column?`.
    pub columns: Vec<String>,
    /// The rows, each with one value per output column.
    pub rows: Vec<Vec<Value>>,
}
