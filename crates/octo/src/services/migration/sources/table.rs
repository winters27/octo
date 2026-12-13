//! Reads another server's SQLite tables without trusting their column types: a value is taken
//! whether it is stored as text, a blob or a number, and a table that can't be read is reported.

use chrono::{DateTime, Utc};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Params, Row};

use super::dates;

pub(super) fn text(row: &Row<'_>, column: usize) -> Option<String> {
    let found = match row.get_ref(column).ok()? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => String::from_utf8_lossy(bytes).trim().to_string(),
        ValueRef::Integer(n) => n.to_string(),
        ValueRef::Real(n) => n.to_string(),
        ValueRef::Null => return None,
    };
    (!found.is_empty()).then_some(found)
}

pub(super) fn real(row: &Row<'_>, column: usize) -> Option<f64> {
    match row.get_ref(column).ok()? {
        ValueRef::Integer(n) => Some(n as f64),
        ValueRef::Real(n) => Some(n),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => std::str::from_utf8(bytes).ok()?.trim().parse().ok(),
        ValueRef::Null => None,
    }
}

pub(super) fn int(row: &Row<'_>, column: usize) -> Option<i64> {
    match row.get_ref(column).ok()? {
        ValueRef::Integer(n) => Some(n),
        _ => real(row, column).map(|n| n as i64),
    }
}

pub(super) fn flag(row: &Row<'_>, column: usize) -> bool {
    int(row, column).is_some_and(|n| n != 0)
}

pub(super) fn when(row: &Row<'_>, column: usize) -> Option<DateTime<Utc>> {
    match row.get_ref(column).ok()? {
        ValueRef::Integer(n) => dates::from_epoch(n),
        ValueRef::Real(n) => dates::from_epoch(n as i64),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => dates::parse(std::str::from_utf8(bytes).ok()?),
        ValueRef::Null => None,
    }
}

/// An id stored as a .NET guid blob, as text with dashes, or as plain text: 32 lowercase hex
/// digits when it is a guid, the text itself when not.
pub(super) fn guid(row: &Row<'_>, column: usize) -> Option<String> {
    const NET_ORDER: [usize; 16] = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];
    if let ValueRef::Blob(bytes) = row.get_ref(column).ok()?
        && bytes.len() == NET_ORDER.len()
    {
        return Some(NET_ORDER.iter().map(|&i| format!("{:02x}", bytes[i])).collect());
    }
    text(row, column).map(|raw| guid_text(&raw))
}

pub(super) fn guid_text(raw: &str) -> String {
    let bare: String = raw.chars().filter(|c| *c != '-').collect();
    if bare.len() == 32 && bare.bytes().all(|b| b.is_ascii_hexdigit()) {
        bare.to_ascii_lowercase()
    } else {
        raw.to_string()
    }
}

pub(super) fn has_table(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get::<_, i64>(0),
    )
    .is_ok_and(|count| count > 0)
}

/// `column` when the table has it, and `NULL` when this version of the program doesn't.
pub(super) fn column_or_null(conn: &Connection, table: &str, column: &str) -> String {
    let held = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2 COLLATE NOCASE",
            [table, column],
            |row| row.get::<_, i64>(0),
        )
        .is_ok_and(|count| count > 0);
    if held {
        format!("{table}.\"{column}\"")
    } else {
        "NULL".to_string()
    }
}

/// Hands over every row of `sql`. Answers why not all of them could be read, or `None`.
pub(super) fn each_row<P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    mut each: impl FnMut(&Row<'_>),
) -> Option<String> {
    let mut stmt = match conn.prepare(sql) {
        Ok(stmt) => stmt,
        Err(e) => return Some(e.to_string()),
    };
    let mut rows = match stmt.query(params) {
        Ok(rows) => rows,
        Err(e) => return Some(e.to_string()),
    };
    loop {
        match rows.next() {
            Ok(Some(row)) => each(row),
            Ok(None) => return None,
            Err(e) => return Some(e.to_string()),
        }
    }
}
