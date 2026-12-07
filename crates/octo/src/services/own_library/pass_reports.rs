//! The reports a pass leaves: the files the library could not read, the files whose tags were
//! cut to fit, and the absences held for the next whole pass. Each says what the library holds
//! after the pass, so it is written only when it differs from the newest of its kind.

use std::collections::BTreeMap;

use octo_library::LibPath;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use super::error::LibraryError;
use super::kinds::{PassKind, ReportKind};
use super::meta::{self, HeldAbsences};
use super::reports;
use super::scanner::PassOutcome;

/// Files a report names; its count is exact.
pub const REPORT_FILES: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreadableFile {
    pub path: String,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct UnreadableNew {
    path: LibPath,
    error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreadableReport {
    pub count: u64,
    pub files: Vec<UnreadableFile>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawCutReport {
    pub count: u64,
    pub files: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldReport {
    pub held: u64,
    #[serde(default)]
    pub files: Vec<String>,
}

/// What the library holds after a pass, and which reports were new.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Written {
    pub unreadable: u64,
    pub raw_cut: u64,
    pub held: u64,
    pub new: Vec<ReportKind>,
}

/// Whether a pass can have changed what the reports say: a whole pass always, another only when
/// it read, marked, held, or found an unreadable file.
pub fn worth_writing(outcome: &PassOutcome) -> bool {
    outcome.end.kind == PassKind::Whole
        || outcome.read > 0
        || outcome.marked > 0
        || outcome.held > 0
        || !outcome.unreadable.is_empty()
}

fn shown(bytes: Vec<u8>) -> String {
    LibPath::from_bytes(bytes).display().into_owned()
}

fn has_song_row(conn: &Connection, lib: i64, path: &LibPath) -> Result<bool, LibraryError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM song WHERE lib = ?1 AND rel_path = ?2)",
        params![lib, path.as_bytes()],
        |row| row.get(0),
    )?)
}

fn unreadable(conn: &Connection, lib: i64) -> Result<UnreadableReport, LibraryError> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM song WHERE lib = ?1 AND rel_path IS NOT NULL AND read_error_kind = 'permanent'",
        [lib],
        |row| row.get(0),
    )?;
    let mut statement = conn.prepare(
        "SELECT rel_path, read_error FROM song
         WHERE lib = ?1 AND rel_path IS NOT NULL AND read_error_kind = 'permanent'
         ORDER BY rel_path LIMIT ?2",
    )?;
    let mut files = statement
        .query_map(params![lib, REPORT_FILES as i64], |row| {
            Ok((
                LibPath::from_bytes(row.get::<_, Vec<u8>>(0)?),
                row.get::<_, String>(1)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let stored_new: Vec<UnreadableNew> =
        meta::get_json(conn, &meta::keys::unreadable_new(lib))?.unwrap_or_default();
    let mut extra = Vec::new();
    for item in stored_new {
        if !has_song_row(conn, lib, &item.path)? {
            extra.push((item.path, item.error));
        }
    }
    let total = count as u64 + extra.len() as u64;
    if !extra.is_empty() {
        files.extend(extra);
        files.sort_by(|left, right| left.0.cmp(&right.0));
        files.truncate(REPORT_FILES);
    }
    let files = files
        .into_iter()
        .map(|(path, error)| UnreadableFile {
            path: path.display().into_owned(),
            error,
        })
        .collect();
    Ok(UnreadableReport { count: total, files })
}

fn raw_cut(conn: &Connection, lib: i64) -> Result<RawCutReport, LibraryError> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM song WHERE lib = ?1 AND rel_path IS NOT NULL AND raw_cut = 1",
        [lib],
        |row| row.get(0),
    )?;
    let mut statement = conn.prepare(
        "SELECT rel_path FROM song WHERE lib = ?1 AND rel_path IS NOT NULL AND raw_cut = 1
         ORDER BY rel_path LIMIT ?2",
    )?;
    let files = statement
        .query_map(params![lib, REPORT_FILES as i64], |row| Ok(shown(row.get(0)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(RawCutReport {
        count: count as u64,
        files,
    })
}

/// Updates the stored list of unreadable new files (files with no song row) from a pass and
/// writes the three reports where they changed.
pub fn write_pass(
    conn: &Connection,
    lib: i64,
    now_ms: i64,
    kind: PassKind,
    pass_unreadable: &[(LibPath, String)],
) -> Result<Written, LibraryError> {
    let key = meta::keys::unreadable_new(lib);
    let stored: Vec<UnreadableNew> = meta::get_json(conn, &key)?.unwrap_or_default();
    let mut map: BTreeMap<LibPath, String> = BTreeMap::new();
    if kind != PassKind::Whole {
        for item in &stored {
            if !has_song_row(conn, lib, &item.path)? {
                map.insert(item.path.clone(), item.error.clone());
            }
        }
    }
    for (path, error) in pass_unreadable {
        if !has_song_row(conn, lib, path)? {
            map.insert(path.clone(), error.clone());
        }
    }
    let next: Vec<UnreadableNew> = map
        .into_iter()
        .map(|(path, error)| UnreadableNew { path, error })
        .collect();
    if next != stored {
        if next.is_empty() {
            conn.execute("DELETE FROM meta WHERE key = ?1", [&key])?;
        } else {
            meta::set_json(conn, &key, &next)?;
        }
    }
    write(conn, lib, now_ms)
}

/// Writes the three reports where they changed, in the caller's write.
pub fn write(conn: &Connection, lib: i64, now_ms: i64) -> Result<Written, LibraryError> {
    let unreadable = unreadable(conn, lib)?;
    let raw_cut = raw_cut(conn, lib)?;
    let held = match meta::get_json::<HeldAbsences>(conn, &meta::keys::held(lib))? {
        Some(held) => HeldReport {
            held: u64::try_from(held.count).unwrap_or(0),
            files: held.files.into_iter().take(reports::EXAMPLES).collect(),
        },
        None => HeldReport::default(),
    };
    let mut new = Vec::new();
    if reports::write_if_changed(conn, ReportKind::Unreadable, now_ms, &unreadable)?.is_some() {
        new.push(ReportKind::Unreadable);
    }
    if reports::write_if_changed(conn, ReportKind::RawCut, now_ms, &raw_cut)?.is_some() {
        new.push(ReportKind::RawCut);
    }
    if reports::write_if_changed(conn, ReportKind::Held, now_ms, &held)?.is_some() {
        new.push(ReportKind::Held);
    }
    Ok(Written {
        unreadable: unreadable.count,
        raw_cut: raw_cut.count,
        held: held.held,
        new,
    })
}

#[cfg(test)]
#[path = "pass_reports_tests.rs"]
mod tests;
