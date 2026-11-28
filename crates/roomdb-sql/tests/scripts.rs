//! Representative scripts. Each is parsed as a whole, and every statement's AST shape is checked.
//! The property tests at the end check that arbitrary input never panics.

mod common;

use common::{bin, col, int, parse_ok, qcol, text};
use proptest::prelude::*;
use roomdb_sql::ast::{
    AggregateFunc, BinaryOp, Constraint, DataType, Expr, IsolationLevel, JoinKind, Literal,
    OrderByItem, SelectItem, Statement, UnaryOp,
};

#[test]
fn script_schema_lowers_every_statement_in_order() {
    let statements = parse_ok(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, created TIMESTAMP);
         CREATE TABLE orders (
             id INTEGER PRIMARY KEY,
             user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
             total REAL CHECK (total >= 0),
             paid BOOLEAN,
             note BLOB
         );
         CREATE INDEX orders_user ON orders (user_id);
         DROP INDEX IF EXISTS old_idx;
         DROP TABLE IF EXISTS scratch;",
    );
    assert_eq!(statements.len(), 5);

    let Statement::CreateTable(users) = &statements[0] else {
        panic!("statement 0 should be CREATE TABLE");
    };
    assert_eq!(users.name, "users");
    assert_eq!(users.columns[2].data_type, DataType::Timestamp);
    assert_eq!(
        users.constraints,
        vec![
            Constraint::PrimaryKey {
                name: None,
                columns: vec!["id".into()],
            },
            Constraint::NotNull {
                name: None,
                column: "email".into(),
            },
            Constraint::Unique {
                name: None,
                columns: vec!["email".into()],
            },
        ]
    );

    let Statement::CreateTable(orders) = &statements[1] else {
        panic!("statement 1 should be CREATE TABLE");
    };
    assert_eq!(orders.columns.len(), 5);
    assert!(orders.constraints.iter().any(|c| matches!(
        c,
        Constraint::Check { expr, .. } if *expr == bin(BinaryOp::GtEq, col("total"), int(0))
    )));
    assert!(orders.constraints.iter().any(|c| matches!(
        c,
        Constraint::ForeignKey(fk) if fk.ref_table == "users"
            && fk.on_delete == roomdb_sql::ast::ReferentialAction::Cascade
    )));

    assert!(matches!(&statements[2], Statement::CreateIndex(i) if i.table == "orders"));
    assert!(matches!(&statements[3], Statement::DropIndex(i) if i.if_exists));
    assert!(
        matches!(&statements[4], Statement::DropTable(t) if t.if_exists && t.name == "scratch")
    );
}

#[test]
fn script_transaction_with_savepoint_lowers_in_order() {
    let statements = parse_ok(
        "BEGIN ISOLATION LEVEL SERIALIZABLE;
         INSERT INTO users (id, email) VALUES (1, 'a@example.test'), (2, 'b@example.test');
         SAVEPOINT before_update;
         UPDATE users SET email = 'c@example.test' WHERE id = 2;
         ROLLBACK TO SAVEPOINT before_update;
         RELEASE SAVEPOINT before_update;
         DELETE FROM users WHERE id = 1 AND NOT email IS NULL;
         COMMIT;",
    );
    assert_eq!(statements.len(), 8);
    assert_eq!(
        statements[0],
        Statement::Begin {
            isolation: Some(IsolationLevel::Serializable),
        }
    );
    let Statement::Insert(insert) = &statements[1] else {
        panic!("statement 1 should be INSERT");
    };
    assert_eq!(insert.rows.len(), 2);
    assert_eq!(insert.rows[1][1], text("b@example.test"));
    assert_eq!(
        statements[2],
        Statement::Savepoint {
            name: "before_update".into(),
        }
    );
    assert!(matches!(&statements[3], Statement::Update(u) if u.table == "users"));
    assert_eq!(
        statements[4],
        Statement::Rollback {
            savepoint: Some("before_update".into()),
        }
    );
    assert_eq!(
        statements[5],
        Statement::ReleaseSavepoint {
            name: "before_update".into(),
        }
    );
    let Statement::Delete(delete) = &statements[6] else {
        panic!("statement 6 should be DELETE");
    };
    assert_eq!(
        delete.filter,
        Some(bin(
            BinaryOp::And,
            bin(BinaryOp::Eq, col("id"), int(1)),
            Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(Expr::IsNull {
                    expr: Box::new(col("email")),
                    negated: false,
                }),
            },
        ))
    );
    assert_eq!(statements[7], Statement::Commit);
}

#[test]
fn script_report_query_lowers_every_clause() {
    let statements = parse_ok(
        "SELECT d.name, COUNT(*) AS staff, AVG(e.salary)
         FROM dept d LEFT JOIN emp e ON e.dept_id = d.id
         WHERE d.active = TRUE
         GROUP BY d.name
         ORDER BY staff DESC, d.name
         LIMIT 20;",
    );
    let Statement::Select(select) = &statements[0] else {
        panic!("expected SELECT");
    };
    assert_eq!(
        select.projection,
        vec![
            SelectItem::Expr {
                expr: qcol("d", "name"),
                alias: None,
            },
            SelectItem::Expr {
                expr: Expr::Aggregate {
                    func: AggregateFunc::Count,
                    arg: None,
                    distinct: false,
                },
                alias: Some("staff".into()),
            },
            SelectItem::Expr {
                expr: Expr::Aggregate {
                    func: AggregateFunc::Avg,
                    arg: Some(Box::new(qcol("e", "salary"))),
                    distinct: false,
                },
                alias: None,
            },
        ]
    );
    let from = select.from.as_ref().expect("FROM clause");
    assert_eq!(from.table.alias.as_deref(), Some("d"));
    assert_eq!(from.joins.len(), 1);
    assert_eq!(from.joins[0].kind, JoinKind::Left);
    assert_eq!(
        select.filter,
        Some(bin(
            BinaryOp::Eq,
            qcol("d", "active"),
            Expr::Literal(Literal::Boolean(true)),
        ))
    );
    assert_eq!(select.group_by, vec![qcol("d", "name")]);
    assert_eq!(
        select.order_by,
        vec![
            OrderByItem {
                expr: col("staff"),
                descending: true,
            },
            OrderByItem {
                expr: qcol("d", "name"),
                descending: false,
            },
        ]
    );
    assert_eq!(select.limit, Some(int(20)));
}

#[test]
fn script_update_with_text_and_arithmetic_lowers() {
    let statements = parse_ok("UPDATE accounts SET balance = balance - 5 WHERE name = 'ann';");
    let Statement::Update(update) = &statements[0] else {
        panic!("expected UPDATE");
    };
    assert_eq!(update.assignments.len(), 1);
    assert_eq!(update.assignments[0].column, "balance");
    assert_eq!(
        update.assignments[0].value,
        bin(BinaryOp::Sub, col("balance"), int(5))
    );
    assert_eq!(
        update.filter,
        Some(bin(BinaryOp::Eq, col("name"), text("ann")))
    );
}

#[test]
fn script_projection_without_from_and_with_literals() {
    let statements = parse_ok("SELECT 1, NULL, TRUE;");
    let Statement::Select(select) = &statements[0] else {
        panic!("expected SELECT");
    };
    assert_eq!(select.from, None);
    assert_eq!(
        select.projection,
        vec![
            SelectItem::Expr {
                expr: int(1),
                alias: None,
            },
            SelectItem::Expr {
                expr: Expr::Literal(Literal::Null),
                alias: None,
            },
            SelectItem::Expr {
                expr: Expr::Literal(Literal::Boolean(true)),
                alias: None,
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// Property tests: no input panics. Case counts are modest.
// ---------------------------------------------------------------------------

const TOKENS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "JOIN",
    "ON",
    "LEFT",
    "GROUP",
    "BY",
    "ORDER",
    "LIMIT",
    "CREATE",
    "TABLE",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "(",
    ")",
    ",",
    "*",
    "=",
    "<",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "COUNT",
    "SUM",
    "x",
    "t",
    "1",
    "2.5",
    "'s'",
    "X'00'",
    "PRIMARY",
    "KEY",
    "REFERENCES",
    "CHECK",
    "BEGIN",
    "COMMIT",
    "+",
    "-",
    "/",
    ";",
    "AS",
    "OVER",
    "UNIQUE",
    "INTEGER",
    "TEXT",
    "DISTINCT",
    "HAVING",
    "UNION",
    "VIEW",
    "ALTER",
    "ON CONFLICT",
    "SAVEPOINT",
    "ROLLBACK",
    "TO",
    "ISOLATION",
    "LEVEL",
    "SNAPSHOT",
    ".",
    "\"q\"",
];

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn arbitrary_text_never_panics(text in ".*") {
        let _ = roomdb_sql::parse(&text);
    }

    #[test]
    fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
        let text = String::from_utf8_lossy(&bytes);
        let _ = roomdb_sql::parse(&text);
    }

    #[test]
    fn token_soup_never_panics(tokens in proptest::collection::vec(proptest::sample::select(TOKENS.to_vec()), 0..40)) {
        let text = tokens.join(" ");
        let _ = roomdb_sql::parse(&text);
    }
}
