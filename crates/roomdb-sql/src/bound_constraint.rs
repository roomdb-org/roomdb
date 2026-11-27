use crate::bound_expr::BoundExpr;
use crate::bound_foreign_key::{BoundForeignKey, column_names};
use crate::table::Table;

/// A bound table constraint, as the catalog stores it. Column positions refer to the table the
/// constraint belongs to. NOT NULL and PRIMARY KEY are not listed: the binder folds them into the
/// columns' flags.
#[derive(Debug, Clone, PartialEq)]
pub enum BoundConstraint {
    /// A UNIQUE constraint. The unique index `index` on `columns` enforces it.
    Unique {
        /// Constraint name, if given.
        name: Option<String>,
        /// The unique index that enforces the constraint. It is created with the table.
        index: String,
        /// The constrained columns.
        columns: Vec<usize>,
    },
    /// A foreign key.
    ForeignKey(BoundForeignKey),
    /// A CHECK constraint. Its type is BOOLEAN or NULL. Its expression refers only to the columns of
    /// its own table.
    Check {
        /// Constraint name, if given.
        name: Option<String>,
        /// The checked expression.
        expr: BoundExpr,
    },
}

impl BoundConstraint {
    /// A name for error messages: the constraint name when given, else a description of it.
    pub(crate) fn label(&self, table: &Table) -> String {
        match self {
            Self::Unique { name, columns, .. } => match name {
                Some(name) => name.clone(),
                None => format!("UNIQUE ({})", column_names(table, columns)),
            },
            Self::ForeignKey(foreign_key) => foreign_key.label(table),
            Self::Check { name, .. } => name.clone().unwrap_or_else(|| "CHECK".to_owned()),
        }
    }
}
