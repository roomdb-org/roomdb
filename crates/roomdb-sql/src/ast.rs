//! RoomDB's own SQL AST, the output of [`crate::parse`].
//!
//! No sqlparser type appears here. The lowering lives in `parse.rs`, so an upstream change to
//! sqlparser stays inside that one module.
//!
//! Names are strings. An unquoted identifier is folded to lowercase, and a quoted identifier keeps
//! its case. Names are not yet resolved against a catalog: that is the binder's job.

pub use crate::assignment::Assignment;
pub use crate::case_when::CaseWhen;
pub use crate::column_def::ColumnDef;
pub use crate::create_index::CreateIndex;
pub use crate::create_table::CreateTable;
pub use crate::delete::Delete;
pub use crate::drop_index::DropIndex;
pub use crate::drop_table::DropTable;
pub use crate::foreign_key::ForeignKey;
pub use crate::from_clause::FromClause;
pub use crate::insert::Insert;
pub use crate::join::Join;
pub use crate::order_by_item::OrderByItem;
pub use crate::select::Select;
pub use crate::table_ref::TableRef;
pub use crate::update::Update;
/// One statement of the v1 subset.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// `CREATE TABLE`.
    CreateTable(CreateTable),
    /// `DROP TABLE`.
    DropTable(DropTable),
    /// `CREATE INDEX`.
    CreateIndex(CreateIndex),
    /// `DROP INDEX`.
    DropIndex(DropIndex),
    /// `INSERT ... VALUES`.
    Insert(Insert),
    /// `UPDATE`.
    Update(Update),
    /// `DELETE`.
    Delete(Delete),
    /// `SELECT`. Boxed, because a SELECT is much larger than the other statements.
    Select(Box<Select>),
    /// `BEGIN` or `START TRANSACTION`, with an optional isolation level.
    Begin {
        /// The isolation level named in the statement, if any.
        isolation: Option<IsolationLevel>,
    },
    /// `COMMIT`.
    Commit,
    /// `ROLLBACK`, or `ROLLBACK TO SAVEPOINT name` when `savepoint` is set.
    Rollback {
        /// The savepoint to roll back to, if any.
        savepoint: Option<String>,
    },
    /// `SAVEPOINT name`.
    Savepoint {
        /// The savepoint name.
        name: String,
    },
    /// `RELEASE SAVEPOINT name`.
    ReleaseSavepoint {
        /// The savepoint name.
        name: String,
    },
    /// `SET TRANSACTION ISOLATION LEVEL level`.
    SetTransaction {
        /// The isolation level for the current transaction.
        isolation: IsolationLevel,
    },
}

/// Isolation levels RoomDB offers. `REPEATABLE READ` and `READ UNCOMMITTED` are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationLevel {
    /// `SERIALIZABLE`.
    Serializable,
    /// `SNAPSHOT`.
    Snapshot,
    /// `READ COMMITTED`.
    ReadCommitted,
}

/// A column type in the v1 subset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    /// `INTEGER`, a 64-bit signed integer.
    Integer,
    /// `REAL`, a 64-bit float.
    Real,
    /// `TEXT`.
    Text,
    /// `BLOB`.
    Blob,
    /// `BOOLEAN`.
    Boolean,
    /// `TIMESTAMP`.
    Timestamp,
    /// `NULL`, a column type that holds only NULL.
    Null,
}

/// A table constraint. A column-level constraint is lowered to the same variant with the column
/// named explicitly.
#[derive(Debug, Clone, PartialEq)]
pub enum Constraint {
    /// `[CONSTRAINT name] PRIMARY KEY (columns)`.
    PrimaryKey {
        /// Constraint name, if given.
        name: Option<String>,
        /// Key columns.
        columns: Vec<String>,
    },
    /// `[CONSTRAINT name] UNIQUE (columns)`.
    Unique {
        /// Constraint name, if given.
        name: Option<String>,
        /// Key columns.
        columns: Vec<String>,
    },
    /// `[CONSTRAINT name] NOT NULL` on one column.
    NotNull {
        /// Constraint name, if given.
        name: Option<String>,
        /// The column.
        column: String,
    },
    /// `[CONSTRAINT name] FOREIGN KEY (columns) REFERENCES table (ref_columns)`.
    ForeignKey(ForeignKey),
    /// `[CONSTRAINT name] CHECK (expr)`. The expression has no aggregates.
    Check {
        /// Constraint name, if given.
        name: Option<String>,
        /// The checked expression.
        expr: Expr,
    },
}

/// A referential action of a foreign key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferentialAction {
    /// `NO ACTION`.
    NoAction,
    /// `RESTRICT`.
    Restrict,
    /// `CASCADE`.
    Cascade,
    /// `SET NULL`.
    SetNull,
    /// `SET DEFAULT`.
    SetDefault,
}

/// One item of a `SELECT` list.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    /// An expression, optionally with `AS alias`.
    Expr {
        /// The expression.
        expr: Expr,
        /// Output name, if given.
        alias: Option<String>,
    },
    /// `*`.
    Wildcard,
    /// `table.*`.
    QualifiedWildcard(String),
}

/// The kind of a join. `JOIN` and `INNER JOIN` are [`JoinKind::Inner`]. `LEFT JOIN` and
/// `LEFT OUTER JOIN` are [`JoinKind::Left`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    /// Inner join.
    Inner,
    /// Left outer join.
    Left,
}

/// A scalar expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A column reference, `column` or `table.column`.
    Column {
        /// Table or alias qualifier, if given.
        table: Option<String>,
        /// Column name.
        name: String,
    },
    /// A literal value.
    Literal(Literal),
    /// A prefix operator.
    Unary {
        /// The operator.
        op: UnaryOp,
        /// The operand.
        expr: Box<Expr>,
    },
    /// An infix operator.
    Binary {
        /// The operator.
        op: BinaryOp,
        /// Left operand.
        left: Box<Expr>,
        /// Right operand.
        right: Box<Expr>,
    },
    /// `expr IS NULL`, or `expr IS NOT NULL` when `negated`.
    IsNull {
        /// The tested expression.
        expr: Box<Expr>,
        /// `IS NOT NULL` was given.
        negated: bool,
    },
    /// `expr IN (list)`, or `expr NOT IN (list)` when `negated`. The list has at least one item.
    In {
        /// The tested expression.
        expr: Box<Expr>,
        /// The values it is compared with, in order.
        list: Vec<Expr>,
        /// `NOT IN` was given.
        negated: bool,
    },
    /// `expr BETWEEN low AND high`, or `NOT BETWEEN` when `negated`.
    Between {
        /// The tested expression.
        expr: Box<Expr>,
        /// The lower bound.
        low: Box<Expr>,
        /// The upper bound.
        high: Box<Expr>,
        /// `NOT BETWEEN` was given.
        negated: bool,
    },
    /// `CASE [operand] WHEN ... THEN ... [ELSE ...] END`. A simple CASE has an operand, and each
    /// WHEN value is compared with it.
    Case {
        /// The operand of a simple CASE.
        operand: Option<Box<Expr>>,
        /// The WHEN and THEN pairs, in order. There is at least one.
        branches: Vec<CaseWhen>,
        /// The ELSE result, if given.
        else_result: Option<Box<Expr>>,
    },
    /// `CAST(expr AS data_type)`.
    Cast {
        /// The expression to convert.
        expr: Box<Expr>,
        /// The target type.
        data_type: DataType,
    },
    /// An aggregate call. Aggregates are allowed only in a `SELECT` list, `HAVING` and `ORDER BY`.
    Aggregate {
        /// The aggregate function.
        func: AggregateFunc,
        /// The argument. `None` for `COUNT(*)`.
        arg: Option<Box<Expr>>,
        /// `DISTINCT` was given inside the call.
        distinct: bool,
    },
}

/// A literal value.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    /// An integer literal in `i64` range.
    Integer(i64),
    /// A decimal or exponent literal. Always finite.
    Real(f64),
    /// A string literal.
    Text(String),
    /// A hexadecimal blob literal, `X'...'`.
    Blob(Vec<u8>),
    /// `TRUE` or `FALSE`.
    Boolean(bool),
    /// `NULL`.
    Null,
}

/// A prefix operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `NOT`.
    Not,
    /// Unary `-`.
    Neg,
    /// Unary `+`.
    Plus,
}

/// An infix operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    /// `=`.
    Eq,
    /// `<>` or `!=`.
    NotEq,
    /// `<`.
    Lt,
    /// `<=`.
    LtEq,
    /// `>`.
    Gt,
    /// `>=`.
    GtEq,
    /// `AND`.
    And,
    /// `OR`.
    Or,
    /// `+`.
    Add,
    /// `-`.
    Sub,
    /// `*`.
    Mul,
    /// `/`.
    Div,
    /// `%`.
    Mod,
}

/// An aggregate function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateFunc {
    /// `COUNT`.
    Count,
    /// `SUM`.
    Sum,
    /// `AVG`.
    Avg,
    /// `MIN`.
    Min,
    /// `MAX`.
    Max,
}
