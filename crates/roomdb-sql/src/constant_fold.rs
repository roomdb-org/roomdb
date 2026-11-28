//! Constant folding: each constant subexpression of a bound statement is evaluated once, before the
//! statement runs, and replaced by a literal of its value.
//!
//! A subexpression is constant when it has no column reference and no aggregate (see
//! `access_path::is_constant`). Its value is the same on every row, so evaluating it once gives the
//! value the statement would compute on each row. The folded tree is evaluated exactly as the
//! unfolded one would be, so the result is unchanged.
//!
//! Errors are not moved. A constant that fails to evaluate is left as it is, so it fails on the
//! rows where it failed before, and not at all when no row reaches it. Folding never raises an
//! error itself. A folded node keeps its type (`data_type`), since the enclosing CAST and CASE read
//! it. A TIMESTAMP value is left unfolded, because a [`Literal`] has no TIMESTAMP form.
//!
//! Only a subexpression is replaced. A node that is not constant keeps its shape, and its constant
//! children are still folded. Nothing is simplified by its truth table, so `x OR TRUE` keeps `x`,
//! and both operands of AND and OR are still evaluated for every row.

use crate::access_path::is_constant;
use crate::ast::Literal;
use crate::bound_aggregate::BoundAggregate;
use crate::bound_assignment::BoundAssignment;
use crate::bound_delete::BoundDelete;
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::bound_from::BoundFrom;
use crate::bound_grouping::BoundGrouping;
use crate::bound_insert::BoundInsert;
use crate::bound_join::BoundJoin;
use crate::bound_order_by_item::BoundOrderByItem;
use crate::bound_select::BoundSelect;
use crate::bound_select_item::BoundSelectItem;
use crate::bound_statement::BoundStatement;
use crate::bound_update::BoundUpdate;
use crate::bound_when::BoundWhen;
use crate::eval::eval;
use crate::value::Value;

/// `statement` with every constant subexpression of its expressions folded. Statements without
/// expressions are returned unchanged.
pub(crate) fn fold_statement(statement: BoundStatement) -> BoundStatement {
    match statement {
        BoundStatement::Select(select) => BoundStatement::Select(Box::new(fold_select(&select))),
        BoundStatement::Insert(insert) => BoundStatement::Insert(BoundInsert {
            table: insert.table,
            columns: insert.columns,
            rows: insert
                .rows
                .iter()
                .map(|row| row.iter().map(fold_expr).collect())
                .collect(),
        }),
        BoundStatement::Update(update) => BoundStatement::Update(BoundUpdate {
            table: update.table,
            assignments: update
                .assignments
                .iter()
                .map(|assignment| BoundAssignment {
                    column: assignment.column,
                    value: fold_expr(&assignment.value),
                })
                .collect(),
            filter: update.filter.as_ref().map(fold_expr),
        }),
        BoundStatement::Delete(delete) => BoundStatement::Delete(BoundDelete {
            table: delete.table,
            filter: delete.filter.as_ref().map(fold_expr),
        }),
        other => other,
    }
}

/// A SELECT with every expression folded: its FROM ON conditions, select list, WHERE, grouping,
/// HAVING and ORDER BY.
fn fold_select(select: &BoundSelect) -> BoundSelect {
    BoundSelect {
        from: select.from.as_ref().map(fold_from),
        projection: select
            .projection
            .iter()
            .map(|item| BoundSelectItem {
                expr: fold_expr(&item.expr),
                alias: item.alias.clone(),
                name: item.name.clone(),
            })
            .collect(),
        filter: select.filter.as_ref().map(fold_expr),
        grouping: select.grouping.as_ref().map(fold_grouping),
        distinct: select.distinct,
        order_by: select
            .order_by
            .iter()
            .map(|item| BoundOrderByItem {
                expr: fold_expr(&item.expr),
                descending: item.descending,
            })
            .collect(),
        offset: select.offset,
        limit: select.limit,
    }
}

fn fold_from(from: &BoundFrom) -> BoundFrom {
    BoundFrom {
        base: from.base.clone(),
        joins: from
            .joins
            .iter()
            .map(|join| BoundJoin {
                kind: join.kind,
                relation: join.relation.clone(),
                on: fold_expr(&join.on),
            })
            .collect(),
    }
}

fn fold_grouping(grouping: &BoundGrouping) -> BoundGrouping {
    BoundGrouping {
        keys: grouping.keys.iter().map(fold_expr).collect(),
        aggregates: grouping
            .aggregates
            .iter()
            .map(|aggregate| BoundAggregate {
                func: aggregate.func,
                arg: aggregate.arg.as_ref().map(fold_expr),
                distinct: aggregate.distinct,
            })
            .collect(),
        having: grouping.having.as_ref().map(fold_expr),
    }
}

/// `expr` with its constant subexpressions replaced by literals of their values. A constant node
/// is replaced only when its evaluation succeeds and its value has a literal form.
pub(crate) fn fold_expr(expr: &BoundExpr) -> BoundExpr {
    let kind = match &expr.kind {
        BoundExprKind::Column { .. } | BoundExprKind::Literal(_) => expr.kind.clone(),
        BoundExprKind::Unary { op, expr: operand } => BoundExprKind::Unary {
            op: *op,
            expr: Box::new(fold_expr(operand)),
        },
        BoundExprKind::Binary { op, left, right } => BoundExprKind::Binary {
            op: *op,
            left: Box::new(fold_expr(left)),
            right: Box::new(fold_expr(right)),
        },
        BoundExprKind::IsNull {
            expr: operand,
            negated,
        } => BoundExprKind::IsNull {
            expr: Box::new(fold_expr(operand)),
            negated: *negated,
        },
        BoundExprKind::In {
            expr: tested,
            list,
            negated,
        } => BoundExprKind::In {
            expr: Box::new(fold_expr(tested)),
            list: list.iter().map(fold_expr).collect(),
            negated: *negated,
        },
        BoundExprKind::Case {
            branches,
            else_result,
        } => BoundExprKind::Case {
            branches: branches
                .iter()
                .map(|when| BoundWhen {
                    condition: fold_expr(&when.condition),
                    result: fold_expr(&when.result),
                })
                .collect(),
            else_result: else_result
                .as_deref()
                .map(|result| Box::new(fold_expr(result))),
        },
        BoundExprKind::Cast { expr: operand } => BoundExprKind::Cast {
            expr: Box::new(fold_expr(operand)),
        },
        BoundExprKind::Aggregate {
            func,
            arg,
            distinct,
        } => BoundExprKind::Aggregate {
            func: *func,
            arg: arg.as_deref().map(|arg| Box::new(fold_expr(arg))),
            distinct: *distinct,
        },
    };
    let folded = BoundExpr {
        kind,
        data_type: expr.data_type,
    };
    if matches!(folded.kind, BoundExprKind::Literal(_)) || !is_constant(&folded) {
        return folded;
    }
    match eval(&folded, &[]).ok().and_then(literal_of) {
        Some(literal) => BoundExpr {
            kind: BoundExprKind::Literal(literal),
            data_type: folded.data_type,
        },
        None => folded,
    }
}

/// The literal with the value `value`, or `None` for a value that has no literal form (TIMESTAMP).
fn literal_of(value: Value) -> Option<Literal> {
    match value {
        Value::Null => Some(Literal::Null),
        Value::Integer(i) => Some(Literal::Integer(i)),
        Value::Real(r) if r.is_finite() => Some(Literal::Real(r)),
        Value::Real(_) | Value::Timestamp(_) => None,
        Value::Text(s) => Some(Literal::Text(s)),
        Value::Blob(bytes) => Some(Literal::Blob(bytes)),
        Value::Boolean(b) => Some(Literal::Boolean(b)),
    }
}

#[cfg(test)]
#[path = "constant_fold_tests.rs"]
mod tests;
