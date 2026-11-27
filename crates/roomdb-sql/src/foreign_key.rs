use crate::ast::ReferentialAction;

/// A foreign key constraint.
#[derive(Debug, Clone, PartialEq)]
pub struct ForeignKey {
    /// Constraint name, if given.
    pub name: Option<String>,
    /// Referencing columns.
    pub columns: Vec<String>,
    /// Referenced table.
    pub ref_table: String,
    /// Referenced columns. Empty when the statement names none, which means the referenced
    /// table's primary key. The binder resolves that.
    pub ref_columns: Vec<String>,
    /// `ON DELETE` action. [`ReferentialAction::NoAction`] when not given.
    pub on_delete: ReferentialAction,
    /// `ON UPDATE` action. [`ReferentialAction::NoAction`] when not given.
    pub on_update: ReferentialAction,
}
