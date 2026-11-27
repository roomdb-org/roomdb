//! Errors from parsing and lowering RoomDB SQL.

pub use crate::position::Position;

/// Why a script could not be parsed or lowered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The text is not valid SQL. `position` is set when the parser reports one.
    #[error("{}", syntax_message(.message, .position))]
    Syntax {
        /// What the parser expected or found.
        message: String,
        /// Where the error is, if the parser gave a position.
        position: Option<Position>,
    },
    /// The text is valid SQL, but it uses a construct outside the v1 subset.
    #[error("not supported in RoomDB SQL v1: {construct}")]
    Unsupported {
        /// The construct, named so the caller can tell the user what to remove.
        construct: String,
    },
    /// A literal in the text cannot be represented, such as an integer out of range.
    #[error("invalid literal: {0}")]
    InvalidLiteral(String),
    /// The binder: a table name is not in the catalog.
    #[error("unknown table `{name}`")]
    UnknownTable {
        /// The name as written (after identifier folding).
        name: String,
    },
    /// The binder: an index name is not in the catalog.
    #[error("unknown index `{name}`")]
    UnknownIndex {
        /// The name as written.
        name: String,
    },
    /// The binder: a column reference matches no column in scope.
    #[error("unknown column {}", column_text(.table, .name))]
    UnknownColumn {
        /// The qualifier as written, if any.
        table: Option<String>,
        /// The column name.
        name: String,
    },
    /// The binder: an unqualified column name matches more than one relation in scope.
    #[error("column reference `{name}` is ambiguous")]
    AmbiguousColumn {
        /// The column name.
        name: String,
    },
    /// The binder: two relations in one FROM clause have the same qualifier.
    #[error("table name `{name}` appears more than once in FROM; give one an alias")]
    DuplicateRelation {
        /// The repeated qualifier.
        name: String,
    },
    /// The binder: a column is named more than once in one list (a table definition, an INSERT
    /// column list, a SET list, or an index).
    #[error("column `{name}` is given more than once")]
    DuplicateColumn {
        /// The repeated column name.
        name: String,
    },
    /// The binder: `CREATE TABLE` names a table that already exists.
    #[error("table `{name}` already exists")]
    TableExists {
        /// The table name.
        name: String,
    },
    /// The binder: `CREATE INDEX` names an index that already exists.
    #[error("index `{name}` already exists")]
    IndexExists {
        /// The index name.
        name: String,
    },
    /// The binder: an `OFFSET` count is not a usable row count.
    #[error("invalid OFFSET: {message}")]
    InvalidOffset {
        /// What is wrong with the count.
        message: String,
    },
    /// The binder: a grouped SELECT uses a column outside an aggregate that is not a GROUP BY key.
    #[error("column `{column}` must appear in GROUP BY or be used in an aggregate function")]
    NotGrouped {
        /// The column, qualified by its relation.
        column: String,
    },
    /// The binder: an expression or value has a type the context does not accept.
    #[error("type mismatch in {context}: expected {expected}, found {found}")]
    TypeMismatch {
        /// Where the mismatch is, such as `WHERE` or `INSERT into column `id``.
        context: String,
        /// The type the context needs, by SQL name.
        expected: String,
        /// The type found, by SQL name.
        found: String,
    },
    /// The binder: a `LIMIT` count is not a usable row count, such as a negative value, a column
    /// reference, or an arithmetic error while it is folded.
    #[error("invalid LIMIT: {message}")]
    InvalidLimit {
        /// What is wrong with the count.
        message: String,
    },
    /// The binder: an `INSERT` row has a different number of values from the column list.
    #[error("{context}: expected {expected} values per row, found {found}")]
    ArityMismatch {
        /// The statement, such as `INSERT`.
        context: String,
        /// The number of columns named.
        expected: usize,
        /// The number of values given.
        found: usize,
    },
    /// The binder: a definition is not well formed, such as two primary keys or a foreign key
    /// whose column counts differ.
    #[error("invalid definition: {message}")]
    InvalidDefinition {
        /// What is wrong with the definition.
        message: String,
    },
    /// The binder: a foreign key names columns that are neither the primary key nor the column set
    /// of a unique index of the referenced table.
    #[error(
        "foreign key of `{table}` references `{ref_table}` ({}), which is not a primary key or unique index",
        names(.columns)
    )]
    ReferencedKeyMissing {
        /// The referencing table.
        table: String,
        /// The referenced table.
        ref_table: String,
        /// The referenced columns, as written.
        columns: Vec<String>,
    },
    /// DROP TABLE of a table that a foreign key of another table references.
    #[error("table `{name}` is referenced by a foreign key of `{by}`, so it cannot be dropped")]
    TableReferenced {
        /// The table to drop.
        name: String,
        /// A table whose foreign key references it.
        by: String,
    },
    /// DROP INDEX of an index that a constraint needs: the index of a UNIQUE constraint, the index
    /// that finds a foreign key's rows, or a unique index that a foreign key references.
    #[error("index `{name}` is needed by {by}, so it cannot be dropped")]
    IndexInUse {
        /// The index.
        name: String,
        /// The constraint that needs it.
        by: String,
    },
}

/// Result type for this crate.
pub type Result<T> = std::result::Result<T, Error>;

fn syntax_message(message: &str, position: &Option<Position>) -> String {
    match position {
        Some(p) => format!("syntax error at {p}: {message}"),
        None => format!("syntax error: {message}"),
    }
}

fn names(columns: &[String]) -> String {
    columns.join(", ")
}

fn column_text(table: &Option<String>, name: &str) -> String {
    match table {
        Some(table) => format!("`{table}.{name}`"),
        None => format!("`{name}`"),
    }
}
