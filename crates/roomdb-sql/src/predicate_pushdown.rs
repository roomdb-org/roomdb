//! Predicate pushdown below joins: a conjunct of WHERE or of an ON that refers to one relation only
//! filters that relation's rows as they are read, so the nested-loop join sees fewer of them.
//!
//! Relation 0 is the base table, and join `k` brings in relation `k`. A conjunct that refers to
//! relation `r` only is pushed into relation `r`'s rows when that is a valid filter:
//!
//! - A WHERE conjunct on a relation that no LEFT join pads. A LEFT join pads its right relation
//!   with NULL for a left row that matches nothing. A WHERE conjunct on a padded relation sees
//!   those NULLs, so a filter on the read would pad rows the old query dropped, or drop rows it kept,
//!   and `WHERE b.id IS NULL` after a LEFT JOIN is the usual case. Such a conjunct is not pushed.
//!   The base table is never padded, so its conjuncts are always pushed.
//! - The ON conjuncts of a join on its own right relation, for INNER and LEFT alike. An ON conjunct
//!   that is false for a right row means that row matches nothing, and removing it changes no pair
//!   the join forms or pads. An unmatched left row is still padded.
//! - The ON conjuncts of an INNER join on an earlier relation, when that relation is not padded.
//!   Such a conjunct is false for a left row or none, so the rows it removes produce no joined row
//!   at this join. A LEFT join keeps its left rows, so its ON conjuncts on the left side are not
//!   pushed.
//!
//! The whole WHERE and every ON are still evaluated on the joined rows, so pushing a conjunct only
//! removes rows that the statement would have dropped. Row order is the same, since a filter keeps
//! the order of its input.
//!
//! # The gate
//!
//! The statement's results and errors are unchanged only when the predicates that are pushed cannot
//! fail, and only when no other predicate of the statement can fail either. A failing predicate
//! evaluated on a row that a filter removes would have raised its error, and the filter hides it.
//! So nothing is pushed unless every conjunct of WHERE and of every ON cannot fail (see
//! `can_fail.rs`). When one can fail, no pushdown happens, and the statement runs as before. Key
//! narrowing of the same statement is gated the same way (see `predicates_cannot_fail`), so a
//! refused statement reads every row of every table, as it did before either optimisation.

use std::collections::BTreeSet;

use crate::access_path::conjuncts;
use crate::ast::JoinKind;
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::bound_from::BoundFrom;
use crate::can_fail::none_can_fail;
use crate::exec_join::flatten_expr;

/// For each relation of `from`, base table first, the conjuncts that filter its rows as they are
/// read. Each conjunct is in its own relation numbering, so it can be given to the access path
/// too. Every list is empty when the gate refuses (see the module docs).
pub(crate) fn pushed_predicates<'a>(
    from: &'a BoundFrom,
    filter: Option<&'a BoundExpr>,
) -> Vec<Vec<&'a BoundExpr>> {
    let relations = from.joins.len() + 1;
    let mut pushed: Vec<Vec<&BoundExpr>> = vec![Vec::new(); relations];
    if !predicates_cannot_fail(from, filter) {
        return pushed;
    }
    let where_conjuncts = conjuncts(filter);
    let on_conjuncts: Vec<Vec<&BoundExpr>> = from
        .joins
        .iter()
        .map(|join| conjuncts(Some(&join.on)))
        .collect();
    for conjunct in where_conjuncts {
        if let Some(relation) = sole_relation(conjunct)
            && !is_padded(from, relation)
        {
            push(&mut pushed, relation, conjunct);
        }
    }
    for (position, on) in on_conjuncts.into_iter().enumerate() {
        let join = position + 1;
        let kind = from.joins[position].kind;
        for conjunct in on {
            let Some(relation) = sole_relation(conjunct) else {
                continue;
            };
            let own = relation == join;
            let earlier_inner =
                relation < join && kind == JoinKind::Inner && !is_padded(from, relation);
            if own || earlier_inner {
                push(&mut pushed, relation, conjunct);
            }
        }
    }
    pushed
}

/// Whether no WHERE and no ON of the statement can fail, so that narrowing its reads or pushing its
/// conjuncts changes neither its results nor its errors. Both key narrowing (`exec_join.rs`) and
/// predicate pushdown use this one gate, and it is per statement: a failing predicate on one table
/// would otherwise be hidden by narrowing another table, since the joined rows pair every table's rows.
pub(crate) fn predicates_cannot_fail(from: &BoundFrom, filter: Option<&BoundExpr>) -> bool {
    none_can_fail(
        filter
            .into_iter()
            .chain(from.joins.iter().map(|join| &join.on)),
    )
}

fn push<'a>(pushed: &mut [Vec<&'a BoundExpr>], relation: usize, conjunct: &'a BoundExpr) {
    if let Some(list) = pushed.get_mut(relation) {
        list.push(conjunct);
    }
}

/// Whether a LEFT join pads relation `relation` with NULL. Only the right relation of a LEFT join
/// is padded, and the base table never is.
fn is_padded(from: &BoundFrom, relation: usize) -> bool {
    relation
        .checked_sub(1)
        .and_then(|position| from.joins.get(position))
        .is_some_and(|join| join.kind == JoinKind::Left)
}

/// The one relation whose columns `expr` refers to. `None` when it refers to no column (a constant),
/// or to columns of two or more relations.
pub(crate) fn sole_relation(expr: &BoundExpr) -> Option<usize> {
    let mut relations = BTreeSet::new();
    collect_relations(expr, &mut relations);
    if relations.len() == 1 {
        relations.into_iter().next()
    } else {
        None
    }
}

fn collect_relations(expr: &BoundExpr, relations: &mut BTreeSet<usize>) {
    match &expr.kind {
        BoundExprKind::Column { relation, .. } => {
            relations.insert(*relation);
        }
        BoundExprKind::Literal(_) => {}
        BoundExprKind::Unary { expr, .. }
        | BoundExprKind::IsNull { expr, .. }
        | BoundExprKind::Cast { expr } => collect_relations(expr, relations),
        BoundExprKind::Binary { left, right, .. } => {
            collect_relations(left, relations);
            collect_relations(right, relations);
        }
        BoundExprKind::In { expr, list, .. } => {
            collect_relations(expr, relations);
            for item in list {
                collect_relations(item, relations);
            }
        }
        BoundExprKind::Case {
            branches,
            else_result,
        } => {
            for when in branches {
                collect_relations(&when.condition, relations);
                collect_relations(&when.result, relations);
            }
            if let Some(result) = else_result {
                collect_relations(result, relations);
            }
        }
        BoundExprKind::Aggregate { arg, .. } => {
            if let Some(arg) = arg {
                collect_relations(arg, relations);
            }
        }
    }
}

/// `conjuncts` rewritten to refer to the columns of one table's own row, as relation 0. `relations`
/// is the number of relations in the FROM clause.
pub(crate) fn over_table_row(conjuncts: &[&BoundExpr], relations: usize) -> Vec<BoundExpr> {
    let zeros = vec![0; relations];
    conjuncts
        .iter()
        .map(|conjunct| flatten_expr(conjunct, &zeros))
        .collect()
}

#[cfg(test)]
#[path = "predicate_pushdown_tests.rs"]
mod tests;
