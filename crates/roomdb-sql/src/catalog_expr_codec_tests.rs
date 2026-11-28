use super::*;
use crate::ast::DataType;
use crate::catalog_reader::CatalogReader;

fn column(relation: usize, column: usize, data_type: DataType) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Column { relation, column },
        data_type,
    }
}

fn literal(literal: Literal, data_type: DataType) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Literal(literal),
        data_type,
    }
}

fn round_trip(expr: &BoundExpr) -> BoundExpr {
    let mut bytes = Vec::new();
    encode_expr(&mut bytes, expr);
    let mut reader = CatalogReader::new(&bytes);
    let decoded = decode_expr(&mut reader).unwrap();
    reader.finish().unwrap();
    decoded
}

#[test]
fn every_literal_kind_round_trips() {
    let literals = [
        literal(Literal::Integer(i64::MIN), DataType::Integer),
        literal(Literal::Integer(-1), DataType::Integer),
        literal(Literal::Real(-0.5), DataType::Real),
        literal(Literal::Real(f64::MAX), DataType::Real),
        literal(Literal::Text("ünï 🦀".to_owned()), DataType::Text),
        literal(Literal::Blob(vec![0, 255, 7]), DataType::Blob),
        literal(Literal::Boolean(true), DataType::Boolean),
        literal(Literal::Boolean(false), DataType::Boolean),
        literal(Literal::Null, DataType::Null),
    ];
    for expr in &literals {
        assert_eq!(&round_trip(expr), expr);
    }
}

#[test]
fn every_operator_and_shape_round_trips() {
    let unary = [UnaryOp::Not, UnaryOp::Neg, UnaryOp::Plus];
    for op in unary {
        let expr = BoundExpr {
            kind: BoundExprKind::Unary {
                op,
                expr: Box::new(column(0, 2, DataType::Integer)),
            },
            data_type: DataType::Integer,
        };
        assert_eq!(round_trip(&expr), expr);
    }
    let binary = [
        BinaryOp::Eq,
        BinaryOp::NotEq,
        BinaryOp::Lt,
        BinaryOp::LtEq,
        BinaryOp::Gt,
        BinaryOp::GtEq,
        BinaryOp::And,
        BinaryOp::Or,
        BinaryOp::Add,
        BinaryOp::Sub,
        BinaryOp::Mul,
        BinaryOp::Div,
        BinaryOp::Mod,
    ];
    for op in binary {
        let expr = BoundExpr {
            kind: BoundExprKind::Binary {
                op,
                left: Box::new(column(0, 0, DataType::Integer)),
                right: Box::new(literal(Literal::Integer(3), DataType::Integer)),
            },
            data_type: DataType::Boolean,
        };
        assert_eq!(round_trip(&expr), expr);
    }
    for negated in [false, true] {
        let expr = BoundExpr {
            kind: BoundExprKind::IsNull {
                expr: Box::new(column(0, 1, DataType::Text)),
                negated,
            },
            data_type: DataType::Boolean,
        };
        assert_eq!(round_trip(&expr), expr);
    }
}

#[test]
fn an_expression_nested_past_the_limit_is_corrupt() {
    // A chain of NOT nodes deeper than the decoder allows.
    let mut expr = column(0, 0, DataType::Boolean);
    for _ in 0..(MAX_DEPTH + 5) {
        expr = BoundExpr {
            kind: BoundExprKind::Unary {
                op: UnaryOp::Not,
                expr: Box::new(expr),
            },
            data_type: DataType::Boolean,
        };
    }
    assert_eq!(depth_of(&expr), MAX_DEPTH + 5);
    let mut bytes = Vec::new();
    encode_expr(&mut bytes, &expr);
    let mut reader = CatalogReader::new(&bytes);
    let error = decode_expr(&mut reader).unwrap_err();
    assert!(error.to_string().contains("nested too deeply"), "{error}");
}

#[test]
fn depth_counts_levels_below_the_root() {
    let leaf = column(0, 0, DataType::Integer);
    assert_eq!(depth_of(&leaf), 0);
    let negated = BoundExpr {
        kind: BoundExprKind::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(leaf.clone()),
        },
        data_type: DataType::Integer,
    };
    assert_eq!(depth_of(&negated), 1);
    let sum = BoundExpr {
        kind: BoundExprKind::Binary {
            op: BinaryOp::Add,
            left: Box::new(negated),
            right: Box::new(leaf),
        },
        data_type: DataType::Integer,
    };
    assert_eq!(depth_of(&sum), 2);
}

#[test]
fn unknown_codes_and_flags_are_corrupt() {
    // Data type code, then the node tag.
    for bytes in [
        vec![0, 99],                                                  // unknown node tag
        vec![0, TAG_LITERAL, 99],                                     // unknown literal code
        vec![0, TAG_UNARY, 99, 0],                                    // unknown unary operator
        vec![0, TAG_BINARY, 99, 0, 0],                                // unknown binary operator
        vec![0, TAG_IS_NULL, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],        // flag not 0 or 1
        vec![0, TAG_LITERAL, LIT_BOOLEAN, 2],                         // boolean not 0 or 1
        vec![0, TAG_LITERAL, LIT_REAL, 0x7f, 0xf8, 0, 0, 0, 0, 0, 0], // NaN
    ] {
        let mut reader = CatalogReader::new(&bytes);
        assert!(
            decode_expr(&mut reader).is_err(),
            "{bytes:?} must be corrupt"
        );
    }
}

#[test]
fn every_truncation_of_an_expression_is_corrupt() {
    let expr = BoundExpr {
        kind: BoundExprKind::Binary {
            op: BinaryOp::And,
            left: Box::new(column(0, 0, DataType::Boolean)),
            right: Box::new(literal(Literal::Text("x".to_owned()), DataType::Text)),
        },
        data_type: DataType::Boolean,
    };
    let mut bytes = Vec::new();
    encode_expr(&mut bytes, &expr);
    for cut in 0..bytes.len() {
        let mut reader = CatalogReader::new(&bytes[..cut]);
        assert!(decode_expr(&mut reader).is_err(), "cut at {cut}");
    }
}
