//! Rewrites an expression of a grouped SELECT from the FROM relations into the group row.
//!
//! The group row holds the value of each GROUP BY key, then the result of each aggregate. A
//! subexpression equal to a key becomes a reference to that key's slot. An aggregate call becomes a
//! reference to its slot, and its argument stays over the input rows. Any other column reference is
//! not grouped, and it is refused by name.

use crate::bound_aggregate::BoundAggregate;
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::bound_when::BoundWhen;
use crate::error::{Error, Result};
use crate::scope::Scope;

/// Rewrites expressions over the FROM relations into expressions over the group row, and collects
/// the aggregates they use. The keys are fixed before the first rewrite.
#[derive(Debug)]
pub(crate) struct GroupRewriter<'a> {
    scope: &'a Scope,
    keys: &'a [BoundExpr],
    aggregates: Vec<BoundAggregate>,
}

impl<'a> GroupRewriter<'a> {
    /// A rewriter for the given keys, with no aggregates collected yet.
    pub(crate) fn new(scope: &'a Scope, keys: &'a [BoundExpr]) -> Self {
        Self {
            scope,
            keys,
            aggregates: Vec::new(),
        }
    }

    /// Rewrites one expression over the group row.
    pub(crate) fn rewrite(&mut self, expr: &BoundExpr) -> Result<BoundExpr> {
        if let Some(slot) = self.keys.iter().position(|key| key == expr) {
            return Ok(slot_ref(slot, expr.data_type));
        }
        let kind = match &expr.kind {
            BoundExprKind::Aggregate {
                func,
                arg,
                distinct,
            } => {
                let aggregate = BoundAggregate {
                    func: *func,
                    arg: arg.as_deref().cloned(),
                    distinct: *distinct,
                };
                let index = match self.aggregates.iter().position(|known| *known == aggregate) {
                    Some(index) => index,
                    None => {
                        self.aggregates.push(aggregate);
                        self.aggregates.len() - 1
                    }
                };
                return Ok(slot_ref(self.keys.len() + index, expr.data_type));
            }
            BoundExprKind::Column { relation, column } => {
                return Err(Error::NotGrouped {
                    column: self.column_name(*relation, *column),
                });
            }
            BoundExprKind::Literal(_) => return Ok(expr.clone()),
            BoundExprKind::Unary { op, expr: operand } => BoundExprKind::Unary {
                op: *op,
                expr: Box::new(self.rewrite(operand)?),
            },
            BoundExprKind::Binary { op, left, right } => BoundExprKind::Binary {
                op: *op,
                left: Box::new(self.rewrite(left)?),
                right: Box::new(self.rewrite(right)?),
            },
            BoundExprKind::IsNull {
                expr: operand,
                negated,
            } => BoundExprKind::IsNull {
                expr: Box::new(self.rewrite(operand)?),
                negated: *negated,
            },
            BoundExprKind::In {
                expr: tested,
                list,
                negated,
            } => BoundExprKind::In {
                expr: Box::new(self.rewrite(tested)?),
                list: list
                    .iter()
                    .map(|item| self.rewrite(item))
                    .collect::<Result<Vec<_>>>()?,
                negated: *negated,
            },
            BoundExprKind::Case {
                branches,
                else_result,
            } => BoundExprKind::Case {
                branches: branches
                    .iter()
                    .map(|when| self.rewrite_when(when))
                    .collect::<Result<Vec<_>>>()?,
                else_result: match else_result {
                    Some(else_result) => Some(Box::new(self.rewrite(else_result)?)),
                    None => None,
                },
            },
            BoundExprKind::Cast { expr: operand } => BoundExprKind::Cast {
                expr: Box::new(self.rewrite(operand)?),
            },
        };
        Ok(BoundExpr {
            kind,
            data_type: expr.data_type,
        })
    }

    /// The aggregates collected so far, in slot order after the keys.
    pub(crate) fn into_aggregates(self) -> Vec<BoundAggregate> {
        self.aggregates
    }

    fn rewrite_when(&mut self, when: &BoundWhen) -> Result<BoundWhen> {
        Ok(BoundWhen {
            condition: self.rewrite(&when.condition)?,
            result: self.rewrite(&when.result)?,
        })
    }

    /// The name of a column for the error message, qualified by its relation.
    fn column_name(&self, relation: usize, column: usize) -> String {
        let relation = &self.scope.relations()[relation];
        format!(
            "{}.{}",
            relation.qualifier, relation.table.columns[column].name
        )
    }
}

/// A reference to a slot of the group row.
fn slot_ref(slot: usize, data_type: crate::ast::DataType) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Column {
            relation: 0,
            column: slot,
        },
        data_type,
    }
}
