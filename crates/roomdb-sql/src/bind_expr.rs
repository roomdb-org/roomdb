//! Binding of expressions over the supported subset.

use crate::ast::{AggregateFunc, BinaryOp, DataType, Expr, Literal, UnaryOp};
use crate::bind_support::unsupported;
use crate::bind_types::{common_type, mismatch, require_boolean, require_integer};
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::error::Result;
use crate::scope::Scope;

/// Binds an expression against the relations in scope.
pub(crate) fn bind_expr(scope: &Scope, expr: &Expr) -> Result<BoundExpr> {
    match expr {
        Expr::Column { table, name } => {
            let (relation, column, data_type) = scope.resolve(table.as_deref(), name)?;
            Ok(BoundExpr {
                kind: BoundExprKind::Column { relation, column },
                data_type,
            })
        }
        Expr::Literal(literal) => Ok(BoundExpr {
            kind: BoundExprKind::Literal(literal.clone()),
            data_type: literal_type(literal),
        }),
        Expr::Unary { op, expr } => bind_unary(scope, *op, expr),
        Expr::Binary { op, left, right } => bind_binary(scope, *op, left, right),
        Expr::IsNull { expr, negated } => {
            let operand = bind_expr(scope, expr)?;
            Ok(BoundExpr {
                kind: BoundExprKind::IsNull {
                    expr: Box::new(operand),
                    negated: *negated,
                },
                data_type: DataType::Boolean,
            })
        }
        Expr::Aggregate { func, .. } => Err(unsupported(&format!(
            "aggregate function {}",
            aggregate_name(*func)
        ))),
    }
}

/// Binds an optional `WHERE` predicate. It must be BOOLEAN or NULL.
pub(crate) fn bind_filter(scope: &Scope, filter: Option<&Expr>) -> Result<Option<BoundExpr>> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    let bound = bind_expr(scope, filter)?;
    require_boolean(&bound, "WHERE")?;
    Ok(Some(bound))
}

fn bind_unary(scope: &Scope, op: UnaryOp, operand: &Expr) -> Result<BoundExpr> {
    let operand = bind_expr(scope, operand)?;
    let data_type = match op {
        UnaryOp::Not => {
            require_boolean(&operand, "NOT")?;
            DataType::Boolean
        }
        UnaryOp::Neg => {
            require_integer(&operand, "unary -")?;
            operand.data_type
        }
        UnaryOp::Plus => {
            require_integer(&operand, "unary +")?;
            operand.data_type
        }
    };
    Ok(BoundExpr {
        kind: BoundExprKind::Unary {
            op,
            expr: Box::new(operand),
        },
        data_type,
    })
}

fn bind_binary(scope: &Scope, op: BinaryOp, left: &Expr, right: &Expr) -> Result<BoundExpr> {
    let left = bind_expr(scope, left)?;
    let right = bind_expr(scope, right)?;
    let symbol = binary_symbol(op);
    let data_type = match op {
        BinaryOp::And | BinaryOp::Or => {
            require_boolean(&left, symbol)?;
            require_boolean(&right, symbol)?;
            DataType::Boolean
        }
        BinaryOp::Eq
        | BinaryOp::NotEq
        | BinaryOp::Lt
        | BinaryOp::LtEq
        | BinaryOp::Gt
        | BinaryOp::GtEq => {
            if common_type(left.data_type, right.data_type).is_none() {
                return Err(mismatch(
                    &format!("comparison {symbol}"),
                    left.data_type,
                    right.data_type,
                ));
            }
            DataType::Boolean
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
            require_integer(&left, symbol)?;
            require_integer(&right, symbol)?;
            if left.data_type == DataType::Null && right.data_type == DataType::Null {
                DataType::Null
            } else {
                DataType::Integer
            }
        }
        BinaryOp::Mod => return Err(unsupported("operator %")),
    };
    Ok(BoundExpr {
        kind: BoundExprKind::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
        },
        data_type,
    })
}

fn literal_type(literal: &Literal) -> DataType {
    match literal {
        Literal::Integer(_) => DataType::Integer,
        Literal::Real(_) => DataType::Real,
        Literal::Text(_) => DataType::Text,
        Literal::Blob(_) => DataType::Blob,
        Literal::Boolean(_) => DataType::Boolean,
        Literal::Null => DataType::Null,
    }
}

fn aggregate_name(func: AggregateFunc) -> &'static str {
    match func {
        AggregateFunc::Count => "COUNT",
        AggregateFunc::Sum => "SUM",
        AggregateFunc::Avg => "AVG",
        AggregateFunc::Min => "MIN",
        AggregateFunc::Max => "MAX",
    }
}

fn binary_symbol(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Eq => "=",
        BinaryOp::NotEq => "<>",
        BinaryOp::Lt => "<",
        BinaryOp::LtEq => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::GtEq => ">=",
        BinaryOp::And => "AND",
        BinaryOp::Or => "OR",
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Mod => "%",
    }
}
