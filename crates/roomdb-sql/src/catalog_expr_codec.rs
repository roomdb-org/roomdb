//! Byte layout of a bound CHECK expression inside a catalog row.
//!
//! Each node is its data type code, a tag for its shape, then its operands. A column is stored as
//! its relation and column positions. Every match over an operator or literal has no wildcard, so a
//! new variant does not compile until it has a code.

use crate::ast::{BinaryOp, Literal, UnaryOp};
use crate::bound_expr::BoundExpr;
use crate::bound_expr_kind::BoundExprKind;
use crate::catalog_codec::{data_type_code, data_type_from_code, put_count, put_string};
use crate::catalog_error::{CatalogError, CatalogResult};
use crate::catalog_reader::CatalogReader;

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
    }
}

const TAG_COLUMN: u8 = 1;
const TAG_LITERAL: u8 = 2;
const TAG_UNARY: u8 = 3;
const TAG_BINARY: u8 = 4;
const TAG_IS_NULL: u8 = 5;

const LIT_INTEGER: u8 = 1;
const LIT_REAL: u8 = 2;
const LIT_TEXT: u8 = 3;
const LIT_BLOB: u8 = 4;
const LIT_BOOLEAN: u8 = 5;
const LIT_NULL: u8 = 6;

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
        tag => {
            return Err(CatalogError::corrupt(format!(
                "CHECK expression has unknown node tag {tag}"
            )));
        }
    };
    Ok(BoundExpr { kind, data_type })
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
    Ok(match reader.u8()? {
        LIT_INTEGER => Literal::Integer(reader.u64()? as i64),
        LIT_REAL => {
            let value = f64::from_bits(reader.u64()?);
            if !value.is_finite() {
                return Err(CatalogError::corrupt("CHECK literal is not a finite REAL"));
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
                "CHECK literal has unknown code {code}"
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
