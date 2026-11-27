use crate::ast::ReferentialAction;
use crate::bound_expr::BoundExpr;

/// A bound table constraint. Column positions refer to the table being created. NOT NULL is not
/// listed: the binder folds it into the column's `nullable` flag.
#[derive(Debug, Clone, PartialEq)]
pub enum BoundConstraint {
    /// The primary key columns.
    PrimaryKey(Vec<usize>),
    /// The columns of a UNIQUE constraint.
    Unique(Vec<usize>),
    /// A foreign key. `ref_columns` are positions in `ref_table`, which may be the table being
    /// created.
    ForeignKey {
        /// Referencing columns, in the table being created.
        columns: Vec<usize>,
        /// Referenced table name.
        ref_table: String,
        /// Referenced columns, in `ref_table`. When the statement names none, these are its
        /// primary key.
        ref_columns: Vec<usize>,
        /// `ON DELETE` action.
        on_delete: ReferentialAction,
        /// `ON UPDATE` action.
        on_update: ReferentialAction,
    },
    /// A CHECK constraint. Its type is BOOLEAN or NULL.
    Check(BoundExpr),
}
