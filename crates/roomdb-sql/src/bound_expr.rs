use crate::ast::DataType;
use crate::bound_expr_kind::BoundExprKind;

/// A bound expression: its shape with every name resolved, and the type it has.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundExpr {
    /// What kind of expression this is, with its operands.
    pub kind: BoundExprKind,
    /// The type of the value. [`DataType::Null`] for a NULL literal, or for arithmetic on NULL
    /// operands only.
    pub data_type: DataType,
}
