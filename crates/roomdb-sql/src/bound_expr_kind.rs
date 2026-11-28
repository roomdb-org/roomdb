use crate::ast::{AggregateFunc, BinaryOp, Literal, UnaryOp};
use crate::bound_expr::BoundExpr;
use crate::bound_when::BoundWhen;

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
    /// `expr IN (list)`, or `NOT IN` when `negated`. Its value follows the three-valued rule in
    /// `eval.rs`.
    In {
        /// The tested expression.
        expr: Box<BoundExpr>,
        /// The values it is compared with, in order.
        list: Vec<BoundExpr>,
        /// `NOT IN` was given.
        negated: bool,
    },
    /// A CASE. The first branch whose condition is TRUE gives the value. The result type is the
    /// type of the enclosing expression, and an INTEGER result is widened to it.
    Case {
        /// The WHEN and THEN pairs, in order. A simple CASE is already rewritten into conditions.
        branches: Vec<BoundWhen>,
        /// The ELSE result. A CASE without one gives NULL when no branch holds.
        else_result: Option<Box<BoundExpr>>,
    },
    /// `CAST(expr AS type)`, where the type is the type of the enclosing expression.
    Cast {
        /// The expression to convert.
        expr: Box<BoundExpr>,
    },
    /// An aggregate call. The binder produces it, and a grouped SELECT replaces each one with a
    /// reference to its slot in the group row before the executor runs, so the executor never
    /// evaluates one.
    Aggregate {
        /// The function.
        func: AggregateFunc,
        /// The argument, or `None` for `COUNT(*)`.
        arg: Option<Box<BoundExpr>>,
        /// `DISTINCT` was given inside the call.
        distinct: bool,
    },
}
