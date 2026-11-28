use crate::ast::JoinKind;
use crate::bound_expr::BoundExpr;
use crate::bound_relation::BoundRelation;

/// A bound join: the joined relation and its `ON` condition.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundJoin {
    /// Inner or left.
    pub kind: JoinKind,
    /// The joined relation.
    pub relation: BoundRelation,
    /// The `ON` condition. It sees the base table and every earlier join, and this one.
    pub on: BoundExpr,
}
