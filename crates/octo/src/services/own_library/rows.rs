//! The song, folder, album, artist and genre rows a pass and ingest write, the same way for
//! both: insert a file, a row taking a file, a move by row key, a read failure, a row going
//! missing, a missing row's path claim, the matcher for one file, and the album and artist
//! refresh.
//! Every function runs inside the caller's write transaction.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use octo_library::LibPath;
use octo_library::facts::{ArtistCredit, SongFacts};
use octo_library::ids;
use octo_library::matcher::{self, MatchKey, MatchRow};
use octo_library::read::{AlbumSong, DeriveInput, ErrorClass, RawRead, ReadError};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use super::cover;
use super::cover_v;
use super::error::LibraryError;
use super::facts_sql::{
    ALBUM_FACT_COLUMNS, SONG_FACT_COLUMNS, album_fact_values, assignments_sql, columns_sql, placeholders_sql,
    song_fact_values, song_facts_from_row,
};
use super::id_authority::{self, IdKind};
use super::id_moves;
use super::kinds::{CreatedSource, IdOrigin, MissingKind, ReadErrorKind, Taint};
use super::meta::{self, LibraryRow};
use super::scanner::{AlbumDates, ReadFile, ReaderSet};
use super::schema;
use super::seam_types::{FsStat, to_stored};
use super::walk::{FolderSeen, SidecarSeen};

/// What a write does to a row's taint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaintWrite {
    Keep,
    /// The taint kind and the pass number that set it.
    Set(Taint, i64),
}

/// A new song row's own values; the file gives the rest.
#[derive(Clone, Copy, Debug)]
pub struct NewSong<'a> {
    pub id: &'a str,
    pub id_source: IdOrigin,
    /// The pass that inserts the row; `None` for ingest.
    pub created_pass: Option<i64>,
    /// When the song counts as added: now, or when its file was made on a first scan.
    pub now_ms: i64,
    pub taint: TaintWrite,
}

/// The columns a row takes from a file, in [`file_values`] order.
const FILE_COLUMNS: &[&str] = &[
    "rel_path",
    "last_rel_path",
    "folder_fk",
    "dev",
    "ino",
    "size",
    "mtime_ns",
    "ctime_ns",
    "read_at",
    "racy",
    "extract_key",
    "extract_source",
    "derive_key",
    "raw",
    "raw_cut",
    "raw_lyrics",
    "read_error",
    "read_error_kind",
    "missing_since",
    "missing_kind",
    "claim_released",
    "updated_utc",
];

fn size_of(stat: &FsStat) -> i64 {
    i64::try_from(stat.size).unwrap_or(i64::MAX)
}

fn ms(ns: i64) -> i64 {
    ns.div_euclid(1_000_000)
}

fn file_values(file: &ReadFile, folder_fk: i64) -> Vec<Value> {
    vec![
        Value::Blob(file.path.as_bytes().to_vec()),
        Value::Blob(file.path.as_bytes().to_vec()),
        Value::Integer(folder_fk),
        Value::Integer(to_stored(file.stat.dev)),
        Value::Integer(to_stored(file.stat.ino)),
        Value::Integer(size_of(&file.stat)),
        Value::Integer(file.stat.mtime_ns),
        Value::Integer(file.stat.ctime_ns),
        Value::Integer(file.read_at_ms),
        Value::Integer(i64::from(file.racy)),
        Value::Text(file.extract_key.clone()),
        Value::Text(file.raw.source.name().to_owned()),
        Value::Text(file.derive_key.clone()),
        Value::Text(file.stored.raw.clone()),
        Value::Integer(i64::from(file.stored.raw_cut)),
        file.stored.raw_lyrics.clone().map_or(Value::Null, Value::Text),
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Integer(0),
        // Navidrome's `updated_at` follows the file's modification time.
        Value::Integer(ms(file.stat.mtime_ns)),
    ]
}

/// When a file was made, for a song the library's first scan finds: its birth time, else its
/// modification time, never after `now_ms`; `now_ms` when the disk gives neither.
pub fn file_made_ms(stat: &FsStat, now_ms: i64) -> i64 {
    [stat.birth_ns, Some(stat.mtime_ns)]
        .into_iter()
        .flatten()
        .map(ms)
        .find(|made| *made > 0)
        .map_or(now_ms, |made| made.min(now_ms))
}

/// Whether no pass before `pass` put a song in the library: `pass` is its first scan, also when
/// it goes on after a stop or when earlier ones found an empty folder.
pub fn holds_no_earlier_pass(conn: &Connection, lib: i64, pass: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM song WHERE lib = ?1 AND created_pass IS NOT NULL
             AND created_pass != ?2)",
        params![lib, pass],
        |row| row.get(0),
    )
}

/// The songs a first scan inserted at its end take their files' times, as its batches gave
/// theirs, and their albums and artists follow.
pub fn date_pass_by_files(conn: &Connection, lib: i64, pass: i64) -> Result<(), LibraryError> {
    let songs: Vec<(i64, i64)> = conn
        .prepare(
            "SELECT sk, CASE WHEN created_source = 'birth' AND birth_utc > 0 THEN birth_utc
                             ELSE mtime_ns / 1000000 END AS made
             FROM song WHERE lib = ?1 AND created_pass = ?2
               AND created_source IN ('birth', 'first-sight') AND made > 0 AND made < created_utc",
        )?
        .query_map(params![lib, pass], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (sk, made) in &songs {
        conn.prepare_cached("UPDATE song SET created_utc = ?1 WHERE sk = ?2")?
            .execute(params![made, sk])?;
    }
    let keys: Vec<i64> = songs.into_iter().map(|(sk, _)| sk).collect();
    date_albums_by_songs(conn, &keys)
}

/// The albums and artists of `songs` count as added no later than their oldest song. A date
/// brought from Navidrome stays.
pub fn date_albums_by_songs(conn: &Connection, songs: &[i64]) -> Result<(), LibraryError> {
    for ak in albums_of(conn, songs)? {
        conn.prepare_cached(
            "UPDATE album SET created_utc = oldest.at
             FROM (SELECT MIN(created_utc) AS at FROM song WHERE album_fk = ?1) AS oldest
             WHERE album.ak = ?1 AND album.created_source NOT IN ('adopted', 'imported')
               AND album.created_utc > oldest.at",
        )?
        .execute([ak])?;
    }
    for sk in songs {
        conn.prepare_cached(
            "UPDATE artist SET created_utc = s.created_utc
             FROM (SELECT created_utc FROM song WHERE sk = ?1) AS s
             WHERE artist.rk IN (SELECT rk FROM song_artist WHERE sk = ?1)
               AND artist.created_utc > s.created_utc",
        )?
        .execute([sk])?;
    }
    Ok(())
}

fn library_of(conn: &Connection, lib: i64) -> Result<LibraryRow, LibraryError> {
    meta::library(conn, lib)?.ok_or(LibraryError::Changed)
}

fn lib_of_song(conn: &Connection, sk: i64) -> Result<i64, LibraryError> {
    conn.query_row("SELECT lib FROM song WHERE sk = ?1", [sk], |row| row.get(0))
        .optional()?
        .ok_or(LibraryError::Changed)
}

/// The path inside Navidrome's library of a path under this root.
pub fn navidrome_path(library: &LibraryRow, rel: &LibPath) -> LibPath {
    if library.navidrome_prefix.is_root() {
        rel.clone()
    } else if rel.is_root() {
        library.navidrome_prefix.clone()
    } else {
        library.navidrome_prefix.join(rel)
    }
}

/// The folder row of `dir` and of every folder above it; answers its key.
pub fn ensure_folder(conn: &Connection, library: &LibraryRow, dir: &LibPath) -> Result<i64, LibraryError> {
    if let Some(fk) = conn
        .query_row(
            "SELECT fk FROM folder WHERE lib = ?1 AND rel_path = ?2",
            params![library.lib, dir.as_bytes()],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        conn.execute(
            "UPDATE folder SET missing_since = NULL WHERE fk = ?1 AND missing_since IS NOT NULL",
            [fk],
        )?;
        return Ok(fk);
    }
    let parent_fk = match dir.parent() {
        Some(parent) if !dir.is_root() => Some(ensure_folder(conn, library, &parent)?),
        _ => None,
    };
    let id = ids::folder_id(library.navidrome_library_id, &navidrome_path(library, dir));
    conn.execute(
        "INSERT INTO folder (id, lib, rel_path, parent_fk) VALUES (?1, ?2, ?3, ?4)",
        params![id, library.lib, dir.as_bytes(), parent_fk],
    )?;
    Ok(conn.last_insert_rowid())
}

fn folder_of(conn: &Connection, library: &LibraryRow, path: &LibPath) -> Result<i64, LibraryError> {
    ensure_folder(conn, library, &path.parent().unwrap_or_else(LibPath::root))
}

/// A listed folder's time, images and sidecar lyric stems.
pub fn update_folder(
    conn: &Connection,
    library: &LibraryRow,
    dir: &LibPath,
    seen: &FolderSeen,
) -> Result<(), LibraryError> {
    let fk = ensure_folder(conn, library, dir)?;
    let images = serde_json::to_string(&seen.images).expect("names serialize");
    let lyrics = serde_json::to_string(&seen.lyrics).expect("names serialize");
    conn.execute(
        "UPDATE folder SET mtime_ns = ?1, images = ?2, lyrics = ?4 WHERE fk = ?3
           AND (mtime_ns != ?1 OR images != ?2 OR lyrics IS NOT ?4)",
        params![seen.mtime_ns, images, fk, lyrics],
    )?;
    set_folder_cover(conn, fk, &seen.sidecar)?;
    Ok(())
}

/// A folder's stored sidecar version.
fn folder_cover(conn: &Connection, fk: i64) -> Result<Option<String>, LibraryError> {
    Ok(conn
        .prepare_cached("SELECT cover_v FROM folder WHERE fk = ?1")?
        .query_row([fk], |row| row.get::<_, Option<String>>(0))
        .optional()?
        .flatten())
}

/// A song's version from a fresh read: its embedded pictures' when it has any, else its folder's
/// sidecar version. A read taken from the store carries no picture marks, so a song with pictures
/// keeps the version it holds.
fn write_song_cover(conn: &Connection, sk: i64, file: &ReadFile, folder_fk: i64) -> Result<(), LibraryError> {
    let version = if file.raw.has_picture {
        if file.reused {
            return Ok(());
        }
        cover_v::of_read(&file.raw, file.stat.size, file.stat.mtime_ns)
    } else {
        folder_cover(conn, folder_fk)?
    };
    conn.prepare_cached("UPDATE song SET cover_v = ?1 WHERE sk = ?2 AND cover_v IS NOT ?1")?
        .execute(params![version, sk])?;
    Ok(())
}

/// The folder takes its sidecar version as the listing read it; its present songs with pictures
/// and no version are versioned by their stored stat, and the albums that can show the folder's
/// images, with their songs without pictures, are versioned again.
fn set_folder_cover(conn: &Connection, fk: i64, sidecar: &SidecarSeen) -> Result<(), LibraryError> {
    let moved = match sidecar {
        SidecarSeen::Read(version) => {
            conn.prepare_cached("UPDATE folder SET cover_v = ?1 WHERE fk = ?2 AND cover_v IS NOT ?1")?
                .execute(params![version, fk])?
                > 0
        }
        SidecarSeen::Unread => false,
    };
    let empty: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM song s JOIN folder f ON f.fk = s.folder_fk
                 WHERE s.folder_fk = ?1 AND s.rel_path IS NOT NULL AND s.cover_v IS NULL
                   AND f.cover_v IS NOT NULL)",
        )?
        .query_row([fk], |row| row.get(0))?;
    let unversioned: Vec<(i64, i64, i64)> = conn
        .prepare_cached(
            "SELECT sk, size, mtime_ns FROM song WHERE folder_fk = ?1 AND rel_path IS NOT NULL
               AND has_cover_art = 1 AND cover_v IS NULL",
        )?
        .query_map([fk], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (sk, size, mtime_ns) in &unversioned {
        let version = cover_v::whole_file(u64::try_from(*size).unwrap_or(0), *mtime_ns);
        conn.prepare_cached("UPDATE song SET cover_v = ?1 WHERE sk = ?2")?
            .execute(params![version, sk])?;
    }
    if !moved && !empty && unversioned.is_empty() {
        return Ok(());
    }
    let mut albums: BTreeSet<i64> = conn
        .prepare_cached(
            "SELECT DISTINCT album_fk FROM song WHERE folder_fk = ?1 AND rel_path IS NOT NULL
               AND album_fk IS NOT NULL",
        )?
        .query_map([fk], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    albums.extend(cover::albums_in_children(conn, fk)?);
    for ak in albums {
        set_album_cover(conn, ak)?;
    }
    Ok(())
}

/// The album's version over the distinct versions of its present songs' pictures and of the
/// folders whose images it can show. Its songs without a picture take their folder's when that
/// shows a front image, else the album's.
pub fn set_album_cover(conn: &Connection, ak: i64) -> Result<(), LibraryError> {
    let folders = cover::album_folders(conn, ak)?;
    let mut parts: Vec<Option<String>> = conn
        .prepare_cached(
            "SELECT DISTINCT cover_v FROM song
             WHERE album_fk = ?1 AND rel_path IS NOT NULL AND has_cover_art = 1",
        )?
        .query_map([ak], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    parts.extend(folders.iter().map(|folder| folder.version.clone()));
    let version = cover_v::album(parts.iter().flatten().map(String::as_str));
    conn.prepare_cached("UPDATE album SET cover_v = ?1 WHERE ak = ?2 AND cover_v IS NOT ?1")?
        .execute(params![version, ak])?;
    for folder in &folders {
        let shown = if folder.has_front() {
            &folder.version
        } else {
            &version
        };
        conn.prepare_cached(
            "UPDATE song SET cover_v = ?1 WHERE album_fk = ?2 AND folder_fk = ?3 AND rel_path IS NOT NULL
               AND has_cover_art IS NOT 1 AND cover_v IS NOT ?1",
        )?
        .execute(params![shown, ak, folder.fk])?;
    }
    Ok(())
}

/// A folder a song left: once none is in it, the images above it can become those of the album
/// left beside it.
fn left_folder(conn: &Connection, from: Option<i64>, to: i64) -> Result<(), LibraryError> {
    let Some(from) = from.filter(|from| *from != to) else {
        return Ok(());
    };
    let held: bool = conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM song WHERE folder_fk = ?1 AND rel_path IS NOT NULL)")?
        .query_row([from], |row| row.get(0))?;
    if !held {
        for ak in cover::albums_around(conn, &BTreeSet::from([from]))? {
            set_album_cover(conn, ak)?;
        }
    }
    Ok(())
}

fn folder_of_song(conn: &Connection, sk: i64) -> Result<Option<i64>, LibraryError> {
    Ok(conn
        .prepare_cached("SELECT folder_fk FROM song WHERE sk = ?1")?
        .query_row([sk], |row| row.get(0))?)
}

/// Folders of a library the listing did not reach, under the listed scope, go missing.
pub fn mark_folders_missing(
    conn: &Connection,
    lib: i64,
    gone: &[LibPath],
    now_ms: i64,
) -> Result<(), LibraryError> {
    for dir in gone {
        conn.execute(
            "UPDATE folder SET missing_since = ?1 WHERE lib = ?2 AND rel_path = ?3 AND missing_since IS NULL",
            params![now_ms, lib, dir.as_bytes()],
        )?;
    }
    Ok(())
}

fn taint_values(taint: TaintWrite) -> Option<(Value, Value)> {
    match taint {
        TaintWrite::Keep => None,
        TaintWrite::Set(kind, pass) => Some((Value::Text(kind.name().to_owned()), Value::Integer(pass))),
    }
}

/// Inserts a song at `file.path` with its folder rows, stat, read, facts and links. The birth
/// time is the file's, else first sight at `now_ms`. Answers the row key.
pub fn insert_song(
    conn: &Connection,
    lib: i64,
    file: &ReadFile,
    new: NewSong<'_>,
) -> Result<i64, LibraryError> {
    let library = library_of(conn, lib)?;
    let folder_fk = folder_of(conn, &library, &file.path)?;
    let (birth_utc, created_source) = match file.stat.birth_ns {
        Some(birth) => (ms(birth), CreatedSource::Birth),
        None => (new.now_ms, CreatedSource::FirstSight),
    };
    let (taint, taint_pass) = match new.taint {
        TaintWrite::Keep => (Value::Null, Value::Null),
        TaintWrite::Set(kind, pass) => (Value::Text(kind.name().to_owned()), Value::Integer(pass)),
    };
    let own = [
        "id",
        "id_source",
        "lib",
        "birth_utc",
        "created_pass",
        "created_utc",
        "created_source",
        "taint",
        "taint_pass",
    ];
    let mut columns: Vec<&str> = own.to_vec();
    columns.extend_from_slice(FILE_COLUMNS);
    columns.extend_from_slice(SONG_FACT_COLUMNS);
    let mut values = vec![
        Value::Text(new.id.to_owned()),
        Value::Text(new.id_source.name().to_owned()),
        Value::Integer(lib),
        Value::Integer(birth_utc),
        new.created_pass.map_or(Value::Null, Value::Integer),
        Value::Integer(new.now_ms),
        Value::Text(created_source.name().to_owned()),
        taint,
        taint_pass,
    ];
    values.extend(file_values(file, folder_fk));
    values.extend(song_fact_values(&file.facts));
    let sql = format!(
        "INSERT INTO song ({}) VALUES ({})",
        columns_sql(&columns),
        placeholders_sql(&columns, 1)
    );
    conn.execute(&sql, params_from_iter(values))?;
    let sk = conn.last_insert_rowid();
    write_song_cover(conn, sk, file, folder_fk)?;
    write_links(conn, sk, &file.facts, new.now_ms)?;
    Ok(sk)
}

/// The row takes the file: its path, folder, stat, read, facts and links; it is present again
/// and its read error goes; its id, birth and creation are kept. The path must be free of other
/// present rows.
pub fn take_file(
    conn: &Connection,
    sk: i64,
    file: &ReadFile,
    now_ms: i64,
    taint: TaintWrite,
) -> Result<(), LibraryError> {
    let lib = lib_of_song(conn, sk)?;
    let library = library_of(conn, lib)?;
    let folder_fk = folder_of(conn, &library, &file.path)?;
    let was_in = folder_of_song(conn, sk)?;
    let mut values = file_values(file, folder_fk);
    values.extend(song_fact_values(&file.facts));
    let mut assignments = format!(
        "{}, {}",
        assignments_sql(FILE_COLUMNS, 1),
        assignments_sql(SONG_FACT_COLUMNS, FILE_COLUMNS.len() + 1)
    );
    if let Some((kind, pass)) = taint_values(taint) {
        let at = values.len() + 1;
        assignments.push_str(&format!(", taint = ?{at}, taint_pass = ?{}", at + 1));
        values.push(kind);
        values.push(pass);
    }
    values.push(Value::Integer(sk));
    let sql = format!("UPDATE song SET {assignments} WHERE sk = ?{}", values.len());
    if conn.execute(&sql, params_from_iter(values))? == 0 {
        return Err(LibraryError::Changed);
    }
    write_song_cover(conn, sk, file, folder_fk)?;
    left_folder(conn, was_in, folder_fk)?;
    write_links(conn, sk, &file.facts, now_ms)
}

/// The row moves to `to` with the stat after the move: path, folder and stat change, the facts
/// are derived again from the stored read for the new path with no file read (the folder can
/// take part in ids); taint, read error, id and dates are kept. A row whose stored read was cut
/// keeps its facts and is queued to be read again.
pub fn move_row(
    conn: &Connection,
    readers: &ReaderSet,
    sk: i64,
    to: &LibPath,
    stat: &FsStat,
    now_ms: i64,
) -> Result<(), LibraryError> {
    let (lib, raw, raw_lyrics, raw_cut): (i64, Option<String>, Option<String>, bool) = conn
        .query_row(
            "SELECT lib, raw, raw_lyrics, raw_cut FROM song WHERE sk = ?1",
            [sk],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?
        .ok_or(LibraryError::Changed)?;
    let library = library_of(conn, lib)?;
    let folder_fk = folder_of(conn, &library, to)?;
    let was_in = folder_of_song(conn, sk)?;
    conn.execute(
        "UPDATE song SET rel_path = ?1, last_rel_path = ?1, folder_fk = ?2, dev = ?3, ino = ?4,
             size = ?5, mtime_ns = ?6, ctime_ns = ?7, missing_since = NULL, missing_kind = NULL,
             claim_released = 0
         WHERE sk = ?8",
        params![
            to.as_bytes(),
            folder_fk,
            to_stored(stat.dev),
            to_stored(stat.ino),
            size_of(stat),
            stat.mtime_ns,
            stat.ctime_ns,
            sk
        ],
    )?;
    left_folder(conn, was_in, folder_fk)?;
    let read = raw
        .as_deref()
        .and_then(|raw| RawRead::from_stored(raw, raw_lyrics.as_deref()));
    match read {
        Some(read) if !raw_cut => {
            let facts = readers
                .deriver
                .derive(
                    &DeriveInput {
                        raw: &read,
                        navidrome_path: &navidrome_path(&library, to),
                        navidrome_library_id: library.navidrome_library_id,
                    },
                    &readers.settings,
                    &readers.rules,
                )
                .map_err(|error| LibraryError::Stored {
                    key: format!("song {sk} raw"),
                    reason: error.reason,
                })?;
            let mut values = song_fact_values(&facts);
            values.push(Value::Text(readers.derive_key.clone()));
            values.push(Value::Integer(sk));
            let sql = format!(
                "UPDATE song SET {}, derive_key = ?{} WHERE sk = ?{}",
                assignments_sql(SONG_FACT_COLUMNS, 1),
                SONG_FACT_COLUMNS.len() + 1,
                SONG_FACT_COLUMNS.len() + 2
            );
            conn.execute(&sql, params_from_iter(values))?;
            write_links(conn, sk, &facts, now_ms)
        }
        _ => {
            conn.execute("UPDATE song SET derive_key = '' WHERE sk = ?1", [sk])?;
            Ok(())
        }
    }
}

/// A row the matcher paired with a missing row merges into it: the old row takes the young
/// row's library, path, stat, read, facts, taint and links and keeps its id, birth and creation;
/// the young row goes and its id becomes an alias of the old one.
pub fn merge_young(conn: &Connection, young: i64, old: i64, now_ms: i64) -> Result<(), LibraryError> {
    merge_young_inner(conn, young, old, None, now_ms)
}

/// `merge_young`, and the merge is also queued in `id_merge` under `origin` so user data
/// recorded against the young id follows it.
pub fn merge_young_with(
    conn: &Connection,
    young: i64,
    old: i64,
    origin: &str,
    now_ms: i64,
) -> Result<(), LibraryError> {
    merge_young_inner(conn, young, old, Some(origin), now_ms)
}

fn merge_young_inner(
    conn: &Connection,
    young: i64,
    old: i64,
    origin: Option<&str>,
    now_ms: i64,
) -> Result<(), LibraryError> {
    let (facts, _, _, _) = song_with_links(conn, young)?;
    let mut columns: Vec<&str> = vec!["lib", "album_fk", "taint", "taint_pass", "cover_v"];
    columns.extend_from_slice(FILE_COLUMNS);
    columns.extend_from_slice(SONG_FACT_COLUMNS);
    let list = columns_sql(&columns);
    conn.execute(
        "CREATE TEMP TABLE IF NOT EXISTS young_copy AS SELECT * FROM song WHERE 0",
        [],
    )?;
    conn.execute("DELETE FROM temp.young_copy", [])?;
    conn.execute(
        "INSERT INTO temp.young_copy SELECT * FROM song WHERE sk = ?1",
        [young],
    )?;
    // The young row goes first, which frees its path for the old row.
    match origin {
        Some(origin) => id_moves::merge_song(conn, young, old, origin, now_ms)?,
        None => {
            id_authority::merge_into(conn, IdKind::Song, young, old)?;
        }
    }
    let changed = conn.execute(
        &format!("UPDATE song SET ({list}) = (SELECT {list} FROM temp.young_copy) WHERE sk = ?1"),
        [old],
    )?;
    conn.execute("DELETE FROM temp.young_copy", [])?;
    if changed == 0 {
        return Err(LibraryError::Changed);
    }
    write_links(conn, old, &facts, now_ms)
}

fn error_kind(error: &ReadError) -> ReadErrorKind {
    if error.parse_deadline {
        ReadErrorKind::Deadline
    } else {
        match error.class {
            ErrorClass::Permanent => ReadErrorKind::Permanent,
            ErrorClass::Transient => ReadErrorKind::Transient,
        }
    }
}

/// The row takes `path` and `stat` and stores the read failure; its facts are kept.
pub fn record_read_error(
    conn: &Connection,
    sk: i64,
    path: &LibPath,
    stat: &FsStat,
    error: &ReadError,
    now_ms: i64,
) -> Result<(), LibraryError> {
    let lib = lib_of_song(conn, sk)?;
    let library = library_of(conn, lib)?;
    let folder_fk = folder_of(conn, &library, path)?;
    let changed = conn.execute(
        "UPDATE song SET rel_path = ?1, last_rel_path = ?1, folder_fk = ?2, dev = ?3, ino = ?4,
             size = ?5, mtime_ns = ?6, ctime_ns = ?7, read_at = ?8, read_error = ?9,
             read_error_kind = ?10, missing_since = NULL, missing_kind = NULL, claim_released = 0
         WHERE sk = ?11",
        params![
            path.as_bytes(),
            folder_fk,
            to_stored(stat.dev),
            to_stored(stat.ino),
            size_of(stat),
            stat.mtime_ns,
            stat.ctime_ns,
            now_ms,
            error.reason,
            error_kind(error),
            sk
        ],
    )?;
    if changed == 0 {
        return Err(LibraryError::Changed);
    }
    Ok(())
}

/// A transient failure on a present row: the error is noted, stat and facts kept, so the next
/// pass reads it again.
pub fn note_transient(conn: &Connection, sk: i64, error: &ReadError) -> Result<(), LibraryError> {
    conn.execute(
        "UPDATE song SET read_error = ?1, read_error_kind = ?2 WHERE sk = ?3",
        params![error.reason, error_kind(error), sk],
    )?;
    Ok(())
}

/// The row goes missing because its file went; it keeps its path in `last_rel_path` and its
/// claim on it.
pub fn mark_missing(conn: &Connection, sk: i64, now_ms: i64) -> Result<(), LibraryError> {
    mark_missing_as(conn, sk, now_ms, MissingKind::Gone)
}

/// The row goes missing for `kind`; it keeps its path in `last_rel_path` and its claim on it.
pub fn mark_missing_as(
    conn: &Connection,
    sk: i64,
    now_ms: i64,
    kind: MissingKind,
) -> Result<(), LibraryError> {
    conn.execute(
        "UPDATE song SET rel_path = NULL, missing_since = ?1, missing_kind = ?2, claim_released = 0
         WHERE sk = ?3 AND rel_path IS NOT NULL",
        params![now_ms, kind, sk],
    )?;
    Ok(())
}

/// The missing row claiming `path`: the latest gone first, then the lowest key.
pub fn revive_candidate(conn: &Connection, lib: i64, path: &LibPath) -> Result<Option<i64>, LibraryError> {
    Ok(conn
        .query_row(
            "SELECT sk FROM song
             WHERE lib = ?1 AND rel_path IS NULL AND last_rel_path = ?2 AND claim_released = 0
             ORDER BY missing_since DESC, sk ASC LIMIT 1",
            params![lib, path.as_bytes()],
            |row| row.get(0),
        )
        .optional()?)
}

/// Records that the row `sk` kept its id `octo_id` across a path or file change: a `pairing`
/// row with no outcome yet, under the library the song is in now. Called inside the commit of
/// the change, after the row's library is set. While no adoption reads pairing rows (the store's
/// `PAIRING_OFF` key, set in Octo mode) it writes nothing; a gone song is `Changed` either way.
pub fn record_pairing(
    conn: &Connection,
    sk: i64,
    from: Option<&LibPath>,
    to: &LibPath,
    octo_id: &str,
    pass: i64,
    now_ms: i64,
) -> Result<(), LibraryError> {
    let lib: Option<i64> = conn
        .prepare_cached("SELECT lib FROM song WHERE sk = ?1")?
        .query_row([sk], |row| row.get(0))
        .optional()?;
    let Some(lib) = lib else {
        return Err(LibraryError::Changed);
    };
    if !meta::pairing_followed(conn)? {
        return Ok(());
    }
    conn.prepare_cached(
        "INSERT INTO pairing (lib, sk, from_path, to_path, octo_id, pass, at_utc)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        lib,
        sk,
        from.map(LibPath::as_bytes),
        to.as_bytes(),
        octo_id,
        pass,
        now_ms
    ])?;
    Ok(())
}

/// What the matcher reads of stored rows, by key. A missing row's path is where it was last.
pub fn match_rows(conn: &Connection, sks: &[i64]) -> Result<Vec<MatchRow>, LibraryError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT s.sk, l.navidrome_library_id, COALESCE(s.rel_path, s.last_rel_path), s.size,
                s.created_utc, {}
         FROM song s JOIN library l ON l.lib = s.lib WHERE s.sk = ?1",
        SONG_FACT_COLUMNS
            .iter()
            .map(|column| format!("s.{column}"))
            .collect::<Vec<_>>()
            .join(", ")
    ))?;
    let mut rows = Vec::with_capacity(sks.len());
    for sk in sks {
        let row = statement
            .query_row([sk], |row| {
                let facts = song_facts_from_row(row, 5)?;
                Ok(MatchRow::new(
                    MatchKey::Row(row.get(0)?),
                    row.get(1)?,
                    LibPath::from_bytes(row.get::<_, Vec<u8>>(2)?),
                    &facts,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .optional()?;
        if let Some(row) = row {
            rows.push(row);
        }
    }
    Ok(rows)
}

/// A read file as the matcher sees it.
pub fn match_file(library: &LibraryRow, index: u32, file: &ReadFile, created_ms: i64) -> MatchRow {
    MatchRow::new(
        MatchKey::File(index),
        library.navidrome_library_id,
        file.path.clone(),
        &file.facts,
        size_of(&file.stat),
        created_ms,
    )
}

/// The matcher for one new file against rows already missing in its library: the ported matcher with
/// this file as the only fresh row of its track PID group. `None` for an empty track PID.
pub fn pair_missing(conn: &Connection, lib: i64, file: &ReadFile) -> Result<Option<i64>, LibraryError> {
    if file.facts.track_pid.is_empty() {
        return Ok(None);
    }
    let library = library_of(conn, lib)?;
    let sks: Vec<i64> = conn
        .prepare_cached(
            "SELECT sk FROM song WHERE lib = ?1 AND rel_path IS NULL AND track_pid = ?2 ORDER BY sk",
        )?
        .query_map(params![lib, file.facts.track_pid], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let missing = match_rows(conn, &sks)?;
    let fresh = [match_file(&library, 0, file, i64::MAX)];
    Ok(matcher::pair(&missing, &fresh, &[])
        .into_iter()
        .find_map(|pairing| match pairing.missing {
            MatchKey::Row(sk) => Some(sk),
            MatchKey::File(_) => None,
        }))
}

/// The people a song is found under besides the names on it, from its artist links.
fn searched_credits(conn: &Connection, sk: i64) -> rusqlite::Result<String> {
    conn.prepare_cached(&format!(
        "SELECT {} FROM song s WHERE s.sk = ?1",
        schema::song_credits_sql("s")
    ))?
    .query_row([sk], |row| row.get(0))
}

/// Rewrites a song's artist and genre links from its facts, and what search finds it under when
/// its other credits changed.
pub fn write_links(conn: &Connection, sk: i64, facts: &SongFacts, now_ms: i64) -> Result<(), LibraryError> {
    let before = searched_credits(conn, sk)?;
    conn.execute("DELETE FROM song_artist WHERE sk = ?1", [sk])?;
    for (position, credit) in facts.credits.iter().enumerate() {
        let rk = ensure_artist(conn, credit, now_ms)?;
        conn.execute(
            "INSERT OR IGNORE INTO song_artist (sk, rk, role, sub_role, position)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![sk, rk, credit.role, credit.sub_role, position as i64],
        )?;
    }
    if searched_credits(conn, sk)? != before {
        for table in schema::SEARCH_TABLES
            .iter()
            .filter(|table| table.content == "song")
        {
            table.refill(conn, sk)?;
        }
    }
    conn.execute("DELETE FROM song_genre WHERE sk = ?1", [sk])?;
    for (position, name) in facts.genres.iter().enumerate() {
        let gk = ensure_genre(conn, name)?;
        conn.execute(
            "INSERT OR IGNORE INTO song_genre (sk, gk, position) VALUES (?1, ?2, ?3)",
            params![sk, gk, position as i64],
        )?;
    }
    Ok(())
}

/// The artist row a credit names.
struct Found {
    key: i64,
}

/// The artist row holding a credit's id as its live id, facts kept current (a song that does not
/// name the artist's sort name or MusicBrainz id leaves the one another song gave); with none, a new row
/// (whose insert drops an alias of the same id). An alias never names the row here: an artist
/// merged away is filed under its own id again, never under the row it merged into.
pub fn ensure_artist(conn: &Connection, credit: &ArtistCredit, now_ms: i64) -> Result<i64, LibraryError> {
    if let Some(key) = id_authority::live_key(conn, IdKind::Artist, &credit.artist_id)? {
        let found = Found { key };
        conn.execute(
            "UPDATE artist SET name = ?1, name_key = ?2, order_artist_name = ?4, updated_utc = ?6,
                 sort_artist_name = CASE WHEN ?3 = '' THEN sort_artist_name ELSE ?3 END,
                 mbz_artist_id = CASE WHEN ?5 = '' THEN mbz_artist_id ELSE ?5 END
             WHERE rk = ?7 AND (name != ?1 OR order_artist_name != ?4
                 OR (?3 != '' AND sort_artist_name != ?3) OR (?5 != '' AND mbz_artist_id != ?5))",
            params![
                credit.name,
                ids::go_lower(&credit.name),
                credit.sort_name,
                credit.order_name,
                credit.mbz_artist_id,
                now_ms,
                found.key
            ],
        )?;
        return Ok(found.key);
    }
    conn.execute(
        "INSERT INTO artist (id, name_key, name, sort_artist_name, order_artist_name,
             mbz_artist_id, created_utc, updated_utc)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            credit.artist_id,
            ids::go_lower(&credit.name),
            credit.name,
            credit.sort_name,
            credit.order_name,
            credit.mbz_artist_id,
            now_ms
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The genre row of a name in any spelling. A spelling other than the row's asks for the genres to
/// be named again ([`super::upkeep::name_genres`]).
pub fn ensure_genre(conn: &Connection, name: &str) -> Result<i64, LibraryError> {
    let id = ids::tag_id("genre", name);
    conn.execute(
        "INSERT INTO genre (id, name) VALUES (?1, ?2) ON CONFLICT(id) DO NOTHING",
        params![id, name],
    )?;
    let (gk, shown): (i64, String) =
        conn.query_row("SELECT gk, name FROM genre WHERE id = ?1", [id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    if shown != name {
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, '1') ON CONFLICT(key) DO NOTHING",
            [super::upkeep::GENRES_UNNAMED],
        )?;
    }
    Ok(gk)
}

/// A song's facts with its links, as Navidrome's album derivation reads them.
fn song_with_links(conn: &Connection, sk: i64) -> Result<(SongFacts, LibPath, String, i64), LibraryError> {
    let sql = format!(
        "SELECT COALESCE(s.rel_path, s.last_rel_path), COALESCE(f.id, ''), s.size, {}
         FROM song s LEFT JOIN folder f ON f.fk = s.folder_fk WHERE s.sk = ?1",
        SONG_FACT_COLUMNS
            .iter()
            .map(|column| format!("s.{column}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let (mut facts, path, folder_id, size) = conn.query_row(&sql, [sk], |row| {
        Ok((
            song_facts_from_row(row, 3)?,
            LibPath::from_bytes(row.get::<_, Vec<u8>>(0)?),
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut credits = conn.prepare_cached(
        "SELECT sa.role, sa.sub_role, a.id, a.name, a.sort_artist_name, a.order_artist_name,
                a.mbz_artist_id
         FROM song_artist sa JOIN artist a ON a.rk = sa.rk
         WHERE sa.sk = ?1 ORDER BY sa.role, sa.position",
    )?;
    facts.credits = credits
        .query_map([sk], |row| {
            Ok(ArtistCredit {
                role: row.get(0)?,
                sub_role: row.get(1)?,
                artist_id: row.get(2)?,
                name: row.get(3)?,
                sort_name: row.get(4)?,
                order_name: row.get(5)?,
                mbz_artist_id: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut genres = conn.prepare_cached(
        "SELECT g.name FROM song_genre sg JOIN genre g ON g.gk = sg.gk
         WHERE sg.sk = ?1 ORDER BY sg.position",
    )?;
    facts.genres = genres
        .query_map([sk], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok((facts, path, folder_id, size))
}

/// The album id the library's rule gave a stored song when its facts were derived from its whole
/// read (stored tags keep only album-level mappings, so the rule cannot be run again from them).
fn album_id_of(conn: &Connection, sk: i64) -> Result<String, LibraryError> {
    Ok(conn.query_row("SELECT album_id FROM song WHERE sk = ?1", [sk], |row| row.get(0))?)
}

/// Album and artist rows for these songs and these album keys: each song
/// links to the album its rule names (a new album row when none holds the id); a song that
/// changed album carries the old album's dates to a new one and records `album_moved`; every
/// touched album's facts are derived again from its present songs, and an album with none goes
/// missing. Album dates are set once: 0.64.2's `created_utc` is the oldest song birth, 0.65.0's
/// the oldest song creation with `birth_utc` the oldest birth.
///
/// Refreshes albums without running the full-table artist missing-status sweep (used during
/// per-batch scan commits so we avoid O(N^2) artist scans across batches).
pub fn refresh_albums_without_artist_prune(
    conn: &Connection,
    readers: &ReaderSet,
    lib: i64,
    songs: &[i64],
    albums: &[i64],
    now_ms: i64,
) -> Result<(), LibraryError> {
    let library = library_of(conn, lib)?;
    let pass = meta::get_i64(conn, meta::keys::PASS_COUNTER)?.unwrap_or(0);
    let mut touched: BTreeSet<i64> = albums.iter().copied().collect();
    // New album rows, with the album their first song came from.
    let mut created: BTreeMap<i64, Option<i64>> = BTreeMap::new();
    for sk in songs {
        let Some((song_lib, old)): Option<(i64, Option<i64>)> = conn
            .prepare_cached("SELECT lib, album_fk FROM song WHERE sk = ?1")?
            .query_row([sk], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?
        else {
            continue;
        };
        let album_id = album_id_of(conn, *sk)?;
        let ak = match id_authority::live_key(conn, IdKind::Album, &album_id)? {
            Some(ak) => ak,
            None => {
                conn.prepare_cached(
                    "INSERT INTO album (id, lib, rule, created_utc, updated_utc) VALUES (?1, ?2, ?3, ?4, ?4)",
                )?
                .execute(params![album_id, song_lib, readers.rules.album, now_ms])?;
                let ak = conn.last_insert_rowid();
                created.insert(ak, old);
                ak
            }
        };
        if old != Some(ak) {
            conn.prepare_cached("UPDATE song SET album_fk = ?1 WHERE sk = ?2")?
                .execute(params![ak, sk])?;
            if let Some(old) = old {
                // An old album in another library is refreshed by that library, under its own rules.
                let old_lib: Option<i64> = conn
                    .prepare_cached("SELECT lib FROM album WHERE ak = ?1")?
                    .query_row([old], |row| row.get(0))
                    .optional()?;
                if old_lib.is_none_or(|old_lib| old_lib == lib) {
                    touched.insert(old);
                }
                if let Some(from) = created.get_mut(&ak) {
                    from.get_or_insert(old);
                }
            }
        }
        touched.insert(ak);
    }
    for (ak, from) in &created {
        set_album_dates(conn, readers, *ak, *from, pass, now_ms)?;
    }
    for ak in &touched {
        refresh_album(conn, readers, &library, *ak, now_ms)?;
    }
    let mut folders = BTreeSet::new();
    for ak in &touched {
        folders.extend(
            conn.prepare_cached(
                "SELECT DISTINCT folder_fk FROM song WHERE album_fk = ?1 AND folder_fk IS NOT NULL",
            )?
            .query_map([ak], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        );
    }
    for ak in cover::albums_around(conn, &folders)?.difference(&touched) {
        set_album_cover(conn, *ak)?;
    }
    Ok(())
}

/// Marks artists with no present songs as missing and un-marks artists that gained present songs.
/// Run once at pass end rather than inside every batch commit.
pub fn prune_missing_artists(conn: &Connection, now_ms: i64) -> Result<(), LibraryError> {
    conn.execute(
        "UPDATE artist SET missing_since = ?1 WHERE missing_since IS NULL AND NOT EXISTS (
             SELECT 1 FROM song_artist sa JOIN song s ON s.sk = sa.sk
             WHERE sa.rk = artist.rk AND s.rel_path IS NOT NULL)",
        [now_ms],
    )?;
    conn.execute(
        "UPDATE artist SET missing_since = NULL WHERE missing_since IS NOT NULL AND EXISTS (
             SELECT 1 FROM song_artist sa JOIN song s ON s.sk = sa.sk
             WHERE sa.rk = artist.rk AND s.rel_path IS NOT NULL)",
        [],
    )?;
    Ok(())
}

/// [`prune_missing_artists`] for the named artists only: a door commit re-checks the artists its
/// songs credited before and after, not every artist.
pub fn prune_missing_artists_for(
    conn: &Connection,
    rks: &BTreeSet<i64>,
    now_ms: i64,
) -> Result<(), LibraryError> {
    let mut lose = conn.prepare_cached(
        "UPDATE artist SET missing_since = ?1 WHERE rk = ?2 AND missing_since IS NULL AND NOT EXISTS (
             SELECT 1 FROM song_artist sa JOIN song s ON s.sk = sa.sk
             WHERE sa.rk = artist.rk AND s.rel_path IS NOT NULL)",
    )?;
    let mut keep = conn.prepare_cached(
        "UPDATE artist SET missing_since = NULL WHERE rk = ?1 AND missing_since IS NOT NULL AND EXISTS (
             SELECT 1 FROM song_artist sa JOIN song s ON s.sk = sa.sk
             WHERE sa.rk = artist.rk AND s.rel_path IS NOT NULL)",
    )?;
    for rk in rks {
        lose.execute(params![now_ms, rk])?;
        keep.execute([rk])?;
    }
    Ok(())
}

/// Refreshes albums and prunes/restores missing artist flags in one call.
pub fn refresh_albums(
    conn: &Connection,
    readers: &ReaderSet,
    lib: i64,
    songs: &[i64],
    albums: &[i64],
    now_ms: i64,
) -> Result<(), LibraryError> {
    refresh_albums_without_artist_prune(conn, readers, lib, songs, albums, now_ms)?;
    prune_missing_artists(conn, now_ms)
}

fn set_album_dates(
    conn: &Connection,
    readers: &ReaderSet,
    ak: i64,
    from: Option<i64>,
    pass: i64,
    now_ms: i64,
) -> Result<(), LibraryError> {
    if let Some(old) = from {
        let carried: Option<(String, i64, Option<i64>)> = conn
            .query_row(
                "SELECT id, created_utc, birth_utc FROM album WHERE ak = ?1",
                [old],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((old_id, created, birth)) = carried {
            let birth = match readers.album_dates {
                AlbumDates::OldestBirth => None,
                AlbumDates::OldestCreatedAndBirth => birth,
            };
            conn.execute(
                "UPDATE album SET created_utc = ?1, birth_utc = ?2 WHERE ak = ?3",
                params![created, birth, ak],
            )?;
            let new_id: String =
                conn.query_row("SELECT id FROM album WHERE ak = ?1", [ak], |row| row.get(0))?;
            conn.execute(
                "INSERT INTO album_moved (from_id, to_id, pass, at_utc, created_utc) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![old_id, new_id, pass, now_ms, created],
            )?;
            return Ok(());
        }
    }
    let (oldest_birth, oldest_created): (Option<i64>, Option<i64>) = conn.query_row(
        "SELECT MIN(birth_utc), MIN(created_utc) FROM song WHERE album_fk = ?1",
        [ak],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let (created, birth) = match readers.album_dates {
        AlbumDates::OldestBirth => (oldest_birth.unwrap_or(now_ms), None),
        AlbumDates::OldestCreatedAndBirth => (oldest_created.unwrap_or(now_ms), oldest_birth),
    };
    conn.execute(
        "UPDATE album SET created_utc = ?1, birth_utc = ?2 WHERE ak = ?3",
        params![created, birth, ak],
    )?;
    Ok(())
}

fn refresh_album(
    conn: &Connection,
    readers: &ReaderSet,
    library: &LibraryRow,
    ak: i64,
    now_ms: i64,
) -> Result<(), LibraryError> {
    let sks: Vec<i64> = conn
        .prepare_cached("SELECT sk FROM song WHERE album_fk = ?1 AND rel_path IS NOT NULL ORDER BY sk")?
        .query_map([ak], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if sks.is_empty() {
        conn.execute(
            "UPDATE album SET missing_since = ?1 WHERE ak = ?2 AND missing_since IS NULL",
            params![now_ms, ak],
        )?;
        return Ok(());
    }
    let mut loaded = Vec::with_capacity(sks.len());
    for sk in &sks {
        let (facts, path, folder_id, size) = song_with_links(conn, *sk)?;
        loaded.push((facts, navidrome_path(library, &path), folder_id, size));
    }
    let songs: Vec<AlbumSong<'_>> = loaded
        .iter()
        .map(|(facts, path, folder_id, size)| AlbumSong {
            facts,
            navidrome_path: path,
            folder_id,
            size: *size,
        })
        .collect();
    let facts = readers.deriver.album_of(&songs, &readers.settings);
    let mut values = album_fact_values(&facts);
    let first_extra = values.len() + 1;
    values.push(Value::Integer(now_ms));
    values.push(Value::Integer(ak));
    let sql = format!(
        "UPDATE album SET {}, updated_utc = ?{}, missing_since = NULL WHERE ak = ?{}",
        assignments_sql(ALBUM_FACT_COLUMNS, 1),
        first_extra,
        first_extra + 1
    );
    conn.execute(&sql, params_from_iter(values))?;
    conn.execute("DELETE FROM album_genre WHERE ak = ?1", [ak])?;
    for (position, name) in facts.genres.iter().enumerate() {
        let gk = ensure_genre(conn, name)?;
        conn.execute(
            "INSERT OR IGNORE INTO album_genre (ak, gk, position) VALUES (?1, ?2, ?3)",
            params![ak, gk, position as i64],
        )?;
    }
    for credit in &facts.credits {
        ensure_artist(conn, credit, now_ms)?;
    }
    set_album_cover(conn, ak)
}

/// The album keys a set of songs links to now (taken before a write that may move them).
pub fn albums_of(conn: &Connection, songs: &[i64]) -> Result<Vec<i64>, LibraryError> {
    let mut albums = BTreeSet::new();
    let mut statement = conn.prepare_cached("SELECT album_fk FROM song WHERE sk = ?1")?;
    for sk in songs {
        if let Some(Some(ak)) = statement
            .query_row([sk], |row| row.get::<_, Option<i64>>(0))
            .optional()?
        {
            albums.insert(ak);
        }
    }
    Ok(albums.into_iter().collect())
}

/// Samples up to `limit` present, untainted, non-zero-size, non-zero-mtime songs spread over the
/// library's top-level folders. Intended for reader connections outside any write transaction.
pub fn sample_present(
    conn: &Connection,
    lib: i64,
    limit: usize,
) -> Result<Vec<super::meta::Witness>, LibraryError> {
    let empty = HashSet::new();
    sample_present_excluding(conn, lib, limit, &empty)
}

/// Like [`sample_present`], excluding any paths already checked before spreading up to `limit`
/// witnesses across top-level folders.
pub fn sample_present_excluding(
    conn: &Connection,
    lib: i64,
    limit: usize,
    exclude: &HashSet<LibPath>,
) -> Result<Vec<super::meta::Witness>, LibraryError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT rel_path, size, mtime_ns FROM song
         WHERE lib = ?1
           AND rel_path IS NOT NULL
           AND taint IS NULL
           AND read_error_kind IS NULL
           AND size > 0
           AND mtime_ns != 0
         ORDER BY rel_path",
    )?;
    let rows: Vec<super::meta::Witness> = stmt
        .query_map([lib], |row| {
            Ok(super::meta::Witness {
                path: LibPath::from_bytes(row.get::<_, Vec<u8>>(0)?),
                size: row.get(1)?,
                mtime_ns: row.get(2)?,
            })
        })?
        .filter_map(|item| match item {
            Ok(witness) if exclude.contains(&witness.path) => None,
            other => Some(other),
        })
        .collect::<rusqlite::Result<_>>()?;
    Ok(super::proof::spread_n(&rows, limit))
}

/// Ensures a new song's `ids` draw keeps the id unique; a thin wrapper for one place to mint.
pub fn mint_song_id(
    conn: &Connection,
    reserved: &dyn Fn(&str) -> bool,
    source: &mut dyn ids::IdSource,
) -> Result<String, LibraryError> {
    id_authority::mint_song_id(conn, reserved, source)
}

#[cfg(test)]
#[path = "rows_tests.rs"]
mod tests;
