use proptest::prelude::*;

use super::*;
use crate::key_codec::encode_key_value;
use crate::value::Value;

const DAY: i64 = MICROS_PER_DAY;

#[test]
fn the_epoch_is_zero_and_formats_without_a_fraction() {
    assert_eq!(parse_timestamp("1970-01-01"), Some(0));
    assert_eq!(parse_timestamp("1970-01-01 00:00:00"), Some(0));
    assert_eq!(format_timestamp(0), "1970-01-01 00:00:00");
}

#[test]
fn values_around_the_epoch_cross_it_by_one_microsecond() {
    assert_eq!(parse_timestamp("1969-12-31 23:59:59.999999"), Some(-1));
    assert_eq!(format_timestamp(-1), "1969-12-31 23:59:59.999999");
    assert_eq!(parse_timestamp("1970-01-01 00:00:00.000001"), Some(1));
    assert_eq!(format_timestamp(1), "1970-01-01 00:00:00.000001");
    assert_eq!(parse_timestamp("1969-12-31"), Some(-DAY));
    assert_eq!(format_timestamp(-DAY), "1969-12-31 00:00:00");
}

#[test]
fn known_dates_have_known_values() {
    // 2000-03-01 is 11017 days after the epoch.
    assert_eq!(parse_timestamp("2000-03-01"), Some(11_017 * DAY));
    // 1900-01-01 is 25567 days before it.
    assert_eq!(parse_timestamp("1900-01-01"), Some(-25_567 * DAY));
    assert_eq!(
        parse_timestamp("2024-02-29 12:34:56"),
        Some(19_782 * DAY + (12 * 3600 + 34 * 60 + 56) * MICROS_PER_SECOND)
    );
}

#[test]
fn the_range_ends_are_year_0001_and_year_9999() {
    assert_eq!(parse_timestamp("0001-01-01"), Some(TIMESTAMP_MIN));
    assert_eq!(format_timestamp(TIMESTAMP_MIN), "0001-01-01 00:00:00");
    assert_eq!(
        parse_timestamp("9999-12-31 23:59:59.999999"),
        Some(TIMESTAMP_MAX)
    );
    assert_eq!(
        format_timestamp(TIMESTAMP_MAX),
        "9999-12-31 23:59:59.999999"
    );
    assert_eq!(parse_timestamp("0000-12-31"), None);
}

#[test]
fn leap_years_follow_the_gregorian_rules() {
    assert!(parse_timestamp("2024-02-29").is_some());
    assert!(parse_timestamp("2000-02-29").is_some());
    assert!(parse_timestamp("1600-02-29").is_some());
    assert_eq!(parse_timestamp("1900-02-29"), None);
    assert_eq!(parse_timestamp("2023-02-29"), None);
    assert_eq!(parse_timestamp("2100-02-29"), None);
    assert_eq!(
        parse_timestamp("2024-03-01").unwrap() - parse_timestamp("2024-02-28").unwrap(),
        2 * DAY
    );
    assert_eq!(
        parse_timestamp("1900-03-01").unwrap() - parse_timestamp("1900-02-28").unwrap(),
        DAY
    );
    assert_eq!(
        format_timestamp(parse_timestamp("2000-02-29").unwrap()),
        "2000-02-29 00:00:00"
    );
}

#[test]
fn fractions_of_one_to_six_digits_scale_to_microseconds() {
    let base = parse_timestamp("2020-01-01 00:00:00").unwrap();
    assert_eq!(
        parse_timestamp("2020-01-01 00:00:00.5"),
        Some(base + 500_000)
    );
    assert_eq!(
        parse_timestamp("2020-01-01 00:00:00.05"),
        Some(base + 50_000)
    );
    assert_eq!(
        parse_timestamp("2020-01-01 00:00:00.123456"),
        Some(base + 123_456)
    );
    assert_eq!(parse_timestamp("2020-01-01 00:00:00.000000"), Some(base));
    assert_eq!(
        format_timestamp(base + 500_000),
        "2020-01-01 00:00:00.500000"
    );
    assert_eq!(parse_timestamp("2020-01-01 00:00:00.1234567"), None);
    assert_eq!(parse_timestamp("2020-01-01 00:00:00."), None);
}

#[test]
fn a_t_separator_and_surrounding_whitespace_are_accepted() {
    assert_eq!(
        parse_timestamp("2020-01-02T03:04:05"),
        parse_timestamp("2020-01-02 03:04:05")
    );
    assert_eq!(
        parse_timestamp("  2020-01-02\t"),
        parse_timestamp("2020-01-02")
    );
}

#[test]
fn dates_and_times_that_do_not_exist_are_refused() {
    for text in [
        "2020-13-01",
        "2020-00-10",
        "2020-02-30",
        "2020-04-31",
        "2020-01-00",
        "2020-01-32",
        "2020-01-01 24:00:00",
        "2020-01-01 23:60:00",
        "2020-01-01 23:59:60",
    ] {
        assert_eq!(parse_timestamp(text), None, "{text}");
    }
}

#[test]
fn text_outside_the_form_is_refused() {
    for text in [
        "",
        "2020",
        "2020-1-01",
        "20-01-01",
        "+2020-01-01",
        "2020/01/01",
        "2020-01-01 1:02:03",
        "2020-01-01 01:02",
        "2020-01-01 01:02:03Z",
        "2020-01-01 01:02:03+00:00",
        "2020-01-01x01:02:03",
        "2020-01-01 01:02:03.12a",
        "10000-01-01",
        "２０２０-01-01",
    ] {
        assert_eq!(parse_timestamp(text), None, "{text:?}");
    }
}

#[test]
fn days_from_civil_and_civil_from_days_agree_on_every_day_of_several_years() {
    for year in [1, 4, 100, 400, 1899, 1900, 1969, 1970, 2000, 2024, 9999] {
        for month in 1..=12 {
            for day in 1..=days_in_month(year, month) {
                let days = days_from_civil(year, month, day);
                assert_eq!(civil_from_days(days), (year, month, day));
                assert_eq!(days_from_civil(year, month, day) + 1, {
                    let next = civil_from_days(days + 1);
                    days_from_civil(next.0, next.1, next.2)
                });
            }
        }
    }
}

proptest! {
    #[test]
    fn every_value_in_range_round_trips_through_text(micros in TIMESTAMP_MIN..=TIMESTAMP_MAX) {
        let text = format_timestamp(micros);
        prop_assert_eq!(parse_timestamp(&text), Some(micros), "{}", text);
    }

    #[test]
    fn key_encoded_order_matches_value_order(
        a in TIMESTAMP_MIN..=TIMESTAMP_MAX,
        b in TIMESTAMP_MIN..=TIMESTAMP_MAX,
    ) {
        let ka = encode_key_value(&Value::Timestamp(a));
        let kb = encode_key_value(&Value::Timestamp(b));
        prop_assert_eq!(ka.cmp(&kb), a.cmp(&b));
        prop_assert_eq!(Value::Timestamp(a).key_order(&Value::Timestamp(b)), a.cmp(&b));
    }

    #[test]
    fn near_values_keep_their_key_order(a in TIMESTAMP_MIN..TIMESTAMP_MAX) {
        let ka = encode_key_value(&Value::Timestamp(a));
        let kb = encode_key_value(&Value::Timestamp(a + 1));
        prop_assert!(ka < kb);
        prop_assert!(encode_key_value(&Value::Null) < ka);
    }
}
