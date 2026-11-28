use super::*;

#[test]
fn each_sql_output_maps_to_one_kind() {
    let rows = Output::from_sql(roomdb_sql::Output::Rows(roomdb_sql::ResultSet {
        columns: vec!["c".to_owned()],
        rows: vec![vec![roomdb_sql::Value::Integer(9)]],
    }));
    assert_eq!(rows.kind(), OutputKind::Rows);
    assert_eq!(rows.affected(), None);
    assert_eq!(rows.rows().map(ResultSet::len), Some(1));

    let affected = Output::from_sql(roomdb_sql::Output::Affected(3));
    assert_eq!(affected.kind(), OutputKind::Affected);
    assert_eq!(affected.affected(), Some(3));
    assert!(affected.rows().is_none());

    let ddl = Output::from_sql(roomdb_sql::Output::Ddl);
    assert_eq!(ddl.kind(), OutputKind::Ddl);
    assert_eq!(ddl.affected(), None);
    assert!(ddl.rows().is_none());
}

#[test]
fn into_rows_returns_only_a_row_set() {
    let rows = Output::from_sql(roomdb_sql::Output::Rows(roomdb_sql::ResultSet {
        columns: vec!["c".to_owned()],
        rows: Vec::new(),
    }));
    assert!(rows.into_rows().is_some());
    assert!(
        Output::from_sql(roomdb_sql::Output::Affected(0))
            .into_rows()
            .is_none()
    );
    assert!(
        Output::from_sql(roomdb_sql::Output::Ddl)
            .into_rows()
            .is_none()
    );
}
