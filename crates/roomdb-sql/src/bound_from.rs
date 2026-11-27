use crate::bound_join::BoundJoin;
use crate::bound_relation::BoundRelation;

/// A bound FROM clause. Relations are numbered in order: the base table is 0, and each join is
/// one more than the join before it. Column references carry these numbers.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundFrom {
    /// The first table.
    pub base: BoundRelation,
    /// Joins, applied in order.
    pub joins: Vec<BoundJoin>,
}
