//! Parsing with sqlparser-rs and lowering into RoomDB's AST.
//!
//! This is the only module that names sqlparser types. Everything here is private, so a change
//! to sqlparser stays in this file.
//!
//! Lowering is strict. A sqlparser struct that carries a field outside the v1 subset is refused
//! by name rather than dropped. Most structs are matched field by field with no `..`, so a new
//! sqlparser field is a compile error here, not a silent change.

use sqlparser::ast as sp;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::ast;
use crate::drop_flags::DropFlags;
use crate::error::{Error, Position, Result};
use crate::room_db_dialect::RoomDbDialect;
use crate::timestamp::parse_timestamp;

/// Parses a script into RoomDB statements.
pub(crate) fn parse(sql: &str) -> Result<Vec<ast::Statement>> {
    // If the tokenizer fails, the parser below reports the same failure.
    if let Ok(tokens) = Tokenizer::new(&RoomDbDialect, sql).tokenize_with_location() {
        refuse_lexical_forms(&tokens)?;
        refuse_deep_table_nesting(&tokens)?;
    }
    let statements = Parser::parse_sql(&RoomDbDialect, sql).map_err(syntax_error)?;
    statements.iter().map(lower_statement).collect()
}

/// Refuses two token forms that sqlparser would otherwise accept: an unquoted name that starts
/// with a digit (`1abc`), which is a syntax error in standard SQL, and a hexadecimal, octal or
/// binary integer (`0x1F`), which RoomDB does not support. Runs on the tokens alone, so the
/// positions are the tokenizer's.
fn refuse_lexical_forms(tokens: &[TokenWithSpan]) -> Result<()> {
    for token in tokens {
        let position = Position {
            line: token.span.start.line,
            column: token.span.start.column,
        };
        match &token.token {
            Token::Word(word)
                if word.quote_style.is_none()
                    && word.value.starts_with(|c: char| c.is_ascii_digit()) =>
            {
                return Err(Error::Syntax {
                    message: format!(
                        "`{}` starts with a digit; quote it to use it as a name",
                        word.value
                    ),
                    position: Some(position),
                });
            }
            Token::Number(text, _) if is_non_decimal(text) => {
                return unsupported(format!("integer literal `{text}` in a base other than 10"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether `text` is a hexadecimal, octal or binary integer, such as `0x1F`.
fn is_non_decimal(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() > 2
        && bytes[0] == b'0'
        && matches!(bytes[1], b'x' | b'X' | b'o' | b'O' | b'b' | b'B')
}

// ---------------------------------------------------------------------------
// Table nesting
// ---------------------------------------------------------------------------

/// The message for a statement nested too deeply to parse. Release builds get it from sqlparser's
/// recursion limit. Every build gets it from [`refuse_deep_table_nesting`] when the nesting is in a
/// FROM or JOIN list.
const TOO_DEEP: &str = "statement is nested too deeply";

/// The deepest table-list nesting the parser accepts. A deeper statement is refused before
/// sqlparser sees it. A debug build overflows a 2 MB thread stack at 18 parentheses in a FROM list,
/// at 20 derived tables, and at 36 JOIN parentheses, and a table-list level costs about 100 KB of
/// stack there. A limit of 10 leaves room for the caller's frames.
///
/// The limit changes which error a statement gets, not which statements are accepted. Every
/// table-list form is refused by the lowering anyway: a derived table, a parenthesized join, and
/// a parenthesized table each fail in [`table_factor`] or sit where a comma-separated FROM list is
/// refused.
const MAX_TABLE_NESTING: usize = 10;

/// Refuses a script with a statement whose table-list nesting is deeper than
/// [`MAX_TABLE_NESTING`].
fn refuse_deep_table_nesting(tokens: &[TokenWithSpan]) -> Result<()> {
    if table_nesting(tokens) > MAX_TABLE_NESTING {
        return Err(Error::Syntax {
            message: TOO_DEEP.to_owned(),
            position: None,
        });
    }
    Ok(())
}

/// The deepest nesting of table-list parentheses in `tokens`, over the statements of a script.
///
/// A parenthesis is a table-list parenthesis when it opens where a FROM or JOIN list takes a
/// table: right after FROM, JOIN or LATERAL, or after a comma or another table-list parenthesis,
/// while the enclosing clause is a FROM list. A clause becomes a FROM list at FROM or JOIN, and
/// stops being one at a clause keyword such as WHERE or ON. A FROM inside a call to EXTRACT,
/// SUBSTRING, TRIM or OVERLAY, or after DISTINCT, starts no FROM list. Expression parentheses
/// outside a FROM list are never counted.
fn table_nesting(tokens: &[TokenWithSpan]) -> usize {
    // One entry per open parenthesis, the root included: (the clause here is a FROM list, this
    // is a table-list parenthesis, this opens a call to a FROM-taking function).
    let mut frames: Vec<(bool, bool, bool)> = vec![(false, false, false)];
    let mut open_tables = 0;
    let mut deepest = 0;
    let mut previous: Option<&Token> = None;
    for token in tokens.iter().map(|t| &t.token) {
        if matches!(token, Token::Whitespace(_)) {
            continue;
        }
        let prev_word = previous.and_then(unquoted_word);
        match token {
            Token::LParen => {
                let from_list = frames.last().is_some_and(|frame| frame.0);
                let opens_table = from_list
                    && (matches!(previous, Some(Token::Comma | Token::LParen))
                        || is_one_of(prev_word, &["FROM", "JOIN", "LATERAL"]));
                let calls_from_function = is_one_of(
                    prev_word,
                    &["EXTRACT", "SUBSTRING", "SUBSTR", "TRIM", "OVERLAY"],
                );
                frames.push((opens_table, opens_table, calls_from_function));
                if opens_table {
                    open_tables += 1;
                    deepest = deepest.max(open_tables);
                }
            }
            Token::RParen if frames.len() > 1 => {
                if let Some((_, true, _)) = frames.pop() {
                    open_tables -= 1;
                }
            }
            Token::SemiColon => {
                frames = vec![(false, false, false)];
                open_tables = 0;
            }
            _ => {
                if let (Some(word), Some(frame)) = (unquoted_word(token), frames.last_mut()) {
                    if word.eq_ignore_ascii_case("FROM") {
                        if !is_one_of(prev_word, &["DISTINCT"]) && !frame.2 {
                            frame.0 = true;
                        }
                    } else if word.eq_ignore_ascii_case("JOIN") {
                        frame.0 = true;
                    } else if is_one_of(
                        Some(word),
                        &[
                            "SELECT",
                            "WHERE",
                            "GROUP",
                            "HAVING",
                            "ORDER",
                            "LIMIT",
                            "OFFSET",
                            "FETCH",
                            "UNION",
                            "INTERSECT",
                            "EXCEPT",
                            "ON",
                            "VALUES",
                            "SET",
                            "WINDOW",
                            "QUALIFY",
                            "RETURNING",
                        ],
                    ) {
                        frame.0 = false;
                    }
                }
            }
        }
        previous = Some(token);
    }
    deepest
}

/// The text of an unquoted word, such as a keyword or a function name.
fn unquoted_word(token: &Token) -> Option<&str> {
    match token {
        Token::Word(word) if word.quote_style.is_none() => Some(&word.value),
        _ => None,
    }
}

/// Whether `word` is one of `names`, ignoring ASCII case.
fn is_one_of(word: Option<&str>, names: &[&str]) -> bool {
    word.is_some_and(|word| names.iter().any(|name| word.eq_ignore_ascii_case(name)))
}

// ---------------------------------------------------------------------------
// Errors and small helpers
// ---------------------------------------------------------------------------

fn unsupported<T>(construct: impl Into<String>) -> Result<T> {
    Err(Error::Unsupported {
        construct: construct.into(),
    })
}

fn reject(refused: bool, construct: &str) -> Result<()> {
    if refused {
        unsupported(construct)
    } else {
        Ok(())
    }
}

/// Converts a sqlparser error. The parser ends its messages with `at Line: N, Column: M`, which
/// is split off into a [`Position`].
fn syntax_error(err: ParserError) -> Error {
    let text = match err {
        ParserError::TokenizerError(text) | ParserError::ParserError(text) => text,
        ParserError::RecursionLimitExceeded => {
            return Error::Syntax {
                message: TOO_DEEP.to_owned(),
                position: None,
            };
        }
    };
    let (message, position) = split_position(&text);
    Error::Syntax { message, position }
}

fn split_position(text: &str) -> (String, Option<Position>) {
    const MARK: &str = " at Line: ";
    if let Some(at) = text.rfind(MARK) {
        let tail = &text[at + MARK.len()..];
        if let Some((line, column)) = tail.split_once(", Column: ")
            && let (Ok(line), Ok(column)) = (line.trim().parse(), column.trim().parse())
        {
            return (text[..at].to_owned(), Some(Position { line, column }));
        }
    }
    (text.to_owned(), None)
}

/// The first `n` words of `text`, uppercased. Used to name an unsupported statement.
fn leading_words(text: &str, n: usize) -> String {
    text.split_whitespace()
        .take(n)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

/// Folds an identifier. An unquoted name is lowercased. A quoted name keeps its case.
fn ident(id: &sp::Ident) -> String {
    if id.quote_style.is_some() {
        id.value.clone()
    } else {
        id.value.to_ascii_lowercase()
    }
}

fn idents(ids: &[sp::Ident]) -> Vec<String> {
    ids.iter().map(ident).collect()
}

/// An alias. sqlparser also reads a single-quoted string as an alias, which is not standard SQL,
/// so that form is refused.
fn alias_name(id: &sp::Ident) -> Result<String> {
    if id.quote_style == Some('\'') {
        return unsupported(format!("string literal '{}' used as an alias", id.value));
    }
    Ok(ident(id))
}

/// A name made of one identifier. A qualified name such as `schema.table` is refused.
fn object_name(name: &sp::ObjectName) -> Result<String> {
    match name.0.as_slice() {
        [sp::ObjectNamePart::Identifier(id)] => Ok(ident(id)),
        _ => unsupported(format!("qualified or computed name `{name}`")),
    }
}

/// The outer name of a column-level constraint wins over an inner one, when both are present.
fn constraint_name(outer: Option<&sp::Ident>, inner: Option<&sp::Ident>) -> Option<String> {
    outer.or(inner).map(ident)
}

// ---------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------

fn lower_statement(stmt: &sp::Statement) -> Result<ast::Statement> {
    use sp::Statement as S;
    match stmt {
        S::CreateTable(ct) => create_table(ct).map(ast::Statement::CreateTable),
        S::CreateIndex(ci) => create_index(ci).map(ast::Statement::CreateIndex),
        S::Drop {
            object_type,
            if_exists,
            names,
            cascade,
            restrict,
            purge,
            temporary,
            table,
        } => drop_statement(
            object_type,
            *if_exists,
            names,
            DropFlags {
                cascade: *cascade,
                restrict: *restrict,
                purge: *purge,
                temporary: *temporary,
                on_table: table.is_some(),
            },
        ),
        S::Insert(insert) => insert_statement(insert).map(ast::Statement::Insert),
        S::Update(update) => update_statement(update).map(ast::Statement::Update),
        S::Delete(delete) => delete_statement(delete).map(ast::Statement::Delete),
        S::Query(query) => select(query).map(|select| ast::Statement::Select(Box::new(select))),
        S::StartTransaction {
            modes,
            begin: _,
            transaction: _,
            modifier,
            statements,
            exception,
            has_end_keyword,
        } => {
            reject(
                modifier.is_some(),
                "transaction modifier (DEFERRED, IMMEDIATE, EXCLUSIVE)",
            )?;
            reject(
                !statements.is_empty() || exception.is_some() || *has_end_keyword,
                "BEGIN ... END block",
            )?;
            let isolation = isolation_from_modes(modes)?;
            Ok(ast::Statement::Begin { isolation })
        }
        S::Commit {
            chain,
            end,
            modifier,
        } => {
            reject(*chain, "COMMIT AND CHAIN")?;
            reject(*end, "END")?;
            reject(modifier.is_some(), "COMMIT modifier")?;
            Ok(ast::Statement::Commit)
        }
        S::Rollback { chain, savepoint } => {
            reject(*chain, "ROLLBACK AND CHAIN")?;
            Ok(ast::Statement::Rollback {
                savepoint: savepoint.as_ref().map(ident),
            })
        }
        S::Savepoint { name } => Ok(ast::Statement::Savepoint { name: ident(name) }),
        S::ReleaseSavepoint { name } => Ok(ast::Statement::ReleaseSavepoint { name: ident(name) }),
        S::Set(sp::Set::SetTransaction {
            modes,
            snapshot,
            session,
        }) => {
            reject(snapshot.is_some(), "SET TRANSACTION SNAPSHOT")?;
            reject(*session, "SET SESSION TRANSACTION")?;
            match isolation_from_modes(modes)? {
                Some(isolation) => Ok(ast::Statement::SetTransaction { isolation }),
                None => unsupported("SET TRANSACTION without an ISOLATION LEVEL"),
            }
        }
        other => unsupported(leading_words(&other.to_string(), 2)),
    }
}

fn isolation_from_modes(modes: &[sp::TransactionMode]) -> Result<Option<ast::IsolationLevel>> {
    let mut found = None;
    for mode in modes {
        match mode {
            sp::TransactionMode::AccessMode(access) => {
                return unsupported(format!("transaction mode {access}"));
            }
            sp::TransactionMode::IsolationLevel(level) => {
                if found.is_some() {
                    return unsupported("more than one ISOLATION LEVEL");
                }
                found = Some(isolation_level(level)?);
            }
        }
    }
    Ok(found)
}

fn isolation_level(level: &sp::TransactionIsolationLevel) -> Result<ast::IsolationLevel> {
    use sp::TransactionIsolationLevel as L;
    match level {
        L::Serializable => Ok(ast::IsolationLevel::Serializable),
        L::Snapshot => Ok(ast::IsolationLevel::Snapshot),
        L::ReadCommitted => Ok(ast::IsolationLevel::ReadCommitted),
        L::ReadUncommitted => unsupported("ISOLATION LEVEL READ UNCOMMITTED"),
        L::RepeatableRead => unsupported("ISOLATION LEVEL REPEATABLE READ"),
    }
}

// ---------------------------------------------------------------------------
// DDL
// ---------------------------------------------------------------------------

fn create_table(ct: &sp::CreateTable) -> Result<ast::CreateTable> {
    let sp::CreateTable {
        or_replace,
        temporary,
        unlogged,
        external,
        dynamic,
        global,
        if_not_exists,
        transient,
        volatile,
        iceberg,
        snapshot,
        name,
        columns,
        constraints,
        table_options,
        file_format,
        location,
        query,
        like,
        clone,
        version,
        comment,
        on_commit,
        on_cluster,
        primary_key,
        order_by,
        partition_by,
        cluster_by,
        clustered_by,
        inherits,
        partition_of,
        for_values,
        ..
    } = ct;

    reject(*or_replace, "CREATE OR REPLACE TABLE")?;
    reject(*temporary, "CREATE TEMPORARY TABLE")?;
    reject(*unlogged, "CREATE UNLOGGED TABLE")?;
    reject(*external, "CREATE EXTERNAL TABLE")?;
    reject(*dynamic, "CREATE DYNAMIC TABLE")?;
    reject(global.is_some(), "CREATE GLOBAL TABLE")?;
    reject(*transient, "CREATE TRANSIENT TABLE")?;
    reject(*volatile, "CREATE VOLATILE TABLE")?;
    reject(*iceberg, "CREATE ICEBERG TABLE")?;
    reject(*snapshot, "CREATE SNAPSHOT TABLE")?;
    reject(file_format.is_some(), "CREATE TABLE ... STORED AS")?;
    reject(location.is_some(), "CREATE TABLE ... LOCATION")?;
    reject(query.is_some(), "CREATE TABLE ... AS SELECT")?;
    reject(like.is_some(), "CREATE TABLE ... LIKE")?;
    reject(clone.is_some(), "CREATE TABLE ... CLONE")?;
    reject(version.is_some(), "CREATE TABLE ... VERSION")?;
    reject(comment.is_some(), "CREATE TABLE ... COMMENT")?;
    reject(on_commit.is_some(), "CREATE TABLE ... ON COMMIT")?;
    reject(on_cluster.is_some(), "CREATE TABLE ... ON CLUSTER")?;
    reject(
        primary_key.is_some(),
        "CREATE TABLE ... PRIMARY KEY expression",
    )?;
    reject(order_by.is_some(), "CREATE TABLE ... ORDER BY")?;
    reject(partition_by.is_some(), "CREATE TABLE ... PARTITION BY")?;
    reject(cluster_by.is_some(), "CREATE TABLE ... CLUSTER BY")?;
    reject(clustered_by.is_some(), "CREATE TABLE ... CLUSTERED BY")?;
    reject(inherits.is_some(), "CREATE TABLE ... INHERITS")?;
    reject(partition_of.is_some(), "CREATE TABLE ... PARTITION OF")?;
    reject(for_values.is_some(), "CREATE TABLE ... FOR VALUES")?;
    reject(
        !matches!(table_options, sp::CreateTableOptions::None),
        "CREATE TABLE ... WITH options",
    )?;

    let name = object_name(name)?;
    let mut out_columns = Vec::with_capacity(columns.len());
    let mut out_constraints = Vec::new();
    for column in columns {
        let sp::ColumnDef {
            name: column_name,
            data_type,
            options,
        } = column;
        let column_name = ident(column_name);
        let mut default = None;
        for option in options {
            if let sp::ColumnOption::Default(expr) = &option.option {
                reject(option.name.is_some(), "CONSTRAINT name on a DEFAULT")?;
                reject(default.is_some(), "more than one DEFAULT on a column")?;
                default = Some(lower_expr(expr, false)?);
            }
        }
        out_columns.push(ast::ColumnDef {
            name: column_name.clone(),
            data_type: data_type_of(data_type)?,
            default,
        });
        for option in options {
            if matches!(option.option, sp::ColumnOption::Default(_)) {
                continue;
            }
            if let Some(constraint) = column_constraint(&column_name, option)? {
                out_constraints.push(constraint);
            }
        }
    }
    for constraint in constraints {
        out_constraints.push(table_constraint(constraint)?);
    }

    Ok(ast::CreateTable {
        if_not_exists: *if_not_exists,
        name,
        columns: out_columns,
        constraints: out_constraints,
    })
}

fn data_type_of(data_type: &sp::DataType) -> Result<ast::DataType> {
    use sp::DataType as T;
    Ok(match data_type {
        T::Integer(None) => ast::DataType::Integer,
        T::Real => ast::DataType::Real,
        T::Text => ast::DataType::Text,
        T::Blob(None) => ast::DataType::Blob,
        T::Boolean => ast::DataType::Boolean,
        T::Timestamp(None, sp::TimezoneInfo::None | sp::TimezoneInfo::WithoutTimeZone) => {
            ast::DataType::Timestamp
        }
        T::Custom(name, modifiers) if modifiers.is_empty() && is_null_type(name) => {
            ast::DataType::Null
        }
        other => {
            return unsupported(format!(
                "type `{other}`; v1 types are INTEGER, REAL, TEXT, BLOB, BOOLEAN, TIMESTAMP and NULL"
            ));
        }
    })
}

/// The types a CAST can name. The others are refused by name, since their values have no
/// conversion yet.
fn cast_target(data_type: ast::DataType) -> Result<ast::DataType> {
    match data_type {
        ast::DataType::Integer
        | ast::DataType::Real
        | ast::DataType::Text
        | ast::DataType::Boolean => Ok(data_type),
        ast::DataType::Blob => Ok(data_type),
        ast::DataType::Timestamp => Ok(data_type),
        ast::DataType::Null => unsupported("CAST to NULL"),
    }
}

fn is_null_type(name: &sp::ObjectName) -> bool {
    matches!(
        name.0.as_slice(),
        [sp::ObjectNamePart::Identifier(id)] if id.value.eq_ignore_ascii_case("NULL")
    )
}

/// Lowers one column option. `None` is returned for the explicit `NULL`, which is the default.
fn column_constraint(
    column: &str,
    option: &sp::ColumnOptionDef,
) -> Result<Option<ast::Constraint>> {
    let sp::ColumnOptionDef {
        name: outer,
        option,
    } = option;
    let outer = outer.as_ref();
    let column = column.to_owned();
    match option {
        sp::ColumnOption::Null => Ok(None),
        sp::ColumnOption::NotNull => Ok(Some(ast::Constraint::NotNull {
            name: outer.map(ident),
            column,
        })),
        sp::ColumnOption::PrimaryKey(pk) => {
            let sp::PrimaryKeyConstraint {
                name,
                index_name,
                index_type,
                columns: _,
                include,
                index_options,
                characteristics,
            } = pk;
            key_options_are_default(
                index_name.is_some(),
                index_type.is_some(),
                !include.is_empty(),
                !index_options.is_empty(),
                characteristics.is_some(),
                "PRIMARY KEY options",
            )?;
            Ok(Some(ast::Constraint::PrimaryKey {
                name: constraint_name(outer, name.as_ref()),
                columns: vec![column],
            }))
        }
        sp::ColumnOption::Unique(uq) => {
            let (name, columns) = unique_constraint(uq)?;
            Ok(Some(ast::Constraint::Unique {
                name: constraint_name(outer, name),
                columns: if columns.is_empty() {
                    vec![column]
                } else {
                    columns
                },
            }))
        }
        sp::ColumnOption::ForeignKey(fk) => {
            let mut lowered = foreign_key(fk)?;
            lowered.name = constraint_name(outer, fk.name.as_ref());
            if lowered.columns.is_empty() {
                lowered.columns = vec![column];
            }
            Ok(Some(ast::Constraint::ForeignKey(lowered)))
        }
        sp::ColumnOption::Check(check) => {
            let (name, expr) = check_constraint(check)?;
            Ok(Some(ast::Constraint::Check {
                name: constraint_name(outer, name),
                expr,
            }))
        }
        other => unsupported(format!("column constraint `{other}`")),
    }
}

fn table_constraint(constraint: &sp::TableConstraint) -> Result<ast::Constraint> {
    match constraint {
        sp::TableConstraint::PrimaryKey(pk) => {
            let sp::PrimaryKeyConstraint {
                name,
                index_name,
                index_type,
                columns,
                include,
                index_options,
                characteristics,
            } = pk;
            key_options_are_default(
                index_name.is_some(),
                index_type.is_some(),
                !include.is_empty(),
                !index_options.is_empty(),
                characteristics.is_some(),
                "PRIMARY KEY options",
            )?;
            Ok(ast::Constraint::PrimaryKey {
                name: name.as_ref().map(ident),
                columns: index_columns(columns)?,
            })
        }
        sp::TableConstraint::Unique(uq) => {
            let (name, columns) = unique_constraint(uq)?;
            Ok(ast::Constraint::Unique {
                name: name.map(ident),
                columns,
            })
        }
        sp::TableConstraint::ForeignKey(fk) => foreign_key(fk).map(ast::Constraint::ForeignKey),
        sp::TableConstraint::Check(check) => {
            let (name, expr) = check_constraint(check)?;
            Ok(ast::Constraint::Check {
                name: name.map(ident),
                expr,
            })
        }
        other => unsupported(format!("table constraint `{other}`")),
    }
}

/// Refuses key options that have no v1 meaning: index names, index types, INCLUDE, index
/// options, and deferrable characteristics.
fn key_options_are_default(
    index_name: bool,
    index_type: bool,
    include: bool,
    index_options: bool,
    characteristics: bool,
    construct: &str,
) -> Result<()> {
    reject(
        index_name || index_type || include || index_options || characteristics,
        construct,
    )
}

fn unique_constraint(uq: &sp::UniqueConstraint) -> Result<(Option<&sp::Ident>, Vec<String>)> {
    let sp::UniqueConstraint {
        name,
        index_name,
        index_type_display: _,
        index_type,
        columns,
        include,
        index_options,
        characteristics,
        nulls_distinct,
    } = uq;
    key_options_are_default(
        index_name.is_some(),
        index_type.is_some(),
        !include.is_empty(),
        !index_options.is_empty(),
        characteristics.is_some(),
        "UNIQUE options",
    )?;
    reject(
        !matches!(nulls_distinct, sp::NullsDistinctOption::None),
        "UNIQUE NULLS [NOT] DISTINCT",
    )?;
    Ok((name.as_ref(), index_columns(columns)?))
}

fn check_constraint(ck: &sp::CheckConstraint) -> Result<(Option<&sp::Ident>, ast::Expr)> {
    let sp::CheckConstraint {
        name,
        expr,
        no_inherit,
        enforced,
    } = ck;
    reject(*no_inherit, "CHECK ... NO INHERIT")?;
    reject(enforced.is_some(), "CHECK ... ENFORCED or NOT ENFORCED")?;
    Ok((name.as_ref(), lower_expr(expr, false)?))
}

fn foreign_key(fk: &sp::ForeignKeyConstraint) -> Result<ast::ForeignKey> {
    let sp::ForeignKeyConstraint {
        name,
        index_name,
        columns,
        foreign_table,
        referred_columns,
        on_delete,
        on_update,
        match_kind,
        characteristics,
    } = fk;
    reject(index_name.is_some(), "FOREIGN KEY index name")?;
    reject(match_kind.is_some(), "FOREIGN KEY MATCH")?;
    reject(characteristics.is_some(), "FOREIGN KEY DEFERRABLE")?;
    Ok(ast::ForeignKey {
        name: name.as_ref().map(ident),
        columns: idents(columns),
        ref_table: object_name(foreign_table)?,
        ref_columns: idents(referred_columns),
        on_delete: referential_action(on_delete.as_ref()),
        on_update: referential_action(on_update.as_ref()),
    })
}

fn referential_action(action: Option<&sp::ReferentialAction>) -> ast::ReferentialAction {
    use sp::ReferentialAction as R;
    match action {
        None | Some(R::NoAction) => ast::ReferentialAction::NoAction,
        Some(R::Restrict) => ast::ReferentialAction::Restrict,
        Some(R::Cascade) => ast::ReferentialAction::Cascade,
        Some(R::SetNull) => ast::ReferentialAction::SetNull,
        Some(R::SetDefault) => ast::ReferentialAction::SetDefault,
    }
}

/// Lowers a column list of key or index columns. Each entry must be a plain column name.
fn index_columns(columns: &[sp::IndexColumn]) -> Result<Vec<String>> {
    columns
        .iter()
        .map(|column| {
            let sp::IndexColumn {
                column,
                operator_class,
            } = column;
            reject(operator_class.is_some(), "operator class in a column list")?;
            let sp::OrderByExpr {
                expr,
                options,
                with_fill,
            } = column;
            reject(with_fill.is_some(), "WITH FILL in a column list")?;
            let sp::OrderByOptions { sort, nulls_first } = options;
            reject(
                sort.is_some() || nulls_first.is_some(),
                "ASC, DESC or NULLS ordering in a column list",
            )?;
            match expr {
                sp::Expr::Identifier(id) => Ok(ident(id)),
                other => unsupported(format!(
                    "expression `{other}` in a column list; only column names are supported"
                )),
            }
        })
        .collect()
}

fn create_index(ci: &sp::CreateIndex) -> Result<ast::CreateIndex> {
    let sp::CreateIndex {
        name,
        table_name,
        using,
        columns,
        unique,
        concurrently,
        r#async,
        if_not_exists,
        include,
        nulls_distinct,
        with,
        predicate,
        index_options,
        alter_options,
    } = ci;
    let Some(name) = name else {
        return unsupported("CREATE INDEX without a name");
    };
    reject(using.is_some(), "CREATE INDEX ... USING")?;
    reject(*concurrently, "CREATE INDEX CONCURRENTLY")?;
    reject(*r#async, "CREATE ASYNC INDEX")?;
    reject(!include.is_empty(), "CREATE INDEX ... INCLUDE")?;
    reject(nulls_distinct.is_some(), "CREATE INDEX ... NULLS DISTINCT")?;
    reject(!with.is_empty(), "CREATE INDEX ... WITH")?;
    reject(
        predicate.is_some(),
        "partial index (CREATE INDEX ... WHERE)",
    )?;
    reject(!index_options.is_empty(), "CREATE INDEX options")?;
    reject(!alter_options.is_empty(), "CREATE INDEX alter options")?;
    Ok(ast::CreateIndex {
        if_not_exists: *if_not_exists,
        unique: *unique,
        name: object_name(name)?,
        table: object_name(table_name)?,
        columns: index_columns(columns)?,
    })
}

fn drop_statement(
    object_type: &sp::ObjectType,
    if_exists: bool,
    names: &[sp::ObjectName],
    flags: DropFlags,
) -> Result<ast::Statement> {
    let DropFlags {
        cascade,
        restrict,
        purge,
        temporary,
        on_table,
    } = flags;
    reject(cascade, "DROP ... CASCADE")?;
    reject(restrict, "DROP ... RESTRICT")?;
    reject(purge, "DROP ... PURGE")?;
    reject(temporary, "DROP TEMPORARY")?;
    reject(on_table, "DROP INDEX ... ON table")?;
    let [name] = names else {
        return unsupported("DROP of more than one object in one statement");
    };
    let name = object_name(name)?;
    match object_type {
        sp::ObjectType::Table => Ok(ast::Statement::DropTable(ast::DropTable {
            if_exists,
            name,
        })),
        sp::ObjectType::Index => Ok(ast::Statement::DropIndex(ast::DropIndex {
            if_exists,
            name,
        })),
        other => unsupported(format!("DROP {other}")),
    }
}

// ---------------------------------------------------------------------------
// DML
// ---------------------------------------------------------------------------

fn insert_statement(ins: &sp::Insert) -> Result<ast::Insert> {
    let sp::Insert {
        insert_token: _,
        optimizer_hints,
        or,
        ignore,
        into,
        table,
        table_alias,
        columns,
        by_name,
        overwrite,
        source,
        assignments,
        partitioned,
        after_columns,
        overriding,
        has_table_keyword,
        on,
        returning,
        output,
        replace_into,
        priority,
        insert_alias,
        settings,
        format_clause,
        multi_table_insert_type,
        multi_table_into_clauses,
        multi_table_when_clauses,
        multi_table_else_clause,
    } = ins;
    reject(!optimizer_hints.is_empty(), "optimizer hints")?;
    reject(or.is_some(), "INSERT OR ...")?;
    reject(*ignore, "INSERT IGNORE")?;
    reject(!*into, "INSERT without INTO")?;
    reject(table_alias.is_some(), "INSERT ... AS alias")?;
    reject(*by_name, "INSERT BY NAME")?;
    reject(*overwrite, "INSERT OVERWRITE")?;
    reject(!assignments.is_empty(), "INSERT ... SET")?;
    reject(partitioned.is_some(), "INSERT ... PARTITION")?;
    reject(
        !after_columns.is_empty(),
        "INSERT ... column list after the table",
    )?;
    reject(overriding.is_some(), "INSERT ... OVERRIDING")?;
    reject(*has_table_keyword, "INSERT INTO TABLE")?;
    match on {
        None => {}
        Some(sp::OnInsert::OnConflict(_)) => return unsupported("UPSERT (INSERT ... ON CONFLICT)"),
        Some(sp::OnInsert::DuplicateKeyUpdate(_)) => {
            return unsupported("INSERT ... ON DUPLICATE KEY UPDATE");
        }
        Some(_) => return unsupported("INSERT ... ON clause"),
    }
    reject(returning.is_some(), "INSERT ... RETURNING")?;
    reject(output.is_some(), "INSERT ... OUTPUT")?;
    reject(*replace_into, "REPLACE INTO")?;
    reject(priority.is_some(), "INSERT priority modifier")?;
    reject(insert_alias.is_some(), "INSERT ... AS alias")?;
    reject(settings.is_some(), "INSERT ... SETTINGS")?;
    reject(format_clause.is_some(), "INSERT ... FORMAT")?;
    reject(
        multi_table_insert_type.is_some()
            || !multi_table_into_clauses.is_empty()
            || !multi_table_when_clauses.is_empty()
            || multi_table_else_clause.is_some(),
        "multi-table INSERT",
    )?;
    let sp::TableObject::TableName(table_name) = table else {
        return unsupported("INSERT into a table function");
    };
    let Some(source) = source else {
        return unsupported("INSERT without VALUES (such as DEFAULT VALUES)");
    };
    let rows = values_rows(source)?;
    Ok(ast::Insert {
        table: object_name(table_name)?,
        columns: columns.iter().map(object_name).collect::<Result<_>>()?,
        rows,
    })
}

fn values_rows(query: &sp::Query) -> Result<Vec<Vec<ast::Expr>>> {
    let (body, order_by, limit_clause) = query_parts(query)?;
    match body {
        sp::SetExpr::Values(values) => {
            reject(
                order_by.is_some() || limit_clause.is_some(),
                "ORDER BY or LIMIT on VALUES",
            )?;
            let sp::Values {
                explicit_row: _,
                value_keyword: _,
                rows,
            } = values;
            rows.iter()
                .map(|row| {
                    row.content
                        .iter()
                        .map(|e| lower_expr(e, false))
                        .collect::<Result<Vec<_>>>()
                })
                .collect()
        }
        sp::SetExpr::Select(_) => unsupported("INSERT ... SELECT"),
        other => unsupported(format!("INSERT source `{other}`")),
    }
}

fn update_statement(up: &sp::Update) -> Result<ast::Update> {
    let sp::Update {
        update_token: _,
        optimizer_hints,
        table,
        on_cluster,
        assignments,
        from,
        selection,
        returning,
        output,
        or,
        order_by,
        limit,
        settings,
    } = up;
    reject(!optimizer_hints.is_empty(), "optimizer hints")?;
    reject(on_cluster.is_some(), "UPDATE ... ON CLUSTER")?;
    reject(from.is_some(), "UPDATE ... FROM")?;
    reject(returning.is_some(), "UPDATE ... RETURNING")?;
    reject(output.is_some(), "UPDATE ... OUTPUT")?;
    reject(or.is_some(), "UPDATE OR ...")?;
    reject(!order_by.is_empty(), "UPDATE ... ORDER BY")?;
    reject(limit.is_some(), "UPDATE ... LIMIT")?;
    reject(settings.is_some(), "UPDATE ... SETTINGS")?;
    let target = target_table(table)?;
    reject(target.alias.is_some(), "table alias in UPDATE")?;
    let assignments = assignments
        .iter()
        .map(assignment)
        .collect::<Result<Vec<_>>>()?;
    Ok(ast::Update {
        table: target.name,
        assignments,
        filter: selection
            .as_ref()
            .map(|e| lower_expr(e, false))
            .transpose()?,
    })
}

fn assignment(item: &sp::Assignment) -> Result<ast::Assignment> {
    let sp::Assignment { target, value } = item;
    let column = match target {
        sp::AssignmentTarget::ColumnName(name) => object_name(name)?,
        sp::AssignmentTarget::Tuple(_) => {
            return unsupported("tuple assignment (SET (a, b) = ...)");
        }
    };
    Ok(ast::Assignment {
        column,
        value: lower_expr(value, false)?,
    })
}

fn delete_statement(del: &sp::Delete) -> Result<ast::Delete> {
    let sp::Delete {
        delete_token: _,
        optimizer_hints,
        tables,
        from,
        on_cluster,
        using,
        selection,
        returning,
        output,
        order_by,
        limit,
        settings,
    } = del;
    reject(!optimizer_hints.is_empty(), "optimizer hints")?;
    reject(!tables.is_empty(), "DELETE with a table list")?;
    reject(on_cluster.is_some(), "DELETE ... ON CLUSTER")?;
    reject(using.is_some(), "DELETE ... USING")?;
    reject(returning.is_some(), "DELETE ... RETURNING")?;
    reject(output.is_some(), "DELETE ... OUTPUT")?;
    reject(!order_by.is_empty(), "DELETE ... ORDER BY")?;
    reject(limit.is_some(), "DELETE ... LIMIT")?;
    reject(settings.is_some(), "DELETE ... SETTINGS")?;
    let sp::FromTable::WithFromKeyword(from_list) = from else {
        return unsupported("DELETE without FROM");
    };
    let [only] = from_list.as_slice() else {
        return unsupported("DELETE from more than one table");
    };
    let target = target_table(only)?;
    reject(target.alias.is_some(), "table alias in DELETE")?;
    Ok(ast::Delete {
        table: target.name,
        filter: selection
            .as_ref()
            .map(|e| lower_expr(e, false))
            .transpose()?,
    })
}

/// The single table of an `UPDATE` or `DELETE`, with no joins.
fn target_table(twj: &sp::TableWithJoins) -> Result<ast::TableRef> {
    let sp::TableWithJoins { relation, joins } = twj;
    reject(!joins.is_empty(), "JOIN in UPDATE or DELETE")?;
    table_factor(relation)
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

/// Checks the parts of a [`sp::Query`] that v1 does not support, and returns the body and the
/// ordering and limit clauses.
fn query_parts(
    query: &sp::Query,
) -> Result<(&sp::SetExpr, &Option<sp::OrderBy>, &Option<sp::LimitClause>)> {
    let sp::Query {
        with,
        body,
        order_by,
        limit_clause,
        fetch,
        locks,
        for_clause,
        settings,
        format_clause,
        pipe_operators,
    } = query;
    reject(with.is_some(), "WITH (common table expression)")?;
    reject(fetch.is_some(), "FETCH")?;
    reject(!locks.is_empty(), "locking clause (FOR UPDATE)")?;
    reject(for_clause.is_some(), "FOR clause")?;
    reject(settings.is_some(), "SETTINGS")?;
    reject(format_clause.is_some(), "FORMAT")?;
    reject(!pipe_operators.is_empty(), "pipe operator")?;
    Ok((body.as_ref(), order_by, limit_clause))
}

fn select(query: &sp::Query) -> Result<ast::Select> {
    let (body, order_by, limit_clause) = query_parts(query)?;
    let select = match body {
        sp::SetExpr::Select(select) => select.as_ref(),
        sp::SetExpr::SetOperation { .. } => {
            return unsupported("UNION, INTERSECT or EXCEPT");
        }
        sp::SetExpr::Query(_) => return unsupported("parenthesized query as a query body"),
        sp::SetExpr::Values(_) => return unsupported("VALUES as a query"),
        other => return unsupported(format!("query body `{other}`")),
    };
    let sp::Select {
        select_token: _,
        optimizer_hints,
        distinct,
        select_modifiers,
        top,
        top_before_distinct: _,
        projection,
        exclude,
        into,
        from,
        lateral_views,
        prewhere,
        selection,
        connect_by,
        group_by,
        cluster_by,
        distribute_by,
        sort_by,
        having,
        named_window,
        qualify,
        window_before_qualify: _,
        value_table_mode,
        flavor,
    } = select;
    reject(!optimizer_hints.is_empty(), "optimizer hints")?;
    let distinct = match distinct {
        None | Some(sp::Distinct::All) => false,
        Some(sp::Distinct::Distinct) => true,
        Some(sp::Distinct::On(_)) => return unsupported("SELECT DISTINCT ON"),
    };
    reject(select_modifiers.is_some(), "SELECT modifiers")?;
    reject(top.is_some(), "TOP")?;
    reject(exclude.is_some(), "SELECT * EXCLUDE")?;
    reject(into.is_some(), "SELECT INTO")?;
    reject(!lateral_views.is_empty(), "LATERAL VIEW")?;
    reject(prewhere.is_some(), "PREWHERE")?;
    reject(!connect_by.is_empty(), "CONNECT BY")?;
    reject(!cluster_by.is_empty(), "CLUSTER BY")?;
    reject(!distribute_by.is_empty(), "DISTRIBUTE BY")?;
    reject(!sort_by.is_empty(), "SORT BY")?;
    reject(!named_window.is_empty(), "WINDOW clause")?;
    reject(qualify.is_some(), "QUALIFY")?;
    reject(value_table_mode.is_some(), "value table mode")?;
    reject(
        !matches!(flavor, sp::SelectFlavor::Standard),
        "FROM-first SELECT",
    )?;

    let projection = projection
        .iter()
        .map(select_item)
        .collect::<Result<Vec<_>>>()?;
    let from = match from.as_slice() {
        [] => None,
        [single] => Some(from_clause(single)?),
        _ => return unsupported("comma-separated FROM tables (use JOIN ... ON)"),
    };
    let filter = selection
        .as_ref()
        .map(|e| lower_expr(e, false))
        .transpose()?;
    let having = having.as_ref().map(|e| lower_expr(e, true)).transpose()?;
    let group_by = match group_by {
        sp::GroupByExpr::Expressions(exprs, modifiers) => {
            reject(
                !modifiers.is_empty(),
                "GROUP BY modifier (ROLLUP, CUBE, ...)",
            )?;
            exprs
                .iter()
                .map(|e| lower_expr(e, false))
                .collect::<Result<Vec<_>>>()?
        }
        sp::GroupByExpr::All(_) => return unsupported("GROUP BY ALL"),
    };
    let (limit, offset) = limit_and_offset(limit_clause)?;
    Ok(ast::Select {
        distinct,
        projection,
        from,
        filter,
        group_by,
        having,
        order_by: order_by_items(order_by)?,
        offset,
        limit,
    })
}

fn select_item(item: &sp::SelectItem) -> Result<ast::SelectItem> {
    match item {
        sp::SelectItem::UnnamedExpr(e) => Ok(ast::SelectItem::Expr {
            expr: lower_expr(e, true)?,
            alias: None,
        }),
        sp::SelectItem::ExprWithAlias { expr, alias } => Ok(ast::SelectItem::Expr {
            expr: lower_expr(expr, true)?,
            alias: Some(alias_name(alias)?),
        }),
        sp::SelectItem::ExprWithAliases { .. } => unsupported("several aliases on one expression"),
        sp::SelectItem::Wildcard(options) => {
            wildcard_options(options)?;
            Ok(ast::SelectItem::Wildcard)
        }
        sp::SelectItem::QualifiedWildcard(kind, options) => {
            wildcard_options(options)?;
            match kind {
                sp::SelectItemQualifiedWildcardKind::ObjectName(name) => {
                    Ok(ast::SelectItem::QualifiedWildcard(object_name(name)?))
                }
                sp::SelectItemQualifiedWildcardKind::Expr(e) => {
                    unsupported(format!("qualified wildcard on expression `{e}`"))
                }
            }
        }
    }
}

fn wildcard_options(options: &sp::WildcardAdditionalOptions) -> Result<()> {
    let sp::WildcardAdditionalOptions {
        wildcard_token: _,
        opt_ilike,
        opt_exclude,
        opt_except,
        opt_replace,
        opt_rename,
        opt_alias,
    } = options;
    reject(
        opt_ilike.is_some()
            || opt_exclude.is_some()
            || opt_except.is_some()
            || opt_replace.is_some()
            || opt_rename.is_some()
            || opt_alias.is_some(),
        "wildcard modifier (EXCLUDE, REPLACE, RENAME, ...)",
    )
}

fn from_clause(twj: &sp::TableWithJoins) -> Result<ast::FromClause> {
    let sp::TableWithJoins { relation, joins } = twj;
    Ok(ast::FromClause {
        table: table_factor(relation)?,
        joins: joins.iter().map(join).collect::<Result<Vec<_>>>()?,
    })
}

pub(crate) fn join(item: &sp::Join) -> Result<ast::Join> {
    let sp::Join {
        relation,
        global,
        join_operator,
    } = item;
    reject(*global, "GLOBAL JOIN")?;
    let (kind, constraint) = match join_operator {
        sp::JoinOperator::Join(c) | sp::JoinOperator::Inner(c) => (ast::JoinKind::Inner, c),
        sp::JoinOperator::Left(c) | sp::JoinOperator::LeftOuter(c) => (ast::JoinKind::Left, c),
        sp::JoinOperator::Right(_) | sp::JoinOperator::RightOuter(_) => {
            return unsupported("RIGHT JOIN");
        }
        sp::JoinOperator::FullOuter(_) => return unsupported("FULL JOIN"),
        sp::JoinOperator::CrossJoin(_) => return unsupported("CROSS JOIN"),
        sp::JoinOperator::CrossApply | sp::JoinOperator::OuterApply => {
            return unsupported("CROSS APPLY or OUTER APPLY");
        }
        _ => return unsupported("this kind of join (only INNER and LEFT are supported)"),
    };
    let on = match constraint {
        sp::JoinConstraint::On(e) => lower_expr(e, false)?,
        sp::JoinConstraint::Using(_) | sp::JoinConstraint::UsingAlias(_, _) => {
            return unsupported("JOIN ... USING (use JOIN ... ON)");
        }
        sp::JoinConstraint::Natural => return unsupported("NATURAL JOIN"),
        sp::JoinConstraint::None => return unsupported("JOIN without ON"),
    };
    Ok(ast::Join {
        kind,
        table: table_factor(relation)?,
        on,
    })
}

fn table_factor(relation: &sp::TableFactor) -> Result<ast::TableRef> {
    match relation {
        sp::TableFactor::Table {
            name,
            alias,
            args,
            with_hints,
            version,
            with_ordinality,
            partitions,
            json_path,
            sample,
            index_directives,
            inheritance,
        } => {
            reject(args.is_some(), "table function in FROM")?;
            reject(!with_hints.is_empty(), "table hints")?;
            reject(version.is_some(), "table version (time travel)")?;
            reject(*with_ordinality, "WITH ORDINALITY")?;
            reject(!partitions.is_empty(), "PARTITION selection")?;
            reject(json_path.is_some(), "JSON path on a table")?;
            reject(sample.is_some(), "TABLESAMPLE")?;
            reject(!index_directives.is_empty(), "index hints")?;
            reject(inheritance.is_some(), "table inheritance (ONLY)")?;
            let alias = match alias {
                None => None,
                Some(sp::TableAlias {
                    explicit: _,
                    name: alias_name_ident,
                    columns,
                    at,
                }) => {
                    reject(!columns.is_empty(), "column aliases on a table")?;
                    reject(at.is_some(), "table alias AT")?;
                    Some(alias_name(alias_name_ident)?)
                }
            };
            Ok(ast::TableRef {
                name: object_name(name)?,
                alias,
            })
        }
        sp::TableFactor::Derived { .. } => unsupported("subquery in FROM"),
        other => unsupported(format!("table expression `{other}`")),
    }
}

fn order_by_items(order_by: &Option<sp::OrderBy>) -> Result<Vec<ast::OrderByItem>> {
    let Some(order_by) = order_by else {
        return Ok(Vec::new());
    };
    let sp::OrderBy { kind, interpolate } = order_by;
    reject(interpolate.is_some(), "INTERPOLATE")?;
    match kind {
        sp::OrderByKind::All(_) => unsupported("ORDER BY ALL"),
        sp::OrderByKind::Expressions(items) => items
            .iter()
            .map(|item| {
                let sp::OrderByExpr {
                    expr,
                    options,
                    with_fill,
                } = item;
                reject(with_fill.is_some(), "WITH FILL")?;
                let sp::OrderByOptions { sort, nulls_first } = options;
                reject(nulls_first.is_some(), "NULLS FIRST or NULLS LAST")?;
                // sqlparser reads an unquoted `ORDER BY ALL` as a column named `all`. `all` is
                // reserved, so the unquoted form means the shorthand, and a quoted one is a column.
                if let sp::Expr::Identifier(id) = expr
                    && id.quote_style.is_none()
                    && id.value.eq_ignore_ascii_case("all")
                {
                    return unsupported("ORDER BY ALL");
                }
                Ok(ast::OrderByItem {
                    expr: lower_expr(expr, true)?,
                    descending: matches!(sort, Some(sp::OrderBySort::Desc)),
                })
            })
            .collect(),
    }
}

/// Lowers `LIMIT count OFFSET offset`. Either part may be absent, but not both. `OFFSET` may come
/// without `LIMIT`, and the `ROW` or `ROWS` word after it is accepted and ignored.
fn limit_and_offset(
    clause: &Option<sp::LimitClause>,
) -> Result<(Option<ast::Expr>, Option<ast::Expr>)> {
    let Some(clause) = clause else {
        return Ok((None, None));
    };
    match clause {
        sp::LimitClause::LimitOffset {
            limit,
            offset,
            limit_by,
        } => {
            reject(!limit_by.is_empty(), "LIMIT ... BY")?;
            let limit = limit
                .as_ref()
                .map(|count| lower_expr(count, false))
                .transpose()?;
            let offset = offset
                .as_ref()
                .map(|offset| lower_expr(&offset.value, false))
                .transpose()?;
            if limit.is_none() && offset.is_none() {
                return unsupported("LIMIT without a count");
            }
            Ok((limit, offset))
        }
        sp::LimitClause::OffsetCommaLimit { .. } => unsupported("LIMIT offset, count"),
    }
}

// ---------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------

/// Lowers an expression. `aggregates` is false where an aggregate is not allowed (WHERE, ON,
/// GROUP BY, VALUES, SET, CHECK). Parentheses carry no node of their own, so grouping is in the
/// tree shape.
fn lower_expr(expr: &sp::Expr, aggregates: bool) -> Result<ast::Expr> {
    let depth = EXPR_DEPTH.with(|d| {
        let depth = d.get();
        d.set(depth + 1);
        depth
    });
    let _guard = ExprDepthGuard;
    if depth >= MAX_EXPR_NESTING {
        return unsupported(format!(
            "expression nested deeper than {MAX_EXPR_NESTING} levels"
        ));
    }
    lower_expr_node(expr, aggregates)
}

/// The deepest expression the parser lowers. A deeper one is refused before the recursion gets
/// deep. In a debug build each level of lowering takes about 10 KB of stack, so a limit of 256
/// overflowed a 2 MB thread at about 180 levels. Release builds use much less.
const MAX_EXPR_NESTING: usize = 128;

thread_local! {
    /// How many `lower_expr` calls are active on this thread.
    static EXPR_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Leaves one level of expression nesting when it drops, on every return path.
struct ExprDepthGuard;

impl Drop for ExprDepthGuard {
    fn drop(&mut self) {
        EXPR_DEPTH.with(|d| d.set(d.get() - 1));
    }
}

/// Lowers one expression node. Its operands are lowered through `lower_expr`, which counts depth.
fn lower_expr_node(expr: &sp::Expr, aggregates: bool) -> Result<ast::Expr> {
    use sp::Expr as E;
    Ok(match expr {
        E::Identifier(id) => ast::Expr::Column {
            table: None,
            name: ident(id),
        },
        E::CompoundIdentifier(parts) => match parts.as_slice() {
            [table, column] => ast::Expr::Column {
                table: Some(ident(table)),
                name: ident(column),
            },
            _ => {
                let joined = parts
                    .iter()
                    .map(|p| p.value.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                return unsupported(format!("name `{joined}` with more than two parts"));
            }
        },
        E::Value(value) => ast::Expr::Literal(literal(&value.value)?),
        E::UnaryOp { op, expr } => {
            if matches!(op, sp::UnaryOperator::Minus) && is_i64_min_magnitude(expr) {
                return Ok(ast::Expr::Literal(ast::Literal::Integer(i64::MIN)));
            }
            let op = match op {
                sp::UnaryOperator::Not => ast::UnaryOp::Not,
                sp::UnaryOperator::Minus => ast::UnaryOp::Neg,
                sp::UnaryOperator::Plus => ast::UnaryOp::Plus,
                other => return unsupported(format!("operator `{other}`")),
            };
            ast::Expr::Unary {
                op,
                expr: Box::new(lower_expr(expr, aggregates)?),
            }
        }
        E::BinaryOp { left, op, right } => ast::Expr::Binary {
            op: binary_op(op)?,
            left: Box::new(lower_expr(left, aggregates)?),
            right: Box::new(lower_expr(right, aggregates)?),
        },
        E::IsNull(inner) => ast::Expr::IsNull {
            expr: Box::new(lower_expr(inner, aggregates)?),
            negated: false,
        },
        E::IsNotNull(inner) => ast::Expr::IsNull {
            expr: Box::new(lower_expr(inner, aggregates)?),
            negated: true,
        },
        E::Nested(inner) => lower_expr(inner, aggregates)?,
        E::Function(func) => function(func, aggregates)?,
        E::Between {
            expr,
            negated,
            low,
            high,
        } => ast::Expr::Between {
            expr: Box::new(lower_expr(expr, aggregates)?),
            low: Box::new(lower_expr(low, aggregates)?),
            high: Box::new(lower_expr(high, aggregates)?),
            negated: *negated,
        },
        E::In {
            expr,
            target,
            negated,
            global,
        } => {
            reject(*global, "GLOBAL IN")?;
            match target {
                sp::InTarget::List(items) => ast::Expr::In {
                    expr: Box::new(lower_expr(expr, aggregates)?),
                    list: items
                        .iter()
                        .map(|item| lower_expr(item, aggregates))
                        .collect::<Result<Vec<_>>>()?,
                    negated: *negated,
                },
                _ => return unsupported("IN with a subquery, UNNEST or a table name"),
            }
        }
        E::Case {
            operand,
            conditions,
            else_result,
            ..
        } => ast::Expr::Case {
            operand: operand
                .as_ref()
                .map(|e| lower_expr(e, aggregates).map(Box::new))
                .transpose()?,
            branches: conditions
                .iter()
                .map(|when| {
                    Ok(ast::CaseWhen {
                        condition: lower_expr(&when.condition, aggregates)?,
                        result: lower_expr(&when.result, aggregates)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            else_result: else_result
                .as_ref()
                .map(|e| lower_expr(e, aggregates).map(Box::new))
                .transpose()?,
        },
        E::Cast {
            kind,
            expr,
            data_type,
            format,
        } => {
            match kind {
                sp::CastKind::Cast => {}
                sp::CastKind::TryCast => return unsupported("TRY_CAST"),
                sp::CastKind::SafeCast => return unsupported("SAFE_CAST"),
                sp::CastKind::DoubleColon => return unsupported("the :: cast operator"),
            }
            reject(format.is_some(), "CAST with FORMAT")?;
            ast::Expr::Cast {
                expr: Box::new(lower_expr(expr, aggregates)?),
                data_type: cast_target(data_type_of(data_type)?)?,
            }
        }
        E::TypedString(typed) => typed_string(typed)?,
        E::Subquery(_) | E::Exists { .. } => return unsupported("subquery expression"),
        other => return unsupported(format!("expression `{other}`")),
    })
}

/// Lowers a typed string literal. Only `TIMESTAMP '...'` is in the subset. Its text is checked
/// here, so a bad literal fails at parse time, and it lowers to `CAST('...' AS TIMESTAMP)`.
fn typed_string(typed: &sp::TypedString) -> Result<ast::Expr> {
    reject(typed.uses_odbc_syntax, "ODBC literal syntax")?;
    let text = match (&typed.data_type, &typed.value.value) {
        (
            sp::DataType::Timestamp(
                None,
                sp::TimezoneInfo::None | sp::TimezoneInfo::WithoutTimeZone,
            ),
            sp::Value::SingleQuotedString(text),
        ) => text,
        (data_type, _) => return unsupported(format!("typed literal `{data_type} '...'`")),
    };
    if parse_timestamp(text).is_none() {
        return Err(Error::InvalidLiteral(format!(
            "TIMESTAMP {text:?} is not a timestamp in the form YYYY-MM-DD [HH:MM:SS[.ffffff]]"
        )));
    }
    Ok(ast::Expr::Cast {
        expr: Box::new(ast::Expr::Literal(ast::Literal::Text(text.clone()))),
        data_type: ast::DataType::Timestamp,
    })
}

/// Whether `expr` is the literal `9223372036854775808`. Its positive form overflows `i64`, so
/// only a unary minus over it can give `i64::MIN`.
fn is_i64_min_magnitude(expr: &sp::Expr) -> bool {
    matches!(
        expr,
        sp::Expr::Value(sp::ValueWithSpan {
            value: sp::Value::Number(text, _),
            ..
        }) if text == "9223372036854775808"
    )
}

fn binary_op(op: &sp::BinaryOperator) -> Result<ast::BinaryOp> {
    use sp::BinaryOperator as B;
    Ok(match op {
        B::Eq => ast::BinaryOp::Eq,
        B::NotEq => ast::BinaryOp::NotEq,
        B::Lt => ast::BinaryOp::Lt,
        B::LtEq => ast::BinaryOp::LtEq,
        B::Gt => ast::BinaryOp::Gt,
        B::GtEq => ast::BinaryOp::GtEq,
        B::And => ast::BinaryOp::And,
        B::Or => ast::BinaryOp::Or,
        B::Plus => ast::BinaryOp::Add,
        B::Minus => ast::BinaryOp::Sub,
        B::Multiply => ast::BinaryOp::Mul,
        B::Divide => ast::BinaryOp::Div,
        B::Modulo => ast::BinaryOp::Mod,
        other => return unsupported(format!("operator `{other}`")),
    })
}

fn function(func: &sp::Function, aggregates: bool) -> Result<ast::Expr> {
    let sp::Function {
        name,
        uses_odbc_syntax,
        parameters,
        args,
        within_group,
        filter,
        null_treatment,
        over,
    } = func;
    if over.is_some() {
        return unsupported(format!("window function `{name}` (OVER clause)"));
    }
    reject(*uses_odbc_syntax, "ODBC function syntax")?;
    reject(
        !matches!(parameters, sp::FunctionArguments::None),
        "function parameters",
    )?;
    reject(!within_group.is_empty(), "WITHIN GROUP")?;
    reject(filter.is_some(), "FILTER clause")?;
    reject(null_treatment.is_some(), "IGNORE NULLS or RESPECT NULLS")?;

    let aggregate = aggregate_function(name)?;
    if !aggregates {
        return unsupported(format!(
            "aggregate `{name}` outside a SELECT list or ORDER BY"
        ));
    }
    let list = match args {
        sp::FunctionArguments::List(list) => list,
        sp::FunctionArguments::Subquery(_) => {
            return unsupported("subquery as a function argument");
        }
        sp::FunctionArguments::None => {
            return unsupported(format!("`{name}` without an argument list"));
        }
    };
    let sp::FunctionArgumentList {
        duplicate_treatment,
        args: arguments,
        clauses,
    } = list;
    reject(
        !clauses.is_empty(),
        "clause inside an aggregate call (ORDER BY, LIMIT, ...)",
    )?;
    let distinct = matches!(duplicate_treatment, Some(sp::DuplicateTreatment::Distinct));
    let arg = match arguments.as_slice() {
        [sp::FunctionArg::Unnamed(sp::FunctionArgExpr::Wildcard)]
            if aggregate == ast::AggregateFunc::Count =>
        {
            reject(distinct, "COUNT(DISTINCT *)")?;
            None
        }
        [sp::FunctionArg::Unnamed(sp::FunctionArgExpr::Wildcard)] => {
            return unsupported(format!("`{name}(*)`; only COUNT takes *"));
        }
        [sp::FunctionArg::Unnamed(sp::FunctionArgExpr::Expr(e))] => {
            Some(Box::new(lower_expr(e, false)?))
        }
        [] => return unsupported(format!("`{name}()` with no argument")),
        _ => {
            return unsupported(format!(
                "`{name}` with more than one argument, or with a named argument"
            ));
        }
    };
    Ok(ast::Expr::Aggregate {
        func: aggregate,
        arg,
        distinct,
    })
}

fn aggregate_function(name: &sp::ObjectName) -> Result<ast::AggregateFunc> {
    let upper = match name.0.as_slice() {
        [sp::ObjectNamePart::Identifier(id)] => id.value.to_ascii_uppercase(),
        _ => return unsupported(format!("function `{name}`")),
    };
    match upper.as_str() {
        "COUNT" => Ok(ast::AggregateFunc::Count),
        "SUM" => Ok(ast::AggregateFunc::Sum),
        "AVG" => Ok(ast::AggregateFunc::Avg),
        "MIN" => Ok(ast::AggregateFunc::Min),
        "MAX" => Ok(ast::AggregateFunc::Max),
        _ => unsupported(format!(
            "function `{name}`; v1 supports only the aggregates COUNT, SUM, AVG, MIN and MAX"
        )),
    }
}

fn literal(value: &sp::Value) -> Result<ast::Literal> {
    use sp::Value as V;
    Ok(match value {
        V::Number(text, _) => number(text)?,
        V::SingleQuotedString(text) => ast::Literal::Text(text.clone()),
        V::HexStringLiteral(hex) => ast::Literal::Blob(decode_hex(hex)?),
        V::Boolean(b) => ast::Literal::Boolean(*b),
        V::Null => ast::Literal::Null,
        other => return unsupported(format!("literal `{other}`")),
    })
}

pub(crate) fn number(text: &str) -> Result<ast::Literal> {
    if text.contains(['.', 'e', 'E']) {
        let value: f64 = text
            .parse()
            .map_err(|_| Error::InvalidLiteral(format!("`{text}` is not a number")))?;
        if value.is_finite() {
            Ok(ast::Literal::Real(value))
        } else {
            Err(Error::InvalidLiteral(format!(
                "`{text}` is out of range for REAL"
            )))
        }
    } else {
        text.parse::<i64>()
            .map(ast::Literal::Integer)
            .map_err(|_| Error::InvalidLiteral(format!("`{text}` is out of range for INTEGER")))
    }
}

fn decode_hex(hex: &str) -> Result<Vec<u8>> {
    let digits = hex.as_bytes();
    if !digits.len().is_multiple_of(2) {
        return Err(Error::InvalidLiteral(format!(
            "blob literal X'{hex}' has an odd number of digits"
        )));
    }
    let (pairs, _) = digits.as_chunks::<2>();
    pairs
        .iter()
        .map(|pair| match (hex_digit(pair[0]), hex_digit(pair[1])) {
            (Some(high), Some(low)) => Ok((high << 4) | low),
            _ => Err(Error::InvalidLiteral(format!(
                "blob literal X'{hex}' is not hexadecimal"
            ))),
        })
        .collect()
}

fn hex_digit(byte: u8) -> Option<u8> {
    (byte as char)
        .to_digit(16)
        .and_then(|d| u8::try_from(d).ok())
}
