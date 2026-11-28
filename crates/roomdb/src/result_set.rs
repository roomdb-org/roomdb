//! The rows a SELECT returns, with the name of each output column.

use crate::value::Value;

/// The result of a SELECT: one name per output column, and the rows in output order.
///
/// Each row has one [`Value`] per column. [`ResultSet::value`] reads one cell by its row and
/// column position.
#[derive(Debug, Clone, PartialEq)]
pub struct ResultSet {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

impl ResultSet {
    pub(crate) fn from_sql(result: roomdb_sql::ResultSet) -> Self {
        let roomdb_sql::ResultSet { columns, rows } = result;
        let rows: Vec<Vec<Value>> = rows
            .into_iter()
            .map(|row| row.into_iter().map(Value::from_sql).collect())
            .collect();
        Self { columns, rows }
    }

    /// The output column names. An item with an alias has the alias. An item that is a plain
    /// column has that column's name. Any other item without an alias is named `?column?`.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// The rows, in output order. Each row has one value per column.
    pub fn rows(&self) -> &[Vec<Value>] {
        &self.rows
    }

    /// The value in row `row` and column `column`, both zero-based, or `None` when either is out
    /// of range.
    pub fn value(&self, row: usize, column: usize) -> Option<&Value> {
        self.rows.get(row)?.get(column)
    }

    /// The number of rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the result has no rows. It can still have columns.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The rows, taken by value, with no copy of their values.
    pub fn into_rows(self) -> Vec<Vec<Value>> {
        self.rows
    }
}

#[cfg(test)]
#[path = "result_set_tests.rs"]
mod tests;
