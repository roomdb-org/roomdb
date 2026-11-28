use super::*;

fn sample() -> ResultSet {
    ResultSet::from_sql(roomdb_sql::ResultSet {
        columns: vec!["id".to_owned(), "name".to_owned()],
        rows: vec![
            vec![
                roomdb_sql::Value::Integer(1),
                roomdb_sql::Value::Text("a".into()),
            ],
            vec![roomdb_sql::Value::Integer(2), roomdb_sql::Value::Null],
        ],
    })
}

#[test]
fn columns_and_rows_keep_their_order() {
    let set = sample();
    assert_eq!(set.columns(), &["id".to_owned(), "name".to_owned()]);
    assert_eq!(set.len(), 2);
    assert!(!set.is_empty());
    assert_eq!(set.rows()[1][0].as_integer(), Some(2));
    assert!(set.rows()[1][1].is_null());
}

#[test]
fn value_reads_one_cell_and_is_none_out_of_range() {
    let set = sample();
    assert_eq!(set.value(0, 1).and_then(Value::as_text), Some("a"));
    assert_eq!(set.value(0, 0).and_then(Value::as_integer), Some(1));
    assert!(set.value(1, 1).is_some_and(Value::is_null));
    assert!(set.value(2, 0).is_none(), "row out of range");
    assert!(set.value(0, 2).is_none(), "column out of range");
}

#[test]
fn an_empty_result_keeps_its_columns() {
    let set = ResultSet::from_sql(roomdb_sql::ResultSet {
        columns: vec!["x".to_owned()],
        rows: Vec::new(),
    });
    assert!(set.is_empty());
    assert_eq!(set.len(), 0);
    assert_eq!(set.columns(), &["x".to_owned()]);
    assert!(set.value(0, 0).is_none());
}

#[test]
fn into_rows_moves_the_rows_out() {
    let rows = sample().into_rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][1].as_text(), Some("a"));
}
