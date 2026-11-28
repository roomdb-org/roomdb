//! Access-path selection: which key ranges of a table, or of one of its indexes, a read must cover
//! to find every row a predicate can keep.
//!
//! The planner looks at the conjuncts of a predicate (the operands of its top-level ANDs). A row is
//! kept only when every conjunct is TRUE, so a conjunct of one of these forms bounds the rows that
//! can be kept, where `col` is a column of the table being read and `c` is a constant:
//!
//! - `col = c` and `c = col`: one value.
//! - `col < c`, `col <= c`, `col > c`, `col >= c`, either way round: one end of an interval.
//!   `col BETWEEN a AND b` is bound as `col >= a AND col <= b`, so it gives both ends.
//! - `col IN (c1, c2, ...)`: a set of values. A NULL item matches nothing and is dropped.
//! - `col IS NULL`: the NULL value, which sorts first in every key.
//!
//! A constant is an expression with no column reference. It is evaluated once, over an empty row,
//! when the statement runs. A constant whose evaluation fails is not used, so the error is still
//! reported by the filter, on the rows it reaches. A constant must also compare with the column's
//! values exactly as their keys do (see [`key_value`]): the value is kept when its type is the
//! column's type, and an INTEGER for a REAL column is widened with `as f64`, as `eval` widens it.
//! Any other pair, such as a REAL for an INTEGER column, is not used: `i64 as f64` rounds above
//! 2^53, so no key range is exactly the set of integers that equal or order against a REAL. A NULL
//! constant makes `=` and the order comparisons NULL for every row, and is not used either.
//!
//! # The choice
//!
//! The candidates are the primary key, then each index in creation order. For each, the planner
//! takes the longest run of leading columns fixed by `=`, `IN` or `IS NULL` (at most one of them by
//! an `IN` with more than one value, so the ranges are at most the size of that list), then the
//! tightest lower and upper bound on the next column, if any. The candidate kept is the first one
//! with the highest rank, in this order:
//!
//! 1. The primary key with every column fixed by an equality.
//! 2. A UNIQUE index with every column fixed by an equality to a non-NULL value.
//! 3. Any key with one or more leading columns fixed. More fixed columns rank higher, then a bound
//!    on the next column.
//! 4. Any key with a bound on its first column.
//! 5. Otherwise, a full scan of the table.
//!
//! The chosen path only narrows the rows read. The caller still evaluates the whole predicate on
//! every row, so the result is the one a full scan gives. A statement is narrowed only when no WHERE
//! and no ON of it can fail (see `predicate_pushdown.rs`). Otherwise the caller passes no conjuncts,
//! and every read is a full scan. That keeps a run-time error the predicate would raise on a row
//! outside the ranges from being hidden. One difference remains: a serializable read records only the
//! ranges it read, so a write elsewhere in the table no longer conflicts with it.

use std::cmp::Ordering;

use crate::ast::{BinaryOp, DataType};
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::eval::eval;
use crate::key_codec::encode_key_values;
use crate::key_range::KeyRange;
use crate::row_schema::RowSchema;
use crate::value::Value;

use std::ops::Bound;

/// How a table is read.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AccessPath {
    /// Every row of the table.
    FullScan,
    /// The rows whose primary keys lie in these ranges.
    PrimaryKey {
        /// The ranges, in key order.
        ranges: Vec<KeyRange>,
    },
    /// The rows whose entries in the index lie in these ranges. Each row is then read by its
    /// primary key.
    Index {
        /// The index name.
        index: String,
        /// The ranges, in key order.
        ranges: Vec<KeyRange>,
    },
}

/// What one conjunct says about one column. Every value has the column's type.
#[derive(Debug, Clone)]
enum Term {
    /// The column equals one of these values. `IS NULL` gives `[NULL]`.
    Equal(Vec<Value>),
    /// The column is above the value, or at it when `true`.
    Lower(Value, bool),
    /// The column is below the value, or at it when `true`.
    Upper(Value, bool),
}

/// A bound on one end, as a value and whether the end is included.
type End = Option<(Value, bool)>;

/// The operands of the top-level ANDs of `filter`, in order. No filter has none.
pub(crate) fn conjuncts(filter: Option<&BoundExpr>) -> Vec<&BoundExpr> {
    let mut out = Vec::new();
    if let Some(filter) = filter {
        collect_conjuncts(filter, &mut out);
    }
    out
}

fn collect_conjuncts<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    match &expr.kind {
        BoundExprKind::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            collect_conjuncts(left, out);
            collect_conjuncts(right, out);
        }
        _ => out.push(expr),
    }
}

/// The access path for reading the table of `schema`, as relation `relation` of a statement, when
/// every row the read returns must still pass each of `conjuncts`. See the module docs for the rule.
pub(crate) fn choose_access_path(
    schema: &RowSchema,
    relation: usize,
    conjuncts: &[&BoundExpr],
) -> AccessPath {
    let terms: Vec<(usize, Term)> = conjuncts
        .iter()
        .filter_map(|conjunct| term_of(conjunct, relation, schema))
        .collect();
    if terms.is_empty() {
        return AccessPath::FullScan;
    }

    let mut best: Option<((u8, usize, bool), AccessPath)> = None;
    let candidates = std::iter::once((None, schema.pk.as_slice(), true)).chain(
        schema
            .indexes
            .iter()
            .map(|index| (Some(&index.name), index.positions.as_slice(), index.unique)),
    );
    for (index, columns, unique) in candidates {
        let (fixed, bound) = shape(columns, &terms);
        let fully_fixed = fixed.len() == columns.len();
        let class = if index.is_none() && fully_fixed {
            5
        } else if index.is_some()
            && unique
            && fully_fixed
            && fixed
                .iter()
                .all(|values| values.iter().all(|v| !v.is_null()))
        {
            4
        } else if !fixed.is_empty() {
            3
        } else if bound.is_some() {
            2
        } else {
            0
        };
        if class == 0 {
            continue;
        }
        let score = (class, fixed.len(), bound.is_some());
        if best.as_ref().is_some_and(|(kept, _)| *kept >= score) {
            continue;
        }
        let ranges = ranges_of(&fixed, bound);
        let path = match index {
            None => AccessPath::PrimaryKey { ranges },
            Some(name) => AccessPath::Index {
                index: name.clone(),
                ranges,
            },
        };
        best = Some((score, path));
    }
    best.map_or(AccessPath::FullScan, |(_, path)| path)
}

/// For a key over `columns`, the values of each leading column fixed by an equality, and the bounds
/// on the next column.
fn shape(columns: &[usize], terms: &[(usize, Term)]) -> (Vec<Vec<Value>>, Option<(End, End)>) {
    let mut fixed = Vec::new();
    let mut several_used = false;
    for &column in columns {
        // The equality with the fewest values, the first one on a tie.
        let equal = terms
            .iter()
            .filter_map(|(c, term)| match term {
                Term::Equal(values) if *c == column => Some(values),
                _ => None,
            })
            .min_by_key(|values| values.len());
        if let Some(values) = equal
            && (values.len() == 1 || !several_used)
        {
            several_used |= values.len() > 1;
            fixed.push(values.clone());
            continue;
        }
        let mut lower: End = None;
        let mut upper: End = None;
        for (c, term) in terms {
            if *c != column {
                continue;
            }
            match term {
                Term::Lower(value, included) => {
                    lower = Some(tighter(lower, value, *included, Ordering::Greater));
                }
                Term::Upper(value, included) => {
                    upper = Some(tighter(upper, value, *included, Ordering::Less));
                }
                Term::Equal(_) => {}
            }
        }
        let bound = (lower.is_some() || upper.is_some()).then_some((lower, upper));
        return (fixed, bound);
    }
    (fixed, None)
}

/// The tighter of a kept end and a new one. `inward` is the order of a tighter value: `Greater`
/// for a lower end, `Less` for an upper end. On equal values an excluded end is tighter.
fn tighter(kept: End, value: &Value, included: bool, inward: Ordering) -> (Value, bool) {
    match kept {
        None => (value.clone(), included),
        Some((kept_value, kept_included)) => match value.key_order(&kept_value) {
            Ordering::Equal => (kept_value, kept_included && included),
            ordering if ordering == inward => (value.clone(), included),
            _ => (kept_value, kept_included),
        },
    }
}

/// The key ranges for the fixed leading values and the bounds on the next column, in key order.
fn ranges_of(fixed: &[Vec<Value>], bound: Option<(End, End)>) -> Vec<KeyRange> {
    let mut prefixes: Vec<Vec<Value>> = vec![Vec::new()];
    for values in fixed {
        prefixes = prefixes
            .iter()
            .flat_map(|prefix| {
                values.iter().map(move |value| {
                    let mut next = prefix.clone();
                    next.push(value.clone());
                    next
                })
            })
            .collect();
    }
    prefixes
        .into_iter()
        .map(|prefix| match &bound {
            None => KeyRange::equal(prefix),
            Some((lower, upper)) => {
                let with = |value: &Value| {
                    let mut values = prefix.clone();
                    values.push(value.clone());
                    values
                };
                let lo = match lower {
                    Some((value, true)) => Bound::Included(with(value)),
                    Some((value, false)) => Bound::Excluded(with(value)),
                    // NULL sorts first, and no order comparison holds for it.
                    None => Bound::Excluded(with(&Value::Null)),
                };
                let hi = match upper {
                    Some((value, true)) => Bound::Included(with(value)),
                    Some((value, false)) => Bound::Excluded(with(value)),
                    None if prefix.is_empty() => Bound::Unbounded,
                    None => Bound::Included(prefix.clone()),
                };
                KeyRange { lo, hi }
            }
        })
        .collect()
}

/// The term a conjunct gives on a column of relation `relation`, if it has one of the forms in the
/// module docs.
fn term_of(conjunct: &BoundExpr, relation: usize, schema: &RowSchema) -> Option<(usize, Term)> {
    let column_type = |column: usize| schema.table.columns.get(column).map(|c| c.data_type);
    match &conjunct.kind {
        BoundExprKind::Binary { op, left, right } => {
            let (column, constant, op) = if let Some(column) = column_of(left, relation) {
                (column, right.as_ref(), *op)
            } else {
                (column_of(right, relation)?, left.as_ref(), flipped(*op)?)
            };
            if !is_constant(constant) {
                return None;
            }
            let value = key_value(column_type(column)?, eval(constant, &[]).ok()?)?;
            let term = match op {
                BinaryOp::Eq => Term::Equal(vec![value]),
                BinaryOp::Lt => Term::Upper(value, false),
                BinaryOp::LtEq => Term::Upper(value, true),
                BinaryOp::Gt => Term::Lower(value, false),
                BinaryOp::GtEq => Term::Lower(value, true),
                _ => return None,
            };
            Some((column, term))
        }
        BoundExprKind::In {
            expr,
            list,
            negated: false,
        } => {
            let column = column_of(expr, relation)?;
            let data_type = column_type(column)?;
            let mut values = Vec::with_capacity(list.len());
            for item in list {
                if !is_constant(item) {
                    return None;
                }
                let value = eval(item, &[]).ok()?;
                if value.is_null() {
                    continue;
                }
                values.push(key_value(data_type, value)?);
            }
            if values.is_empty() {
                return None;
            }
            // In key order, once each, so the ranges come out in key order.
            values.sort_by_key(|value| encode_key_values(std::slice::from_ref(value)));
            values.dedup();
            Some((column, Term::Equal(values)))
        }
        BoundExprKind::IsNull {
            expr,
            negated: false,
        } => {
            let column = column_of(expr, relation)?;
            column_type(column)?;
            Some((column, Term::Equal(vec![Value::Null])))
        }
        _ => None,
    }
}

/// The operator with its operands swapped: `c < col` is `col > c`. `None` for an operator that is
/// not a comparison.
fn flipped(op: BinaryOp) -> Option<BinaryOp> {
    Some(match op {
        BinaryOp::Eq => BinaryOp::Eq,
        BinaryOp::NotEq => BinaryOp::NotEq,
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        _ => return None,
    })
}

/// The column position when `expr` is a bare column of relation `relation`.
fn column_of(expr: &BoundExpr, relation: usize) -> Option<usize> {
    match expr.kind {
        BoundExprKind::Column {
            relation: r,
            column,
        } if r == relation => Some(column),
        _ => None,
    }
}

/// Whether `expr` has no column reference and no aggregate, so it has one value for every row.
pub(crate) fn is_constant(expr: &BoundExpr) -> bool {
    match &expr.kind {
        BoundExprKind::Column { .. } | BoundExprKind::Aggregate { .. } => false,
        BoundExprKind::Literal(_) => true,
        BoundExprKind::Unary { expr, .. }
        | BoundExprKind::IsNull { expr, .. }
        | BoundExprKind::Cast { expr } => is_constant(expr),
        BoundExprKind::Binary { left, right, .. } => is_constant(left) && is_constant(right),
        BoundExprKind::In { expr, list, .. } => is_constant(expr) && list.iter().all(is_constant),
        BoundExprKind::Case {
            branches,
            else_result,
        } => {
            branches
                .iter()
                .all(|when| is_constant(&when.condition) && is_constant(&when.result))
                && else_result.as_deref().is_none_or(is_constant)
        }
    }
}

/// `value` as a key value of a column of type `column`, when comparing the column with `value`
/// in SQL gives the same order as comparing their keys. `None` otherwise, and for NULL.
///
/// - The same type: the value itself. TEXT and BLOB compare bytewise, as their keys do, and
///   INTEGER, REAL, BOOLEAN and TIMESTAMP keys sort in value order.
/// - An INTEGER for a REAL column: `eval` compares `i as f64` with the REAL, so the key is that
///   REAL.
/// - Any other pair is `None`. In particular a REAL for an INTEGER column: `eval` compares
///   `i as f64`, which rounds above 2^53, so several integers can equal one REAL.
fn key_value(column: DataType, value: Value) -> Option<Value> {
    match (column, value) {
        (_, Value::Null) => None,
        (DataType::Real, Value::Real(r)) if r.is_nan() => None,
        (DataType::Real, Value::Real(r)) => Some(Value::Real(if r == 0.0 { 0.0 } else { r })),
        (DataType::Real, Value::Integer(i)) => Some(Value::Real(i as f64)),
        (DataType::Integer, value @ Value::Integer(_))
        | (DataType::Text, value @ Value::Text(_))
        | (DataType::Blob, value @ Value::Blob(_))
        | (DataType::Boolean, value @ Value::Boolean(_))
        | (DataType::Timestamp, value @ Value::Timestamp(_)) => Some(value),
        _ => None,
    }
}

#[cfg(test)]
#[path = "access_path_tests.rs"]
mod tests;
