//! TIMESTAMP values: a count of microseconds since 1970-01-01 00:00:00 UTC, as an `i64`.
//!
//! There are no time zones. The range is the years 0001 to 9999, from `0001-01-01 00:00:00` to
//! `9999-12-31 23:59:59.999999`, in the proleptic Gregorian calendar. There are no leap seconds.
//!
//! The text form is `YYYY-MM-DD`, which is midnight, or `YYYY-MM-DD HH:MM:SS` with an optional
//! fraction of one to six digits after a `.`. A `T` may stand in place of the space. Every field
//! has exactly the digits shown. Leading and trailing ASCII whitespace is ignored, as for the other
//! text casts. The canonical form, which [`format_timestamp`] writes, uses a space and prints the
//! fraction as six digits only when it is not zero.
//!
//! Dates convert to day counts with the days-from-civil and civil-from-days algorithms of Howard
//! Hinnant, which are exact over the whole range.

const MICROS_PER_SECOND: i64 = 1_000_000;
const MICROS_PER_DAY: i64 = 86_400 * MICROS_PER_SECOND;

/// The smallest TIMESTAMP, `0001-01-01 00:00:00`, in microseconds since the epoch.
pub const TIMESTAMP_MIN: i64 = -719_162 * MICROS_PER_DAY;

/// The largest TIMESTAMP, `9999-12-31 23:59:59.999999`, in microseconds since the epoch.
pub const TIMESTAMP_MAX: i64 = 2_932_897 * MICROS_PER_DAY - 1;

/// Parses the text form of a TIMESTAMP into microseconds since the epoch. Returns `None` when the
/// text is not in the form, or names a date or time that does not exist, such as month 13,
/// February 30 or hour 24.
pub fn parse_timestamp(text: &str) -> Option<i64> {
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace());
    let bytes = text.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = digits(&bytes[0..4])?;
    let month = digits(&bytes[5..7])?;
    let day = digits(&bytes[8..10])?;
    if year < 1 || !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let mut micros = days_from_civil(year, month, day) * MICROS_PER_DAY;
    if bytes.len() == 10 {
        return Some(micros);
    }
    let time = &bytes[10..];
    if time.len() < 9 || !matches!(time[0], b' ' | b'T') || time[3] != b':' || time[6] != b':' {
        return None;
    }
    let hour = digits(&time[1..3])?;
    let minute = digits(&time[4..6])?;
    let second = digits(&time[7..9])?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    micros += (hour * 3600 + minute * 60 + second) * MICROS_PER_SECOND;
    let fraction = &time[9..];
    if !fraction.is_empty() {
        let fraction_digits = fraction.strip_prefix(b".")?;
        if fraction_digits.is_empty() || fraction_digits.len() > 6 {
            return None;
        }
        let scale = 10i64.pow(6 - fraction_digits.len() as u32);
        micros += digits(fraction_digits)? * scale;
    }
    Some(micros)
}

/// Writes a TIMESTAMP in the canonical form `YYYY-MM-DD HH:MM:SS`, with `.ffffff` only when the
/// fraction is not zero. A value outside the range is clamped to it; no stored value is outside.
pub fn format_timestamp(micros: i64) -> String {
    let micros = micros.clamp(TIMESTAMP_MIN, TIMESTAMP_MAX);
    let days = micros.div_euclid(MICROS_PER_DAY);
    let of_day = micros.rem_euclid(MICROS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let seconds = of_day / MICROS_PER_SECOND;
    let fraction = of_day % MICROS_PER_SECOND;
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let mut out = format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}");
    if fraction != 0 {
        out.push_str(&format!(".{fraction:06}"));
    }
    out
}

/// The value of a run of ASCII digits, or `None` if any byte is not a digit. At most six digits
/// are ever passed, so the value fits.
fn digits(bytes: &[u8]) -> Option<i64> {
    bytes.iter().try_fold(0i64, |acc, &b| {
        b.is_ascii_digit().then(|| acc * 10 + i64::from(b - b'0'))
    })
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The number of days from 1970-01-01 to the given date, negative before it.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    // Years start in March, so the leap day is the last day of the year.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The date that is `days` days after 1970-01-01, as (year, month, day).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * 400;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
#[path = "timestamp_tests.rs"]
mod tests;
