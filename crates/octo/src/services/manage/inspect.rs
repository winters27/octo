//! What the inspector shows for one song or album: the tags its file holds, file facts, whether
//! Octo can write it and why not, its other copies, what Manage changed on it, and where its
//! lyrics and cover come from.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use octo_library::LibPath;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use super::errors::{ManageError, octo_code};
use super::service::ManageService;
use super::tag_write::{self, ALBUM_KEYS, TAG_KEYS, TagValues};
use crate::services::accounts::Principal;
use crate::services::gate::library_read;
use crate::services::library_server::query::LibraryScope;

pub const READ_ONLY: &str = "This library is read-only, so Octo can't change its files";
pub const NOT_EDITABLE: &str = "Octo can't edit tags in this file type yet.";
pub const LINKED_OUTSIDE: &str =
    "This song is a link to a file outside your libraries, so Octo can't edit it.";
pub const FILE_TOO_LARGE: &str = "This file is too large for Octo to edit safely.";
pub const FILE_MISSING: &str = "This song's file is missing.";
pub const FILE_TRASHED: &str = "This song is in the library's trash.";
pub const FILE_UNREADABLE: &str = "Octo couldn't read this file.";
pub const SONG_NOT_FOUND: &str = "Song not found";
pub const ALBUM_NOT_FOUND: &str = "Album not found";

/// Files over this size are never edited.
pub const EDIT_SIZE_LIMIT: u64 = 1 << 30;
/// How many changes an item's history lists, newest first.
pub const HISTORY_LIMIT: i64 = 20;
/// How many of an album's songs are read for its tags.
pub const ALBUM_READ_LIMIT: i64 = 200;

/// The suffixes whose tags Octo writes. WavPack, APE, Musepack and raw AAC are read only.
const EDITABLE_SUFFIXES: &[&str] = &[
    "mp3", "flac", "m4a", "m4b", "mp4", "alac", "ogg", "oga", "opus", "wav", "aif", "aiff", "aifc",
];

/// The libraries `principal` can see: `None` for every library.
pub fn visible_libs(principal: &Principal) -> Option<Vec<i64>> {
    match LibraryScope::for_principal(principal, None) {
        LibraryScope::All => None,
        LibraryScope::Only(ids) => Some(ids),
    }
}

/// `lib IN (...)` for `alias`, built from numbers only; `1 = 1` for every library and `0 = 1` for
/// none.
pub fn lib_clause(alias: &str, libs: &Option<Vec<i64>>) -> String {
    match libs {
        None => "1 = 1".to_string(),
        Some(ids) if ids.is_empty() => "0 = 1".to_string(),
        Some(ids) => {
            let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
            format!("{alias}.lib IN ({list})")
        }
    }
}

/// One song row as the inspector needs it.
#[derive(Debug, Clone)]
pub struct SongFacts {
    pub sk: i64,
    pub id: String,
    pub lib: i64,
    pub library: String,
    pub root: PathBuf,
    pub rel_path: Option<Vec<u8>>,
    pub last_rel_path: Vec<u8>,
    pub missing: bool,
    pub missing_kind: Option<String>,
    pub read_error: Option<String>,
    pub generation: i64,
    pub mtime_ns: i64,
    pub size: i64,
    pub suffix: String,
    pub bit_rate: i64,
    pub sample_rate: i64,
    pub bit_depth: Option<i64>,
    pub channels: i64,
    pub duration: f64,
    pub lyrics: String,
    pub track_pid: String,
    pub has_cover_art: bool,
    pub folder_images: String,
    pub folder_lyrics: Option<String>,
    pub folder_fk: Option<i64>,
    pub album_fk: Option<i64>,
}

impl SongFacts {
    /// The change stamp the editor sends back: the row's generation, the file's time and size.
    pub fn stamp(&self) -> String {
        stamp_of(self.generation, self.mtime_ns, self.size)
    }

    /// The file's absolute path, or `None` while it is missing.
    pub fn abs_path(&self) -> Option<PathBuf> {
        let rel = self.rel_path.as_ref()?;
        Some(self.root.join(LibPath::from_bytes(rel.clone()).to_os_string()))
    }

    /// The path under the library's root as text, for admins.
    pub fn path_text(&self) -> String {
        let rel = self.rel_path.as_ref().unwrap_or(&self.last_rel_path);
        LibPath::from_bytes(rel.clone()).display().into_owned()
    }

    /// The file name without its extension, as sidecar lyric stems are kept.
    pub fn stem(&self) -> String {
        let rel = self.rel_path.as_ref().unwrap_or(&self.last_rel_path);
        let name = LibPath::from_bytes(rel.clone());
        let name = String::from_utf8_lossy(name.file_name()).into_owned();
        match name.rfind('.') {
            Some(dot) if dot > 0 => name[..dot].to_string(),
            _ => name,
        }
    }
}

/// `"<generation>-<mtime_ns>-<size>"`.
pub fn stamp_of(generation: i64, mtime_ns: i64, size: i64) -> String {
    format!("{generation}-{mtime_ns}-{size}")
}

const SONG_COLUMNS: &str = "s.sk, s.id, s.lib, l.name, l.root, s.rel_path, s.last_rel_path, \
     s.missing_since IS NOT NULL, s.missing_kind, s.read_error, s.generation, s.mtime_ns, s.size, \
     s.suffix, s.bit_rate, s.sample_rate, s.bit_depth, s.channels, s.duration, s.lyrics, \
     s.track_pid, s.has_cover_art, coalesce(f.images, '[]'), f.lyrics, s.folder_fk, s.album_fk";

fn song_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SongFacts> {
    let root: Vec<u8> = row.get(4)?;
    Ok(SongFacts {
        sk: row.get(0)?,
        id: row.get(1)?,
        lib: row.get(2)?,
        library: row.get(3)?,
        root: PathBuf::from(LibPath::from_bytes(root).to_os_string()),
        rel_path: row.get(5)?,
        last_rel_path: row.get(6)?,
        missing: row.get(7)?,
        missing_kind: row.get(8)?,
        read_error: row.get(9)?,
        generation: row.get(10)?,
        mtime_ns: row.get(11)?,
        size: row.get(12)?,
        suffix: row.get(13)?,
        bit_rate: row.get(14)?,
        sample_rate: row.get(15)?,
        bit_depth: row.get(16)?,
        channels: row.get(17)?,
        duration: row.get(18)?,
        lyrics: row.get(19)?,
        track_pid: row.get(20)?,
        has_cover_art: row.get::<_, i64>(21)? != 0,
        folder_images: row.get(22)?,
        folder_lyrics: row.get(23)?,
        folder_fk: row.get(24)?,
        album_fk: row.get(25)?,
    })
}

/// The song with live id or alias `id` in `libs`.
pub fn song_by_id(
    conn: &Connection,
    id: &str,
    libs: &Option<Vec<i64>>,
) -> rusqlite::Result<Option<SongFacts>> {
    let sql = format!(
        "SELECT {SONG_COLUMNS} FROM song s JOIN library l ON l.lib = s.lib \
         LEFT JOIN folder f ON f.fk = s.folder_fk \
         WHERE (s.id = ?1 OR s.sk = (SELECT sk FROM song_alias WHERE id = ?1)) AND {}",
        lib_clause("s", libs)
    );
    conn.query_row(&sql, [id], song_from_row).optional()
}

/// The present songs of album `ak` in `libs`, by disc, track and path, at most `limit`.
pub fn album_songs(
    conn: &Connection,
    ak: i64,
    libs: &Option<Vec<i64>>,
    limit: i64,
) -> rusqlite::Result<Vec<SongFacts>> {
    let sql = format!(
        "SELECT {SONG_COLUMNS} FROM song s JOIN library l ON l.lib = s.lib \
         LEFT JOIN folder f ON f.fk = s.folder_fk \
         WHERE s.album_fk = ?1 AND s.missing_since IS NULL AND {} \
         ORDER BY s.disc_number, s.track_number, s.rel_path LIMIT ?2",
        lib_clause("s", libs)
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params![ak, limit], song_from_row)?;
    rows.collect()
}

/// The album key of live id or alias `id`.
pub fn album_key(conn: &Connection, id: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT ak FROM album WHERE id = ?1 UNION ALL SELECT ak FROM album_alias WHERE id = ?1 LIMIT 1",
        [id],
        |row| row.get(0),
    )
    .optional()
}

/// Whether Octo may write this song's file, and the words when it may not. The file-system
/// checks run on the caller's thread: call from a blocking thread.
pub fn writable(song: &SongFacts, roots: &[PathBuf]) -> Result<(), &'static str> {
    if song.missing {
        return Err(if song.missing_kind.as_deref() == Some("trashed") {
            FILE_TRASHED
        } else {
            FILE_MISSING
        });
    }
    if song.read_error.is_some() {
        return Err(FILE_UNREADABLE);
    }
    if !EDITABLE_SUFFIXES.contains(&song.suffix.to_ascii_lowercase().as_str()) {
        return Err(NOT_EDITABLE);
    }
    if song.size as u64 > EDIT_SIZE_LIMIT {
        return Err(FILE_TOO_LARGE);
    }
    let Some(abs) = song.abs_path() else {
        return Err(FILE_MISSING);
    };
    if root_is_read_only(&song.root) {
        return Err(READ_ONLY);
    }
    if links_outside(&abs, roots) {
        return Err(LINKED_OUTSIDE);
    }
    Ok(())
}

/// Whether the file system holding `root` is mounted read-only.
#[cfg(unix)]
pub fn root_is_read_only(root: &Path) -> bool {
    rustix::fs::statvfs(root)
        .map(|stat| stat.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY))
        .unwrap_or(false)
}

#[cfg(not(unix))]
pub fn root_is_read_only(_root: &Path) -> bool {
    false
}

/// Whether `abs` is a symlink whose target lies under none of `roots` (the library roots and the
/// shared pool). A link into the pool or another library is edited at its target.
pub fn links_outside(abs: &Path, roots: &[PathBuf]) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(abs) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    let Ok(target) = std::fs::canonicalize(abs) else {
        return true;
    };
    !roots.iter().any(|root| {
        std::fs::canonicalize(root)
            .map(|root| target.starts_with(root))
            .unwrap_or(false)
    })
}

/// The file's link count; 1 where the platform does not say.
pub fn link_count(abs: &Path) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(abs).map(|meta| meta.nlink()).unwrap_or(1)
    }
    #[cfg(not(unix))]
    {
        let _ = abs;
        1
    }
}

/// The tag names whose file stores the year only: the original date in an ID3v2.3 tag (MP3, WAV,
/// AIFF). Reads at most the first 4 bytes of an MP3 and walks chunk headers of WAV and AIFF, under
/// the file's shared lock.
pub fn year_only(abs: &Path, suffix: &str) -> Vec<&'static str> {
    let big_endian = match suffix.to_ascii_lowercase().as_str() {
        "mp3" => None,
        "wav" => Some(false),
        "aif" | "aiff" | "aifc" => Some(true),
        _ => return Vec::new(),
    };
    let major = library_read::with_file_lock(abs, || {
        let mut file = std::fs::File::open(abs).ok()?;
        match big_endian {
            None => mp3_id3_major(&mut file),
            Some(big_endian) => chunk_id3_major(&mut file, big_endian),
        }
    });
    if major == Some(3) {
        vec!["originaldate"]
    } else {
        Vec::new()
    }
}

fn mp3_id3_major(file: &mut std::fs::File) -> Option<u8> {
    let mut head = [0u8; 4];
    file.read_exact(&mut head).ok()?;
    (&head[..3] == b"ID3").then_some(head[3])
}

/// The ID3 major version inside a RIFF (`big_endian` false) or AIFF (`big_endian` true) file:
/// chunk headers are walked, at most 4,096 of them, and only the ID3 chunk's first 4 bytes read.
fn chunk_id3_major(file: &mut std::fs::File, big_endian: bool) -> Option<u8> {
    let total = file.metadata().ok()?.len();
    let mut at: u64 = 12;
    for _ in 0..4096 {
        if at + 8 > total {
            return None;
        }
        file.seek(SeekFrom::Start(at)).ok()?;
        let mut header = [0u8; 8];
        file.read_exact(&mut header).ok()?;
        let size_bytes = [header[4], header[5], header[6], header[7]];
        let size = u64::from(if big_endian {
            u32::from_be_bytes(size_bytes)
        } else {
            u32::from_le_bytes(size_bytes)
        });
        if header[..4].eq_ignore_ascii_case(b"id3 ") {
            let mut tag = [0u8; 4];
            file.read_exact(&mut tag).ok()?;
            return (&tag[..3] == b"ID3").then_some(tag[3]);
        }
        at = at.checked_add(8)?.checked_add(size + (size & 1))?;
    }
    None
}

/// Where the song's lyrics come from: `embedded`, `sidecar` (a lyrics file beside it) or `folder`
/// (the album's lyrics folder). `None` when it has none.
pub fn lyrics_source(conn: &Connection, song: &SongFacts) -> rusqlite::Result<Option<&'static str>> {
    if !matches!(song.lyrics.trim(), "" | "[]") {
        return Ok(Some("embedded"));
    }
    let stem = song.stem().to_lowercase();
    let holds = |json: Option<&str>| {
        json.and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
            .is_some_and(|stems| stems.iter().any(|kept| kept.to_lowercase() == stem))
    };
    if holds(song.folder_lyrics.as_deref()) {
        return Ok(Some("sidecar"));
    }
    let Some(folder) = song.folder_fk else {
        return Ok(None);
    };
    let mut statement =
        conn.prepare("SELECT rel_path, lyrics FROM folder WHERE parent_fk = ?1 AND lyrics IS NOT NULL")?;
    let children = statement
        .query_map([folder], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (rel, lyrics) in children {
        let name = LibPath::from_bytes(rel);
        if String::from_utf8_lossy(name.file_name()).eq_ignore_ascii_case("lyrics") && holds(Some(&lyrics)) {
            return Ok(Some("folder"));
        }
    }
    Ok(None)
}

/// Where the song's cover comes from: `embedded`, `sidecar` or `none`.
pub fn cover_source(song: &SongFacts) -> &'static str {
    if song.has_cover_art {
        return "embedded";
    }
    let images: Vec<String> = serde_json::from_str(&song.folder_images).unwrap_or_default();
    if images.is_empty() { "none" } else { "sidecar" }
}

/// Every present copy of the song's track in `libs` (rows with the same track identity), this
/// one first.
pub fn versions(
    conn: &Connection,
    song: &SongFacts,
    libs: &Option<Vec<i64>>,
) -> rusqlite::Result<Vec<Value>> {
    let mut out = vec![version_json(song, true)];
    if song.track_pid.is_empty() {
        return Ok(out);
    }
    let sql = format!(
        "SELECT {SONG_COLUMNS} FROM song s JOIN library l ON l.lib = s.lib \
         LEFT JOIN folder f ON f.fk = s.folder_fk \
         WHERE s.track_pid = ?1 AND s.sk <> ?2 AND s.missing_since IS NULL AND {} ORDER BY s.sk LIMIT 20",
        lib_clause("s", libs)
    );
    let mut statement = conn.prepare(&sql)?;
    let others = statement
        .query_map(params![song.track_pid, song.sk], song_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    out.extend(others.iter().map(|other| version_json(other, false)));
    Ok(out)
}

fn version_json(song: &SongFacts, current: bool) -> Value {
    json!({
        "id": song.id,
        "current": current,
        "suffix": song.suffix,
        "bitRate": song.bit_rate,
        "bitDepth": song.bit_depth,
        "sampleRate": song.sample_rate,
        "size": song.size,
        "library": song.library,
    })
}

/// What Manage changed on song `sk`, newest first: `{what, who, at}`.
pub fn history(conn: &Connection, sk: i64) -> rusqlite::Result<Vec<Value>> {
    let mut statement = conn.prepare(
        "SELECT r.label, r.started_by, coalesce(f.at, r.finished_at, r.created_at) FROM edit_file f \
         JOIN edit_run r ON r.run = f.run \
         WHERE f.sk = ?1 AND f.state = 'done' ORDER BY coalesce(f.at, r.created_at) DESC, f.pk DESC LIMIT ?2",
    )?;
    statement
        .query_map(params![sk, HISTORY_LIMIT], |row| {
            let at: i64 = row.get(2)?;
            Ok(json!({ "what": row.get::<_, String>(0)?, "who": row.get::<_, String>(1)?, "at": iso_ms(at) }))
        })?
        .collect()
}

/// Milliseconds since the epoch as an ISO 8601 UTC time.
pub fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn facts_json(song: &SongFacts, admin: bool) -> Value {
    let mut facts = json!({
        "suffix": song.suffix,
        "bitRate": song.bit_rate,
        "sampleRate": song.sample_rate,
        "bitDepth": song.bit_depth,
        "channels": song.channels,
        "duration": song.duration,
        "size": song.size,
        "library": song.library,
    });
    if admin {
        facts["path"] = Value::String(song.path_text());
    }
    facts
}

/// The tags `values` holds for `keys`, as the inspector edits them; absent tags are left out.
fn tags_json(values: &TagValues, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|key| values.get(*key).map(|value| ((*key).to_string(), value.clone())))
        .collect()
}

/// Tags read from the file under its shared lock, through the scanner's own extractor, keyed as
/// a run's `before` and `after` are. The caller is on a blocking thread.
fn read_tags(song: &SongFacts) -> Option<TagValues> {
    let abs = song.abs_path()?;
    let extractor = tag_write::spare_extractor();
    library_read::with_file_lock(&abs, || {
        let mut file = std::fs::File::open(&abs).map_err(|error| error.to_string())?;
        tag_write::read_values(&*extractor, &mut file, &abs)
    })
    .ok()
}

/// The library roots and the shared pool folder, for the link check.
pub(crate) fn roots_of(conn: &Connection, pool: Option<&Path>) -> rusqlite::Result<Vec<PathBuf>> {
    let mut statement = conn.prepare("SELECT root FROM library")?;
    let mut roots = statement
        .query_map([], |row| row.get::<_, Vec<u8>>(0))?
        .map(|root| root.map(|root| PathBuf::from(LibPath::from_bytes(root).to_os_string())))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if let Some(pool) = pool {
        roots.push(pool.to_path_buf());
    }
    Ok(roots)
}

impl ManageService {
    /// `getManageItem` for `kind` `song` or `album`.
    pub async fn manage_item(
        &self,
        principal: &Principal,
        id: &str,
        kind: &str,
    ) -> Result<Value, ManageError> {
        let store = self.library()?;
        let libs = visible_libs(principal);
        let pool = self.pool_dir();
        let id = id.trim().to_string();
        let album = match kind {
            "song" | "" => false,
            "album" => true,
            _ => {
                return Err(ManageError::new(
                    10,
                    octo_code::BAD_PARAM,
                    "kind must be song or album",
                ));
            }
        };
        let read = store
            .read(move |conn| {
                let roots = roots_of(conn, pool.as_deref())?;
                if album {
                    let Some(ak) = album_key(conn, &id)? else {
                        return Ok(None);
                    };
                    let songs = album_songs(conn, ak, &libs, ALBUM_READ_LIMIT)?;
                    if songs.is_empty() {
                        return Ok(None);
                    }
                    let lyrics = lyrics_source(conn, &songs[0])?;
                    Ok(Some((id, songs, roots, Vec::new(), Vec::new(), lyrics)))
                } else {
                    let Some(song) = song_by_id(conn, &id, &libs)? else {
                        return Ok(None);
                    };
                    let versions = versions(conn, &song, &libs)?;
                    let history = history(conn, song.sk)?;
                    let lyrics = lyrics_source(conn, &song)?;
                    Ok(Some((
                        song.id.clone(),
                        vec![song],
                        roots,
                        versions,
                        history,
                        lyrics,
                    )))
                }
            })
            .await
            .map_err(read_failed)?;
        let Some((live_id, songs, roots, versions, history, lyrics)) = read else {
            let words = if album { ALBUM_NOT_FOUND } else { SONG_NOT_FOUND };
            return Err(ManageError::new(70, octo_code::NOT_FOUND, words));
        };
        let admin = principal.is_admin();
        tokio::task::spawn_blocking(move || {
            item_json(&live_id, album, &songs, &roots, versions, history, lyrics, admin)
        })
        .await
        .map_err(|error| ManageError::new(0, "", format!("Octo couldn't read this item: {error}")))
    }
}

/// The `manageItem` object. Runs on a blocking thread: it reads tags and stats files.
#[allow(clippy::too_many_arguments)]
fn item_json(
    id: &str,
    album: bool,
    songs: &[SongFacts],
    roots: &[PathBuf],
    versions: Vec<Value>,
    history: Vec<Value>,
    lyrics: Option<&'static str>,
    admin: bool,
) -> Value {
    let first = &songs[0];
    let keys: &[&str] = if album { &ALBUM_KEYS } else { &TAG_KEYS };
    let tags = read_tags(first)
        .map(|values| tags_json(&values, keys))
        .unwrap_or_default();
    let mut why: Option<&'static str> = None;
    for song in songs {
        if let Err(words) = writable(song, roots) {
            why = Some(words);
            break;
        }
    }
    let abs = first.abs_path();
    let year_only = abs
        .as_deref()
        .map(|abs| year_only(abs, &first.suffix))
        .unwrap_or_default();
    let link_count = abs.as_deref().map(link_count).unwrap_or(0);
    let facts = if album {
        json!({
            "songCount": songs.len(),
            "duration": songs.iter().map(|song| song.duration).sum::<f64>(),
            "size": songs.iter().map(|song| song.size).sum::<i64>(),
            "library": first.library,
        })
    } else {
        facts_json(first, admin)
    };
    json!({
        "id": id,
        "kind": if album { "album" } else { "song" },
        "tags": tags,
        "stamp": first.stamp(),
        "writable": why.is_none(),
        "writableWhy": why.unwrap_or(""),
        "yearOnly": year_only,
        "facts": facts,
        "linkCount": link_count,
        "lyrics": { "present": lyrics.is_some(), "source": lyrics.unwrap_or("") },
        "versions": versions,
        "history": history,
        "coverSource": cover_source(first),
    })
}

/// A library read that failed, as code 0 with words.
pub fn read_failed(error: impl std::fmt::Display) -> ManageError {
    ManageError::new(0, "", format!("Octo couldn't read its library: {error}"))
}

impl ManageService {
    /// Family's shared pool folder, when the gate has one.
    pub fn pool_dir(&self) -> Option<PathBuf> {
        crate::services::gate::gated_fs::live_roots_snapshot()
            .path_for(crate::services::gate::gated_fs::Target::Pool)
            .map(Path::to_path_buf)
    }
}

/// The song columns [`song_row`] reads, for other Manage reads.
pub(crate) fn song_columns() -> &'static str {
    SONG_COLUMNS
}

/// One song row read with [`song_columns`].
pub(crate) fn song_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SongFacts> {
    song_from_row(row)
}
