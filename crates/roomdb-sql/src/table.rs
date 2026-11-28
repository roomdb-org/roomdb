use crate::column::Column;

/// A table in the catalog: a name and its columns, in declaration order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    /// Table name.
    pub name: String,
    /// Columns, in declaration order.
    pub columns: Vec<Column>,
}

impl Table {
    /// The position of the column with this name, if the table has one.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|column| column.name == name)
    }

    /// The positions of the primary key columns, in declaration order. Empty when the table has
    /// no primary key.
    pub fn primary_key(&self) -> Vec<usize> {
        self.columns
            .iter()
            .enumerate()
            .filter(|(_, column)| column.primary_key)
            .map(|(position, _)| position)
            .collect()
    }
}

#[cfg(test)]
#[path = "table_tests.rs"]
mod tests;
