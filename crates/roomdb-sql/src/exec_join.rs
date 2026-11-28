//! The FROM clause of a SELECT with joins: a nested-loop join over the base table and each joined
//! table, left to right.
//!
//! A joined row is the base table's row followed by one row of each joined table, in FROM order. A
//! bound column reference names its relation and its position in that relation's table, so the
//! executor first rewrites every expression over the FROM relations into a reference to the
//! column's position in the joined row. After that, the single-table steps of SELECT (WHERE,
//! grouping, HAVING, ORDER BY, DISTINCT, OFFSET, LIMIT, the select list) run unchanged.
//!
//! Every table of the FROM clause is read once, through the transaction, before any row is
//! joined. A table is read even when the rows before it are empty, so a serializable transaction
//! records a read of every table the query names.
//!
//! Each read may be narrowed to key ranges (see `access_path.rs`), by these conjuncts only:
//!
//! - The base table: the conjuncts of WHERE.
//! - A table joined by INNER JOIN: the conjuncts of WHERE and of its own ON. A joined row that
//!   fails either is never kept, and the table's columns in a kept row are never NULL padding.
//! - A table joined by LEFT JOIN: the conjuncts of its own ON that refer to it only, when the
//!   predicates are allowed (see below). A WHERE conjunct on it is never used, since it also sees
//!   the NULL padding of a left row with no match.
//!
//! Narrowing and predicate pushdown (see `predicate_pushdown.rs`) run only when no conjunct of WHERE
//! or of any ON can fail, for the whole statement. Then no read is narrowed and every table is read
//! in full, as before. A narrowed read would otherwise hide a failing predicate's error on the rows
//! it leaves out. Pushdown also filters each read's rows by the single-relation conjuncts that are
//! valid for that relation, so the nested loop sees fewer rows. Constant subexpressions are folded
//! before the statement runs (see `constant_fold.rs`).

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::access_path::conjuncts;
use crate::ast::JoinKind;
use crate::bound_aggregate::BoundAggregate;
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::bound_from::BoundFrom;
use crate::bound_grouping::BoundGrouping;
use crate::bound_order_by_item::BoundOrderByItem;
use crate::bound_select::BoundSelect;
use crate::bound_select_item::BoundSelectItem;
use crate::bound_when::BoundWhen;
use crate::eval::{eval, is_true};
use crate::exec_error::ExecResult;
use crate::predicate_pushdown::{over_table_row, predicates_cannot_fail, pushed_predicates};
use crate::table_reads::TableReads;
use crate::value::Value;

/// The position in a joined row of each relation's first column, in FROM order.
pub(crate) fn offsets(from: &BoundFrom) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(from.joins.len() + 1);
    let mut next = 0;
    for relation in std::iter::once(&from.base).chain(from.joins.iter().map(|join| &join.relation))
    {
        offsets.push(next);
        next += relation.table.columns.len();
    }
    offsets
}

/// The joined rows of `from`, in order: for each row of the base table in primary key order, the
/// rows it joins with, by the primary key order of each joined table in turn.
///
/// An INNER join keeps each pair of rows whose ON is TRUE. A LEFT join does the same, and keeps a
/// left row that no right row matches once, with NULL in every column of the joined table.
///
/// `on` conditions are rewritten here, so the caller passes `from` as the binder made it. `filter`
/// is the WHERE of the query, also as the binder made it. It only narrows the reads: the caller
/// still applies it to the joined rows.
pub(crate) fn join_rows<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    from: &BoundFrom,
    filter: Option<&BoundExpr>,
    reads: &mut TableReads,
) -> ExecResult<Vec<Vec<Value>>> {
    let offsets = offsets(from);
    // Key narrowing needs every WHERE and every ON to be unable to fail (see `predicate_pushdown.rs`).
    let narrow = predicates_cannot_fail(from, filter);
    let where_conjuncts = if narrow {
        conjuncts(filter)
    } else {
        Vec::new()
    };
    let relations = from.joins.len() + 1;
    // The predicates pushed into each relation's rows, in each relation's own numbering. Empty
    // when pushdown is off or the gate refuses (see `predicate_pushdown.rs`).
    let pushed = if reads.pushes_predicates() {
        pushed_predicates(from, filter)
    } else {
        vec![Vec::new(); relations]
    };
    let mut rows = reads.read(tree, txn, &from.base.table.name, 0, &where_conjuncts)?;
    rows = reads.filter_pushed(
        &from.base.table.name,
        rows,
        &over_table_row(&pushed[0], relations),
    )?;
    // Read every joined table first, so each one is read even when no row reaches it.
    let mut right_tables = Vec::with_capacity(from.joins.len());
    for (position, join) in from.joins.iter().enumerate() {
        let relation = position + 1;
        let narrowing: Vec<&BoundExpr> = match join.kind {
            JoinKind::Inner if narrow => where_conjuncts
                .iter()
                .copied()
                .chain(conjuncts(Some(&join.on)))
                .collect(),
            JoinKind::Inner => Vec::new(),
            JoinKind::Left => pushed[relation].clone(),
        };
        let read = reads.read(tree, txn, &join.relation.table.name, relation, &narrowing)?;
        right_tables.push(reads.filter_pushed(
            &join.relation.table.name,
            read,
            &over_table_row(&pushed[relation], relations),
        )?);
    }
    for (join, right_rows) in from.joins.iter().zip(&right_tables) {
        let on = flatten_expr(&join.on, &offsets);
        let width = join.relation.table.columns.len();
        let mut joined = Vec::new();
        for left in &rows {
            let mut matched = false;
            for right in right_rows {
                let mut row = Vec::with_capacity(left.len() + width);
                row.extend_from_slice(left);
                row.extend_from_slice(right);
                if is_true(&eval(&on, &row)?) {
                    matched = true;
                    joined.push(row);
                }
            }
            if !matched && join.kind == JoinKind::Left {
                let mut row = Vec::with_capacity(left.len() + width);
                row.extend_from_slice(left);
                row.resize(left.len() + width, Value::Null);
                joined.push(row);
            }
        }
        rows = joined;
    }
    Ok(rows)
}

/// `select` with every expression over the FROM relations rewritten over the joined row. The select
/// list, HAVING and ORDER BY of a grouped query are over the group row, so they stay as they are.
pub(crate) fn flatten_select(select: &BoundSelect, offsets: &[usize]) -> BoundSelect {
    let flatten = |expr: &BoundExpr| flatten_expr(expr, offsets);
    let grouped = select.grouping.is_some();
    BoundSelect {
        from: select.from.clone(),
        projection: if grouped {
            select.projection.clone()
        } else {
            select
                .projection
                .iter()
                .map(|item| BoundSelectItem {
                    expr: flatten(&item.expr),
                    alias: item.alias.clone(),
                    name: item.name.clone(),
                })
                .collect()
        },
        filter: select.filter.as_ref().map(flatten),
        grouping: select.grouping.as_ref().map(|grouping| BoundGrouping {
            keys: grouping.keys.iter().map(flatten).collect(),
            aggregates: grouping
                .aggregates
                .iter()
                .map(|aggregate| BoundAggregate {
                    func: aggregate.func,
                    arg: aggregate.arg.as_ref().map(flatten),
                    distinct: aggregate.distinct,
                })
                .collect(),
            having: grouping.having.clone(),
        }),
        distinct: select.distinct,
        order_by: if grouped {
            select.order_by.clone()
        } else {
            select
                .order_by
                .iter()
                .map(|item| BoundOrderByItem {
                    expr: flatten(&item.expr),
                    descending: item.descending,
                })
                .collect()
        },
        offset: select.offset,
        limit: select.limit,
    }
}

/// `expr` with each column reference turned into a reference to its position in the joined row,
/// as relation 0.
pub(crate) fn flatten_expr(expr: &BoundExpr, offsets: &[usize]) -> BoundExpr {
    let flatten = |expr: &BoundExpr| Box::new(flatten_expr(expr, offsets));
    let kind = match &expr.kind {
        BoundExprKind::Column { relation, column } => BoundExprKind::Column {
            relation: 0,
            column: offsets[*relation] + column,
        },
        BoundExprKind::Literal(literal) => BoundExprKind::Literal(literal.clone()),
        BoundExprKind::Unary { op, expr } => BoundExprKind::Unary {
            op: *op,
            expr: flatten(expr),
        },
        BoundExprKind::Binary { op, left, right } => BoundExprKind::Binary {
            op: *op,
            left: flatten(left),
            right: flatten(right),
        },
        BoundExprKind::IsNull { expr, negated } => BoundExprKind::IsNull {
            expr: flatten(expr),
            negated: *negated,
        },
        BoundExprKind::In {
            expr,
            list,
            negated,
        } => BoundExprKind::In {
            expr: flatten(expr),
            list: list
                .iter()
                .map(|item| flatten_expr(item, offsets))
                .collect(),
            negated: *negated,
        },
        BoundExprKind::Case {
            branches,
            else_result,
        } => BoundExprKind::Case {
            branches: branches
                .iter()
                .map(|when| BoundWhen {
                    condition: flatten_expr(&when.condition, offsets),
                    result: flatten_expr(&when.result, offsets),
                })
                .collect(),
            else_result: else_result.as_deref().map(flatten),
        },
        BoundExprKind::Cast { expr } => BoundExprKind::Cast {
            expr: flatten(expr),
        },
        BoundExprKind::Aggregate {
            func,
            arg,
            distinct,
        } => BoundExprKind::Aggregate {
            func: *func,
            arg: arg.as_deref().map(flatten),
            distinct: *distinct,
        },
    };
    BoundExpr {
        kind,
        data_type: expr.data_type,
    }
}

#[cfg(test)]
#[path = "exec_join_tests.rs"]
mod tests;
