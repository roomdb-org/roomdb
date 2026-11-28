use crate::ast::Constraint;
use crate::column_def::ColumnDef;

/// `CREATE TABLE name (...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    /// `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// Table name.
    pub name: String,
    /// Columns, in declaration order.
    pub columns: Vec<ColumnDef>,
    /// Constraints. Column-level constraints are listed here too, in column order, followed by
    /// table-level constraints in source order.
    pub constraints: Vec<Constraint>,
}
