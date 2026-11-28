use crate::ast::Expr;

/// `INSERT INTO table [(columns)] VALUES (...), (...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    /// Target table.
    pub table: String,
    /// Named columns. Empty when the statement names none.
    pub columns: Vec<String>,
    /// One vector of expressions per row.
    pub rows: Vec<Vec<Expr>>,
}
