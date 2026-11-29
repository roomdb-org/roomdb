//! RoomDB SQL: parsing the v1 SQL subset into RoomDB's own AST, and binding that AST against a
//! catalog.
//!
//! [`parse`] takes a script and returns one [`ast::Statement`] per statement. Parsing uses
//! sqlparser-rs (pinned) with a RoomDB dialect, and the sqlparser AST is lowered into [`ast`]
//! inside a single module. Anything outside the subset is refused with [`Error::Unsupported`],
//! which names the construct.
//!
//! [`bind`] resolves the names of a parsed statement against a [`Catalog`], type-checks it, and
//! returns a [`bound::BoundStatement`]. It does not change the catalog, plan, or execute.
//!
//! ```
//! use roomdb_sql::{ast::Statement, parse};
//!
//! let statements = parse("SELECT name FROM users WHERE id = 1").unwrap();
//! assert!(matches!(statements[0], Statement::Select(_)));
//! ```

#![forbid(unsafe_code)]

mod access_path;
mod accumulator;
mod assignment;
pub mod ast;
mod bind;
mod bind_aggregate;
mod bind_case;
mod bind_cast;
mod bind_ddl;
mod bind_dml;
mod bind_expr;
mod bind_group;
mod bind_limit;
mod bind_offset;
mod bind_order_by;
mod bind_predicate;
mod bind_select;
mod bind_support;
mod bind_types;
pub mod bound;
mod bound_aggregate;
mod bound_assignment;
mod bound_constraint;
mod bound_create_index;
mod bound_create_table;
mod bound_delete;
mod bound_drop_index;
mod bound_drop_table;
mod bound_expr;
mod bound_expr_kind;
mod bound_foreign_key;
mod bound_from;
mod bound_grouping;
mod bound_insert;
mod bound_join;
mod bound_limit;
mod bound_offset;
mod bound_order_by_item;
mod bound_relation;
mod bound_select;
mod bound_select_item;
mod bound_statement;
mod bound_update;
mod bound_when;
mod can_fail;
mod case_when;
mod catalog;
mod catalog_codec;
mod catalog_constraint_codec;
mod catalog_error;
mod catalog_expr_codec;
mod catalog_key;
mod catalog_ops;
mod catalog_reader;
mod column;
mod column_def;
mod column_value;
mod constant_fold;
mod create_index;
mod create_table;
mod delete;
mod drop_flags;
mod drop_index;
mod drop_table;
mod error;
mod eval;
mod eval_case;
mod eval_cast;
mod eval_error;
mod exec_ddl;
mod exec_delete;
mod exec_error;
mod exec_group;
mod exec_insert;
mod exec_join;
mod exec_scan;
mod exec_select;
mod exec_update;
mod execute;
mod fk_effect;
mod foreign_key;
mod foreign_key_lookup;
mod from_clause;
mod group_rewriter;
mod has_aggregate;
mod in_memory_catalog;
mod index;
mod insert;
mod join;
mod key_codec;
mod key_event;
mod key_range;
mod key_space;
mod order_by_item;
mod output;
mod parse;
mod position;
mod predicate_pushdown;
mod range_scan;
mod result_set;
mod room_db_dialect;
mod row_change;
mod row_codec;
mod row_error;
mod row_index;
mod row_ops;
mod row_schema;
mod row_writes;
mod savepoint_stack;
mod scope;
mod script_failure;
mod select;
mod session;
mod session_control;
mod session_error;
mod session_output;
mod session_state;
mod statement_check;
mod stored_catalog;
mod stored_index;
mod stored_table;
mod table;
mod table_reads;
mod table_ref;
mod timestamp;
mod update;
mod value;

pub use catalog::Catalog;
pub use catalog_error::{CatalogError, CatalogResult};
pub use catalog_key::{CATALOG_PREFIX, check_user_key};
pub use catalog_ops::{create_table, drop_index, drop_table, list_indexes, list_tables};
pub use column::Column;
pub use error::{Error, Position, Result};
pub use eval_error::EvalError;
pub use exec_error::{ExecError, ExecResult};
pub use execute::execute;
pub use in_memory_catalog::InMemoryCatalog;
pub use index::Index;
pub use output::Output;
pub use result_set::ResultSet;
pub use row_error::{RowError, RowResult};
pub use row_ops::{
    create_index, delete_row, get_row, index_scan, insert_row, scan_table, update_row,
};
pub use script_failure::ScriptFailure;
pub use session::Session;
pub use session_control::CommitFailure;
pub use session_error::{SessionError, SessionResult};
pub use session_output::SessionOutput;
pub use session_state::{SessionState, SessionStep};
pub use stored_catalog::StoredCatalog;
pub use table::Table;
pub use timestamp::{TIMESTAMP_MAX, TIMESTAMP_MIN, format_timestamp, parse_timestamp};
pub use value::Value;

/// Binds one parsed statement against a catalog.
///
/// Every column reference is resolved to a position in its relation, every expression gets a
/// type, and the statement is checked against the catalog. Transaction control statements have no
/// names to bind and come back unchanged.
///
/// The result is valid only for the catalog it was bound against. A later step that changes the
/// catalog must bind again.
///
/// # Errors
///
/// - [`Error::UnknownTable`], [`Error::UnknownIndex`], [`Error::UnknownColumn`] when a name is not
///   in the catalog or in scope.
/// - [`Error::AmbiguousColumn`] when an unqualified column name matches two relations.
/// - [`Error::DuplicateRelation`], [`Error::DuplicateColumn`], [`Error::TableExists`] and
///   [`Error::IndexExists`] when a name is given twice or already exists.
/// - [`Error::TypeMismatch`] when an expression or value has a type the context does not accept.
/// - [`Error::ArityMismatch`] when an `INSERT` row has the wrong number of values.
/// - [`Error::InvalidDefinition`] when a table definition is not well formed.
/// - [`Error::Unsupported`] when the statement uses a construct the executor does not support yet.
///   The error names the construct.
pub fn bind(statement: &ast::Statement, catalog: &dyn Catalog) -> Result<bound::BoundStatement> {
    bind::bind(statement, catalog)
}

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
