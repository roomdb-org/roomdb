//! Run-time errors from evaluating a bound expression over a row.

/// Why an expression could not be evaluated. The binder checks types and names, so most of these
/// come from values: overflow, division by zero, and a REAL result that is not a finite number.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum EvalError {
    /// INTEGER arithmetic overflowed the range of i64.
    #[error("integer overflow in `{operator}`")]
    IntegerOverflow {
        /// The operator as written in SQL: `+`, `-`, `*` or `/`, and `-` for negation.
        operator: &'static str,
    },
    /// The right operand of `/` or `%` is zero. For `/` this applies to INTEGER and REAL operands
    /// alike.
    #[error("division by zero")]
    DivisionByZero,
    /// A REAL result of an operator is infinite or NaN.
    #[error("REAL result of `{operator}` is not a finite number")]
    RealNotFinite {
        /// The operator as written in SQL.
        operator: &'static str,
    },
    /// An operand has a type the operator does not take. The binder refuses these, so this means
    /// the expression was not bound against the row it is evaluated over.
    #[error("operand of `{operator}` has the wrong type")]
    TypeMismatch {
        /// The operator as written in SQL.
        operator: &'static str,
    },
    /// The operator is outside the executor's subset. The binder refuses it already.
    #[error("operator `{operator}` is not supported")]
    Unsupported {
        /// The operator as written in SQL.
        operator: &'static str,
    },
    /// A column reference names a position past the end of the row.
    #[error("column {column} is outside the row")]
    MissingColumn {
        /// The column position.
        column: usize,
    },
    /// A CAST has no value of the target type for its input: text that is not a number of that
    /// type, a REAL outside the range of INTEGER, or a BLOB that is not valid UTF-8 cast to TEXT.
    #[error("{message}")]
    InvalidCast {
        /// What failed, naming the value and the target type.
        message: String,
    },
}
