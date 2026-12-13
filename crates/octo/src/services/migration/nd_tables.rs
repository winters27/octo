//! Reads Navidrome's tables without losing anything quietly. Any cell may hold text, a blob or a
//! number, since Navidrome has changed how it stores one and the same column between releases.
//! Whatever can't be read is counted under the table's plain name, for the review before a move
//! and the report after it.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use rusqlite::Connection;
use rusqlite::types::{Value, ValueRef};

use crate::services::own_library::card::grouped;
use crate::services::user_data::utc::utc_moment;

/// A row held something that can't be what its column is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unreadable;

/// What was lost of one table.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Loss {
    name: &'static str,
    /// Rows left out, of how many.
    rows: usize,
    of: usize,
    /// Rows that came without one of their dates.
    dates: usize,
    /// The table was not there or stopped answering partway.
    table: bool,
}

/// One Navidrome database and what could not be read of it.
pub(super) struct NdTables<'c> {
    conn: &'c Connection,
    losses: Vec<Loss>,
}

/// One row, its cells by column name. A column this Navidrome does not have reads as empty.
pub(super) struct NdRow<'r> {
    cols: &'r [&'static str],
    cells: Vec<Value>,
    date_lost: &'r Cell<bool>,
}

impl NdRow<'_> {
    fn cell(&self, name: &str) -> &Value {
        self.cols
            .iter()
            .position(|col| *col == name)
            .and_then(|at| self.cells.get(at))
            .unwrap_or(&Value::Null)
    }

    /// The cell as text, empty when there is none.
    pub(super) fn text(&self, name: &str) -> Result<String, Unreadable> {
        match self.cell(name) {
            Value::Null => Ok(String::new()),
            Value::Text(text) => Ok(text.clone()),
            Value::Integer(number) => Ok(number.to_string()),
            Value::Real(number) => Ok(number.to_string()),
            Value::Blob(bytes) => String::from_utf8(bytes.clone()).map_err(|_| Unreadable),
        }
    }

    /// The text of a cell the row means nothing without.
    pub(super) fn needed(&self, name: &str) -> Result<String, Unreadable> {
        self.text(name).and_then(|text| {
            if text.trim().is_empty() {
                Err(Unreadable)
            } else {
                Ok(text)
            }
        })
    }

    pub(super) fn number(&self, name: &str) -> Result<Option<i64>, Unreadable> {
        self.whole(name, f64::trunc)
    }

    /// The number to the nearest whole one.
    pub(super) fn rounded(&self, name: &str) -> Result<Option<i64>, Unreadable> {
        self.whole(name, f64::round)
    }

    fn whole(&self, name: &str, whole: fn(f64) -> f64) -> Result<Option<i64>, Unreadable> {
        let real = |number: f64| {
            number
                .is_finite()
                .then_some(Some(whole(number) as i64))
                .ok_or(Unreadable)
        };
        match self.cell(name) {
            Value::Null => Ok(None),
            Value::Integer(number) => Ok(Some(*number)),
            Value::Real(number) => real(*number),
            Value::Text(_) | Value::Blob(_) => {
                let text = self.text(name)?;
                let text = text.trim();
                if text.is_empty() {
                    Ok(None)
                } else if text.eq_ignore_ascii_case("true") {
                    Ok(Some(1))
                } else if text.eq_ignore_ascii_case("false") {
                    Ok(Some(0))
                } else if let Ok(number) = text.parse::<i64>() {
                    Ok(Some(number))
                } else {
                    real(text.parse::<f64>().map_err(|_| Unreadable)?)
                }
            }
        }
    }

    pub(super) fn flag(&self, name: &str) -> Result<bool, Unreadable> {
        Ok(self.number(name)?.unwrap_or(0) != 0)
    }

    /// The moment in Unix milliseconds. A date that can't be read is counted, and the row comes
    /// without it.
    pub(super) fn date(&self, name: &str) -> Option<i64> {
        self.date_ns(name).map(|ns| ns / NS_PER_MS)
    }

    /// [`Self::date`] in Unix nanoseconds, as fine as Navidrome kept it.
    pub(super) fn date_ns(&self, name: &str) -> Option<i64> {
        let cell = self.cell(name);
        let found = navidrome_ns(ValueRef::from(cell));
        if found.is_none() && !no_date(cell) {
            self.date_lost.set(true);
        }
        found
    }
}

/// Whether the cell says there is no date: nothing, zero, or Go's zero time.
fn no_date(cell: &Value) -> bool {
    let blank = |text: &str| {
        let text = text.trim();
        text.is_empty() || text == "0" || text.starts_with("0001-01-01") || text.starts_with("0000-00-00")
    };
    match cell {
        Value::Null => true,
        Value::Integer(number) => *number <= 0,
        Value::Real(number) => *number <= 0.0,
        Value::Text(text) => blank(text),
        Value::Blob(bytes) => std::str::from_utf8(bytes).is_ok_and(blank),
    }
}

const NS_PER_MS: i64 = 1_000_000;

/// Each moment as Unix milliseconds in the order they happened. Navidrome dates several things
/// within one millisecond, and the later of two must still come out later.
pub(super) fn in_their_order(moments: HashMap<String, i64>) -> HashMap<String, i64> {
    let mut moments: Vec<(i64, String)> = moments.into_iter().map(|(id, ns)| (ns, id)).collect();
    moments.sort_unstable();
    let mut last: Option<(i64, i64)> = None;
    moments
        .into_iter()
        .map(|(ns, id)| {
            let ms = match last {
                Some((before, ms)) if before == ns => ms,
                Some((_, ms)) => (ns / NS_PER_MS).max(ms + 1),
                None => ns / NS_PER_MS,
            };
            last = Some((ns, ms));
            (id, ms)
        })
        .collect()
}

/// A Navidrome time as Unix nanoseconds: text with or without an offset, or a Unix number of
/// seconds, milliseconds, microseconds or nanoseconds. Empty, zero and unreadable times, and any
/// before 1970 (Go's zero time is year 1), answer None.
pub(super) fn navidrome_ns(value: ValueRef<'_>) -> Option<i64> {
    let number = |n: i64| match n.unsigned_abs() {
        0..100_000_000_000 => n.saturating_mul(1_000_000_000),
        100_000_000_000..100_000_000_000_000 => n.saturating_mul(1_000_000),
        100_000_000_000_000..100_000_000_000_000_000 => n.saturating_mul(1_000),
        _ => n,
    };
    let ns = match value {
        ValueRef::Integer(n) => number(n),
        ValueRef::Real(n) if n.is_finite() => number(n as i64),
        ValueRef::Text(raw) | ValueRef::Blob(raw) => {
            let text = std::str::from_utf8(raw).ok()?.trim();
            match text.parse::<i64>() {
                Ok(n) => number(n),
                Err(_) => utc_moment(text)?.timestamp_nanos_opt()?,
            }
        }
        ValueRef::Null | ValueRef::Real(_) => return None,
    };
    (ns >= NS_PER_MS).then_some(ns)
}

impl<'c> NdTables<'c> {
    pub(super) fn new(conn: &'c Connection) -> Self {
        NdTables {
            conn,
            losses: Vec::new(),
        }
    }

    /// The table's columns in lower case; none when the table is not there.
    fn columns(&self, table: &str) -> rusqlite::Result<HashSet<String>> {
        self.conn
            .prepare("SELECT lower(name) FROM pragma_table_info(?1)")?
            .query_map([table], |row| row.get(0))?
            .collect()
    }

    pub(super) fn has(&self, table: &str) -> bool {
        self.columns(table).is_ok_and(|cols| !cols.is_empty())
    }

    /// Every row of a table that is in every Navidrome Octo moves from. Not finding it is a loss.
    pub(super) fn read<T>(
        &mut self,
        table: &str,
        name: &'static str,
        cols: &[&'static str],
        row: impl FnMut(&NdRow<'_>) -> Result<Option<T>, Unreadable>,
    ) -> Vec<T> {
        if self.has(table) {
            self.rows(table, name, cols, row)
        } else {
            self.lose(name, 0, 0, 0, true);
            Vec::new()
        }
    }

    /// Every row of a table only newer Navidromes have.
    pub(super) fn read_if_there<T>(
        &mut self,
        table: &str,
        name: &'static str,
        cols: &[&'static str],
        row: impl FnMut(&NdRow<'_>) -> Result<Option<T>, Unreadable>,
    ) -> Vec<T> {
        if self.has(table) {
            self.rows(table, name, cols, row)
        } else {
            Vec::new()
        }
    }

    /// `row` answers None for a row that is left out on purpose and [`Unreadable`] for one that is
    /// counted. Rows come in the order Navidrome wrote them.
    fn rows<T>(
        &mut self,
        table: &str,
        name: &'static str,
        cols: &[&'static str],
        mut row: impl FnMut(&NdRow<'_>) -> Result<Option<T>, Unreadable>,
    ) -> Vec<T> {
        let date_lost = Cell::new(false);
        let (mut found, mut of, mut lost, mut dates) = (Vec::new(), 0usize, 0usize, 0usize);
        let mut walk = || -> rusqlite::Result<()> {
            let there = self.columns(table)?;
            let wanted: Vec<String> = cols
                .iter()
                .map(|col| {
                    if there.contains(*col) {
                        format!("\"{col}\"")
                    } else {
                        "NULL".to_string()
                    }
                })
                .collect();
            let mut stmt = self
                .conn
                .prepare(&format!("SELECT {} FROM \"{table}\"", wanted.join(", ")))?;
            let mut rows = stmt.query([])?;
            while let Some(sql_row) = rows.next()? {
                of += 1;
                let cells: rusqlite::Result<Vec<Value>> = (0..cols.len())
                    .map(|at| {
                        sql_row.get_ref(at).map(|cell| match cell {
                            ValueRef::Null => Value::Null,
                            ValueRef::Integer(number) => Value::Integer(number),
                            ValueRef::Real(number) => Value::Real(number),
                            ValueRef::Text(raw) => Value::Text(String::from_utf8_lossy(raw).into_owned()),
                            ValueRef::Blob(raw) => Value::Blob(raw.to_vec()),
                        })
                    })
                    .collect();
                date_lost.set(false);
                let read = row(&NdRow {
                    cols,
                    cells: cells?,
                    date_lost: &date_lost,
                });
                match read {
                    Ok(Some(item)) => {
                        dates += usize::from(date_lost.get());
                        found.push(item);
                    }
                    Ok(None) => {}
                    Err(Unreadable) => lost += 1,
                }
            }
            Ok(())
        };
        let stopped = walk()
            .inspect_err(|error| {
                tracing::warn!("MIGRATION could not read all of Navidrome's {table}: {error}")
            })
            .is_err();
        if stopped || lost > 0 || dates > 0 {
            self.lose(name, lost, of, dates, stopped);
        }
        found
    }

    fn lose(&mut self, name: &'static str, rows: usize, of: usize, dates: usize, table: bool) {
        self.losses.push(Loss {
            name,
            rows,
            of,
            dates,
            table,
        });
    }

    /// What was lost, one sentence each.
    pub(super) fn lost_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for loss in &self.losses {
            if loss.table {
                lines.push(if loss.of == 0 {
                    format!("Octo couldn't read the {} in this database, so none come across.", loss.name)
                } else {
                    format!(
                        "Octo could only read part of the {} in this database, so the rest don't come across.",
                        loss.name
                    )
                });
            }
            if loss.rows > 0 {
                lines.push(format!(
                    "Octo couldn't read {} of {} {} in this database, so they don't come across.",
                    grouped(loss.rows as u64),
                    grouped(loss.of as u64),
                    loss.name
                ));
            }
            if loss.dates > 0 {
                lines.push(format!(
                    "{} of {} {} have a date Octo couldn't read, so they come across without it.",
                    grouped(loss.dates as u64),
                    grouped(loss.of as u64),
                    loss.name
                ));
            }
        }
        lines
    }
}
