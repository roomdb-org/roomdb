//! Binding of GROUP BY and HAVING, and the rewrite of a grouped SELECT into the group row.

use crate::ast::Expr;
use crate::bind_expr::bind_expr;
use crate::bind_order_by::refuse_output_reference;
use crate::bind_types::require_boolean;
use crate::bound_expr::BoundExpr;
use crate::bound_grouping::BoundGrouping;
use crate::bound_order_by_item::BoundOrderByItem;
use crate::bound_select_item::BoundSelectItem;
use crate::error::Result;
use crate::group_rewriter::GroupRewriter;
use crate::has_aggregate::refuse_aggregate;
use crate::scope::Scope;

/// Binds the GROUP BY keys over the FROM relations. A key has no aggregate, and it is not a column
/// position or an output alias.
pub(crate) fn bind_group_keys(
    scope: &Scope,
    projection: &[BoundSelectItem],
    group_by: &[Expr],
) -> Result<Vec<BoundExpr>> {
    group_by
        .iter()
        .map(|key| {
            refuse_output_reference(projection, key, "GROUP BY")?;
            let bound = bind_expr(scope, key)?;
            refuse_aggregate(&bound, "GROUP BY")?;
            Ok(bound)
        })
        .collect()
}

/// Binds an optional HAVING predicate over the FROM relations. It may hold aggregates, and it must
/// be BOOLEAN or NULL.
pub(crate) fn bind_having(scope: &Scope, having: Option<&Expr>) -> Result<Option<BoundExpr>> {
    let Some(having) = having else {
        return Ok(None);
    };
    let bound = bind_expr(scope, having)?;
    require_boolean(&bound, "HAVING")?;
    Ok(Some(bound))
}

/// The bound parts of a grouped SELECT, after the rewrite into the group row.
pub(crate) struct GroupedParts {
    /// The select list, over the group row.
    pub(crate) projection: Vec<BoundSelectItem>,
    /// The ORDER BY items, over the group row.
    pub(crate) order_by: Vec<BoundOrderByItem>,
    /// The keys, the aggregates and HAVING.
    pub(crate) grouping: BoundGrouping,
}

/// Rewrites the select list, ORDER BY and HAVING of a grouped SELECT into the group row. The
/// select list is rewritten first, so an error there is the one the caller sees first.
pub(crate) fn group_parts(
    scope: &Scope,
    keys: Vec<BoundExpr>,
    projection: Vec<BoundSelectItem>,
    having: Option<BoundExpr>,
    order_by: Vec<BoundOrderByItem>,
) -> Result<GroupedParts> {
    let mut rewriter = GroupRewriter::new(scope, &keys);
    let projection = projection
        .into_iter()
        .map(|item| {
            let expr = rewriter.rewrite(&item.expr)?;
            Ok(BoundSelectItem { expr, ..item })
        })
        .collect::<Result<Vec<_>>>()?;
    let order_by = order_by
        .into_iter()
        .map(|item| {
            Ok(BoundOrderByItem {
                expr: rewriter.rewrite(&item.expr)?,
                descending: item.descending,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let having = having.map(|having| rewriter.rewrite(&having)).transpose()?;
    let aggregates = rewriter.into_aggregates();
    Ok(GroupedParts {
        projection,
        order_by,
        grouping: BoundGrouping {
            keys,
            aggregates,
            having,
        },
    })
}
