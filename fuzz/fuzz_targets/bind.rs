//! Parses arbitrary bytes and binds every statement that parses against a fixed catalog. Input
//! that is not UTF-8 is skipped. Any result is fine; a panic is a bug.
//!
//! The catalog is the one in `crates/roomdb-sql/tests/parser_fuzz.rs`: `users`, `orders`, `tags`
//! and `events`, with a plain, a unique and a composite index. The `Catalog` trait has no foreign
//! key accessor, so foreign keys are exercised by `CREATE TABLE ... REFERENCES` input bound
//! against these parents (the corpus has such statements).

#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use roomdb_sql::ast::DataType;
use roomdb_sql::{Column, InMemoryCatalog, Index, Table};

fn column(name: &str, data_type: DataType, nullable: bool, primary_key: bool) -> Column {
    Column {
        name: name.to_owned(),
        data_type,
        nullable,
        primary_key,
        default: None,
    }
}

fn index(name: &str, table: &str, columns: &[&str], unique: bool) -> Index {
    Index {
        name: name.to_owned(),
        table: table.to_owned(),
        columns: columns.iter().map(|c| (*c).to_owned()).collect(),
        unique,
    }
}

fn catalog() -> &'static InMemoryCatalog {
    static CATALOG: OnceLock<InMemoryCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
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
        catalog.add_index(index("users_name", "users", &["name"], false));
        catalog.add_index(index("tags_label", "tags", &["label"], true));
        catalog.add_index(index(
            "orders_user_amount",
            "orders",
            &["user_id", "amount"],
            false,
        ));
        catalog
    })
}

fuzz_target!(|data: &[u8]| {
    let Ok(sql) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(statements) = roomdb_sql::parse(sql) {
        for statement in &statements {
            let _ = roomdb_sql::bind(statement, catalog());
        }
    }
});
