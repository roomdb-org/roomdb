use crate::ast::AggregateFunc;
use crate::bound_expr::BoundExpr;

/// One aggregate of a grouped SELECT. Its argument is over the FROM relations, and it is evaluated
/// once per input row.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundAggregate {
    /// The function.
    pub func: AggregateFunc,
    /// The argument, or `None` for `COUNT(*)`.
    pub arg: Option<BoundExpr>,
    /// `DISTINCT` was given inside the call: each distinct non-NULL argument counts once.
    pub distinct: bool,
}
