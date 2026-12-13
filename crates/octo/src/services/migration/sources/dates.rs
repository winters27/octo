//! Reads the date forms other music servers and exports use, and writes the one form Octo keeps.

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};

use crate::services::user_data::format_utc;

/// Past this, a number of seconds would be beyond the year 5000, so it counts milliseconds.
const SECONDS_LIMIT: i64 = 100_000_000_000;

/// Forms without a time zone. Every source that writes one means UTC.
const PLAIN_FORMS: &[&str] = &[
    "%Y-%m-%d %H:%M:%S%.f",
    "%Y-%m-%dT%H:%M:%S%.f",
    "%Y-%m-%d %H:%M:%S%.fZ",
    "%Y-%m-%d %H:%M",
    "%d %b %Y %H:%M",
    "%d %b %Y, %H:%M",
];

const ZONED_FORMS: &[&str] = &["%Y-%m-%d %H:%M:%S%.f%:z", "%Y-%m-%dT%H:%M:%S%.f%z"];

/// A Unix time in seconds or milliseconds; nothing for zero and below, which stands for "never".
pub fn from_epoch(value: i64) -> Option<DateTime<Utc>> {
    if value <= 0 {
        None
    } else if value > SECONDS_LIMIT {
        DateTime::from_timestamp_millis(value)
    } else {
        DateTime::from_timestamp(value, 0)
    }
}

pub fn parse(raw: &str) -> Option<DateTime<Utc>> {
    let raw = raw.trim().trim_end_matches(" UTC");
    if raw.is_empty() {
        return None;
    }
    if let Ok(number) = raw.parse::<f64>() {
        return from_epoch(number as i64);
    }
    let found = DateTime::parse_from_rfc3339(raw)
        .ok()
        .or_else(|| {
            ZONED_FORMS
                .iter()
                .find_map(|form| DateTime::parse_from_str(raw, form).ok())
        })
        .map(|date| date.with_timezone(&Utc))
        .or_else(|| {
            PLAIN_FORMS
                .iter()
                .find_map(|form| NaiveDateTime::parse_from_str(raw, form).ok())
                .map(|date| date.and_utc())
        })
        .or_else(|| {
            NaiveDate::parse_from_str(raw, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|date| date.and_utc())
        })?;
    (found.timestamp() > 0).then_some(found)
}

/// `raw` in the form Octo keeps dates in, or nothing when it is no date.
pub fn kept(raw: &str) -> Option<String> {
    parse(raw).map(format_utc)
}

#[cfg(test)]
mod tests {
    use super::kept;

    #[test]
    fn every_form_a_source_writes_is_kept_as_utc() {
        for (raw, want) in [
            ("2025-02-03T04:05:06.0000000Z", Some("2025-02-03T04:05:06.000Z")),
            ("2025-02-03 04:05:06Z", Some("2025-02-03T04:05:06.000Z")),
            ("2025-02-03 04:05:06", Some("2025-02-03T04:05:06.000Z")),
            ("2026-12-13 11:00:56.8355535", Some("2026-12-13T11:00:56.835Z")),
            ("2024-01-02 03:04", Some("2024-01-02T03:04:00.000Z")),
            ("2025-02-03T04:05:06-08:00", Some("2025-02-03T12:05:06.000Z")),
            ("2023-06-01 10:20:30 UTC", Some("2023-06-01T10:20:30.000Z")),
            ("01 Nov 2024 18:30", Some("2024-11-01T18:30:00.000Z")),
            ("1733011200", Some("2024-12-01T00:00:00.000Z")),
            ("1733011200.0", Some("2024-12-01T00:00:00.000Z")),
            ("1733011200000", Some("2024-12-01T00:00:00.000Z")),
            ("0001-01-01T00:00:00.0000000Z", None),
            ("0", None),
            ("", None),
            ("yesterday", None),
        ] {
            assert_eq!(kept(raw).as_deref(), want, "{raw}");
        }
    }
}
