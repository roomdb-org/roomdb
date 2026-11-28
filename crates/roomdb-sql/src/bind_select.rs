//! Binding of SELECT.

use crate::ast::{FromClause, Select, SelectItem, TableRef};
use crate::bind_expr::{bind_expr, bind_filter};
use crate::bind_group::{bind_group_keys, bind_having, group_parts};
use crate::bind_limit::bind_limit;
use crate::bind_offset::bind_offset;
use crate::bind_order_by::bind_order_by;
use crate::bind_support::{lookup_table, unsupported};
use crate::bind_types::require_boolean;
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::bound_from::BoundFrom;
use crate::bound_join::BoundJoin;
use crate::bound_relation::BoundRelation;
use crate::bound_select::BoundSelect;
use crate::bound_select_item::BoundSelectItem;
use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::has_aggregate::{contains_aggregate, refuse_aggregate};
use crate::scope::Scope;

/// The name of a select item that is neither aliased nor a plain column.
const UNNAMED: &str = "?column?";

/// Binds a SELECT.
///
/// A query is grouped when it has a GROUP BY, a HAVING, or an aggregate in its select list or ORDER
/// BY. A grouped query has its select list, ORDER BY and HAVING rewritten over the group row. See
/// [`crate::bound_grouping::BoundGrouping`].
pub(crate) fn bind_select(select: &Select, catalog: &dyn Catalog) -> Result<BoundSelect> {
    let mut scope = Scope::default();
    let from = select
        .from
        .as_ref()
        .map(|from| bind_from(from, catalog, &mut scope))
        .transpose()?;
    let projection = bind_projection(&select.projection, &scope)?;
    let filter = bind_filter(&scope, select.filter.as_ref())?;
    let keys = bind_group_keys(&scope, &projection, &select.group_by)?;
    let having = bind_having(&scope, select.having.as_ref())?;
    let order_by = bind_order_by(&scope, &projection, &select.order_by)?;
    let offset = bind_offset(&scope, select.offset.as_ref())?;
    let limit = bind_limit(&scope, select.limit.as_ref())?;

    let grouped = !select.group_by.is_empty()
        || having.is_some()
        || projection.iter().any(|item| contains_aggregate(&item.expr))
        || order_by.iter().any(|item| contains_aggregate(&item.expr));
    let (projection, order_by, grouping) = if grouped {
        let parts = group_parts(&scope, keys, projection, having, order_by)?;
        (parts.projection, parts.order_by, Some(parts.grouping))
    } else {
        (projection, order_by, None)
    };
    // With DISTINCT, rows are compared on their output values, so a sort key must be one of them.
    // The standard refuses any other form, and so do we, by name.
    if select.distinct
        && order_by
            .iter()
            .any(|item| !projection.iter().any(|output| output.expr == item.expr))
    {
        return Err(Error::Unsupported {
            construct: "ORDER BY on a column that is not in the select list, with DISTINCT"
                .to_owned(),
        });
    }
    Ok(BoundSelect {
        from,
        projection,
        filter,
        grouping,
        distinct: select.distinct,
        order_by,
        offset,
        limit,
    })
}

/// Binds the FROM clause and fills `scope` as it goes. Each join's `ON` sees only the relations
/// before it and the joined relation itself.
fn bind_from(from: &FromClause, catalog: &dyn Catalog, scope: &mut Scope) -> Result<BoundFrom> {
    let base = bind_relation(&from.table, catalog)?;
    scope.push(base.clone())?;
    let mut joins = Vec::with_capacity(from.joins.len());
    for join in &from.joins {
        let relation = bind_relation(&join.table, catalog)?;
        scope.push(relation.clone())?;
        let on = bind_expr(scope, &join.on)?;
        refuse_aggregate(&on, "ON")?;
        require_boolean(&on, "ON")?;
        joins.push(BoundJoin {
            kind: join.kind,
            relation,
            on,
        });
    }
    Ok(BoundFrom { base, joins })
}

fn bind_relation(table_ref: &TableRef, catalog: &dyn Catalog) -> Result<BoundRelation> {
    let table = lookup_table(catalog, &table_ref.name)?;
    let qualifier = table_ref
        .alias
        .clone()
        .unwrap_or_else(|| table_ref.name.clone());
    Ok(BoundRelation { qualifier, table })
}

fn bind_projection(items: &[SelectItem], scope: &Scope) -> Result<Vec<BoundSelectItem>> {
    let mut projection = Vec::new();
    for item in items {
        match item {
            SelectItem::Expr { expr, alias } => {
                let expr = bind_expr(scope, expr)?;
                let name = output_name(scope, &expr, alias.as_deref());
                projection.push(BoundSelectItem {
                    expr,
                    alias: alias.clone(),
                    name,
                });
            }
            SelectItem::Wildcard => {
                if scope.relations().is_empty() {
                    return Err(unsupported("SELECT * without FROM"));
                }
                for relation in 0..scope.relations().len() {
                    expand_relation(scope, relation, &mut projection);
                }
            }
            SelectItem::QualifiedWildcard(qualifier) => {
                let relation = scope
                    .position_of(qualifier)
                    .ok_or_else(|| Error::UnknownTable {
                        name: qualifier.clone(),
                    })?;
                expand_relation(scope, relation, &mut projection);
            }
        }
    }
    Ok(projection)
}

/// The output name of a select item: the alias, else the name of a plain column, else `?column?`.
fn output_name(scope: &Scope, expr: &BoundExpr, alias: Option<&str>) -> String {
    if let Some(alias) = alias {
        return alias.to_owned();
    }
    match expr.kind {
        BoundExprKind::Column { relation, column } => scope.relations()[relation].table.columns
            [column]
            .name
            .clone(),
        _ => UNNAMED.to_owned(),
    }
}

fn expand_relation(scope: &Scope, relation: usize, out: &mut Vec<BoundSelectItem>) {
    for (column, definition) in scope.relations()[relation].table.columns.iter().enumerate() {
        out.push(BoundSelectItem {
            expr: BoundExpr {
                kind: BoundExprKind::Column { relation, column },
                data_type: definition.data_type,
            },
            alias: None,
            name: definition.name.clone(),
        });
    }
}
