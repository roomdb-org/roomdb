//! Evaluation of CASE. Branches are tried in order and evaluated lazily: only the chosen result is
//! evaluated, so a branch that is not taken cannot fail, for example with a division by zero.

use crate::ast::DataType;
use crate::bound_expr::BoundExpr;
use crate::bound_when::BoundWhen;
use crate::eval::{eval, is_true};
use crate::eval_error::EvalError;
use crate::value::Value;

/// The value of a CASE over `row`. The first branch whose condition is TRUE gives the result. With
/// no such branch, the ELSE result gives it, and with no ELSE the value is NULL. `data_type` is the
/// type of the CASE, and an INTEGER result is widened to REAL when the CASE is REAL.
pub(crate) fn eval_case(
    branches: &[BoundWhen],
    else_result: Option<&BoundExpr>,
    data_type: DataType,
    row: &[Value],
) -> Result<Value, EvalError> {
    for branch in branches {
        if is_true(&eval(&branch.condition, row)?) {
            return Ok(widen(eval(&branch.result, row)?, data_type));
        }
    }
    match else_result {
        Some(else_result) => Ok(widen(eval(else_result, row)?, data_type)),
        None => Ok(Value::Null),
    }
}

/// Widens an INTEGER to REAL when the CASE is REAL. Two values that compare equal must also group
/// and deduplicate equal, so a REAL column never holds an INTEGER.
fn widen(value: Value, data_type: DataType) -> Value {
    match (value, data_type) {
        (Value::Integer(i), DataType::Real) => Value::Real(i as f64),
        (value, _) => value,
    }
}
