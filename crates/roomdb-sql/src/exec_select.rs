//! SELECT: the scan, WHERE, grouping, HAVING, ORDER BY, DISTINCT, OFFSET, LIMIT and the select list,
//! over one table, over joined tables (see `exec_join.rs`), or over no table.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use roomdb_common::Vfs;
use roomdb_storage::{BTree, TxnId};

use crate::access_path::conjuncts;
use crate::bound_expr::BoundExpr;
use crate::bound_order_by_item::BoundOrderByItem;
use crate::bound_select::BoundSelect;
use crate::can_fail::none_can_fail;
use crate::eval::{eval, is_true};
use crate::exec_error::ExecResult;
use crate::exec_group::group_rows;
use crate::exec_join::{flatten_select, join_rows, offsets};
use crate::key_codec::encode_key_values;
use crate::result_set::ResultSet;
use crate::table_reads::TableReads;
use crate::value::Value;

/// Runs a SELECT inside `txn`.
///
/// The steps are: read the base table in primary key order and join each joined table to it (see
/// `exec_join.rs`). A read covers only the key ranges that the conjuncts of WHERE allow (see
/// `access_path.rs`), and every row of the table when a WHERE or ON of the statement can fail, so
/// that such an error is raised as a full scan raises it. With no FROM, the read uses one empty row.
/// Keep the rows whose WHERE is TRUE. A grouped query then groups them, and each group is one row of
/// keys and aggregates. For each row, keep it if HAVING is TRUE, then evaluate the ORDER BY keys and
/// the select list. Sort the rows with a stable sort on the keys. DISTINCT drops a row
/// whose select list equals an earlier row's, so it keeps the first occurrence. Then OFFSET skips
/// rows, and LIMIT keeps the next ones.
///
/// ORDER BY sorts NULL first in ascending order, and a descending item reverses its whole order,
/// so NULL comes last. Rows that tie on every key keep their order before the sort. Without ORDER BY
/// that order is the primary key order (of the base table, then of each joined table), or the group
/// order for a grouped query.
pub(crate) fn select<V: Vfs>(
    tree: &mut BTree<V>,
    txn: TxnId,
    select: &BoundSelect,
    reads: &mut TableReads,
) -> ExecResult<ResultSet> {
    let flattened;
    let (select, input) = match &select.from {
        None => (select, vec![Vec::new()]),
        Some(from) if from.joins.is_empty() => {
            // Key narrowing needs the WHERE to be unable to fail (see `predicate_pushdown.rs`).
            let narrowing = if none_can_fail(select.filter.as_ref()) {
                conjuncts(select.filter.as_ref())
            } else {
                Vec::new()
            };
            let rows = reads.read(tree, txn, &from.base.table.name, 0, &narrowing)?;
            (select, rows)
        }
        Some(from) => {
            let rows = join_rows(tree, txn, from, select.filter.as_ref(), reads)?;
            flattened = flatten_select(select, &offsets(from));
            (&flattened, rows)
        }
    };
    let filtered = filter_rows(input, select.filter.as_ref())?;
    let context_rows = match &select.grouping {
        None => filtered,
        Some(grouping) => group_rows(&filtered, grouping)?,
    };
    let having = select
        .grouping
        .as_ref()
        .and_then(|grouping| grouping.having.as_ref());

    let mut kept: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
    for row in &context_rows {
        let keep = match having {
            None => true,
            Some(having) => is_true(&eval(having, row)?),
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
    let mut rows: Vec<Vec<Value>> = kept.into_iter().map(|(_, projected)| projected).collect();
    if select.distinct {
        rows = distinct_rows(rows);
    }
    let skip = select.offset.map_or(0, |offset| {
        usize::try_from(offset.count).unwrap_or(usize::MAX)
    });
    let take = select.limit.map_or(usize::MAX, |limit| {
        usize::try_from(limit.count).unwrap_or(usize::MAX)
    });
    let rows = rows.into_iter().skip(skip).take(take).collect();

    Ok(ResultSet {
        columns: select
            .projection
            .iter()
            .map(|item| item.name.clone())
            .collect(),
        rows,
    })
}

/// The rows whose WHERE is TRUE. With no WHERE every row is kept.
fn filter_rows(rows: Vec<Vec<Value>>, filter: Option<&BoundExpr>) -> ExecResult<Vec<Vec<Value>>> {
    let Some(filter) = filter else {
        return Ok(rows);
    };
    let mut kept = Vec::new();
    for row in rows {
        if is_true(&eval(filter, &row)?) {
            kept.push(row);
        }
    }
    Ok(kept)
}

/// Keeps the first row of each set of equal rows. Two values are equal when their key encodings
/// are, so NULL equals NULL here, as the standard requires for DISTINCT.
fn distinct_rows(rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    let mut seen = BTreeSet::new();
    rows.into_iter()
        .filter(|row| seen.insert(encode_key_values(row)))
        .collect()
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
