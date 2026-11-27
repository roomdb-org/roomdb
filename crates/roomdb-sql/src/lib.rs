//! RoomDB SQL, phase 1: parsing the v1 SQL subset into RoomDB's own AST.
//!
//! [`parse`] takes a script and returns one [`ast::Statement`] per statement. It does not bind
//! names, plan, or execute. Parsing uses sqlparser-rs (pinned) with a RoomDB dialect, and the
//! sqlparser AST is lowered into [`ast`] inside a single module. Anything outside the subset is
//! refused with [`Error::Unsupported`], which names the construct.
//!
//! ```
//! use roomdb_sql::{ast::Statement, parse};
//!
//! let statements = parse("SELECT name FROM users WHERE id = 1").unwrap();
//! assert!(matches!(statements[0], Statement::Select(_)));
//! ```

#![forbid(unsafe_code)]

mod assignment;
pub mod ast;
mod column_def;
mod create_index;
mod create_table;
mod delete;
mod drop_flags;
mod drop_index;
mod drop_table;
mod error;
mod foreign_key;
mod from_clause;
mod insert;
mod join;
mod order_by_item;
mod parse;
mod position;
mod room_db_dialect;
mod select;
mod table_ref;
mod update;

pub use error::{Error, Position, Result};

/// Parses a script of `;`-separated statements in the v1 subset.
///
/// An empty script gives an empty vector.
///
/// # Errors
///
/// - [`Error::Syntax`] when the text is not valid SQL. The position is set when the parser
///   reports one.
/// - [`Error::Unsupported`] when the text is valid SQL outside the v1 subset. The error names the
///   construct.
/// - [`Error::InvalidLiteral`] when a literal cannot be represented, such as an integer out of
///   range.
pub fn parse(sql: &str) -> Result<Vec<ast::Statement>> {
    parse::parse(sql)
}
