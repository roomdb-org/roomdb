//! Helpers shared by the integration tests. Each test file uses a subset of these.
#![allow(dead_code)]

pub mod run;

use roomdb_sql::ast::{BinaryOp, Expr, Literal, Select, SelectItem, Statement};
use roomdb_sql::{Error, parse};

/// Parses a script and returns its statements. Panics if it does not parse.
pub fn parse_ok(sql: &str) -> Vec<Statement> {
    parse(sql).unwrap_or_else(|e| panic!("`{sql}` should parse: {e}"))
}

/// Parses a script that must hold exactly one statement.
pub fn one(sql: &str) -> Statement {
    let mut statements = parse_ok(sql);
    assert_eq!(statements.len(), 1, "`{sql}` should be one statement");
    statements.remove(0)
}

/// Parses a `SELECT` and returns its AST.
pub fn select(sql: &str) -> Select {
    match one(sql) {
        Statement::Select(select) => *select,
        other => panic!("`{sql}` should be a SELECT, got {other:?}"),
    }
}

/// Parses `SELECT <expr>` and returns the expression, so the expression is tested on its own.
pub fn expr(text: &str) -> Expr {
    let select = select(&format!("SELECT {text}"));
    match select.projection.as_slice() {
        [SelectItem::Expr { expr, alias: None }] => expr.clone(),
        other => panic!("`{text}` should be one expression, got {other:?}"),
    }
}

/// Parses a script and returns its error. Panics if it parses.
pub fn error(sql: &str) -> Error {
    match parse(sql) {
        Ok(statements) => panic!("`{sql}` should fail, got {statements:?}"),
        Err(e) => e,
    }
}

/// An unqualified column reference.
pub fn col(name: &str) -> Expr {
    Expr::Column {
        table: None,
        name: name.to_owned(),
    }
}

/// A qualified column reference.
pub fn qcol(table: &str, name: &str) -> Expr {
    Expr::Column {
        table: Some(table.to_owned()),
        name: name.to_owned(),
    }
}

pub fn int(value: i64) -> Expr {
    Expr::Literal(Literal::Integer(value))
}

pub fn text(value: &str) -> Expr {
    Expr::Literal(Literal::Text(value.to_owned()))
}

pub fn bin(op: BinaryOp, left: Expr, right: Expr) -> Expr {
    Expr::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
    }
}
