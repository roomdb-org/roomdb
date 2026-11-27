//! RoomDB's own SQL AST, the output of [`crate::parse`].
//!
//! No sqlparser type appears here. The lowering lives in `parse.rs`, so an upstream change to
//! sqlparser stays inside that one module.
//!
//! Names are strings. An unquoted identifier is folded to lowercase, and a quoted identifier keeps
//! its case. Names are not yet resolved against a catalog: that is the binder's job.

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
    /// `SELECT`.
    Select(Select),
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

/// A column definition: a name and a type. Column constraints are listed on the table.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    /// Column name.
    pub name: String,
    /// Column type.
    pub data_type: DataType,
}

/// `CREATE TABLE name (...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    /// `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// Table name.
    pub name: String,
    /// Columns, in declaration order.
    pub columns: Vec<ColumnDef>,
    /// Constraints. Column-level constraints are listed here too, in column order, followed by
    /// table-level constraints in source order.
    pub constraints: Vec<Constraint>,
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

/// A foreign key constraint.
#[derive(Debug, Clone, PartialEq)]
pub struct ForeignKey {
    /// Constraint name, if given.
    pub name: Option<String>,
    /// Referencing columns.
    pub columns: Vec<String>,
    /// Referenced table.
    pub ref_table: String,
    /// Referenced columns. Empty when the statement names none, which means the referenced
    /// table's primary key. The binder resolves that.
    pub ref_columns: Vec<String>,
    /// `ON DELETE` action. [`ReferentialAction::NoAction`] when not given.
    pub on_delete: ReferentialAction,
    /// `ON UPDATE` action. [`ReferentialAction::NoAction`] when not given.
    pub on_update: ReferentialAction,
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

/// `DROP TABLE [IF EXISTS] name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTable {
    /// `IF EXISTS` was given.
    pub if_exists: bool,
    /// Table name.
    pub name: String,
}

/// `CREATE INDEX name ON table (columns)`. The index name is required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateIndex {
    /// `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// `UNIQUE` was given.
    pub unique: bool,
    /// Index name.
    pub name: String,
    /// Indexed table.
    pub table: String,
    /// Indexed columns, in order. Each is a plain column name.
    pub columns: Vec<String>,
}

/// `DROP INDEX [IF EXISTS] name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropIndex {
    /// `IF EXISTS` was given.
    pub if_exists: bool,
    /// Index name.
    pub name: String,
}

/// `INSERT INTO table [(columns)] VALUES (...), (...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    /// Target table.
    pub table: String,
    /// Named columns. Empty when the statement names none.
    pub columns: Vec<String>,
    /// One vector of expressions per row.
    pub rows: Vec<Vec<Expr>>,
}

/// `UPDATE table SET ... [WHERE ...]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    /// Target table.
    pub table: String,
    /// Assignments, in source order.
    pub assignments: Vec<Assignment>,
    /// The `WHERE` predicate.
    pub filter: Option<Expr>,
}

/// One `column = value` in an `UPDATE`.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    /// Column being set.
    pub column: String,
    /// New value.
    pub value: Expr,
}

/// `DELETE FROM table [WHERE ...]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    /// Target table.
    pub table: String,
    /// The `WHERE` predicate.
    pub filter: Option<Expr>,
}

/// A `SELECT` with its ordering and limit.
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// Output items, in order.
    pub projection: Vec<SelectItem>,
    /// The `FROM` clause, absent for `SELECT` without a table.
    pub from: Option<FromClause>,
    /// The `WHERE` predicate.
    pub filter: Option<Expr>,
    /// The `GROUP BY` expressions.
    pub group_by: Vec<Expr>,
    /// The `ORDER BY` items.
    pub order_by: Vec<OrderByItem>,
    /// The `LIMIT` count.
    pub limit: Option<u64>,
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

/// A `FROM` clause: one base table and any joins, left to right.
#[derive(Debug, Clone, PartialEq)]
pub struct FromClause {
    /// The first table.
    pub table: TableRef,
    /// Joins, applied in order.
    pub joins: Vec<Join>,
}

/// A table reference with an optional alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    /// Table name.
    pub name: String,
    /// Alias, if given.
    pub alias: Option<String>,
}

/// A join with an `ON` condition.
#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    /// Inner or left.
    pub kind: JoinKind,
    /// The joined table.
    pub table: TableRef,
    /// The `ON` condition.
    pub on: Expr,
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

/// One `ORDER BY` item.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderByItem {
    /// The sort key.
    pub expr: Expr,
    /// `DESC` was given. `ASC` and no keyword both give `false`.
    pub descending: bool,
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
    /// An aggregate call. Aggregates are allowed only in a `SELECT` list and `ORDER BY`.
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
