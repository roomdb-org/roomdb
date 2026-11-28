//! Execution of IN, BETWEEN, CASE and CAST: the three-valued rules, the widening of CASE, and the
//! conversion rules of CAST, including the text rules.

mod common;

use common::run::{boolean, int, null, query, query_error, real, scalar, text};
use proptest::prelude::*;
use roomdb_sql::{Error, ExecError, Value};

const T: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, s TEXT); \
     INSERT INTO t VALUES (1, 1, 'x'), (2, 2, 'y'), (3, NULL, NULL)";

// ---------------------------------------------------------------------------
// IN
// ---------------------------------------------------------------------------

#[test]
fn in_finds_a_listed_value_and_negates() {
    assert_eq!(scalar("2 IN (1, 2, 3)"), boolean(true));
    assert_eq!(scalar("4 IN (1, 2, 3)"), boolean(false));
    assert_eq!(scalar("4 NOT IN (1, 2, 3)"), boolean(true));
    assert_eq!(scalar("2 NOT IN (1, 2, 3)"), boolean(false));
}

#[test]
fn in_with_a_null_in_the_list_is_unknown_unless_a_value_matches() {
    assert_eq!(scalar("1 IN (NULL, 2)"), null());
    assert_eq!(scalar("1 IN (NULL, 1)"), boolean(true));
    assert_eq!(scalar("2 IN (NULL, 1)"), null());
    assert_eq!(scalar("2 NOT IN (NULL, 1)"), null());
    assert_eq!(scalar("1 NOT IN (NULL, 1)"), boolean(false));
}

#[test]
fn in_with_a_null_on_the_left_is_unknown() {
    assert_eq!(scalar("NULL IN (1, 2)"), null());
    assert_eq!(scalar("NULL NOT IN (1)"), null());
    assert_eq!(scalar("NULL IN (NULL)"), null());
}

#[test]
fn in_compares_integer_and_real_as_real() {
    assert_eq!(scalar("2 IN (1.5, 2.0)"), boolean(true));
    assert_eq!(scalar("2.0 IN (2)"), boolean(true));
}

#[test]
fn in_compares_text_and_boolean() {
    assert_eq!(scalar("'b' IN ('a', 'b')"), boolean(true));
    assert_eq!(scalar("TRUE IN (FALSE)"), boolean(false));
}

#[test]
fn where_keeps_only_true_so_a_null_in_the_list_drops_the_other_rows() {
    // a = 1 gives TRUE. a = 2 and a = NULL give NULL, which drops the row.
    assert_eq!(
        query(&format!("{T}; SELECT id FROM t WHERE a IN (1, NULL)")),
        vec![vec![int(1)]]
    );
    // NOT IN with a NULL in the list keeps no row at all: a = 1 is FALSE, and the others are NULL.
    assert_eq!(
        query(&format!("{T}; SELECT id FROM t WHERE a NOT IN (1, NULL)")),
        Vec::<Vec<Value>>::new()
    );
}

#[test]
fn in_over_a_column_and_a_text_column() {
    assert_eq!(
        query(&format!("{T}; SELECT id FROM t WHERE s IN ('y', 'z')")),
        vec![vec![int(2)]]
    );
    assert_eq!(
        query(&format!("{T}; SELECT id FROM t WHERE a NOT IN (1, 2)")),
        Vec::<Vec<Value>>::new()
    );
}

#[test]
fn in_with_a_mismatched_type_is_a_binding_error() {
    let error = query_error("SELECT 'a' IN (1, 2)");
    assert!(
        matches!(&error, ExecError::Bind(Error::TypeMismatch { context, .. }) if context == "comparison IN"),
        "{error:?}"
    );
}

// ---------------------------------------------------------------------------
// BETWEEN
// ---------------------------------------------------------------------------

#[test]
fn between_is_inclusive_at_both_ends() {
    assert_eq!(scalar("5 BETWEEN 1 AND 10"), boolean(true));
    assert_eq!(scalar("1 BETWEEN 1 AND 10"), boolean(true));
    assert_eq!(scalar("10 BETWEEN 1 AND 10"), boolean(true));
    assert_eq!(scalar("11 BETWEEN 1 AND 10"), boolean(false));
    assert_eq!(scalar("0 BETWEEN 1 AND 10"), boolean(false));
}

#[test]
fn between_with_reversed_bounds_is_never_true() {
    assert_eq!(scalar("5 BETWEEN 10 AND 1"), boolean(false));
    assert_eq!(
        query(&format!("{T}; SELECT id FROM t WHERE a BETWEEN 10 AND 1")),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(scalar("5 NOT BETWEEN 10 AND 1"), boolean(true));
}

#[test]
fn not_between_excludes_the_bounds() {
    assert_eq!(scalar("5 NOT BETWEEN 1 AND 10"), boolean(false));
    assert_eq!(scalar("0 NOT BETWEEN 1 AND 10"), boolean(true));
    assert_eq!(scalar("1 NOT BETWEEN 1 AND 10"), boolean(false));
}

#[test]
fn between_follows_the_three_valued_rule() {
    assert_eq!(scalar("NULL BETWEEN 1 AND 2"), null());
    // NULL >= 1 is unknown, and 1 <= 2 is true, so the conjunction is unknown.
    assert_eq!(scalar("1 BETWEEN NULL AND 2"), null());
    // 3 >= NULL is unknown, but 3 <= 2 is false, so the conjunction is false.
    assert_eq!(scalar("3 BETWEEN NULL AND 2"), boolean(false));
    assert_eq!(scalar("NULL NOT BETWEEN 1 AND 2"), null());
    // 3 < NULL is unknown, but 3 > 2 is true, so the disjunction is true.
    assert_eq!(scalar("3 NOT BETWEEN NULL AND 2"), boolean(true));
}

#[test]
fn between_over_mixed_and_text_values() {
    assert_eq!(scalar("1.5 BETWEEN 1 AND 2"), boolean(true));
    assert_eq!(scalar("'b' BETWEEN 'a' AND 'c'"), boolean(true));
    assert_eq!(
        query(&format!("{T}; SELECT id FROM t WHERE a BETWEEN 1 AND 2")),
        vec![vec![int(1)], vec![int(2)]]
    );
}

// ---------------------------------------------------------------------------
// CASE
// ---------------------------------------------------------------------------

#[test]
fn searched_case_takes_the_first_true_when() {
    assert_eq!(
        scalar("CASE WHEN 1 > 2 THEN 'a' WHEN 2 > 1 THEN 'b' ELSE 'c' END"),
        text("b")
    );
    assert_eq!(
        scalar("CASE WHEN TRUE THEN 'x' WHEN TRUE THEN 'y' END"),
        text("x")
    );
}

#[test]
fn searched_case_without_else_is_null_and_a_null_condition_is_not_true() {
    assert_eq!(scalar("CASE WHEN FALSE THEN 1 END"), null());
    assert_eq!(scalar("CASE WHEN NULL THEN 1 ELSE 2 END"), int(2));
    assert_eq!(scalar("CASE WHEN NULL THEN 1 END"), null());
}

#[test]
fn simple_case_compares_the_operand_with_each_value() {
    assert_eq!(
        scalar("CASE 2 WHEN 1 THEN 'one' WHEN 2 THEN 'two' END"),
        text("two")
    );
    assert_eq!(scalar("CASE 3 WHEN 1 THEN 'one' END"), null());
    // NULL = NULL is unknown, so the NULL operand matches no WHEN.
    assert_eq!(scalar("CASE NULL WHEN NULL THEN 1 ELSE 0 END"), int(0));
}

#[test]
fn case_of_integer_and_real_is_real() {
    assert_eq!(scalar("CASE WHEN TRUE THEN 1 ELSE 2.5 END"), real(1.0));
    assert_eq!(scalar("CASE WHEN FALSE THEN 1 ELSE 2.5 END"), real(2.5));
    assert_eq!(
        scalar("CASE WHEN FALSE THEN 1.5 WHEN TRUE THEN 3 END"),
        real(3.0)
    );
    // An all-INTEGER CASE stays INTEGER.
    assert_eq!(scalar("CASE WHEN TRUE THEN 1 ELSE 2 END"), int(1));
}

#[test]
fn case_results_of_mixed_types_are_a_binding_error() {
    let error = query_error("SELECT CASE WHEN TRUE THEN 1 ELSE 'a' END");
    assert!(
        matches!(&error, ExecError::Bind(Error::TypeMismatch { context, .. }) if context == "CASE"),
        "{error:?}"
    );
}

#[test]
fn searched_case_condition_must_be_boolean() {
    let error = query_error("SELECT CASE WHEN 1 THEN 2 END");
    assert!(
        matches!(&error, ExecError::Bind(Error::TypeMismatch { context, .. }) if context == "CASE WHEN"),
        "{error:?}"
    );
}

#[test]
fn case_evaluates_only_the_branch_it_takes() {
    // The division would fail, but the branch is not taken.
    assert_eq!(scalar("CASE WHEN 0 = 0 THEN 1 ELSE 1 / 0 END"), int(1));
    // a = 1 gives 10 / 1 > 5, which keeps row 1. a = 2 gives 5 > 5, which drops it. The NULL row
    // takes the first branch, so the division never sees it.
    assert_eq!(
        query(&format!(
            "{T}; SELECT id FROM t WHERE CASE WHEN a IS NULL THEN FALSE ELSE 10 / a > 5 END"
        )),
        vec![vec![int(1)]]
    );
}

#[test]
fn case_of_mixed_numbers_widens_in_distinct() {
    // The INTEGER 1 and the REAL 1.0 are one value after widening, so DISTINCT keeps one row.
    assert_eq!(
        query("SELECT DISTINCT CASE WHEN TRUE THEN 1 ELSE 1.0 END"),
        vec![vec![real(1.0)]]
    );
}

// ---------------------------------------------------------------------------
// CAST: every pair of INTEGER, REAL, TEXT and BOOLEAN
// ---------------------------------------------------------------------------

#[test]
fn cast_converts_every_pair_of_the_four_types() {
    // (source literal, target, expected)
    let cases = [
        ("1", "INTEGER", int(1)),
        ("1", "REAL", real(1.0)),
        ("1", "TEXT", text("1")),
        ("1", "BOOLEAN", boolean(true)),
        ("1.5", "INTEGER", int(1)),
        ("1.5", "REAL", real(1.5)),
        ("1.5", "TEXT", text("1.5")),
        ("1.5", "BOOLEAN", boolean(true)),
        ("'1'", "INTEGER", int(1)),
        ("'1'", "REAL", real(1.0)),
        ("'1'", "TEXT", text("1")),
        ("'1'", "BOOLEAN", boolean(true)),
        ("TRUE", "INTEGER", int(1)),
        ("TRUE", "REAL", real(1.0)),
        ("TRUE", "TEXT", text("true")),
        ("TRUE", "BOOLEAN", boolean(true)),
        ("FALSE", "INTEGER", int(0)),
        ("FALSE", "REAL", real(0.0)),
        ("FALSE", "TEXT", text("false")),
        ("FALSE", "BOOLEAN", boolean(false)),
    ];
    for (source, target, expected) in cases {
        assert_eq!(
            scalar(&format!("CAST({source} AS {target})")),
            expected,
            "CAST({source} AS {target})"
        );
    }
}

#[test]
fn cast_of_null_is_null_for_every_target() {
    for target in ["INTEGER", "REAL", "TEXT", "BOOLEAN"] {
        assert_eq!(scalar(&format!("CAST(NULL AS {target})")), null());
    }
}

#[test]
fn cast_of_a_column_uses_the_row_value() {
    assert_eq!(
        query(&format!("{T}; SELECT CAST(a AS TEXT) FROM t WHERE id = 2")),
        vec![vec![text("2")]]
    );
}

#[test]
fn real_to_integer_truncates_toward_zero() {
    assert_eq!(scalar("CAST(2.9 AS INTEGER)"), int(2));
    assert_eq!(scalar("CAST(-2.9 AS INTEGER)"), int(-2));
    assert_eq!(scalar("CAST(-0.5 AS INTEGER)"), int(0));
}

#[test]
fn real_to_integer_out_of_range_is_a_run_time_error() {
    let error = query_error("SELECT CAST(1e30 AS INTEGER)");
    assert!(
        matches!(&error, ExecError::Eval(roomdb_sql::EvalError::InvalidCast { message }) if message.contains("out of range")),
        "{error:?}"
    );
}

#[test]
fn real_to_text_uses_the_shortest_form_with_a_fraction() {
    assert_eq!(scalar("CAST(1.0 AS TEXT)"), text("1.0"));
    assert_eq!(scalar("CAST(-0.25 AS TEXT)"), text("-0.25"));
    assert_eq!(scalar("CAST(1e30 AS TEXT)"), text("1e30"));
}

#[test]
fn real_to_boolean_is_false_only_for_zero() {
    assert_eq!(scalar("CAST(0.0 AS BOOLEAN)"), boolean(false));
    assert_eq!(scalar("CAST(0.5 AS BOOLEAN)"), boolean(true));
}

#[test]
fn text_to_integer_accepts_surrounding_space_and_a_sign() {
    assert_eq!(scalar("CAST('  42 ' AS INTEGER)"), int(42));
    assert_eq!(scalar("CAST('+7' AS INTEGER)"), int(7));
    assert_eq!(scalar("CAST('-0' AS INTEGER)"), int(0));
    assert_eq!(
        scalar("CAST('-9223372036854775808' AS INTEGER)"),
        int(i64::MIN)
    );
    assert_eq!(scalar("CAST('\t12\n' AS INTEGER)"), int(12));
}

#[test]
fn text_to_integer_failures_are_run_time_errors() {
    for text in [
        "''",
        "'   '",
        "'+'",
        "'-'",
        "'1.0'",
        "'1e3'",
        "'12a'",
        "'1 2'",
        "'0x10'",
        "'9223372036854775808'",
    ] {
        let error = query_error(&format!("SELECT CAST({text} AS INTEGER)"));
        assert!(
            matches!(
                &error,
                ExecError::Eval(roomdb_sql::EvalError::InvalidCast { .. })
            ),
            "CAST({text}) should fail, got {error:?}"
        );
    }
}

#[test]
fn text_to_real_accepts_the_decimal_forms() {
    assert_eq!(scalar("CAST(' 1.5 ' AS REAL)"), real(1.5));
    assert_eq!(scalar("CAST('.5' AS REAL)"), real(0.5));
    assert_eq!(scalar("CAST('5.' AS REAL)"), real(5.0));
    assert_eq!(scalar("CAST('1e3' AS REAL)"), real(1000.0));
    assert_eq!(scalar("CAST('-2.5E-1' AS REAL)"), real(-0.25));
    assert_eq!(scalar("CAST('+3' AS REAL)"), real(3.0));
}

#[test]
fn text_to_real_refuses_words_and_non_finite_values() {
    for text in [
        "'inf'",
        "'nan'",
        "'infinity'",
        "'0x10'",
        "'1e400'",
        "'.'",
        "'1e'",
        "'1_0'",
        "''",
    ] {
        let error = query_error(&format!("SELECT CAST({text} AS REAL)"));
        assert!(
            matches!(
                &error,
                ExecError::Eval(roomdb_sql::EvalError::InvalidCast { .. })
            ),
            "CAST({text}) should fail, got {error:?}"
        );
    }
}

#[test]
fn text_to_boolean_accepts_true_false_and_one_zero_in_any_case() {
    assert_eq!(scalar("CAST(' TRUE ' AS BOOLEAN)"), boolean(true));
    assert_eq!(scalar("CAST('false' AS BOOLEAN)"), boolean(false));
    assert_eq!(scalar("CAST('1' AS BOOLEAN)"), boolean(true));
    assert_eq!(scalar("CAST('0' AS BOOLEAN)"), boolean(false));
    let error = query_error("SELECT CAST('yes' AS BOOLEAN)");
    assert!(
        matches!(
            &error,
            ExecError::Eval(roomdb_sql::EvalError::InvalidCast { .. })
        ),
        "{error:?}"
    );
}

// ---------------------------------------------------------------------------
// CAST to and from BLOB
// ---------------------------------------------------------------------------

fn blob(bytes: &[u8]) -> Value {
    Value::Blob(bytes.to_vec())
}

#[test]
fn text_to_blob_gives_the_utf8_bytes() {
    assert_eq!(scalar("CAST('ab' AS BLOB)"), blob(b"ab"));
    assert_eq!(scalar("CAST('\u{e9}' AS BLOB)"), blob(&[0xc3, 0xa9]));
    assert_eq!(scalar("CAST('' AS BLOB)"), blob(&[]));
}

#[test]
fn blob_to_text_decodes_valid_utf8() {
    assert_eq!(scalar("CAST(X'6162' AS TEXT)"), text("ab"));
    assert_eq!(scalar("CAST(X'C3A9' AS TEXT)"), text("\u{e9}"));
    assert_eq!(scalar("CAST(X'' AS TEXT)"), text(""));
}

#[test]
fn blob_to_text_fails_at_run_time_on_invalid_utf8() {
    for literal in ["X'FF'", "X'6180'", "X'E282'", "X'C0AF'"] {
        let error = query_error(&format!("SELECT CAST({literal} AS TEXT)"));
        assert!(
            matches!(&error, ExecError::Eval(roomdb_sql::EvalError::InvalidCast { message })
                if message.contains("not valid UTF-8")),
            "{literal}: {error:?}"
        );
    }
}

#[test]
fn blob_to_blob_is_the_identity_and_null_to_blob_is_null() {
    assert_eq!(scalar("CAST(X'00FF' AS BLOB)"), blob(&[0x00, 0xff]));
    assert_eq!(scalar("CAST(X'' AS BLOB)"), blob(&[]));
    assert_eq!(scalar("CAST(NULL AS BLOB)"), null());
}

#[test]
fn text_to_blob_to_text_round_trips_through_a_blob_column() {
    let rows = query(
        "CREATE TABLE b (id INTEGER PRIMARY KEY, v BLOB); \
         INSERT INTO b VALUES (1, CAST('h\u{e9}llo' AS BLOB)), (2, NULL); \
         SELECT v, CAST(v AS TEXT) FROM b ORDER BY id",
    );
    assert_eq!(
        rows,
        vec![
            vec![blob("h\u{e9}llo".as_bytes()), text("h\u{e9}llo")],
            vec![null(), null()],
        ]
    );
}

#[test]
fn blob_with_a_number_or_boolean_is_refused_by_name() {
    let cases = [
        ("CAST(X'00' AS INTEGER)", "CAST from BLOB to INTEGER"),
        ("CAST(X'00' AS REAL)", "CAST from BLOB to REAL"),
        ("CAST(X'00' AS BOOLEAN)", "CAST from BLOB to BOOLEAN"),
        ("CAST(1 AS BLOB)", "CAST from INTEGER to BLOB"),
        ("CAST(1.5 AS BLOB)", "CAST from REAL to BLOB"),
        ("CAST(TRUE AS BLOB)", "CAST from BOOLEAN to BLOB"),
    ];
    for (expr, expected) in cases {
        let error = query_error(&format!("SELECT {expr}"));
        assert!(
            matches!(&error, ExecError::Bind(Error::Unsupported { construct }) if construct == expected),
            "{expr}: {error:?}"
        );
    }
}

#[test]
fn a_refused_blob_cast_of_a_column_is_refused_before_any_row() {
    let error = query_error(&format!(
        "{T}; SELECT CAST(CAST(s AS BLOB) AS INTEGER) FROM t"
    ));
    assert!(
        matches!(&error, ExecError::Bind(Error::Unsupported { construct }) if construct == "CAST from BLOB to INTEGER"),
        "{error:?}"
    );
}

#[test]
fn cast_to_null_stays_refused() {
    let error = roomdb_sql::parse("SELECT CAST(1 AS NULL)").unwrap_err();
    assert!(
        matches!(&error, Error::Unsupported { construct } if construct == "CAST to NULL"),
        "{error:?}"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Any string without NUL survives TEXT to BLOB to TEXT through SQL. A quote is doubled in the
    /// literal.
    #[test]
    fn text_to_blob_to_text_round_trips_in_sql(source in "[^\u{0}]{0,12}") {
        let literal = source.replace('\'', "''");
        prop_assert_eq!(
            scalar(&format!("CAST(CAST('{literal}' AS BLOB) AS TEXT)")),
            text(&source)
        );
        prop_assert_eq!(
            scalar(&format!("CAST('{literal}' AS BLOB)")),
            blob(source.as_bytes())
        );
    }
}

#[test]
fn a_failed_cast_in_where_fails_the_statement() {
    let error = query_error(&format!(
        "{T}; SELECT id FROM t WHERE CAST(s AS INTEGER) > 1"
    ));
    assert!(
        matches!(
            &error,
            ExecError::Eval(roomdb_sql::EvalError::InvalidCast { .. })
        ),
        "{error:?}"
    );
}

// ---------------------------------------------------------------------------
// TIMESTAMP literals and CAST
// ---------------------------------------------------------------------------

fn timestamp(micros: i64) -> Value {
    Value::Timestamp(micros)
}

#[test]
fn a_timestamp_literal_is_microseconds_since_the_epoch() {
    assert_eq!(scalar("TIMESTAMP '1970-01-01'"), timestamp(0));
    assert_eq!(
        scalar("TIMESTAMP '1970-01-01 00:00:01.5'"),
        timestamp(1_500_000)
    );
    assert_eq!(
        scalar("TIMESTAMP '1969-12-31 23:59:59.999999'"),
        timestamp(-1)
    );
    assert_eq!(
        scalar("TIMESTAMP '0001-01-01'"),
        timestamp(roomdb_sql::TIMESTAMP_MIN)
    );
    assert_eq!(
        scalar("TIMESTAMP '9999-12-31 23:59:59.999999'"),
        timestamp(roomdb_sql::TIMESTAMP_MAX)
    );
}

#[test]
fn cast_converts_timestamp_to_and_from_text_and_to_itself() {
    let cases = [
        (
            "'2024-02-29 01:02:03'",
            "TIMESTAMP",
            timestamp(1_709_168_523_000_000),
        ),
        (
            "'2024-02-29T01:02:03'",
            "TIMESTAMP",
            timestamp(1_709_168_523_000_000),
        ),
        ("'1970-01-02'", "TIMESTAMP", timestamp(86_400_000_000)),
        (
            "TIMESTAMP '1970-01-02'",
            "TEXT",
            text("1970-01-02 00:00:00"),
        ),
        (
            "TIMESTAMP '1970-01-02 00:00:00.010'",
            "TEXT",
            text("1970-01-02 00:00:00.010000"),
        ),
        (
            "TIMESTAMP '1970-01-02'",
            "TIMESTAMP",
            timestamp(86_400_000_000),
        ),
        ("NULL", "TIMESTAMP", null()),
    ];
    for (source, target, expected) in cases {
        assert_eq!(
            scalar(&format!("CAST({source} AS {target})")),
            expected,
            "CAST({source} AS {target})"
        );
    }
}

#[test]
fn cast_between_timestamp_and_numbers_or_booleans_is_refused_by_name() {
    let cases = [
        (
            "TIMESTAMP '2024-01-01'",
            "INTEGER",
            "CAST from TIMESTAMP to INTEGER",
        ),
        (
            "TIMESTAMP '2024-01-01'",
            "REAL",
            "CAST from TIMESTAMP to REAL",
        ),
        (
            "TIMESTAMP '2024-01-01'",
            "BOOLEAN",
            "CAST from TIMESTAMP to BOOLEAN",
        ),
        ("1", "TIMESTAMP", "CAST from INTEGER to TIMESTAMP"),
        ("1.0", "TIMESTAMP", "CAST from REAL to TIMESTAMP"),
        ("TRUE", "TIMESTAMP", "CAST from BOOLEAN to TIMESTAMP"),
    ];
    for (source, target, name) in cases {
        let error = query_error(&format!("SELECT CAST({source} AS {target})"));
        assert!(
            matches!(&error, ExecError::Bind(Error::Unsupported { construct }) if construct == name),
            "CAST({source} AS {target}): {error:?}"
        );
    }
}

#[test]
fn cast_of_text_that_is_not_a_timestamp_fails_at_run_time() {
    for source in [
        "'2023-02-29'",
        "'2024-01-01 24:00:00'",
        "''",
        "'2024-01-01Z'",
    ] {
        let error = query_error(&format!("SELECT CAST({source} AS TIMESTAMP)"));
        assert!(
            matches!(
                &error,
                ExecError::Eval(roomdb_sql::EvalError::InvalidCast { .. })
            ),
            "{source}: {error:?}"
        );
    }
}

#[test]
fn a_timestamp_literal_that_is_not_a_timestamp_fails_to_parse() {
    for literal in ["2023-02-29", "2024-04-31", "2024-01-01 12:00", "1-01-01"] {
        let error = roomdb_sql::parse(&format!("SELECT TIMESTAMP '{literal}'")).unwrap_err();
        assert!(
            matches!(error, Error::InvalidLiteral(_)),
            "{literal}: {error:?}"
        );
    }
}
