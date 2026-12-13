//! The one way `userdata.db` writes a date, `2026-12-13T02:06:43.842Z`, and how a date any other
//! server or app wrote becomes it. Always three decimals, so dates sort as text in the order they
//! happened.

use chrono::{DateTime, NaiveDateTime, Utc};

use super::format_utc;

/// The moment a date names, with a `T` or a space, any number of decimals, and an offset or none
/// (then it is UTC). None when it names no moment.
pub fn utc_moment(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    DateTime::parse_from_rfc3339(text)
        .or_else(|_| DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f%:z"))
        .or_else(|_| DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f %z"))
        .or_else(|_| DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f %z %Z"))
        .map(|at| at.with_timezone(&Utc))
        .or_else(|_| {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f")
                .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f"))
                .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M"))
                .map(|at| at.and_utc())
        })
        .ok()
}

/// A date as `userdata.db` keeps it. None when it names no moment.
pub fn stored_utc(text: &str) -> Option<String> {
    utc_moment(text).map(format_utc)
}

/// The later of two dates, by the moment each names.
pub fn later_utc(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if utc_moment(&a) >= utc_moment(&b) { a } else { b }),
        (a, b) => a.or(b),
    }
}

/// The earlier of two dates, by the moment each names. One that names none never wins.
pub fn earlier_utc(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(match (utc_moment(&a), utc_moment(&b)) {
            (None, Some(_)) => b,
            (Some(first), Some(second)) if second < first => b,
            _ => a,
        }),
        (a, b) => a.or(b),
    }
}

/// One date in the one way this database writes it, or as it was when it names no moment.
macro_rules! one_date {
    ($date:expr) => {
        concat!(
            "(SELECT CASE WHEN strftime('%s', head || zone) IS NULL THEN date
                 ELSE strftime('%Y-%m-%dT%H:%M:%S', head || zone) || '.' || substr(decimals || '000', 1, 3) || 'Z' END
              FROM (SELECT date, head, zone, substr(rest, 1, length(rest) - length(zone)) AS decimals
                    FROM (SELECT date, head, rest, ltrim(rest, '0123456789') AS zone
                          FROM (SELECT date, substr(date, 1, 19) AS head,
                                       CASE WHEN substr(date, 20, 1) = '.' THEN substr(date, 21)
                                            ELSE substr(date, 20) END AS rest
                                FROM (SELECT ",
            $date,
            " AS date)))))"
        )
    };
}

macro_rules! one_date_format_sql {
    ($table:literal, $($column:literal),+) => {
        concat!($(
            "UPDATE ", $table, " SET ", $column, " = ", one_date!($column), " WHERE ", $column, " != '';\n",
        )+)
    };
}

macro_rules! one_date_format_in_json_sql {
    ($table:literal, $column:literal, $($name:literal),+) => {
        concat!($(
            "UPDATE ", $table, " SET ", $column, " = json_set(", $column, ", '$.", $name, "', ",
            one_date!(concat!("json_extract(", $column, ", '$.", $name, "')")),
            ") WHERE json_valid(", $column, ") AND json_extract(", $column, ", '$.", $name, "') != '';\n",
        )+)
    };
}

/// Every date an older Octo stored in whole seconds, or in the format the old server sent it in.
pub const ONE_DATE_FORMAT_SQL: &str = concat!(
    one_date_format_sql!("annotation", "starred_utc", "last_played_utc", "rated_utc"),
    one_date_format_sql!("pending_favorite", "starred_utc", "last_played_utc"),
    one_date_format_sql!("scrobble_history", "played_utc"),
    one_date_format_sql!("playlist", "created_utc", "updated_utc"),
    one_date_format_sql!("playlist_track", "added_utc"),
    one_date_format_sql!("play_queue", "changed_utc"),
    one_date_format_sql!("bookmark", "created_utc", "updated_utc"),
    one_date_format_sql!("share", "created_utc", "updated_utc", "expires_utc"),
    one_date_format_sql!("pending_source_alias", "created_utc", "bound_utc"),
    one_date_format_in_json_sql!("carry_log", "old_row", "starred_utc", "last_played_utc"),
    one_date_format_in_json_sql!("carry_log", "new_row", "starred_utc", "last_played_utc"),
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_way_a_date_is_written_is_stored_one_way() {
        for (raw, stored) in [
            ("2026-12-13 02:06:43.842+00:00", "2026-12-13T02:06:43.842Z"),
            ("2026-12-13 02:06:43.842980065+00:00", "2026-12-13T02:06:43.842Z"),
            ("2026-12-12 18:06:43.842-08:00", "2026-12-13T02:06:43.842Z"),
            ("2026-12-13T02:06:43Z", "2026-12-13T02:06:43.000Z"),
            ("2026-12-13T02:06:43.8420000Z", "2026-12-13T02:06:43.842Z"),
            ("2026-12-13 02:06:43", "2026-12-13T02:06:43.000Z"),
            (" 2026-12-13T02:06:43.8 ", "2026-12-13T02:06:43.800Z"),
        ] {
            assert_eq!(stored_utc(raw).as_deref(), Some(stored), "{raw}");
        }
        for raw in ["", "soon", "2026-13-40 00:00:00"] {
            assert_eq!(stored_utc(raw), None, "{raw}");
        }
    }

    #[test]
    fn dates_compare_by_moment_not_text() {
        let spaced = || Some("2026-12-13 09:00:00+00:00".to_string());
        let t = || Some("2026-12-13T01:00:00Z".to_string());
        assert_eq!(later_utc(spaced(), t()), spaced());
        assert_eq!(earlier_utc(spaced(), t()), t());
        assert_eq!(later_utc(None, t()), t());
        assert_eq!(earlier_utc(Some("soon".to_string()), t()), t());
    }
}
