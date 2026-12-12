//! What `userdata.db` keeps about playlists that come from files in the music folder: one
//! `playlist_file` row per file (its path, the playlist it fills, whether the file keeps it in
//! step, the fingerprint and the size and time of the file at its last import), and the writes
//! that create or refill such a playlist in one transaction with its row.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use crate::services::user_data::{UserDataError, UserDataStore};

/// Version 7 of `userdata.db`: the `playlist_file` rows, and when each rating was given
/// (`annotation.rated_utc`, Navidrome's `rated_at`, the `daterated` rule fields read it).
pub const PLAYLIST_FILE_V7_SQL: &str = "
        ALTER TABLE annotation ADD COLUMN rated_utc TEXT;
        CREATE TABLE playlist_file (
            path TEXT PRIMARY KEY NOT NULL,
            playlist_id TEXT NOT NULL,
            sync INTEGER NOT NULL DEFAULT 1 CHECK (sync IN (0, 1)),
            imported_hash TEXT NOT NULL DEFAULT '',
            size INTEGER NOT NULL DEFAULT 0,
            mtime_ns INTEGER NOT NULL DEFAULT 0,
            missing INTEGER NOT NULL DEFAULT 0,
            updated_utc TEXT NOT NULL
        );
        CREATE INDEX idx_playlist_file_playlist ON playlist_file(playlist_id);
    ";

/// The words a client hears when it edits the songs of a playlist its file keeps in step.
pub const SYNCED_WORDS: &str = "This playlist comes from a playlist file in the music folder, so its songs change only when the file does.";

/// Whether a playlist's songs come from a file that keeps them in step.
pub fn synced_from_file(conn: &Connection, playlist_id: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT EXISTS (SELECT 1 FROM playlist_file WHERE playlist_id = ?1 AND sync = 1)")?
        .query_row([playlist_id], |row| row.get::<_, bool>(0))
}

/// The refusal for a track edit of a synced playlist.
pub fn synced_refusal() -> UserDataError {
    UserDataError::InvalidInput(SYNCED_WORDS.to_string())
}

/// One file's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub path: String,
    pub playlist_id: String,
    pub sync: bool,
    pub imported_hash: String,
    pub size: i64,
    pub mtime_ns: i64,
    /// How many of the file's entries matched no song at its last import.
    pub missing: i64,
    pub updated_utc: String,
}

/// A playlist as a playlist rule may name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistRef {
    pub id: String,
    pub owner: String,
    pub public: bool,
    pub smart: bool,
    /// Its rules name another playlist.
    pub uses_playlists: bool,
}

/// Every file row, by path, and every playlist, by id.
pub async fn load(
    store: &UserDataStore,
) -> Result<(HashMap<String, FileRow>, HashMap<String, PlaylistRef>), UserDataError> {
    let store = store.ensure_open().await?;
    let found = store
        .read(|conn| {
            let mut files = HashMap::new();
            let mut stmt = conn.prepare(
                "SELECT path, playlist_id, sync, imported_hash, size, mtime_ns, missing, updated_utc
                 FROM playlist_file",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(FileRow {
                    path: row.get(0)?,
                    playlist_id: row.get(1)?,
                    sync: row.get::<_, i64>(2)? != 0,
                    imported_hash: row.get(3)?,
                    size: row.get(4)?,
                    mtime_ns: row.get(5)?,
                    missing: row.get(6)?,
                    updated_utc: row.get(7)?,
                })
            })?;
            for row in rows {
                let row = row?;
                files.insert(row.path.clone(), row);
            }
            let mut playlists = HashMap::new();
            let mut stmt = conn.prepare("SELECT id, owner, public, rules_json FROM playlist")?;
            let rows = stmt.query_map([], |row| {
                let rules: Option<String> = row.get(3)?;
                let rules = rules.filter(|text| !text.trim().is_empty());
                let uses_playlists = rules
                    .as_deref()
                    .and_then(|text| crate::services::manage::rules::Rules::parse(text).ok())
                    .is_some_and(|parsed| !parsed.uses_playlists().is_empty());
                Ok(PlaylistRef {
                    id: row.get(0)?,
                    owner: row.get(1)?,
                    public: row.get::<_, i64>(2)? != 0,
                    smart: rules.is_some(),
                    uses_playlists,
                })
            })?;
            for row in rows {
                let row = row?;
                playlists.insert(row.id.clone(), row);
            }
            Ok((files, playlists))
        })
        .await?;
    Ok(found)
}

/// What an import writes.
#[derive(Debug, Clone)]
pub struct ImportWrite {
    pub path: String,
    pub size: i64,
    pub mtime_ns: i64,
    pub hash: String,
    pub owner: String,
    /// The name, comment and sharing a new playlist starts with; a playlist already there keeps
    /// its own.
    pub name: String,
    pub comment: String,
    pub public: bool,
    pub content: Content,
    /// How many entries matched no song (0 for smart playlists).
    pub missing: i64,
    pub now_utc: String,
}

/// A playlist file's songs or rules.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Songs(Vec<String>),
    Rules(String),
}

/// What an import did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Imported {
    Added(String),
    Updated(String),
    /// Nothing about the playlist changed; only the file's size and time were noted.
    Unchanged(String),
    /// The playlist was made from this file once and the file no longer keeps it in step.
    NotSynced(String),
}

/// What a file's row notes about the file at its last import.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Noted {
    hash: String,
    size: i64,
    mtime_ns: i64,
    missing: i64,
}

/// Creates the file's playlist, or refills the one it made before (keeping that playlist's
/// name, comment, owner and sharing), and notes the file, all in one transaction. A file whose
/// playlist was deleted makes a new one.
pub async fn write_import(store: &UserDataStore, write: ImportWrite) -> Result<Imported, UserDataError> {
    let live = store.ensure_open().await?;
    let outcome = live
        .write(move |tx| {
            let row: Option<(String, bool, Noted)> = tx
                .query_row(
                    "SELECT playlist_id, sync, imported_hash, size, mtime_ns, missing
                     FROM playlist_file WHERE path = ?1",
                    [&write.path],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get::<_, i64>(1)? != 0,
                            Noted {
                                hash: row.get(2)?,
                                size: row.get(3)?,
                                mtime_ns: row.get(4)?,
                                missing: row.get(5)?,
                            },
                        ))
                    },
                )
                .optional()?;
            let noted_now = Noted {
                hash: write.hash.clone(),
                size: write.size,
                mtime_ns: write.mtime_ns,
                missing: write.missing,
            };
            let row_current = row.as_ref().is_some_and(|(_, _, noted)| *noted == noted_now);
            let existing = match &row {
                Some((id, _, _)) => tx
                    .query_row("SELECT rules_json FROM playlist WHERE id = ?1", [id], |row| {
                        row.get::<_, Option<String>>(0)
                    })
                    .optional()?
                    .map(|rules| (id.clone(), rules)),
                None => None,
            };
            if let (Some((id, false, _)), Some(_)) = (&row, &existing) {
                return Ok(Imported::NotSynced(id.clone()));
            }
            let note = |tx: &Connection, id: &str, fresh: bool| -> rusqlite::Result<()> {
                tx.execute(
                    "INSERT INTO playlist_file
                         (path, playlist_id, sync, imported_hash, size, mtime_ns, missing, updated_utc)
                     VALUES (?1, ?2, 1, ?3, ?4, ?5, ?8, ?6)
                     ON CONFLICT(path) DO UPDATE SET
                         playlist_id = excluded.playlist_id,
                         sync = CASE WHEN ?7 THEN 1 ELSE playlist_file.sync END,
                         imported_hash = excluded.imported_hash,
                         size = excluded.size,
                         mtime_ns = excluded.mtime_ns,
                         missing = excluded.missing,
                         updated_utc = excluded.updated_utc",
                    params![
                        write.path,
                        id,
                        write.hash,
                        write.size,
                        write.mtime_ns,
                        write.now_utc,
                        fresh,
                        write.missing
                    ],
                )?;
                Ok(())
            };
            let same_kind = |rules: &Option<String>| {
                matches!(
                    (
                        &write.content,
                        rules.as_deref().filter(|text| !text.trim().is_empty())
                    ),
                    (Content::Songs(_), None) | (Content::Rules(_), Some(_))
                )
            };
            if let Some((id, rules)) = existing.filter(|(_, rules)| same_kind(rules)) {
                let changed = match &write.content {
                    Content::Songs(songs) => {
                        let mut stmt = tx.prepare_cached(
                            "SELECT song_id FROM playlist_track WHERE playlist_id = ?1 ORDER BY position",
                        )?;
                        let held: Vec<String> = stmt
                            .query_map([&id], |row| row.get(0))?
                            .collect::<rusqlite::Result<_>>()?;
                        drop(stmt);
                        if held == *songs {
                            false
                        } else {
                            tx.execute("DELETE FROM playlist_track WHERE playlist_id = ?1", [&id])?;
                            insert_tracks(tx, &id, songs, &write.now_utc)?;
                            true
                        }
                    }
                    Content::Rules(text) => {
                        if rules.as_deref() == Some(text.as_str()) {
                            false
                        } else {
                            tx.execute(
                                "UPDATE playlist SET rules_json = ?1 WHERE id = ?2",
                                params![text, id],
                            )?;
                            true
                        }
                    }
                };
                if changed {
                    tx.execute(
                        "UPDATE playlist SET updated_utc = ?1 WHERE id = ?2",
                        params![write.now_utc, id],
                    )?;
                }
                if changed || !row_current {
                    note(tx, &id, false)?;
                }
                return Ok(if changed {
                    Imported::Updated(id)
                } else {
                    Imported::Unchanged(id)
                });
            }
            let (prefix, rules) = match &write.content {
                Content::Songs(_) => ("pl", None),
                Content::Rules(text) => ("sp", Some(text.clone())),
            };
            let id = format!("{prefix}-{}", hex::encode(rand::random::<[u8; 8]>()));
            tx.execute(
                "INSERT INTO playlist (id, owner, name, comment, public, rules_json, created_utc, updated_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    id,
                    write.owner,
                    write.name,
                    write.comment,
                    i64::from(write.public),
                    rules,
                    write.now_utc
                ],
            )?;
            if let Content::Songs(songs) = &write.content {
                insert_tracks(tx, &id, songs, &write.now_utc)?;
            }
            note(tx, &id, true)?;
            Ok(Imported::Added(id))
        })
        .await?;
    if !matches!(outcome, Imported::Unchanged(_) | Imported::NotSynced(_)) {
        store.playlists_changed();
    }
    Ok(outcome)
}

fn insert_tracks(tx: &Connection, id: &str, songs: &[String], now: &str) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO playlist_track (playlist_id, position, song_id, added_utc) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (position, song) in songs.iter().enumerate() {
        stmt.execute(params![id, position as i64, song, now])?;
    }
    Ok(())
}

/// Drops the rows of `paths` whose playlist is gone too (the caller found each file gone), so
/// rows don't pile up for files and playlists that no longer exist. Returns how many went.
pub async fn forget(store: &UserDataStore, paths: Vec<String>) -> Result<usize, UserDataError> {
    if paths.is_empty() {
        return Ok(0);
    }
    let live = store.ensure_open().await?;
    Ok(live
        .write(move |tx| {
            let mut stmt = tx.prepare_cached(
                "DELETE FROM playlist_file WHERE path = ?1
                 AND NOT EXISTS (SELECT 1 FROM playlist WHERE playlist.id = playlist_file.playlist_id)",
            )?;
            let mut gone = 0;
            for path in &paths {
                gone += stmt.execute([path])?;
            }
            Ok(gone)
        })
        .await?)
}

/// Turns a file's keeping-in-step on or off (Navidrome's `sync` flag on a playlist that has a
/// path). Off, the playlist's songs are the owner's to edit and the file no longer refills it.
pub async fn set_sync(store: &UserDataStore, playlist_id: &str, sync: bool) -> Result<bool, UserDataError> {
    let live = store.ensure_open().await?;
    let playlist_id = playlist_id.to_string();
    let changed = live
        .write(move |tx| {
            Ok(tx.execute(
                "UPDATE playlist_file SET sync = ?1 WHERE playlist_id = ?2 AND sync <> ?1",
                params![i64::from(sync), playlist_id],
            )? > 0)
        })
        .await?;
    if changed {
        store.playlists_changed();
    }
    Ok(changed)
}

/// The file a playlist comes from and whether it keeps the playlist in step.
pub async fn file_of(
    store: &UserDataStore,
    playlist_id: &str,
) -> Result<Option<(String, bool)>, UserDataError> {
    if !store.exists_or_open() {
        return Ok(None);
    }
    let live = store.ensure_open().await?;
    let playlist_id = playlist_id.to_string();
    Ok(live
        .read(move |conn| {
            conn.query_row(
                "SELECT path, sync FROM playlist_file WHERE playlist_id = ?1",
                [&playlist_id],
                |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
            )
            .optional()
        })
        .await?)
}
