//! The running state of one aggregate over the rows of one group.
//!
//! NULL arguments are skipped, so COUNT(x) counts non-NULL values, and SUM, AVG, MIN and MAX ignore
//! NULLs. COUNT(*) counts every row. With DISTINCT, each distinct non-NULL value counts once, where
//! distinctness is the key encoding's equality.
//!
//! SUM of INTEGER sums in 128 bits and checks the final total against i64, so the result does not
//! depend on the order of the rows. AVG is REAL. A REAL SUM or AVG that is not finite is an error.

use std::collections::BTreeSet;

use crate::ast::AggregateFunc;
use crate::eval::normal_real;
use crate::eval_error::EvalError;
use crate::key_codec::encode_key_value;
use crate::value::Value;

/// One aggregate's state for one group.
#[derive(Debug, Clone)]
pub(crate) struct Accumulator {
    func: AggregateFunc,
    distinct: bool,
    seen: BTreeSet<Vec<u8>>,
    count: u64,
    int_sum: i128,
    real_sum: f64,
    saw_real: bool,
    extreme: Option<Value>,
}

impl Accumulator {
    /// An empty accumulator for an aggregate function.
    pub(crate) fn new(func: AggregateFunc, distinct: bool) -> Self {
        Self {
            func,
            distinct,
            seen: BTreeSet::new(),
            count: 0,
            int_sum: 0,
            real_sum: 0.0,
            saw_real: false,
            extreme: None,
        }
    }

    /// Counts one row, for `COUNT(*)`.
    pub(crate) fn add_row(&mut self) {
        self.count += 1;
    }

    /// Adds one argument value.
    pub(crate) fn add(&mut self, value: &Value) -> Result<(), EvalError> {
        if value.is_null() {
            return Ok(());
        }
        if self.distinct && !self.seen.insert(encode_key_value(value)) {
            return Ok(());
        }
        self.count += 1;
        match self.func {
            AggregateFunc::Count => {}
            AggregateFunc::Sum | AggregateFunc::Avg => match value {
                Value::Integer(i) => self.int_sum += i128::from(*i),
                Value::Real(r) => {
                    self.real_sum += *r;
                    self.saw_real = true;
                }
                _ => {
                    return Err(EvalError::TypeMismatch {
                        operator: aggregate_name(self.func),
                    });
                }
            },
            AggregateFunc::Min | AggregateFunc::Max => {
                let replace = match &self.extreme {
                    None => true,
                    Some(current) => {
                        let order = value.key_order(current);
                        if self.func == AggregateFunc::Min {
                            order.is_lt()
                        } else {
                            order.is_gt()
                        }
                    }
                };
                if replace {
                    self.extreme = Some(value.clone());
                }
            }
        }
        Ok(())
    }

    /// The result of the aggregate. NULL for SUM and AVG over no non-NULL value, and for MIN and
    /// MAX likewise. COUNT gives 0.
    pub(crate) fn finish(self) -> Result<Value, EvalError> {
        let name = aggregate_name(self.func);
        match self.func {
            AggregateFunc::Count => i64::try_from(self.count)
                .map(Value::Integer)
                .map_err(|_| EvalError::IntegerOverflow { operator: name }),
            AggregateFunc::Sum if self.count == 0 => Ok(Value::Null),
            AggregateFunc::Sum if self.saw_real => {
                finite(self.int_sum as f64 + self.real_sum, name)
            }
            AggregateFunc::Sum => i64::try_from(self.int_sum)
                .map(Value::Integer)
                .map_err(|_| EvalError::IntegerOverflow { operator: name }),
            AggregateFunc::Avg if self.count == 0 => Ok(Value::Null),
            AggregateFunc::Avg => finite(
                (self.int_sum as f64 + self.real_sum) / self.count as f64,
                name,
            ),
            AggregateFunc::Min | AggregateFunc::Max => Ok(self.extreme.unwrap_or(Value::Null)),
        }
    }
}

/// A REAL result, which must be finite. Negative zero is stored as zero.
fn finite(value: f64, operator: &'static str) -> Result<Value, EvalError> {
    if value.is_finite() {
        Ok(Value::Real(normal_real(value)))
    } else {
        Err(EvalError::RealNotFinite { operator })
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
