//! Byte layout of a bound CHECK expression inside a catalog row.
//!
//! Each node is its data type code, a tag for its shape, then its operands. A column is stored as
//! its relation and column positions. Every match over an operator or literal has no wildcard, so a
//! new variant does not compile until it has a code.

use crate::ast::{BinaryOp, Literal, UnaryOp};
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::bound_when::BoundWhen;
use crate::catalog_codec::{data_type_code, data_type_from_code, put_count, put_string};
use crate::catalog_error::{CatalogError, CatalogResult};
use crate::catalog_reader::CatalogReader;
use crate::timestamp::{TIMESTAMP_MAX, TIMESTAMP_MIN};
use crate::value::Value;

/// The deepest CHECK expression that the binder accepts, counted in levels of operators and
/// operands below the root (a column or literal has depth 0). The binder refuses a deeper CHECK at
/// CREATE TABLE, so every stored expression decodes. A row deeper than this was not written by
/// RoomDB.
pub(crate) const MAX_DEPTH: usize = 200;

/// The depth of `expr`: 0 for a column or literal, and one more than its deepest operand otherwise.
pub(crate) fn depth_of(expr: &BoundExpr) -> usize {
    match &expr.kind {
        BoundExprKind::Column { .. } | BoundExprKind::Literal(_) => 0,
        BoundExprKind::Unary { expr, .. } | BoundExprKind::IsNull { expr, .. } => {
            1 + depth_of(expr)
        }
        BoundExprKind::Binary { left, right, .. } => 1 + depth_of(left).max(depth_of(right)),
        BoundExprKind::In { expr, list, .. } => {
            1 + list.iter().map(depth_of).fold(depth_of(expr), usize::max)
        }
        BoundExprKind::Case {
            branches,
            else_result,
        } => {
            let branch_depth = branches
                .iter()
                .map(|when| depth_of(&when.condition).max(depth_of(&when.result)))
                .fold(0, usize::max);
            let else_depth = else_result.as_deref().map_or(0, depth_of);
            1 + branch_depth.max(else_depth)
        }
        BoundExprKind::Cast { expr } => 1 + depth_of(expr),
        // An aggregate is never stored: the binder refuses one in a CHECK.
        BoundExprKind::Aggregate { .. } => 0,
    }
}

const TAG_COLUMN: u8 = 1;
const TAG_LITERAL: u8 = 2;
const TAG_UNARY: u8 = 3;
const TAG_BINARY: u8 = 4;
const TAG_IS_NULL: u8 = 5;
const TAG_IN: u8 = 6;
const TAG_CASE: u8 = 7;
const TAG_CAST: u8 = 8;
/// Never written: a node with no stored form, such as an aggregate, is encoded with this tag.
const TAG_NOT_STORABLE: u8 = 0;

const LIT_INTEGER: u8 = 1;
const LIT_REAL: u8 = 2;
const LIT_TEXT: u8 = 3;
const LIT_BLOB: u8 = 4;
const LIT_BOOLEAN: u8 = 5;
const LIT_NULL: u8 = 6;
/// A TIMESTAMP column DEFAULT, as its i64 microseconds. Only [`encode_value`] writes it: an
/// expression never holds a TIMESTAMP literal, because the parser lowers one to a CAST of TEXT.
const LIT_TIMESTAMP: u8 = 7;

/// Appends the encoding of `expr`.
pub(crate) fn encode_expr(out: &mut Vec<u8>, expr: &BoundExpr) {
    out.push(data_type_code(expr.data_type));
    match &expr.kind {
        BoundExprKind::Column { relation, column } => {
            out.push(TAG_COLUMN);
            put_count(out, *relation);
            put_count(out, *column);
        }
        BoundExprKind::Literal(literal) => {
            out.push(TAG_LITERAL);
            encode_literal(out, literal);
        }
        BoundExprKind::Unary { op, expr } => {
            out.push(TAG_UNARY);
            out.push(unary_code(*op));
            encode_expr(out, expr);
        }
        BoundExprKind::Binary { op, left, right } => {
            out.push(TAG_BINARY);
            out.push(binary_code(*op));
            encode_expr(out, left);
            encode_expr(out, right);
        }
        BoundExprKind::IsNull { expr, negated } => {
            out.push(TAG_IS_NULL);
            out.push(u8::from(*negated));
            encode_expr(out, expr);
        }
        BoundExprKind::In {
            expr,
            list,
            negated,
        } => encode_in(out, expr, list, *negated),
        BoundExprKind::Case {
            branches,
            else_result,
        } => encode_case(out, branches, else_result.as_deref()),
        BoundExprKind::Cast { expr } => {
            out.push(TAG_CAST);
            encode_expr(out, expr);
        }
        BoundExprKind::Aggregate { .. } => out.push(TAG_NOT_STORABLE),
    }
}

/// Reads one expression.
///
/// # Errors
///
/// `Corrupt` for an unknown tag or code, a short row, a non-finite REAL literal, or nesting deeper
/// than the decoder allows.
pub(crate) fn decode_expr(reader: &mut CatalogReader<'_>) -> CatalogResult<BoundExpr> {
    decode_at(reader, 0)
}

fn decode_at(reader: &mut CatalogReader<'_>, depth: usize) -> CatalogResult<BoundExpr> {
    if depth > MAX_DEPTH {
        return Err(CatalogError::corrupt(
            "CHECK expression is nested too deeply",
        ));
    }
    let data_type = data_type_from_code(reader.u8()?)?;
    let kind = match reader.u8()? {
        TAG_COLUMN => BoundExprKind::Column {
            relation: reader.count()?,
            column: reader.count()?,
        },
        TAG_LITERAL => BoundExprKind::Literal(decode_literal(reader)?),
        TAG_UNARY => BoundExprKind::Unary {
            op: unary_from_code(reader.u8()?)?,
            expr: Box::new(decode_at(reader, depth + 1)?),
        },
        TAG_BINARY => BoundExprKind::Binary {
            op: binary_from_code(reader.u8()?)?,
            left: Box::new(decode_at(reader, depth + 1)?),
            right: Box::new(decode_at(reader, depth + 1)?),
        },
        TAG_IS_NULL => {
            let negated = match reader.u8()? {
                0 => false,
                1 => true,
                _ => return Err(CatalogError::corrupt("IS NULL flag is not 0 or 1")),
            };
            BoundExprKind::IsNull {
                expr: Box::new(decode_at(reader, depth + 1)?),
                negated,
            }
        }
        TAG_IN => decode_in(reader, depth)?,
        TAG_CASE => decode_case(reader, depth)?,
        TAG_CAST => BoundExprKind::Cast {
            expr: Box::new(decode_at(reader, depth + 1)?),
        },
        TAG_NOT_STORABLE => {
            return Err(CatalogError::corrupt(
                "CHECK expression has a node that is never stored",
            ));
        }
        tag => {
            return Err(CatalogError::corrupt(format!(
                "CHECK expression has unknown node tag {tag}"
            )));
        }
    };
    Ok(BoundExpr { kind, data_type })
}

/// Appends an IN node. Kept out of `encode_expr`, so that the recursive frame stays small.
fn encode_in(out: &mut Vec<u8>, expr: &BoundExpr, list: &[BoundExpr], negated: bool) {
    out.push(TAG_IN);
    out.push(u8::from(negated));
    encode_expr(out, expr);
    put_count(out, list.len());
    for item in list {
        encode_expr(out, item);
    }
}

/// Appends a CASE node. Kept out of `encode_expr`, so that the recursive frame stays small.
fn encode_case(out: &mut Vec<u8>, branches: &[BoundWhen], else_result: Option<&BoundExpr>) {
    out.push(TAG_CASE);
    put_count(out, branches.len());
    for when in branches {
        encode_expr(out, &when.condition);
        encode_expr(out, &when.result);
    }
    match else_result {
        Some(result) => {
            out.push(1);
            encode_expr(out, result);
        }
        None => out.push(0),
    }
}

/// Reads the body of an IN node. Kept out of `decode_at`, so that the recursive frame stays small.
fn decode_in(reader: &mut CatalogReader<'_>, depth: usize) -> CatalogResult<BoundExprKind> {
    let negated = flag(reader, "IN")?;
    let expr = Box::new(decode_at(reader, depth + 1)?);
    let count = reader.count()?;
    let mut list = Vec::new();
    for _ in 0..count {
        list.push(decode_at(reader, depth + 1)?);
    }
    Ok(BoundExprKind::In {
        expr,
        list,
        negated,
    })
}

/// Reads the body of a CASE node. Kept out of `decode_at`, so that the recursive frame stays small.
fn decode_case(reader: &mut CatalogReader<'_>, depth: usize) -> CatalogResult<BoundExprKind> {
    let count = reader.count()?;
    let mut branches = Vec::new();
    for _ in 0..count {
        let condition = decode_at(reader, depth + 1)?;
        let result = decode_at(reader, depth + 1)?;
        branches.push(BoundWhen { condition, result });
    }
    let else_result = if flag(reader, "CASE ELSE")? {
        Some(Box::new(decode_at(reader, depth + 1)?))
    } else {
        None
    };
    Ok(BoundExprKind::Case {
        branches,
        else_result,
    })
}

/// Reads a 0 or 1 flag.
fn flag(reader: &mut CatalogReader<'_>, what: &str) -> CatalogResult<bool> {
    match reader.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(CatalogError::corrupt(format!("{what} flag is not 0 or 1"))),
    }
}

/// Appends the encoding of a column DEFAULT value. It uses the literal codes of an expression.
pub(crate) fn encode_value(out: &mut Vec<u8>, value: &Value) {
    let literal = match value {
        Value::Timestamp(micros) => {
            out.push(LIT_TIMESTAMP);
            out.extend_from_slice(&micros.to_be_bytes());
            return;
        }
        Value::Null => Literal::Null,
        Value::Integer(value) => Literal::Integer(*value),
        Value::Real(value) => Literal::Real(*value),
        Value::Text(value) => Literal::Text(value.clone()),
        Value::Blob(value) => Literal::Blob(value.clone()),
        Value::Boolean(value) => Literal::Boolean(*value),
    };
    encode_literal(out, &literal);
}

/// Reads a column DEFAULT value written by [`encode_value`].
pub(crate) fn decode_value(reader: &mut CatalogReader<'_>) -> CatalogResult<Value> {
    let code = reader.u8()?;
    if code == LIT_TIMESTAMP {
        let micros = reader.u64()? as i64;
        if !(TIMESTAMP_MIN..=TIMESTAMP_MAX).contains(&micros) {
            return Err(CatalogError::corrupt("stored TIMESTAMP is out of range"));
        }
        return Ok(Value::Timestamp(micros));
    }
    Ok(match decode_literal_code(code, reader)? {
        Literal::Null => Value::Null,
        Literal::Integer(value) => Value::Integer(value),
        Literal::Real(value) => Value::Real(value),
        Literal::Text(value) => Value::Text(value),
        Literal::Blob(value) => Value::Blob(value),
        Literal::Boolean(value) => Value::Boolean(value),
    })
}

fn encode_literal(out: &mut Vec<u8>, literal: &Literal) {
    match literal {
        Literal::Integer(value) => {
            out.push(LIT_INTEGER);
            out.extend_from_slice(&value.to_be_bytes());
        }
        Literal::Real(value) => {
            out.push(LIT_REAL);
            out.extend_from_slice(&value.to_bits().to_be_bytes());
        }
        Literal::Text(text) => {
            out.push(LIT_TEXT);
            put_string(out, text);
        }
        Literal::Blob(bytes) => {
            out.push(LIT_BLOB);
            put_count(out, bytes.len());
            out.extend_from_slice(bytes);
        }
        Literal::Boolean(value) => {
            out.push(LIT_BOOLEAN);
            out.push(u8::from(*value));
        }
        Literal::Null => out.push(LIT_NULL),
    }
}

fn decode_literal(reader: &mut CatalogReader<'_>) -> CatalogResult<Literal> {
    let code = reader.u8()?;
    decode_literal_code(code, reader)
}

/// Reads the rest of a literal whose code byte `code` was already read.
fn decode_literal_code(code: u8, reader: &mut CatalogReader<'_>) -> CatalogResult<Literal> {
    Ok(match code {
        LIT_INTEGER => Literal::Integer(reader.u64()? as i64),
        LIT_REAL => {
            let value = f64::from_bits(reader.u64()?);
            if !value.is_finite() {
                return Err(CatalogError::corrupt("stored literal is not a finite REAL"));
            }
            Literal::Real(value)
        }
        LIT_TEXT => Literal::Text(reader.string()?),
        LIT_BLOB => Literal::Blob(reader.bytes()?),
        LIT_BOOLEAN => match reader.u8()? {
            0 => Literal::Boolean(false),
            1 => Literal::Boolean(true),
            _ => return Err(CatalogError::corrupt("BOOLEAN literal is not 0 or 1")),
        },
        LIT_NULL => Literal::Null,
        code => {
            return Err(CatalogError::corrupt(format!(
                "stored literal has unknown code {code}"
            )));
        }
    })
}

fn unary_code(op: UnaryOp) -> u8 {
    match op {
        UnaryOp::Not => 1,
        UnaryOp::Neg => 2,
        UnaryOp::Plus => 3,
    }
}

fn unary_from_code(code: u8) -> CatalogResult<UnaryOp> {
    Ok(match code {
        1 => UnaryOp::Not,
        2 => UnaryOp::Neg,
        3 => UnaryOp::Plus,
        _ => {
            return Err(CatalogError::corrupt(format!(
                "CHECK expression has unknown unary operator {code}"
            )));
        }
    })
}

fn binary_code(op: BinaryOp) -> u8 {
    match op {
        BinaryOp::Eq => 1,
        BinaryOp::NotEq => 2,
        BinaryOp::Lt => 3,
        BinaryOp::LtEq => 4,
        BinaryOp::Gt => 5,
        BinaryOp::GtEq => 6,
        BinaryOp::And => 7,
        BinaryOp::Or => 8,
        BinaryOp::Add => 9,
        BinaryOp::Sub => 10,
        BinaryOp::Mul => 11,
        BinaryOp::Div => 12,
        BinaryOp::Mod => 13,
    }
}

fn binary_from_code(code: u8) -> CatalogResult<BinaryOp> {
    Ok(match code {
        1 => BinaryOp::Eq,
        2 => BinaryOp::NotEq,
        3 => BinaryOp::Lt,
        4 => BinaryOp::LtEq,
        5 => BinaryOp::Gt,
        6 => BinaryOp::GtEq,
        7 => BinaryOp::And,
        8 => BinaryOp::Or,
        9 => BinaryOp::Add,
        10 => BinaryOp::Sub,
        11 => BinaryOp::Mul,
        12 => BinaryOp::Div,
        13 => BinaryOp::Mod,
        _ => {
            return Err(CatalogError::corrupt(format!(
                "CHECK expression has unknown binary operator {code}"
            )));
        }
    })
}

#[cfg(test)]
#[path = "catalog_expr_codec_tests.rs"]
mod tests;
