//! The kinds read straight from the library database, the facts other kinds are checked
//! against, and the "This is fine" marks.

use std::collections::HashMap;

use rusqlite::{Connection, Row, params};

use super::{Ask, Dismissal, Fix, Item, KIND_CAP, Target, fix_ids as ids, meta_line, plural, words};
use crate::services::own_library::meta::HeldAbsences;

/// One kind the database answers: its first items in key order and how many there are.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KindRows {
    pub kind: &'static str,
    pub items: Vec<Item>,
    pub total: usize,
}

/// What the library holds of one song another check named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowFacts {
    pub present: bool,
    pub trashed: bool,
    pub size: i64,
    pub mtime_ns: i64,
}

impl RowFacts {
    /// In the library now: present and not in a trash.
    pub fn live(&self) -> bool {
        self.present && !self.trashed
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryFindings {
    pub kinds: Vec<KindRows>,
    /// Keyed by song id; an id the library does not hold is absent.
    pub facts: HashMap<String, RowFacts>,
    pub dismissed: Vec<Dismissal>,
}

const SONG_COLUMNS: &str = "s.id, s.lib, coalesce(s.rel_path, s.last_rel_path), s.title, s.artist, \
     s.album, s.updated_utc, s.missing_since, s.read_error, s.album_artist, s.year, s.genre, \
     s.track_number";

const MISSING: &str = "s.missing_since IS NOT NULL AND s.missing_kind = 'gone'";
const UNREADABLE: &str = "s.rel_path IS NOT NULL AND s.read_error IS NOT NULL";
/// Present, read, and read without an error: only such a song's tags and length are known.
const READ_OK: &str = "s.rel_path IS NOT NULL AND s.read_error IS NULL AND s.read_at IS NOT NULL";
const MISSING_TAGS: &str = "s.rel_path IS NOT NULL AND s.read_error IS NULL AND s.read_at IS NOT NULL \
     AND (trim(s.title) = '' OR trim(s.album_artist) = '' OR s.year = 0 OR trim(s.genre) = '' \
     OR s.track_number = 0)";
const NO_LENGTH: &str =
    "s.rel_path IS NOT NULL AND s.read_error IS NULL AND s.read_at IS NOT NULL AND s.duration <= 0";

/// Every database kind, the facts of `ids` and the marks, read in one transaction so they agree.
pub fn read_all(conn: &Connection, ids: &[String]) -> rusqlite::Result<LibraryFindings> {
    let read = conn.unchecked_transaction()?;
    let dismissed = dismissed(&read)?;
    let kinds = vec![
        song_kind(&read, "missing", MISSING, missing_item)?,
        song_kind(&read, "unreadable", UNREADABLE, unreadable_item)?,
        no_cover(&read)?,
        song_kind(&read, "missing-tags", MISSING_TAGS, missing_tags_item)?,
        song_kind(&read, "no-length", NO_LENGTH, no_length_item)?,
        no_lyrics(&read)?,
        held(&read, &dismissed)?,
    ];
    let facts = facts(&read, ids)?;
    read.commit()?;
    Ok(LibraryFindings {
        kinds,
        facts,
        dismissed,
    })
}

struct SongRow {
    id: String,
    lib: i64,
    rel: Vec<u8>,
    title: String,
    artist: String,
    album: String,
    updated: i64,
    since: Option<i64>,
    read_error: Option<String>,
    album_artist: String,
    year: i64,
    genre: String,
    track: i64,
}

fn song_row(row: &Row<'_>) -> rusqlite::Result<SongRow> {
    Ok(SongRow {
        id: row.get(0)?,
        lib: row.get(1)?,
        rel: row.get(2)?,
        title: row.get(3)?,
        artist: row.get(4)?,
        album: row.get(5)?,
        updated: row.get(6)?,
        since: row.get(7)?,
        read_error: row.get(8)?,
        album_artist: row.get(9)?,
        year: row.get(10)?,
        genre: row.get(11)?,
        track: row.get(12)?,
    })
}

/// A song kind: the whole count, then the first items in id order, marked songs left out.
fn song_kind(
    conn: &Connection,
    kind: &'static str,
    filter: &str,
    make: fn(SongRow) -> Item,
) -> rusqlite::Result<KindRows> {
    let scope = format!(
        "FROM song s WHERE {filter} AND NOT EXISTS (SELECT 1 FROM attention_dismissed d \
         WHERE d.kind = '{kind}' AND d.key = 'song:' || s.id)"
    );
    let total: i64 = conn.query_row(&format!("SELECT count(*) {scope}"), [], |row| row.get(0))?;
    let mut statement = conn.prepare(&format!(
        "SELECT {SONG_COLUMNS} {scope} ORDER BY s.id LIMIT {KIND_CAP}"
    ))?;
    let items = statement
        .query_map([], song_row)?
        .map(|row| row.map(make))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(KindRows {
        kind,
        items,
        total: usize::try_from(total).unwrap_or(0),
    })
}

fn song_item(kind: &'static str, row: &SongRow) -> Item {
    let mut item = Item::new(kind, format!("song:{}", row.id));
    item.title = song_title(&row.title, &row.rel);
    item.detail = meta_line(&row.artist, &row.album);
    item.song_ids = vec![row.id.clone()];
    item.target = Target::Song {
        lib: row.lib,
        id: row.id.clone(),
        rel: row.rel.clone(),
    };
    item
}

fn missing_item(row: SongRow) -> Item {
    let mut item = song_item("missing", &row);
    item.why = format!("The file is gone from {}.", path_text(&row.rel));
    item.at = row.since;
    item.state = row.since.unwrap_or(0).to_string();
    item.fixes = vec![
        Fix::new(ids::LOOK_FOR_IT, "Look for it", words::LOOK_FOR_IT_DOES),
        Fix::new(ids::REMOVE, "Remove from the library", words::REMOVE_DOES).asking(Ask {
            title: format!("Remove {} from the library?", item.title),
            body: words::REMOVE_BODY.to_string(),
            go: "Remove".to_string(),
        }),
        Fix::fine(),
    ];
    item.seal()
}

fn unreadable_item(row: SongRow) -> Item {
    let mut item = song_item("unreadable", &row);
    let error = row.read_error.clone().unwrap_or_default();
    item.why = if error.trim().is_empty() {
        words::UNREADABLE_WHY.to_string()
    } else {
        format!("Octo couldn't read this file: {}", sentence(&error))
    };
    item.state = format!("{}:{error}", row.updated);
    item.fixes = vec![
        Fix::new(ids::TRY_AGAIN, "Try again", words::TRY_AGAIN_DOES),
        Fix::new(
            ids::FIND_REPLACEMENT,
            "Find a replacement",
            words::FIND_REPLACEMENT_DOES,
        ),
        Fix::new(ids::TRASH, "Move to trash", words::TRASH_DOES),
        Fix::fine(),
    ];
    item.seal()
}

fn missing_tags_item(row: SongRow) -> Item {
    let mut item = song_item("missing-tags", &row);
    let mut gaps = Vec::new();
    if row.title.trim().is_empty() {
        gaps.push("title");
    }
    if row.album_artist.trim().is_empty() {
        gaps.push("album artist");
    }
    if row.year == 0 {
        gaps.push("year");
    }
    if row.genre.trim().is_empty() {
        gaps.push("genre");
    }
    if row.track == 0 {
        gaps.push("track number");
    }
    item.why = format!("Missing: {}.", gaps.join(", "));
    item.state = format!("{}:{}", gaps.join(","), row.updated);
    item.fixes = vec![
        Fix::on_client(ids::LOOK_UP, "Look up", words::LOOK_UP_DOES, "lookup"),
        Fix::on_client(ids::EDIT, "Edit", words::EDIT_DOES, "edit"),
        Fix::fine(),
    ];
    item.seal()
}

fn no_length_item(row: SongRow) -> Item {
    let mut item = song_item("no-length", &row);
    item.why = words::NO_LENGTH_WHY.to_string();
    item.state = row.updated.to_string();
    item.fixes = vec![
        Fix::new(ids::READ_AGAIN, "Read it again", words::READ_AGAIN_DOES),
        Fix::new(ids::TRASH, "Move to trash", words::TRASH_DOES),
        Fix::fine(),
    ];
    item.seal()
}

fn no_lyrics_item(row: SongRow) -> Item {
    let mut item = song_item("no-lyrics", &row);
    item.why = words::NO_LYRICS_WHY.to_string();
    item.state = row.updated.to_string();
    item.fixes = vec![
        Fix::on_client(ids::FIND_LYRICS, "Find lyrics", words::FIND_LYRICS_DOES, "lyrics"),
        Fix::fine(),
    ];
    item.seal()
}

/// Albums with present songs, every one of them read, none with a picture, no folder image.
fn no_cover(conn: &Connection) -> rusqlite::Result<KindRows> {
    const PRESENT: &str = "s.album_fk = a.ak AND s.rel_path IS NOT NULL";
    let scope = format!(
        "FROM album a WHERE a.missing_since IS NULL AND a.embed_art_path IS NULL \
         AND EXISTS (SELECT 1 FROM song s WHERE {PRESENT}) \
         AND NOT EXISTS (SELECT 1 FROM song s WHERE {PRESENT} \
             AND (s.has_cover_art = 1 OR s.read_at IS NULL)) \
         AND NOT EXISTS (SELECT 1 FROM song s JOIN folder f ON f.fk = s.folder_fk \
             WHERE {PRESENT} AND f.images <> '[]') \
         AND NOT EXISTS (SELECT 1 FROM attention_dismissed d \
             WHERE d.kind = 'no-cover' AND d.key = 'album:' || a.id)"
    );
    let total: i64 = conn.query_row(&format!("SELECT count(*) {scope}"), [], |row| row.get(0))?;
    let mut statement = conn.prepare(&format!(
        "SELECT a.id, a.name, a.album_artist, a.updated_utc, \
             (SELECT count(*) FROM song s WHERE {PRESENT}) {scope} ORDER BY a.id LIMIT {KIND_CAP}"
    ))?;
    let items = statement
        .query_map([], |row| {
            let id: String = row.get(0)?;
            let name: String = row.get(1)?;
            let artist: String = row.get(2)?;
            let updated: i64 = row.get(3)?;
            let songs: i64 = row.get(4)?;
            let mut item = Item::new("no-cover", format!("album:{id}"));
            item.title = if name.trim().is_empty() {
                words::UNKNOWN_ALBUM.to_string()
            } else {
                name
            };
            item.detail = meta_line(
                &artist,
                &plural(usize::try_from(songs).unwrap_or(0), "song", "songs"),
            );
            item.why = words::NO_COVER_WHY.to_string();
            item.album_id = Some(id);
            item.state = updated.to_string();
            item.fixes = vec![
                Fix::on_client(ids::FIND_COVER, "Find a cover", words::FIND_COVER_DOES, "cover"),
                Fix::fine(),
            ];
            Ok(item.seal())
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(KindRows {
        kind: "no-cover",
        items,
        total: usize::try_from(total).unwrap_or(0),
    })
}

/// Read songs with no lyrics of their own in a folder the walk listed, whose stem is not among
/// the folder's lyric files. A folder with NULL `lyrics` was never walked, so its songs stay out,
/// as do those of a record that does not parse. Each folder's record is parsed once; past the cap
/// a song is only counted.
fn no_lyrics(conn: &Connection) -> rusqlite::Result<KindRows> {
    let mut statement = conn.prepare(&format!(
        "SELECT {SONG_COLUMNS}, f.lyrics, s.folder_fk FROM song s JOIN folder f ON f.fk = s.folder_fk \
         WHERE {READ_OK} AND s.lyrics IN ('', '[]') AND f.lyrics IS NOT NULL \
         AND NOT EXISTS (SELECT 1 FROM attention_dismissed d \
             WHERE d.kind = 'no-lyrics' AND d.key = 'song:' || s.id) \
         ORDER BY s.id"
    ))?;
    let mut rows = statement.query([])?;
    let mut items = Vec::new();
    let mut total = 0usize;
    // A folder's lyric stems, or None when its record does not parse
    let mut folders: HashMap<i64, Option<Vec<String>>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let folder: i64 = row.get(14)?;
        if let std::collections::hash_map::Entry::Vacant(vacant) = folders.entry(folder) {
            let record: String = row.get(13)?;
            vacant.insert(serde_json::from_str::<Vec<String>>(&record).ok());
        }
        let Some(Some(stems)) = folders.get(&folder) else {
            continue;
        };
        let rel: Vec<u8> = row.get(2)?;
        let stem = stem_of(&rel);
        if stems.contains(&stem) {
            continue;
        }
        total += 1;
        if items.len() < KIND_CAP {
            items.push(no_lyrics_item(song_row(row)?));
        }
    }
    Ok(KindRows {
        kind: "no-lyrics",
        items,
        total,
    })
}

/// One item per library holding absences for its next whole pass. The key names the pass the
/// hold began after, so a later hold shows again even when an earlier one was marked fine.
fn held(conn: &Connection, dismissed: &[Dismissal]) -> rusqlite::Result<KindRows> {
    let mut statement = conn.prepare(
        "SELECT l.lib, l.name, m.value FROM meta m JOIN library l ON m.key = 'held:' || l.lib \
         ORDER BY l.lib",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut items = Vec::new();
    for (lib, name, value) in rows {
        let Ok(held) = serde_json::from_str::<HeldAbsences>(&value) else {
            continue;
        };
        if held.count <= 0 {
            continue;
        }
        let key = format!("held:{lib}:{}", held.since_pass);
        if dismissed
            .iter()
            .any(|mark| mark.kind == "held" && mark.key == key)
        {
            continue;
        }
        let mut item = Item::new("held", key);
        item.title = words::HELD_TITLE.to_string();
        item.detail = format!(
            "{} in {name}",
            plural(usize::try_from(held.count).unwrap_or(0), "song", "songs")
        );
        item.why = words::HELD_WHY.to_string();
        item.state = held.count.to_string();
        item.target = Target::Held;
        item.fixes = vec![
            Fix::new(ids::CHECK_NOW, "Check now", words::CHECK_NOW_DOES),
            Fix::fine(),
        ];
        items.push(item.seal());
    }
    // The list finds and pages items by key as text; `l.lib` order puts 10 before 9 there
    items.sort_by(|a, b| a.key.cmp(&b.key));
    let total = items.len();
    Ok(KindRows {
        kind: "held",
        items,
        total,
    })
}

/// Presence, trash and file facts of the songs `ids` names.
fn facts(conn: &Connection, ids: &[String]) -> rusqlite::Result<HashMap<String, RowFacts>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let list = serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_string());
    let mut statement = conn.prepare(
        "SELECT s.id, s.rel_path IS NOT NULL, coalesce(s.missing_kind = 'trashed', 0), s.size, \
             s.mtime_ns FROM song s WHERE s.id IN (SELECT value FROM json_each(?1))",
    )?;
    statement
        .query_map([list], |row| {
            Ok((
                row.get::<_, String>(0)?,
                RowFacts {
                    present: row.get(1)?,
                    trashed: row.get(2)?,
                    size: row.get(3)?,
                    mtime_ns: row.get(4)?,
                },
            ))
        })?
        .collect()
}

/// Whether song `id` still has the problem a song kind lists, read now. Kinds that are not read
/// from one song row answer false.
pub fn still_listed(conn: &Connection, kind: &str, id: &str) -> rusqlite::Result<bool> {
    let filter = match kind {
        "missing" => MISSING,
        "unreadable" => UNREADABLE,
        "missing-tags" => MISSING_TAGS,
        "no-length" => NO_LENGTH,
        _ => return Ok(false),
    };
    conn.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM song s WHERE s.id = ?1 AND {filter})"),
        [id],
        |row| row.get(0),
    )
}

/// The full paths of the present songs `ids` names, in `ids` order, for the lyrics lookup. A
/// path that is not UTF-8 is left out: the lyrics worker takes text paths.
pub fn song_paths(conn: &Connection, ids: &[String]) -> rusqlite::Result<Vec<String>> {
    let list = serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_string());
    let mut statement = conn.prepare(
        "SELECT l.root, s.rel_path FROM json_each(?1) j \
             JOIN song s ON s.id = j.value JOIN library l ON l.lib = s.lib \
         WHERE s.rel_path IS NOT NULL ORDER BY j.key",
    )?;
    let rows = statement
        .query_map([list], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(root, rel)| {
            let root = String::from_utf8(root).ok()?;
            let rel = String::from_utf8(rel).ok()?;
            Some(format!("{}/{rel}", root.trim_end_matches('/')))
        })
        .collect())
}

/// Every mark, oldest first.
pub fn dismissed(conn: &Connection) -> rusqlite::Result<Vec<Dismissal>> {
    let mut statement = conn.prepare(
        "SELECT kind, key, members, dismissed_by, dismissed_at FROM attention_dismissed \
         ORDER BY dismissed_at, kind, key",
    )?;
    statement
        .query_map([], |row| {
            Ok(Dismissal {
                kind: row.get(0)?,
                key: row.get(1)?,
                members: row.get(2)?,
                by: row.get(3)?,
                at: row.get(4)?,
            })
        })?
        .collect()
}

/// Marks an item fine; marking it again records who and when anew.
pub fn dismiss(conn: &Connection, mark: &Dismissal) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO attention_dismissed (kind, key, members, dismissed_by, dismissed_at) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (kind, key) DO UPDATE SET members = excluded.members, \
             dismissed_by = excluded.dismissed_by, dismissed_at = excluded.dismissed_at",
        params![mark.kind, mark.key, mark.members, mark.by, mark.at],
    )?;
    Ok(())
}

/// Lifts a mark; false when there was none.
pub fn undismiss(conn: &Connection, kind: &str, key: &str) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "DELETE FROM attention_dismissed WHERE kind = ?1 AND key = ?2",
        params![kind, key],
    )? > 0)
}

fn file_name(rel: &[u8]) -> &[u8] {
    match rel.iter().rposition(|byte| *byte == b'/') {
        Some(at) => &rel[at + 1..],
        None => rel,
    }
}

fn path_text(rel: &[u8]) -> String {
    String::from_utf8_lossy(rel).into_owned()
}

/// The song's title, or its file name when the title is blank.
fn song_title(title: &str, rel: &[u8]) -> String {
    if title.trim().is_empty() {
        String::from_utf8_lossy(file_name(rel)).into_owned()
    } else {
        title.to_string()
    }
}

/// A file name without its last extension, as the folder walk records lyric files: a name with
/// no dot past its first byte stays whole.
fn stem_of(rel: &[u8]) -> String {
    let name = String::from_utf8_lossy(file_name(rel));
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[..dot].to_string(),
        _ => name.into_owned(),
    }
}

/// The text as a sentence: trimmed, with a closing stop.
fn sentence(text: &str) -> String {
    let text = text.trim();
    if text.ends_with(['.', '!', '?']) {
        text.to_string()
    } else {
        format!("{text}.")
    }
}

#[cfg(test)]
#[path = "sql_tests.rs"]
mod tests;
