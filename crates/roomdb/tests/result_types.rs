//! The facade's result types, read through their public accessors only: every value kind, the
//! column names, and the kinds of output. The enums are `#[non_exhaustive]`, so the matches below
//! carry a wildcard arm, as a user's code must.

use roomdb::{DataType, Database, Options, Output, OutputKind, ResultSet, Value};
use roomdb_sim::SimVfs;

const TIMESTAMP_2024_01_15_1030: i64 = 1_705_314_600_000_000;

fn create(vfs: &SimVfs) -> Database<SimVfs> {
    Database::create(vfs, "db", Options::default()).unwrap()
}

/// A table with one column of each stored type, one row with every type set and one row of NULLs.
fn kinds_table(db: &Database<SimVfs>) {
    db.execute(
        "CREATE TABLE kinds (id INTEGER PRIMARY KEY, r REAL, t TEXT, b BLOB, f BOOLEAN, ts TIMESTAMP);
         INSERT INTO kinds VALUES (1, 1.5, 'x', x'00FF', TRUE, TIMESTAMP '2024-01-15 10:30:00');
         INSERT INTO kinds VALUES (2, NULL, NULL, NULL, NULL, NULL)",
    )
    .unwrap();
}

/// Maps a data type to a label, with the wildcard arm a user match needs.
fn label(data_type: DataType) -> &'static str {
    match data_type {
        DataType::Integer => "integer",
        DataType::Real => "real",
        DataType::Text => "text",
        DataType::Blob => "blob",
        DataType::Boolean => "boolean",
        DataType::Timestamp => "timestamp",
        DataType::Null => "null",
        _ => "other",
    }
}

fn output_label(output: &Output) -> &'static str {
    match output.kind() {
        OutputKind::Rows => "rows",
        OutputKind::Affected => "affected",
        OutputKind::Ddl => "ddl",
        _ => "other",
    }
}

#[test]
fn every_value_kind_reads_through_its_accessor() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    kinds_table(&db);
    let rows = db
        .query("SELECT id, r, t, b, f, ts FROM kinds WHERE id = 1")
        .unwrap();

    let id = rows.value(0, 0).unwrap();
    assert_eq!(id.data_type(), DataType::Integer);
    assert_eq!(id.as_integer(), Some(1));

    let real = rows.value(0, 1).unwrap();
    assert_eq!(label(real.data_type()), "real");
    assert_eq!(real.as_real(), Some(1.5));
    assert_eq!(real.as_integer(), None);

    let text = rows.value(0, 2).unwrap();
    assert_eq!(text.data_type(), DataType::Text);
    assert_eq!(text.as_text(), Some("x"));

    let blob = rows.value(0, 3).unwrap();
    assert_eq!(blob.data_type(), DataType::Blob);
    assert_eq!(blob.as_blob(), Some(&[0x00u8, 0xFF][..]));
    assert_eq!(blob.as_text(), None);

    let boolean = rows.value(0, 4).unwrap();
    assert_eq!(boolean.data_type(), DataType::Boolean);
    assert_eq!(boolean.as_boolean(), Some(true));

    let timestamp = rows.value(0, 5).unwrap();
    assert_eq!(timestamp.data_type(), DataType::Timestamp);
    assert_eq!(timestamp.as_timestamp(), Some(TIMESTAMP_2024_01_15_1030));
    assert_eq!(
        timestamp.as_integer(),
        None,
        "a timestamp is not an integer"
    );
}

#[test]
fn null_reads_as_null_in_every_column() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    kinds_table(&db);
    let rows = db
        .query("SELECT r, t, b, f, ts FROM kinds WHERE id = 2")
        .unwrap();
    for column in 0..5 {
        let value = rows.value(0, column).unwrap();
        assert!(value.is_null(), "column {column}");
        assert_eq!(value.data_type(), DataType::Null);
        assert_eq!(value.as_integer(), None);
        assert_eq!(value.as_text(), None);
    }
}

#[test]
fn a_timestamp_and_a_blob_column_read_through_the_facade() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    db.execute(
        "CREATE TABLE events (id INTEGER PRIMARY KEY, at TIMESTAMP, payload BLOB);
         INSERT INTO events VALUES (1, TIMESTAMP '2024-01-15 10:30:00', x'DEADBEEF');
         INSERT INTO events VALUES (2, NULL, x'')",
    )
    .unwrap();
    let rows = db
        .query("SELECT at, payload FROM events ORDER BY id")
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.value(0, 0).and_then(Value::as_timestamp),
        Some(TIMESTAMP_2024_01_15_1030)
    );
    assert_eq!(
        rows.value(0, 1).and_then(Value::as_blob),
        Some(&[0xDE, 0xAD, 0xBE, 0xEF][..])
    );
    assert_eq!(
        rows.value(1, 1).and_then(Value::as_blob),
        Some(&[][..]),
        "an empty blob is a blob, not NULL"
    );
    assert!(rows.value(1, 0).unwrap().is_null());
}

#[test]
fn column_names_follow_aliases_and_plain_columns() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    kinds_table(&db);
    let rows = db
        .query("SELECT id, t AS label, id + 1 FROM kinds ORDER BY id")
        .unwrap();
    assert_eq!(
        rows.columns(),
        &["id".to_owned(), "label".to_owned(), "?column?".to_owned()]
    );
    assert_eq!(rows.value(0, 2).and_then(Value::as_integer), Some(2));
    assert_eq!(rows.value(0, 1).and_then(Value::as_text), Some("x"));
}

#[test]
fn outputs_of_each_kind_are_told_apart() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    let outputs = db
        .execute(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);
             INSERT INTO t VALUES (1, 'a'), (2, 'b');
             SELECT id FROM t ORDER BY id;
             DELETE FROM t WHERE id = 2",
        )
        .unwrap();
    let kinds: Vec<OutputKind> = outputs.iter().map(Output::kind).collect();
    assert_eq!(
        kinds,
        vec![
            OutputKind::Ddl,
            OutputKind::Affected,
            OutputKind::Rows,
            OutputKind::Affected
        ]
    );
    let labels: Vec<&str> = outputs.iter().map(output_label).collect();
    assert_eq!(labels, ["ddl", "affected", "rows", "affected"]);

    // A DDL output has neither a count nor rows.
    assert!(outputs[0].affected().is_none());
    assert!(outputs[0].rows().is_none());
    // An affected count has no rows.
    assert_eq!(outputs[1].affected(), Some(2));
    assert!(outputs[1].rows().is_none());
    // A row set has no count.
    assert!(outputs[2].affected().is_none());
    let rows: &ResultSet = outputs[2].rows().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.value(1, 0).and_then(Value::as_integer), Some(2));
    assert_eq!(outputs[3].affected(), Some(1));
}

#[test]
fn a_row_set_can_be_taken_by_value() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    kinds_table(&db);
    let mut outputs = db.execute("SELECT t FROM kinds ORDER BY id").unwrap();
    let rows = outputs.pop().unwrap().into_rows().unwrap();
    let owned: Vec<Vec<Value>> = rows.into_rows();
    assert_eq!(owned.len(), 2);
    assert_eq!(owned[0][0].as_text(), Some("x"));
    assert!(owned[1][0].is_null());
}

#[test]
fn value_is_none_outside_the_result() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    kinds_table(&db);
    let rows = db.query("SELECT id FROM kinds").unwrap();
    assert!(rows.value(0, 0).is_some());
    assert!(rows.value(2, 0).is_none(), "no third row");
    assert!(rows.value(0, 1).is_none(), "no second column");
    assert!(!rows.is_empty());
}

#[test]
fn wildcard_arms_compile_on_every_accessor_kind() {
    let vfs = SimVfs::new();
    let db = create(&vfs);
    kinds_table(&db);
    let rows = db.query("SELECT id, ts FROM kinds ORDER BY id").unwrap();
    let labels: Vec<&str> = rows
        .rows()
        .iter()
        .flatten()
        .map(|value| label(value.data_type()))
        .collect();
    assert_eq!(labels, ["integer", "timestamp", "integer", "null"]);
    let outputs = db.execute("SELECT 1 FROM kinds").unwrap();
    assert_eq!(output_label(&outputs[0]), "rows");
}
