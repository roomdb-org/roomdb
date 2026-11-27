use crate::bound_aggregate::BoundAggregate;
use crate::bound_expr::BoundExpr;

/// The grouping of a grouped SELECT: a query with GROUP BY, with an aggregate in its select list,
/// HAVING or ORDER BY, or with HAVING alone.
///
/// Each group has one value per key, then one per aggregate, and the select list, HAVING and ORDER
/// BY are bound over that row. A column of the group row is a `Column` with relation 0 and the
/// position of the key or aggregate, so the evaluator reads them like any other row.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundGrouping {
    /// The GROUP BY expressions, over the FROM relations. Empty for one group over the whole input.
    pub keys: Vec<BoundExpr>,
    /// The aggregates, each one a slot after the keys.
    pub aggregates: Vec<BoundAggregate>,
    /// The HAVING predicate over the group row, of type BOOLEAN or NULL.
    pub having: Option<BoundExpr>,
}
