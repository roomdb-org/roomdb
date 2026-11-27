use crate::ast::{BinaryOp, Literal, UnaryOp};
use crate::bound_expr::BoundExpr;

/// The shape of a bound expression.
#[derive(Debug, Clone, PartialEq)]
pub enum BoundExprKind {
    /// A column of one relation. `relation` is the position in the FROM clause: 0 for the base
    /// table, then 1 for the first join, and so on. `column` is the position in that table.
    Column {
        /// Position of the relation in the FROM clause.
        relation: usize,
        /// Position of the column in its table.
        column: usize,
    },
    /// A literal value.
    Literal(Literal),
    /// A prefix operator.
    Unary {
        /// The operator.
        op: UnaryOp,
        /// The operand.
        expr: Box<BoundExpr>,
    },
    /// An infix operator.
    Binary {
        /// The operator.
        op: BinaryOp,
        /// Left operand.
        left: Box<BoundExpr>,
        /// Right operand.
        right: Box<BoundExpr>,
    },
    /// `expr IS NULL`, or `expr IS NOT NULL` when `negated`.
    IsNull {
        /// The tested expression.
        expr: Box<BoundExpr>,
        /// `IS NOT NULL` was given.
        negated: bool,
    },
}
