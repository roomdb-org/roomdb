//! Binding of SELECT.

use crate::ast::{FromClause, Select, SelectItem, TableRef};
use crate::bind_expr::{bind_expr, bind_filter};
use crate::bind_limit::bind_limit;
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
use crate::scope::Scope;

pub(crate) fn bind_select(select: &Select, catalog: &dyn Catalog) -> Result<BoundSelect> {
    if !select.group_by.is_empty() {
        return Err(unsupported("GROUP BY"));
    }
    let mut scope = Scope::default();
    let from = select
        .from
        .as_ref()
        .map(|from| bind_from(from, catalog, &mut scope))
        .transpose()?;
    let projection = bind_projection(&select.projection, &scope)?;
    let filter = bind_filter(&scope, select.filter.as_ref())?;
    let order_by = bind_order_by(&scope, &projection, &select.order_by)?;
    let limit = bind_limit(&scope, select.limit.as_ref())?;
    Ok(BoundSelect {
        from,
        projection,
        filter,
        order_by,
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
            SelectItem::Expr { expr, alias } => projection.push(BoundSelectItem {
                expr: bind_expr(scope, expr)?,
                alias: alias.clone(),
            }),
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

fn expand_relation(scope: &Scope, relation: usize, out: &mut Vec<BoundSelectItem>) {
    for (column, definition) in scope.relations()[relation].table.columns.iter().enumerate() {
        out.push(BoundSelectItem {
            expr: BoundExpr {
                kind: BoundExprKind::Column { relation, column },
                data_type: definition.data_type,
            },
            alias: None,
        });
    }
}
