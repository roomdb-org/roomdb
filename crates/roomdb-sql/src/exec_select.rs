//! SELECT: the scan, WHERE, ORDER BY, LIMIT and the select list, over one table or over no table.

use std::cmp::Ordering;

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::bound_expr_kind::BoundExprKind;
use crate::bound_order_by_item::BoundOrderByItem;
use crate::bound_select::BoundSelect;
use crate::error::Error;
use crate::eval::{eval, is_true};
use crate::exec_error::ExecResult;
use crate::result_set::ResultSet;
use crate::row_ops::scan_table;
use crate::value::Value;

/// The name used for a select item that is neither aliased nor a plain column.
const UNNAMED: &str = "?column?";

/// Runs a SELECT inside `txn`.
///
/// The steps are: scan the base table in primary key order, or use one empty row when there is no
/// FROM. Keep the rows whose WHERE is TRUE. For each kept row, evaluate the ORDER BY keys and the
/// select list. Sort the kept rows with a stable sort on the keys, cut to LIMIT, and return the
/// projected values. The keys and the select list are evaluated for every kept row before LIMIT
/// cuts, so a run-time error in any of them fails the statement.
///
/// ORDER BY sorts NULL first in ascending order, and a descending item reverses its whole order,
/// so NULL comes last. Rows that tie on every key keep their primary key order.
pub(crate) fn select<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    select: &BoundSelect,
) -> ExecResult<ResultSet> {
    let input = match &select.from {
        None => vec![Vec::new()],
        Some(from) => {
            if !from.joins.is_empty() {
                return Err(Error::Unsupported {
                    construct: "JOIN".to_owned(),
                }
                .into());
            }
            scan_table(tree, txn, &from.base.table.name)?
        }
    };

    let mut kept: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
    for row in &input {
        let keep = match &select.filter {
            None => true,
            Some(filter) => is_true(&eval(filter, row)?),
        };
        if !keep {
            continue;
        }
        let keys = select
            .order_by
            .iter()
            .map(|item| eval(&item.expr, row))
            .collect::<Result<Vec<_>, _>>()?;
        let projected = select
            .projection
            .iter()
            .map(|item| eval(&item.expr, row))
            .collect::<Result<Vec<_>, _>>()?;
        kept.push((keys, projected));
    }

    kept.sort_by(|a, b| order_keys(&a.0, &b.0, &select.order_by));
    let limit = select.limit.map_or(usize::MAX, |limit| {
        usize::try_from(limit.count).unwrap_or(usize::MAX)
    });
    let rows = kept
        .into_iter()
        .take(limit)
        .map(|(_, projected)| projected)
        .collect();

    Ok(ResultSet {
        columns: output_names(select),
        rows,
    })
}

/// Compares two rows by their ORDER BY keys, item by item.
fn order_keys(left: &[Value], right: &[Value], items: &[BoundOrderByItem]) -> Ordering {
    for ((a, b), item) in left.iter().zip(right).zip(items) {
        let ordering = a.key_order(b);
        let ordering = if item.descending {
            ordering.reverse()
        } else {
            ordering
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

/// The output name of each select item. An alias wins. A plain column keeps its own name, and any
/// other item is `?column?`.
fn output_names(select: &BoundSelect) -> Vec<String> {
    select
        .projection
        .iter()
        .map(|item| {
            if let Some(alias) = &item.alias {
                return alias.clone();
            }
            match (&item.expr.kind, &select.from) {
                (BoundExprKind::Column { column, .. }, Some(from)) => from
                    .base
                    .table
                    .columns
                    .get(*column)
                    .map_or_else(|| UNNAMED.to_owned(), |definition| definition.name.clone()),
                _ => UNNAMED.to_owned(),
            }
        })
        .collect()
}
