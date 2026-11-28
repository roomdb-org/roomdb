//! Every constraint kind, at column level and table level, and every type name.

mod common;

use common::{bin, col, error, int, one};
use roomdb_sql::ast::{
    BinaryOp, ColumnDef, Constraint, CreateTable, DataType, Expr, ForeignKey, Literal,
    ReferentialAction, Statement,
};

fn table(sql: &str) -> CreateTable {
    match one(sql) {
        Statement::CreateTable(table) => table,
        other => panic!("`{sql}` should be CREATE TABLE, got {other:?}"),
    }
}

fn constraints(sql: &str) -> Vec<Constraint> {
    table(sql).constraints
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[test]
fn every_type_name_lowers_to_its_data_type() {
    let t =
        table("CREATE TABLE t (a INTEGER, b REAL, c TEXT, d BLOB, e BOOLEAN, f TIMESTAMP, g NULL)");
    let types: Vec<DataType> = t.columns.iter().map(|c| c.data_type).collect();
    assert_eq!(
        types,
        vec![
            DataType::Integer,
            DataType::Real,
            DataType::Text,
            DataType::Blob,
            DataType::Boolean,
            DataType::Timestamp,
            DataType::Null,
        ]
    );
}

#[test]
fn type_names_are_case_insensitive() {
    let t = table("CREATE TABLE t (a integer, b Text, c null)");
    assert_eq!(t.columns[0].data_type, DataType::Integer);
    assert_eq!(t.columns[1].data_type, DataType::Text);
    assert_eq!(t.columns[2].data_type, DataType::Null);
}

#[test]
fn null_type_column_has_no_constraint() {
    let t = table("CREATE TABLE t (a NULL)");
    assert_eq!(
        t.columns,
        vec![ColumnDef {
            name: "a".into(),
            data_type: DataType::Null,
            default: None,
        }]
    );
    assert!(t.constraints.is_empty());
}

// ---------------------------------------------------------------------------
// Column-level constraints
// ---------------------------------------------------------------------------

#[test]
fn column_primary_key() {
    assert_eq!(
        constraints("CREATE TABLE t (id INTEGER PRIMARY KEY)"),
        vec![Constraint::PrimaryKey {
            name: None,
            columns: vec!["id".into()],
        }]
    );
}

#[test]
fn column_unique() {
    assert_eq!(
        constraints("CREATE TABLE t (email TEXT UNIQUE)"),
        vec![Constraint::Unique {
            name: None,
            columns: vec!["email".into()],
        }]
    );
}

#[test]
fn column_not_null() {
    assert_eq!(
        constraints("CREATE TABLE t (name TEXT NOT NULL)"),
        vec![Constraint::NotNull {
            name: None,
            column: "name".into(),
        }]
    );
}

#[test]
fn column_references_with_on_delete_cascade() {
    assert_eq!(
        constraints("CREATE TABLE t (owner INTEGER REFERENCES users (id) ON DELETE CASCADE)"),
        vec![Constraint::ForeignKey(ForeignKey {
            name: None,
            columns: vec!["owner".into()],
            ref_table: "users".into(),
            ref_columns: vec!["id".into()],
            on_delete: ReferentialAction::Cascade,
            on_update: ReferentialAction::NoAction,
        })]
    );
}

#[test]
fn column_check_keeps_its_expression() {
    assert_eq!(
        constraints("CREATE TABLE t (qty INTEGER CHECK (qty > 0))"),
        vec![Constraint::Check {
            name: None,
            expr: bin(BinaryOp::Gt, col("qty"), int(0)),
        }]
    );
}

#[test]
fn named_column_constraint_keeps_its_name() {
    assert_eq!(
        constraints("CREATE TABLE t (id INTEGER CONSTRAINT pk PRIMARY KEY)"),
        vec![Constraint::PrimaryKey {
            name: Some("pk".into()),
            columns: vec!["id".into()],
        }]
    );
}

#[test]
fn explicit_null_column_option_adds_no_constraint() {
    let t = table("CREATE TABLE t (a INTEGER NULL)");
    assert_eq!(t.columns.len(), 1);
    assert!(t.constraints.is_empty());
}

// ---------------------------------------------------------------------------
// Table-level constraints
// ---------------------------------------------------------------------------

#[test]
fn table_primary_key_unique_foreign_key_and_check() {
    let sql = "CREATE TABLE t (a INTEGER, b INTEGER, \
               CONSTRAINT pk PRIMARY KEY (a, b), \
               UNIQUE (b), \
               FOREIGN KEY (a) REFERENCES other (x) ON UPDATE SET NULL, \
               CHECK (a <> b))";
    assert_eq!(
        constraints(sql),
        vec![
            Constraint::PrimaryKey {
                name: Some("pk".into()),
                columns: vec!["a".into(), "b".into()],
            },
            Constraint::Unique {
                name: None,
                columns: vec!["b".into()],
            },
            Constraint::ForeignKey(ForeignKey {
                name: None,
                columns: vec!["a".into()],
                ref_table: "other".into(),
                ref_columns: vec!["x".into()],
                on_delete: ReferentialAction::NoAction,
                on_update: ReferentialAction::SetNull,
            }),
            Constraint::Check {
                name: None,
                expr: bin(BinaryOp::NotEq, col("a"), col("b")),
            },
        ]
    );
}

#[test]
fn named_table_check_and_foreign_key_keep_their_names() {
    let sql = "CREATE TABLE t (a INTEGER, CONSTRAINT fk FOREIGN KEY (a) REFERENCES p (id), \
               CONSTRAINT ck CHECK (a > 0))";
    assert_eq!(
        constraints(sql),
        vec![
            Constraint::ForeignKey(ForeignKey {
                name: Some("fk".into()),
                columns: vec!["a".into()],
                ref_table: "p".into(),
                ref_columns: vec!["id".into()],
                on_delete: ReferentialAction::NoAction,
                on_update: ReferentialAction::NoAction,
            }),
            Constraint::Check {
                name: Some("ck".into()),
                expr: bin(BinaryOp::Gt, col("a"), int(0)),
            },
        ]
    );
}

#[test]
fn column_and_table_primary_key_lower_to_the_same_constraint() {
    assert_eq!(
        constraints("CREATE TABLE t (id INTEGER PRIMARY KEY)"),
        constraints("CREATE TABLE t (id INTEGER, PRIMARY KEY (id))")
    );
}

#[test]
fn column_and_table_unique_lower_to_the_same_constraint() {
    assert_eq!(
        constraints("CREATE TABLE t (a INTEGER UNIQUE)"),
        constraints("CREATE TABLE t (a INTEGER, UNIQUE (a))")
    );
}

#[test]
fn column_and_table_foreign_key_lower_to_the_same_constraint() {
    assert_eq!(
        constraints("CREATE TABLE t (a INTEGER REFERENCES p (id))"),
        constraints("CREATE TABLE t (a INTEGER, FOREIGN KEY (a) REFERENCES p (id))")
    );
}

#[test]
fn foreign_key_without_referenced_columns_leaves_them_empty() {
    assert_eq!(
        constraints("CREATE TABLE t (a INTEGER REFERENCES p)"),
        vec![Constraint::ForeignKey(ForeignKey {
            name: None,
            columns: vec!["a".into()],
            ref_table: "p".into(),
            ref_columns: vec![],
            on_delete: ReferentialAction::NoAction,
            on_update: ReferentialAction::NoAction,
        })]
    );
}

#[test]
fn every_referential_action_lowers() {
    let cases = [
        ("NO ACTION", ReferentialAction::NoAction),
        ("RESTRICT", ReferentialAction::Restrict),
        ("CASCADE", ReferentialAction::Cascade),
        ("SET NULL", ReferentialAction::SetNull),
        ("SET DEFAULT", ReferentialAction::SetDefault),
    ];
    for (text, expected) in cases {
        let sql = format!("CREATE TABLE t (a INTEGER REFERENCES p (id) ON DELETE {text})");
        let Constraint::ForeignKey(fk) = constraints(&sql).remove(0) else {
            panic!("expected a foreign key for {text}");
        };
        assert_eq!(fk.on_delete, expected, "ON DELETE {text}");
    }
}

#[test]
fn check_expression_may_not_name_an_aggregate() {
    let err = error("CREATE TABLE t (a INTEGER, CHECK (COUNT(a) > 0))");
    assert!(
        matches!(err, roomdb_sql::Error::Unsupported { .. }),
        "{err:?}"
    );
}

#[test]
fn check_expression_keeps_nested_grouping() {
    let Constraint::Check { expr, .. } =
        constraints("CREATE TABLE t (a INTEGER, CHECK ((a + 1) * 2 < 10))").remove(0)
    else {
        panic!("expected CHECK");
    };
    assert_eq!(
        expr,
        bin(
            BinaryOp::Lt,
            bin(BinaryOp::Mul, bin(BinaryOp::Add, col("a"), int(1)), int(2)),
            int(10)
        )
    );
}

#[test]
fn constraints_follow_column_order_then_table_order() {
    let sql = "CREATE TABLE t (a INTEGER NOT NULL, b INTEGER UNIQUE, PRIMARY KEY (a))";
    let kinds: Vec<&str> = constraints(sql)
        .iter()
        .map(|c| match c {
            Constraint::NotNull { .. } => "not null",
            Constraint::Unique { .. } => "unique",
            Constraint::PrimaryKey { .. } => "primary key",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, vec!["not null", "unique", "primary key"]);
}

#[test]
fn literal_check_value_is_kept_as_written() {
    let Constraint::Check { expr, .. } =
        constraints("CREATE TABLE t (a TEXT CHECK (a = 'x'))").remove(0)
    else {
        panic!("expected CHECK");
    };
    assert_eq!(
        expr,
        bin(
            BinaryOp::Eq,
            col("a"),
            Expr::Literal(Literal::Text("x".into()))
        )
    );
}
