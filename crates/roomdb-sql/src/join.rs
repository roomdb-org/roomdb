use crate::ast::Expr;
use crate::ast::JoinKind;
use crate::table_ref::TableRef;

/// A join with an `ON` condition.
#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    /// Inner or left.
    pub kind: JoinKind,
    /// The joined table.
    pub table: TableRef,
    /// The `ON` condition.
    pub on: Expr,
}
