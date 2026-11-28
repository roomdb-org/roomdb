//! A fuzz-style test of parsing and binding that runs on stable in `cargo test`.
//!
//! Inputs come from four generators: arbitrary strings, sequences drawn from a token vocabulary,
//! valid statements mutated by inserting, deleting, replacing or swapping tokens and characters,
//! and deeply nested expressions and queries. Each input is parsed, and every statement that
//! parses is bound against a fixed catalog. The only property is that nothing panics: errors are
//! the expected result for most inputs. A panic fails the case, and proptest shrinks it.
//!
//! The libFuzzer targets in `fuzz/` run the same body for longer. This test is the part that runs
//! on every `cargo test`.

use proptest::prelude::*;
use roomdb_sql::ast::DataType;
use roomdb_sql::{Column, InMemoryCatalog, Index, Table, bind, parse};

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

fn column(name: &str, data_type: DataType, nullable: bool, primary_key: bool) -> Column {
    Column {
        name: name.to_owned(),
        data_type,
        nullable,
        primary_key,
        default: None,
    }
}

/// `users`, `orders`, `tags` and `events`, with a plain index, a unique index, and a composite
/// index. The `Catalog` trait has no foreign key accessor, so foreign keys are bound only from
/// `CREATE TABLE ... REFERENCES` statements in the seed list, against these parents. The same
/// catalog is built in `fuzz/fuzz_targets/bind.rs`.
fn catalog() -> InMemoryCatalog {
    let mut catalog = InMemoryCatalog::new();
    catalog.add_table(Table {
        name: "users".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("name", DataType::Text, true, false),
            column("age", DataType::Integer, true, false),
            column("active", DataType::Boolean, true, false),
            column("score", DataType::Real, true, false),
        ],
    });
    catalog.add_table(Table {
        name: "orders".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("user_id", DataType::Integer, true, false),
            column("amount", DataType::Integer, true, false),
            column("note", DataType::Text, true, false),
        ],
    });
    catalog.add_table(Table {
        name: "tags".to_owned(),
        columns: vec![column("label", DataType::Text, true, false)],
    });
    catalog.add_table(Table {
        name: "events".to_owned(),
        columns: vec![
            column("id", DataType::Integer, false, true),
            column("at", DataType::Timestamp, true, false),
            column("payload", DataType::Blob, true, false),
        ],
    });
    catalog.add_index(Index {
        name: "users_name".to_owned(),
        table: "users".to_owned(),
        columns: vec!["name".to_owned()],
        unique: false,
    });
    catalog.add_index(Index {
        name: "tags_label".to_owned(),
        table: "tags".to_owned(),
        columns: vec!["label".to_owned()],
        unique: true,
    });
    catalog.add_index(Index {
        name: "orders_user_amount".to_owned(),
        table: "orders".to_owned(),
        columns: vec!["user_id".to_owned(), "amount".to_owned()],
        unique: false,
    });
    catalog
}

/// Valid statements that parse and bind against [`catalog`]. Mutations start from these.
const SEEDS: &[&str] = &[
    "SELECT * FROM users",
    "SELECT id, name AS n FROM users WHERE age > 30 AND active ORDER BY name DESC LIMIT 5",
    "SELECT 1 + 2 * 3 - 4 / 2",
    "SELECT -score, +score FROM users WHERE score IS NOT NULL",
    "SELECT u.name, o.amount FROM users u JOIN orders o ON o.user_id = u.id WHERE o.amount >= 10",
    "SELECT u.name FROM users u LEFT JOIN orders o ON o.user_id = u.id",
    "SELECT user_id, COUNT(*), SUM(amount) FROM orders GROUP BY user_id HAVING COUNT(*) > 1",
    "SELECT DISTINCT name FROM users ORDER BY name LIMIT 3 OFFSET 1",
    "SELECT name FROM users WHERE age IN (1, 2, 3) OR age BETWEEN 10 AND 20",
    "SELECT CASE WHEN age > 18 THEN 'adult' ELSE 'minor' END FROM users",
    "SELECT CAST(age AS TEXT), CAST('1' AS INTEGER) FROM users",
    "SELECT MIN(score), MAX(score), AVG(score) FROM users",
    "INSERT INTO users VALUES (1, 'a', 30, TRUE, 1.5)",
    "INSERT INTO users (name, id) VALUES ('a', 1), (NULL, 2)",
    "INSERT INTO tags VALUES ('x')",
    "UPDATE users SET age = age + 1, name = 'b' WHERE id = 1",
    "DELETE FROM users WHERE age > 1",
    "CREATE TABLE accounts (id INTEGER PRIMARY KEY, owner TEXT NOT NULL, balance REAL)",
    "CREATE TABLE child (id INTEGER PRIMARY KEY, uid INTEGER REFERENCES users(id) ON DELETE CASCADE)",
    "CREATE TABLE nodes (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES nodes(id))",
    "CREATE TABLE t (b TEXT REFERENCES tags(label), c INTEGER CHECK (c > 0), UNIQUE (b, c))",
    "CREATE TABLE IF NOT EXISTS t (a INTEGER, FOREIGN KEY (a) REFERENCES users)",
    "CREATE INDEX users_age ON users (age, name)",
    "CREATE UNIQUE INDEX orders_note ON orders (note)",
    "DROP INDEX users_name",
    "DROP TABLE IF EXISTS tags",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
];

/// Tokens the mutators insert, and the vocabulary for the token generator: keywords,
/// punctuation, names from the catalog, edge-case literals, and non-ASCII text.
const VOCABULARY: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "CREATE",
    "TABLE",
    "INDEX",
    "UNIQUE",
    "DROP",
    "IF",
    "EXISTS",
    "NOT",
    "NULL",
    "AND",
    "OR",
    "IS",
    "IN",
    "BETWEEN",
    "LIKE",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "CAST",
    "AS",
    "JOIN",
    "LEFT",
    "INNER",
    "CROSS",
    "ON",
    "USING",
    "GROUP",
    "BY",
    "HAVING",
    "ORDER",
    "ASC",
    "DESC",
    "LIMIT",
    "OFFSET",
    "ALL",
    "DISTINCT",
    "UNION",
    "WITH",
    "PRIMARY",
    "KEY",
    "REFERENCES",
    "FOREIGN",
    "CHECK",
    "DEFAULT",
    "CASCADE",
    "RESTRICT",
    "INTEGER",
    "REAL",
    "TEXT",
    "BLOB",
    "BOOLEAN",
    "TIMESTAMP",
    "TRUE",
    "FALSE",
    "COUNT",
    "SUM",
    "MIN",
    "MAX",
    "AVG",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "RELEASE",
    "TRANSACTION",
    "users",
    "orders",
    "tags",
    "events",
    "id",
    "name",
    "age",
    "active",
    "score",
    "user_id",
    "amount",
    "note",
    "label",
    "at",
    "payload",
    "users_name",
    "u.id",
    "o.amount",
    "*",
    "(",
    ")",
    ",",
    ";",
    ".",
    "=",
    "<>",
    "!=",
    "<",
    "<=",
    ">",
    ">=",
    "+",
    "-",
    "/",
    "%",
    "||",
    "::",
    "?",
    "$1",
    "0",
    "1",
    "-1",
    "1.5",
    "1e999",
    "-1e999",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775808",
    "99999999999999999999999999",
    "0x1F",
    "1abc",
    "'x'",
    "''",
    "'",
    "\"",
    "\"\"",
    "\"Quoted\"",
    "X'00ff'",
    "x'zz'",
    "'é'",
    "é",
    "\u{1F600}",
    "--",
    "/*",
    "*/",
    "\n",
];

/// Cases per property: 512, or `PROPTEST_CASES` when it is set, for a longer run.
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(512)
}

/// Parses `sql` and binds every statement that parses. Results are discarded; only a panic
/// matters.
fn parse_and_bind(sql: &str, catalog: &InMemoryCatalog) {
    if let Ok(statements) = parse(sql) {
        for statement in &statements {
            let _ = bind(statement, catalog);
        }
    }
}

// ---------------------------------------------------------------------------
// Generators
// ---------------------------------------------------------------------------

/// A token from [`VOCABULARY`].
fn token() -> impl Strategy<Value = &'static str> {
    prop::sample::select(VOCABULARY)
}

/// A sequence of vocabulary tokens joined by spaces, or with no separator.
fn token_soup() -> impl Strategy<Value = String> {
    (prop::collection::vec(token(), 0..24), any::<bool>())
        .prop_map(|(tokens, spaced)| tokens.join(if spaced { " " } else { "" }))
}

/// One edit to a statement split into tokens.
#[derive(Debug, Clone)]
enum Edit {
    InsertToken(usize, &'static str),
    DeleteToken(usize),
    ReplaceToken(usize, &'static str),
    SwapTokens(usize, usize),
    InsertChar(usize, char),
    DeleteChar(usize),
}

fn edit() -> impl Strategy<Value = Edit> {
    let index = any::<usize>();
    prop_oneof![
        (index, token()).prop_map(|(i, t)| Edit::InsertToken(i, t)),
        index.prop_map(Edit::DeleteToken),
        (index, token()).prop_map(|(i, t)| Edit::ReplaceToken(i, t)),
        (index, index).prop_map(|(i, j)| Edit::SwapTokens(i, j)),
        (index, any::<char>()).prop_map(|(i, c)| Edit::InsertChar(i, c)),
        index.prop_map(Edit::DeleteChar),
    ]
}

/// Applies `edits` to `seed`. Token edits work on the whitespace-separated words; character edits
/// work on the joined text, at character boundaries.
fn mutate(seed: &str, edits: &[Edit]) -> String {
    let mut tokens: Vec<String> = seed.split_whitespace().map(str::to_owned).collect();
    let mut chars: Option<Vec<char>> = None;
    for edit in edits {
        if let Some(text) = chars.take() {
            let joined: String = text.into_iter().collect();
            tokens = joined.split(' ').map(str::to_owned).collect();
        }
        match *edit {
            Edit::InsertToken(i, t) => tokens.insert(i % (tokens.len() + 1), t.to_owned()),
            Edit::DeleteToken(i) if !tokens.is_empty() => {
                tokens.remove(i % tokens.len());
            }
            Edit::ReplaceToken(i, t) if !tokens.is_empty() => {
                let at = i % tokens.len();
                tokens[at] = t.to_owned();
            }
            Edit::SwapTokens(i, j) if !tokens.is_empty() => {
                let len = tokens.len();
                tokens.swap(i % len, j % len);
            }
            Edit::InsertChar(i, c) => {
                let mut text: Vec<char> = tokens.join(" ").chars().collect();
                text.insert(i % (text.len() + 1), c);
                chars = Some(text);
            }
            Edit::DeleteChar(i) => {
                let mut text: Vec<char> = tokens.join(" ").chars().collect();
                if !text.is_empty() {
                    let at = i % text.len();
                    text.remove(at);
                }
                chars = Some(text);
            }
            _ => {}
        }
    }
    match chars {
        Some(text) => text.into_iter().collect(),
        None => tokens.join(" "),
    }
}

/// A seed from [`SEEDS`] with one to four edits.
fn mutated_seed() -> impl Strategy<Value = String> {
    (
        prop::sample::select(SEEDS),
        prop::collection::vec(edit(), 1..5),
    )
        .prop_map(|(seed, edits)| mutate(seed, &edits))
}

/// How deep the generator nests a FROM-clause shape (a derived table, or parentheses around a
/// table). In a debug build, sqlparser spends about 120 KB of stack per level on this path, so
/// 17 parenthesized tables or 20 derived tables overflow a 2 MB test thread before sqlparser's
/// recursion limit refuses them. A release build refuses them with "nested too deeply"; see
/// `deep_from_nesting_is_refused_in_release`. That overflow is an abort inside sqlparser, not a
/// panic, so it cannot be caught, and the generator stays below it.
const MAX_FROM_NESTING: usize = 10;

/// Deep nesting: parentheses, prefix operators, scalar subqueries, EXISTS, CASE, function calls,
/// long operator chains, and (to [`MAX_FROM_NESTING`]) FROM-clause nesting. sqlparser's
/// recursion limit and the lowering depth limit should refuse the deep ones with an error.
fn deep_nesting() -> impl Strategy<Value = String> {
    (0usize..10, 1usize..300).prop_map(|(shape, depth)| {
        let from_depth = depth % (MAX_FROM_NESTING + 1);
        match shape {
            0 => format!("SELECT {}1{}", "(".repeat(depth), ")".repeat(depth)),
            1 => format!("SELECT {}TRUE", "NOT ".repeat(depth)),
            2 => format!("SELECT {}1", "- ".repeat(depth)),
            3 => format!("SELECT {}1{}", "(SELECT ".repeat(depth), ")".repeat(depth)),
            4 => format!(
                "SELECT 1 WHERE {}TRUE{}",
                "EXISTS (SELECT 1 WHERE ".repeat(depth),
                ")".repeat(depth)
            ),
            5 => format!(
                "SELECT {}1{}",
                "CASE WHEN TRUE THEN ".repeat(depth),
                " END".repeat(depth)
            ),
            6 => format!(
                "SELECT {}age{} FROM users",
                "ABS(".repeat(depth),
                ")".repeat(depth)
            ),
            7 => format!("SELECT 1{}", " + 1".repeat(depth * 4)),
            8 => format!(
                "SELECT * FROM {}users{}",
                "(SELECT * FROM ".repeat(from_depth),
                ") AS s".repeat(from_depth)
            ),
            _ => format!(
                "SELECT * FROM {}users{}",
                "(".repeat(from_depth),
                ")".repeat(from_depth)
            ),
        }
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Every seed parses to one statement that binds, so mutations start from the success path and
/// not only from error paths.
#[test]
fn seeds_parse_and_bind() {
    let catalog = catalog();
    for seed in SEEDS {
        let statements = parse(seed).unwrap_or_else(|e| panic!("`{seed}` should parse: {e}"));
        assert_eq!(statements.len(), 1, "`{seed}` should be one statement");
        if let Err(e) = bind(&statements[0], &catalog) {
            panic!("`{seed}` should bind: {e}");
        }
    }
}

/// The mutator applies each kind of edit.
#[test]
fn mutate_applies_edits() {
    assert_eq!(mutate("a b c", &[Edit::DeleteToken(1)]), "a c");
    assert_eq!(mutate("a b c", &[Edit::SwapTokens(0, 2)]), "c b a");
    assert_eq!(mutate("a b", &[Edit::InsertToken(1, "x")]), "a x b");
    assert_eq!(mutate("a b", &[Edit::ReplaceToken(0, "x")]), "x b");
    assert_eq!(mutate("ab", &[Edit::InsertChar(1, 'é')]), "aéb");
    assert_eq!(
        mutate("ab cd", &[Edit::DeleteChar(2), Edit::DeleteToken(0)]),
        ""
    );
}

/// The two FROM-clause inputs that overflow a debug build's 2 MB stack inside sqlparser are
/// refused with an error in a release build. The test is compiled only without debug
/// assertions, so `cargo test --release` runs it and a plain `cargo test` does not.
#[cfg(not(debug_assertions))]
#[test]
fn deep_from_nesting_is_refused_in_release() {
    let catalog = catalog();
    for depth in [17, 20, 300] {
        let derived = format!(
            "SELECT * FROM {}users{}",
            "(SELECT * FROM ".repeat(depth),
            ") AS s".repeat(depth)
        );
        let parenthesized = format!(
            "SELECT * FROM {}users{}",
            "(".repeat(depth),
            ")".repeat(depth)
        );
        for sql in [derived, parenthesized] {
            assert!(parse(&sql).is_err(), "depth {depth} should be refused");
            parse_and_bind(&sql, &catalog);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(), ..ProptestConfig::default() })]

    /// Arbitrary Unicode text never makes parsing or binding panic.
    #[test]
    fn arbitrary_text_does_not_panic(sql in "\\PC{0,200}") {
        parse_and_bind(&sql, &catalog());
    }

    /// Sequences of SQL tokens never make parsing or binding panic.
    #[test]
    fn token_soup_does_not_panic(sql in token_soup()) {
        parse_and_bind(&sql, &catalog());
    }

    /// Valid statements with a few edits never make parsing or binding panic.
    #[test]
    fn mutated_seeds_do_not_panic(sql in mutated_seed()) {
        parse_and_bind(&sql, &catalog());
    }

    /// Deeply nested input is refused with an error, not a panic or a stack overflow.
    #[test]
    fn deep_nesting_does_not_panic(sql in deep_nesting()) {
        parse_and_bind(&sql, &catalog());
    }
}
