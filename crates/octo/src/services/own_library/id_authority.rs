//! The id rules over song, album and artist rows: an id is unique across a kind's live rows and
//! aliases; a row that takes an id removes its alias; a row that gives one up keeps it as an
//! alias; merges re-point aliases with no chains; an alias is never written for an id that is
//! live; only a purge removes aliases. New song ids are drawn at random past every held id.

use std::collections::HashSet;

use octo_library::ids::{IdSource, MintError, mint_id};
use rusqlite::{Connection, OptionalExtension, params};

use super::error::LibraryError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IdKind {
    Song,
    Album,
    Artist,
}

impl IdKind {
    pub const ALL: [IdKind; 3] = [IdKind::Song, IdKind::Album, IdKind::Artist];

    pub fn table(self) -> &'static str {
        match self {
            IdKind::Song => "song",
            IdKind::Album => "album",
            IdKind::Artist => "artist",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            IdKind::Song => "sk",
            IdKind::Album => "ak",
            IdKind::Artist => "rk",
        }
    }

    pub fn alias_table(self) -> &'static str {
        match self {
            IdKind::Song => "song_alias",
            IdKind::Album => "album_alias",
            IdKind::Artist => "artist_alias",
        }
    }
}

/// What every temporary id starts with; no real id has this character.
pub const TEMPORARY_PREFIX: &str = "~";

/// The id a row holds only while rows trade ids inside one transaction.
pub fn temporary_id(key: i64) -> String {
    format!("{TEMPORARY_PREFIX}tmp-{key}")
}

pub fn is_temporary(id: &str) -> bool {
    id.starts_with(TEMPORARY_PREFIX)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub key: i64,
    /// The row's id now.
    pub live_id: String,
    pub via_alias: bool,
}

/// The row an id names: a live id first, then an alias.
pub fn resolve(conn: &Connection, kind: IdKind, id: &str) -> rusqlite::Result<Option<Resolved>> {
    if let Some(key) = live_key(conn, kind, id)? {
        return Ok(Some(Resolved {
            key,
            live_id: id.to_owned(),
            via_alias: false,
        }));
    }
    let sql = format!(
        "SELECT r.{key}, r.id FROM {alias} a JOIN {table} r ON r.{key} = a.{key} WHERE a.id = ?1",
        key = kind.key(),
        alias = kind.alias_table(),
        table = kind.table(),
    );
    conn.query_row(&sql, [id], |row| {
        Ok(Resolved {
            key: row.get(0)?,
            live_id: row.get(1)?,
            via_alias: true,
        })
    })
    .optional()
}

/// The row holding `id` as its live id.
pub fn live_key(conn: &Connection, kind: IdKind, id: &str) -> rusqlite::Result<Option<i64>> {
    let sql = format!("SELECT {} FROM {} WHERE id = ?1", kind.key(), kind.table());
    conn.query_row(&sql, [id], |row| row.get(0)).optional()
}

pub fn current_id(conn: &Connection, kind: IdKind, key: i64) -> rusqlite::Result<Option<String>> {
    let sql = format!("SELECT id FROM {} WHERE {} = ?1", kind.table(), kind.key());
    conn.query_row(&sql, [key], |row| row.get(0)).optional()
}

/// Whether any row or alias of any kind, or any folder, holds `id`; answers share one id space.
pub fn is_taken_anywhere(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM song WHERE id = ?1)
             OR EXISTS (SELECT 1 FROM song_alias WHERE id = ?1)
             OR EXISTS (SELECT 1 FROM album WHERE id = ?1)
             OR EXISTS (SELECT 1 FROM album_alias WHERE id = ?1)
             OR EXISTS (SELECT 1 FROM artist WHERE id = ?1)
             OR EXISTS (SELECT 1 FROM artist_alias WHERE id = ?1)
             OR EXISTS (SELECT 1 FROM folder WHERE id = ?1)",
        [id],
        |row| row.get(0),
    )
}

/// A new song id that `reserved` (ids held outside the store) and the store do not hold.
pub fn mint_song_id(
    conn: &Connection,
    reserved: &dyn Fn(&str) -> bool,
    source: &mut dyn IdSource,
) -> Result<String, LibraryError> {
    mint_id(source, |id| -> rusqlite::Result<bool> {
        Ok(reserved(id) || is_taken_anywhere(conn, id)?)
    })
    .map_err(|error| match error {
        MintError::Exhausted(_) => LibraryError::NoFreeId,
        MintError::Check(error) => LibraryError::Sql(error),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AliasWrite {
    Written,
    /// Temporary ids are never aliased.
    SkippedTemporary,
    /// The id is live on a row of the kind; the caller reports the skip where it is not expected.
    SkippedLive,
}

/// Makes `id` an alias of row `key`, moving it if it named another row.
pub fn add_alias(conn: &Connection, kind: IdKind, key: i64, id: &str) -> rusqlite::Result<AliasWrite> {
    if is_temporary(id) {
        return Ok(AliasWrite::SkippedTemporary);
    }
    if live_key(conn, kind, id)?.is_some() {
        return Ok(AliasWrite::SkippedLive);
    }
    let sql = format!(
        "INSERT INTO {alias} (id, {key}) VALUES (?1, ?2)
         ON CONFLICT(id) DO UPDATE SET {key} = excluded.{key}",
        alias = kind.alias_table(),
        key = kind.key(),
    );
    conn.execute(&sql, params![id, key])?;
    Ok(AliasWrite::Written)
}

/// Gives each listed row its new id in one step, so rows may trade ids among themselves. Every
/// new id's alias is removed, and every given-up id that no row holds after becomes an alias of
/// the row that gave it up. Answers each given-up id with what happened to it.
pub fn assign_ids(
    conn: &Connection,
    kind: IdKind,
    changes: &[(i64, String)],
) -> Result<Vec<(String, AliasWrite)>, LibraryError> {
    let mut new_ids = HashSet::new();
    // (row, new id, old id) for the rows whose id changes.
    let mut moving: Vec<(i64, &str, String)> = Vec::new();
    for (key, new_id) in changes {
        if !new_ids.insert(new_id.as_str()) {
            return Err(LibraryError::IdLiveElsewhere { id: new_id.clone() });
        }
        let old_id = current_id(conn, kind, *key)?.ok_or(LibraryError::Changed)?;
        if old_id != *new_id {
            moving.push((*key, new_id.as_str(), old_id));
        }
    }
    for (_, new_id, _) in &moving {
        if let Some(holder) = live_key(conn, kind, new_id)?
            && !moving.iter().any(|(changing, _, _)| *changing == holder)
        {
            return Err(LibraryError::IdLiveElsewhere {
                id: (*new_id).to_owned(),
            });
        }
    }
    let set_id = format!("UPDATE {} SET id = ?1 WHERE {} = ?2", kind.table(), kind.key());
    let drop_alias = format!("DELETE FROM {} WHERE id = ?1", kind.alias_table());
    for (key, _, _) in &moving {
        conn.execute(&set_id, params![temporary_id(*key), key])?;
    }
    for (key, new_id, _) in &moving {
        conn.execute(&drop_alias, [new_id])?;
        conn.execute(&set_id, params![new_id, key])?;
    }
    let mut given_up = Vec::with_capacity(moving.len());
    for (key, _, old_id) in moving {
        let write = add_alias(conn, kind, key, &old_id)?;
        given_up.push((old_id, write));
    }
    Ok(given_up)
}

/// Gives one row a new id; answers what happened to its old id, or `None` when it had this id.
pub fn set_id(
    conn: &Connection,
    kind: IdKind,
    key: i64,
    new_id: &str,
) -> Result<Option<AliasWrite>, LibraryError> {
    Ok(assign_ids(conn, kind, &[(key, new_id.to_owned())])?
        .pop()
        .map(|(_, write)| write))
}

/// Merges row `from` into row `into`: `from`'s aliases move to `into`, its links move where the
/// schema has them, the row goes, and its id becomes an alias of `into`.
pub fn merge_into(conn: &Connection, kind: IdKind, from: i64, into: i64) -> Result<AliasWrite, LibraryError> {
    let from_id = current_id(conn, kind, from)?.ok_or(LibraryError::Changed)?;
    if from == into {
        return Ok(AliasWrite::SkippedLive);
    }
    if current_id(conn, kind, into)?.is_none() {
        return Err(LibraryError::Changed);
    }
    conn.execute(
        &format!(
            "UPDATE {alias} SET {key} = ?1 WHERE {key} = ?2",
            alias = kind.alias_table(),
            key = kind.key()
        ),
        params![into, from],
    )?;
    match kind {
        IdKind::Song => {}
        IdKind::Album => {
            conn.execute(
                "UPDATE song SET album_fk = ?1 WHERE album_fk = ?2",
                params![into, from],
            )?;
        }
        IdKind::Artist => {
            conn.execute(
                "UPDATE OR IGNORE song_artist SET rk = ?1 WHERE rk = ?2",
                params![into, from],
            )?;
            conn.execute("DELETE FROM song_artist WHERE rk = ?1", [from])?;
        }
    }
    conn.execute(
        &format!("DELETE FROM {} WHERE {} = ?1", kind.table(), kind.key()),
        [from],
    )?;
    Ok(add_alias(conn, kind, into, &from_id)?)
}

/// Deletes a row and its aliases. Answers whether the row was there.
pub fn purge(conn: &Connection, kind: IdKind, key: i64) -> Result<bool, LibraryError> {
    let sql = format!("DELETE FROM {} WHERE {} = ?1", kind.table(), kind.key());
    Ok(conn.execute(&sql, [key])? > 0)
}

#[cfg(test)]
#[path = "id_authority_tests.rs"]
mod tests;
