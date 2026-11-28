//! Binding of expressions over the supported subset.

use crate::ast::{BinaryOp, DataType, Expr, Literal, UnaryOp};
use crate::bind_aggregate::bind_aggregate;
use crate::bind_case::bind_case;
use crate::bind_cast::bind_cast;
use crate::bind_predicate::{bind_between, bind_in};
use crate::bind_types::{
    arithmetic_type, common_type, mismatch, require_boolean, require_integer, require_numeric,
};
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::error::Result;
use crate::has_aggregate::refuse_aggregate;
use crate::scope::Scope;

/// Binds an expression against the relations in scope.
///
/// An aggregate call binds to [`BoundExprKind::Aggregate`]. Whether it is allowed in that place is
/// the caller's check: a SELECT list, HAVING and ORDER BY allow it, and every other context refuses
/// it with [`refuse_aggregate`].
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
        Expr::In {
            expr,
            list,
            negated,
        } => bind_in(scope, expr, list, *negated),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => bind_between(scope, expr, low, high, *negated),
        Expr::Case {
            operand,
            branches,
            else_result,
        } => bind_case(scope, operand.as_deref(), branches, else_result.as_deref()),
        Expr::Cast { expr, data_type } => bind_cast(scope, expr, *data_type),
        Expr::Aggregate {
            func,
            arg,
            distinct,
        } => bind_aggregate(scope, *func, arg.as_deref(), *distinct),
    }
}

/// Binds an optional `WHERE` predicate. It must be BOOLEAN or NULL, and it has no aggregate.
pub(crate) fn bind_filter(scope: &Scope, filter: Option<&Expr>) -> Result<Option<BoundExpr>> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    let bound = bind_expr(scope, filter)?;
    refuse_aggregate(&bound, "WHERE")?;
    require_boolean(&bound, "WHERE")?;
    Ok(Some(bound))
}

/// Requires the two operands of a comparison to have a common type. `symbol` names the operator in
/// the error.
pub(crate) fn check_comparable(left: &BoundExpr, right: &BoundExpr, symbol: &str) -> Result<()> {
    if common_type(left.data_type, right.data_type).is_none() {
        return Err(mismatch(
            &format!("comparison {symbol}"),
            left.data_type,
            right.data_type,
        ));
    }
    Ok(())
}

/// A binary node with the given type. Used where the binder builds a node from bound operands.
pub(crate) fn binary_node(
    op: BinaryOp,
    left: BoundExpr,
    right: BoundExpr,
    data_type: DataType,
) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
        },
        data_type,
    }
}

fn bind_unary(scope: &Scope, op: UnaryOp, operand: &Expr) -> Result<BoundExpr> {
    let operand = bind_expr(scope, operand)?;
    let data_type = match op {
        UnaryOp::Not => {
            require_boolean(&operand, "NOT")?;
            DataType::Boolean
        }
        UnaryOp::Neg => {
            require_numeric(&operand, "unary -")?;
            operand.data_type
        }
        UnaryOp::Plus => {
            require_numeric(&operand, "unary +")?;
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
            check_comparable(&left, &right, symbol)?;
            DataType::Boolean
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
            require_numeric(&left, symbol)?;
            require_numeric(&right, symbol)?;
            arithmetic_type(left.data_type, right.data_type)
        }
        BinaryOp::Mod => {
            require_integer(&left, symbol)?;
            require_integer(&right, symbol)?;
            arithmetic_type(left.data_type, right.data_type)
        }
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
