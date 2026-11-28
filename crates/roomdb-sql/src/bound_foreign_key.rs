use crate::ast::ReferentialAction;
use crate::table::Table;

/// A foreign key, bound and as the catalog stores it. Column positions in `columns` refer to the
/// referencing table, and positions in `ref_columns` to `ref_table`. The two lists pair up in order.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundForeignKey {
    /// Constraint name, if given.
    pub name: Option<String>,
    /// Referencing columns, in the referencing table.
    pub columns: Vec<usize>,
    /// Referenced table name. It may be the referencing table itself.
    pub ref_table: String,
    /// Referenced columns, in `ref_table`. They are its primary key or the columns of one of its
    /// unique indexes.
    pub ref_columns: Vec<usize>,
    /// `ON DELETE` action.
    pub on_delete: ReferentialAction,
    /// `ON UPDATE` action.
    pub on_update: ReferentialAction,
    /// The index on `columns` in the referencing table. It finds the referencing rows of a key, and
    /// it is created with the table.
    pub index: String,
}

impl BoundForeignKey {
    /// A name for error messages: the constraint name when given, else the columns and the table
    /// it references. `table` is the referencing table.
    pub(crate) fn label(&self, table: &Table) -> String {
        match &self.name {
            Some(name) => name.clone(),
            None => format!(
                "FOREIGN KEY ({}) REFERENCES {}",
                column_names(table, &self.columns),
                self.ref_table
            ),
        }
    }
}

/// The names of the columns at `positions`, comma separated.
pub(crate) fn column_names(table: &Table, positions: &[usize]) -> String {
    positions
        .iter()
        .map(|&p| table.columns[p].name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}
