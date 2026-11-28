//! One test per statement class in the v1 subset. Each asserts on the RoomDB AST.

mod common;

use common::{bin, col, int, one, qcol, select, text};
use roomdb_sql::ast::{
    Assignment, BinaryOp, ColumnDef, CreateIndex, CreateTable, DataType, Delete, DropIndex,
    DropTable, Expr, FromClause, Insert, IsolationLevel, Join, JoinKind, Literal, OrderByItem,
    SelectItem, Statement, TableRef, Update,
};

#[test]
fn create_table_lowers_columns_in_order() {
    assert_eq!(
        one("CREATE TABLE users (id INTEGER, name TEXT)"),
        Statement::CreateTable(CreateTable {
            if_not_exists: false,
            name: "users".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    data_type: DataType::Integer,
                    default: None,
                },
                ColumnDef {
                    name: "name".into(),
                    data_type: DataType::Text,
                    default: None,
                },
            ],
            constraints: vec![],
        })
    );
}

#[test]
fn create_table_if_not_exists_is_kept() {
    let Statement::CreateTable(table) = one("CREATE TABLE IF NOT EXISTS t (a INTEGER)") else {
        panic!("expected CREATE TABLE");
    };
    assert!(table.if_not_exists);
}

#[test]
fn drop_table_with_and_without_if_exists() {
    assert_eq!(
        one("DROP TABLE users"),
        Statement::DropTable(DropTable {
            if_exists: false,
            name: "users".into(),
        })
    );
    assert_eq!(
        one("DROP TABLE IF EXISTS users"),
        Statement::DropTable(DropTable {
            if_exists: true,
            name: "users".into(),
        })
    );
}

#[test]
fn create_unique_index_names_table_and_columns() {
    assert_eq!(
        one("CREATE UNIQUE INDEX users_name ON users (name)"),
        Statement::CreateIndex(CreateIndex {
            if_not_exists: false,
            unique: true,
            name: "users_name".into(),
            table: "users".into(),
            columns: vec!["name".into()],
        })
    );
}

#[test]
fn create_index_keeps_column_order_and_allows_several_columns() {
    let Statement::CreateIndex(index) = one("CREATE INDEX i ON t (b, a)") else {
        panic!("expected CREATE INDEX");
    };
    assert!(!index.unique);
    assert_eq!(index.columns, vec!["b".to_owned(), "a".to_owned()]);
}

#[test]
fn drop_index_with_and_without_if_exists() {
    assert_eq!(
        one("DROP INDEX users_name"),
        Statement::DropIndex(DropIndex {
            if_exists: false,
            name: "users_name".into(),
        })
    );
    assert_eq!(
        one("DROP INDEX IF EXISTS users_name"),
        Statement::DropIndex(DropIndex {
            if_exists: true,
            name: "users_name".into(),
        })
    );
}

#[test]
fn insert_values_with_column_list_and_several_rows() {
    assert_eq!(
        one("INSERT INTO users (id, name) VALUES (1, 'ann'), (2, NULL)"),
        Statement::Insert(Insert {
            table: "users".into(),
            columns: vec!["id".into(), "name".into()],
            rows: vec![
                vec![Expr::Literal(Literal::Integer(1)), text("ann")],
                vec![
                    Expr::Literal(Literal::Integer(2)),
                    Expr::Literal(Literal::Null),
                ],
            ],
        })
    );
}

#[test]
fn insert_without_column_list_leaves_columns_empty() {
    let Statement::Insert(insert) = one("INSERT INTO t VALUES (1, 2)") else {
        panic!("expected INSERT");
    };
    assert!(insert.columns.is_empty());
    assert_eq!(insert.rows.len(), 1);
    assert_eq!(insert.rows[0].len(), 2);
}

#[test]
fn update_lowers_assignments_in_order_and_the_filter() {
    assert_eq!(
        one("UPDATE users SET name = 'bo', age = age + 1 WHERE id = 2"),
        Statement::Update(Update {
            table: "users".into(),
            assignments: vec![
                Assignment {
                    column: "name".into(),
                    value: text("bo"),
                },
                Assignment {
                    column: "age".into(),
                    value: bin(
                        BinaryOp::Add,
                        col("age"),
                        Expr::Literal(Literal::Integer(1))
                    ),
                },
            ],
            filter: Some(bin(
                BinaryOp::Eq,
                col("id"),
                Expr::Literal(Literal::Integer(2))
            )),
        })
    );
}

#[test]
fn update_without_where_has_no_filter() {
    let Statement::Update(update) = one("UPDATE t SET a = 1") else {
        panic!("expected UPDATE");
    };
    assert_eq!(update.filter, None);
}

#[test]
fn delete_with_where() {
    assert_eq!(
        one("DELETE FROM users WHERE id = 2"),
        Statement::Delete(Delete {
            table: "users".into(),
            filter: Some(bin(
                BinaryOp::Eq,
                col("id"),
                Expr::Literal(Literal::Integer(2))
            )),
        })
    );
}

#[test]
fn delete_without_where_deletes_all_rows_in_the_ast() {
    assert_eq!(
        one("DELETE FROM users"),
        Statement::Delete(Delete {
            table: "users".into(),
            filter: None,
        })
    );
}

#[test]
fn select_with_where_group_order_and_limit() {
    let select = select(
        "SELECT dept, COUNT(*) FROM emp WHERE salary > 10 GROUP BY dept \
         ORDER BY dept DESC LIMIT 5",
    );
    assert_eq!(
        select.from,
        Some(FromClause {
            table: TableRef {
                name: "emp".into(),
                alias: None,
            },
            joins: vec![],
        })
    );
    assert_eq!(
        select.filter,
        Some(bin(
            BinaryOp::Gt,
            col("salary"),
            Expr::Literal(Literal::Integer(10))
        ))
    );
    assert_eq!(select.group_by, vec![col("dept")]);
    assert_eq!(
        select.order_by,
        vec![OrderByItem {
            expr: col("dept"),
            descending: true,
        }]
    );
    assert_eq!(select.limit, Some(int(5)));
}

#[test]
fn select_projection_keeps_aliases_and_order() {
    let select = select("SELECT id, name AS n, 1 + 2 FROM users");
    assert_eq!(
        select.projection,
        vec![
            SelectItem::Expr {
                expr: col("id"),
                alias: None,
            },
            SelectItem::Expr {
                expr: col("name"),
                alias: Some("n".into()),
            },
            SelectItem::Expr {
                expr: bin(
                    BinaryOp::Add,
                    Expr::Literal(Literal::Integer(1)),
                    Expr::Literal(Literal::Integer(2)),
                ),
                alias: None,
            },
        ]
    );
}

#[test]
fn select_wildcards_and_table_alias() {
    let select = select("SELECT *, u.* FROM users u");
    assert_eq!(
        select.projection,
        vec![
            SelectItem::Wildcard,
            SelectItem::QualifiedWildcard("u".into()),
        ]
    );
    assert_eq!(
        select.from.map(|f| f.table),
        Some(TableRef {
            name: "users".into(),
            alias: Some("u".into()),
        })
    );
}

#[test]
fn select_without_from_has_no_from_clause() {
    let select = select("SELECT 1");
    assert_eq!(select.from, None);
    assert!(select.projection.len() == 1);
}

#[test]
fn select_joins_are_kept_in_order() {
    let select = select(
        "SELECT u.name FROM users u JOIN orders o ON o.user_id = u.id \
         LEFT JOIN items i ON i.order_id = o.id",
    );
    let from = select.from.expect("FROM clause");
    assert_eq!(from.joins.len(), 2);
    assert_eq!(from.joins[0].kind, JoinKind::Inner);
    assert_eq!(from.joins[1].kind, JoinKind::Left);
    assert_eq!(from.joins[1].table.name, "items");
}

#[test]
fn begin_with_and_without_isolation_level() {
    assert_eq!(one("BEGIN"), Statement::Begin { isolation: None });
    assert_eq!(
        one("BEGIN ISOLATION LEVEL SNAPSHOT"),
        Statement::Begin {
            isolation: Some(IsolationLevel::Snapshot),
        }
    );
}

#[test]
fn start_transaction_is_begin() {
    assert_eq!(
        one("START TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
        Statement::Begin {
            isolation: Some(IsolationLevel::Serializable),
        }
    );
}

#[test]
fn commit_and_rollback() {
    assert_eq!(one("COMMIT"), Statement::Commit);
    assert_eq!(one("ROLLBACK"), Statement::Rollback { savepoint: None });
}

#[test]
fn savepoint_rollback_to_and_release() {
    assert_eq!(
        one("SAVEPOINT s1"),
        Statement::Savepoint { name: "s1".into() }
    );
    assert_eq!(
        one("ROLLBACK TO SAVEPOINT s1"),
        Statement::Rollback {
            savepoint: Some("s1".into()),
        }
    );
    assert_eq!(
        one("RELEASE SAVEPOINT s1"),
        Statement::ReleaseSavepoint { name: "s1".into() }
    );
}

#[test]
fn set_transaction_isolation_level() {
    assert_eq!(
        one("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
        Statement::SetTransaction {
            isolation: IsolationLevel::Serializable,
        }
    );
    assert_eq!(
        one("SET TRANSACTION ISOLATION LEVEL READ COMMITTED"),
        Statement::SetTransaction {
            isolation: IsolationLevel::ReadCommitted,
        }
    );
}

#[test]
fn identifiers_fold_unquoted_and_keep_quoted_case() {
    assert_eq!(
        one("CREATE TABLE Users (Id INTEGER)"),
        Statement::CreateTable(CreateTable {
            if_not_exists: false,
            name: "users".into(),
            columns: vec![ColumnDef {
                name: "id".into(),
                data_type: DataType::Integer,
                default: None,
            }],
            constraints: vec![],
        })
    );
    let Statement::CreateTable(table) = one("CREATE TABLE \"Users\" (\"Id\" INTEGER)") else {
        panic!("expected CREATE TABLE");
    };
    assert_eq!(table.name, "Users");
    assert_eq!(table.columns[0].name, "Id");
}

#[test]
fn qualified_column_reference_keeps_its_table() {
    let select = select("SELECT t.a FROM t");
    assert_eq!(
        select.projection,
        vec![SelectItem::Expr {
            expr: qcol("t", "a"),
            alias: None,
        }]
    );
}

#[test]
fn join_ast_carries_its_on_condition() {
    let select = select("SELECT 1 FROM a JOIN b ON b.x = a.x");
    let from = select.from.expect("FROM clause");
    assert_eq!(
        from.joins,
        vec![Join {
            kind: JoinKind::Inner,
            table: TableRef {
                name: "b".into(),
                alias: None,
            },
            on: bin(BinaryOp::Eq, qcol("b", "x"), qcol("a", "x")),
        }]
    );
}
