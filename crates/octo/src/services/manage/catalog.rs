//! The Manage lists (`getLibraryList`): one page of songs, albums or artists that match the rules, in
//! the asked order, with the count on the first page. The rules, the person's libraries and the kid
//! filter run in one SQL query; rows are only filled in after the page is read, never filtered.

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use super::counts::Counted;
use super::errors::ManageError;
use super::paging::{Hit, ListCtx, MAX_PAGE, bind_playlists, read_all, read_page_with, seed_of};
use super::rules::{Field, Group, MatchMode, RuleUse, Rules, SortKey, check_use, words as rule_words};
use super::rules_sql::{CompileInput, Compiled, ListKind, compile, sorts};
use super::selection::Viewer;
use super::service::ManageService;
use crate::services::library_server::query::format_ms_utc;
use crate::services::own_library::cover_v;
use crate::services::user_data::rule_fns::{AnnCache, AnnRow};

/// Rows per page when `size` is not sent.
pub const DEFAULT_PAGE: usize = 100;

/// The `sort` keys each kind takes; `-` in front sorts descending.
pub const SONG_SORTS: &[&str] = &[
    "title",
    "artist",
    "album",
    "albumartist",
    "disc",
    "track",
    "year",
    "added",
    "duration",
    "playcount",
    "lastplayed",
    "rating",
    "loved",
    "random",
];
pub const ALBUM_SORTS: &[&str] = &[
    "album",
    "albumartist",
    "year",
    "added",
    "duration",
    "playcount",
    "albumrating",
    "albumloved",
];
pub const ARTIST_SORTS: &[&str] = &["artist", "added", "artistrating", "artistloved"];

/// The words the rules compiler refuses the same sorts with.
pub const SONGS_SORT_WORDS: &str = rule_words::SORT_SONGS;
pub const ALBUMS_SORT_WORDS: &str = rule_words::SORT_ALBUMS;
pub const ARTISTS_SORT_WORDS: &str = rule_words::SORT_ARTISTS;

/// Keys per `IN (...)` list.
const CHUNK: usize = 500;

/// What a list request asks for.
#[derive(Debug, Clone)]
pub struct ListAsk {
    pub kind: ListKind,
    /// None: every row the person sees.
    pub rules: Option<Rules>,
    /// The `sort` parameter as sent.
    pub sort: Option<String>,
    /// The `next` value of the previous page.
    pub cursor: Option<String>,
    pub size: usize,
}

/// Rules that match every row.
pub fn no_rules() -> Rules {
    Rules {
        top: Group {
            match_mode: MatchMode::All,
            rules: Vec::new(),
        },
        sort: Vec::new(),
        limit: None,
        limit_percent: None,
        offset: None,
        json_len: 0,
    }
}

/// The order a kind lists in when nothing else is asked.
pub fn default_sort(kind: ListKind) -> Field {
    match kind {
        ListKind::Song => Field::Title,
        ListKind::Album => Field::Album,
        ListKind::Artist => Field::Artist,
    }
}

/// The sort keys for a list: the `sort` parameter (checked against the kind's keys), else the rules'
/// own sort (checked against the same keys), else the kind's default. Ties always break on the row
/// id.
pub fn sort_keys(kind: ListKind, asked: Option<&str>, rules: &Rules) -> Result<Vec<SortKey>, ManageError> {
    let (allowed, refused) = match kind {
        ListKind::Song => (SONG_SORTS, SONGS_SORT_WORDS),
        ListKind::Album => (ALBUM_SORTS, ALBUMS_SORT_WORDS),
        ListKind::Artist => (ARTIST_SORTS, ARTISTS_SORT_WORDS),
    };
    let Some(text) = asked.map(str::trim).filter(|text| !text.is_empty()) else {
        if !rules.sort.is_empty() {
            if rules.sort.iter().any(|key| !sorts(kind, &key.field)) {
                return Err(ManageError::bad_param(refused));
            }
            return Ok(rules.sort.clone());
        }
        return Ok(vec![SortKey {
            field: default_sort(kind),
            desc: false,
        }]);
    };
    let mut keys = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        let (desc, name) = match part.strip_prefix('-') {
            Some(rest) => (true, rest.trim()),
            None => (false, part),
        };
        let name = name.to_ascii_lowercase();
        if !allowed.contains(&name.as_str()) {
            return Err(ManageError::bad_param(refused));
        }
        // An album's or artist's own rating and star sort by the list kind's annotations.
        let field = match name.as_str() {
            "albumrating" | "artistrating" => Field::Rating,
            "albumloved" | "artistloved" => Field::Loved,
            other => Field::parse(other).ok_or_else(|| ManageError::bad_param(refused))?,
        };
        keys.push(SortKey { field, desc });
    }
    Ok(keys)
}

impl ManageService {
    /// One page of the list. The first page (no cursor) also carries `total`, or `totalAtLeast`
    /// when counting ran past its budget.
    pub async fn list(&self, viewer: &Viewer, ask: ListAsk) -> Result<Value, ManageError> {
        let rules = ask.rules.unwrap_or_else(no_rules);
        check_use(&rules, RuleUse::ManageList { admin: viewer.admin })?;
        let sort = sort_keys(ask.kind, ask.sort.as_deref(), &rules)?;
        let cursor = ask.cursor.as_deref();
        let seed = seed_of(cursor)?;
        let size = ask.size.clamp(1, MAX_PAGE);
        let store = self.library()?;
        let user_data = &self.parts.user_data;
        let ctx = ListCtx {
            library: &store,
            user_data,
            accounts: &self.parts.accounts,
        };
        let now_ms = self.now_ms();
        let playlists = bind_playlists(
            ctx,
            &viewer.user,
            &rules,
            None,
            viewer.scope.libs.as_deref(),
            now_ms,
        )
        .await?;
        let compiled = Arc::new(compile(&CompileInput {
            kind: ask.kind,
            rules: &rules,
            sort: &sort,
            scope: &viewer.scope,
            owner: &viewer.user,
            now_ms,
            playlists: &playlists,
            seed,
        })?);
        // One snapshot of the viewer's marks for the whole request: the filter, the walk, the
        // rows' own marks and the count all read it, and the count is kept under the version
        // the snapshot was read at.
        let (ann_version, ann) = user_data.ann_snapshot(&viewer.user).await?;
        let page = read_page_with(ctx, &compiled, Arc::clone(&ann), cursor, size, usize::MAX).await?;
        let keys: Vec<i64> = page.items.iter().map(|hit| hit.row).collect();
        let (kind, admin, libs) = (ask.kind, viewer.admin, viewer.scope.libs.clone());
        let marks = Arc::clone(&ann);
        let items = store
            .read(move |conn| items_of(conn, kind, &keys, &marks, admin, &libs))
            .await?;
        let mut answer = Map::new();
        answer.insert("items".into(), Value::Array(items));
        if let Some(next) = page.next {
            answer.insert("next".into(), next.into());
        }
        if cursor.is_none() {
            let commits = self.parts.own_library.state().get().commits;
            match self
                .counts
                .count_with(ctx, &compiled, Some(ann_version), ann, commits, now_ms)
                .await?
            {
                Counted::Exact(total) => answer.insert("total".into(), total.into()),
                Counted::AtLeast(floor) => answer.insert("totalAtLeast".into(), floor.into()),
            };
        }
        Ok(Value::Object(answer))
    }
}

/// `?, ?, ?` for `count` values.
pub fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

/// A SQL test that `<alias>.lib` is one of `libs` (None: every library). The ids are numbers, so
/// they are written into the text.
pub fn lib_clause(alias: &str, libs: &Option<Vec<i64>>) -> String {
    match libs {
        None => "1 = 1".to_string(),
        Some(ids) if ids.is_empty() => "0 = 1".to_string(),
        Some(ids) => {
            let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
            format!("{alias}.lib IN ({list})")
        }
    }
}

/// Every row the compiled rules show `owner`, in order (row key and id); at most `want` when it
/// is set. The paging reads set the annotation and id-set scopes themselves.
pub async fn walk_keys(
    ctx: ListCtx<'_>,
    owner: &str,
    compiled: &Arc<Compiled>,
    want: Option<usize>,
) -> Result<Vec<Hit>, ManageError> {
    Ok(read_all(ctx, owner, compiled, want.unwrap_or(usize::MAX)).await?)
}

/// The ids of row keys, in the keys' order; keys with no row are left out.
pub fn ids_of(conn: &Connection, kind: ListKind, keys: &[i64]) -> rusqlite::Result<Vec<(i64, String)>> {
    let (table, key) = match kind {
        ListKind::Song => ("song", "sk"),
        ListKind::Album => ("album", "ak"),
        ListKind::Artist => ("artist", "rk"),
    };
    let mut found: HashMap<i64, String> = HashMap::with_capacity(keys.len());
    for chunk in keys.chunks(CHUNK) {
        let sql = format!(
            "SELECT {key}, id FROM {table} WHERE {key} IN ({})",
            placeholders(chunk.len())
        );
        let mut statement = conn.prepare(&sql)?;
        let mut rows = statement.query(params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            found.insert(row.get(0)?, row.get(1)?);
        }
    }
    Ok(keys
        .iter()
        .filter_map(|key| found.remove(key).map(|id| (*key, id)))
        .collect())
}

/// The list items of row keys, in the keys' order, with `ann`'s stars, ratings and plays.
pub fn items_of(
    conn: &Connection,
    kind: ListKind,
    keys: &[i64],
    ann: &AnnCache,
    admin: bool,
    libs: &Option<Vec<i64>>,
) -> rusqlite::Result<Vec<Value>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    match kind {
        ListKind::Song => song_items(conn, keys, ann, admin),
        ListKind::Album => album_items(conn, keys, ann),
        ListKind::Artist => artist_items(conn, keys, ann, libs),
    }
}

fn put(item: &mut Map<String, Value>, key: &str, value: impl Into<Value>) {
    item.insert(key.to_string(), value.into());
}

fn put_marks(item: &mut Map<String, Value>, mark: Option<&AnnRow>) {
    let blank = AnnRow::default();
    let mark = mark.unwrap_or(&blank);
    put(item, "userRating", mark.rating);
    put(item, "playCount", mark.play_count);
    if mark.starred {
        put(item, "starred", mark.starred_utc.clone().unwrap_or_default());
    }
}

/// Whole seconds of a stored length.
fn seconds(duration: f64) -> i64 {
    if duration.is_finite() && duration > 0.0 {
        duration.round() as i64
    } else {
        0
    }
}

fn song_items(conn: &Connection, keys: &[i64], ann: &AnnCache, admin: bool) -> rusqlite::Result<Vec<Value>> {
    let marks = placeholders(keys.len());
    let mut genres: HashMap<i64, Vec<Value>> = HashMap::new();
    let mut genre_rows = conn.prepare(&format!(
        "SELECT sg.sk, g.name FROM song_genre sg JOIN genre g ON g.gk = sg.gk
         WHERE sg.sk IN ({marks}) ORDER BY sg.sk, sg.position"
    ))?;
    let mut rows = genre_rows.query(params_from_iter(keys.iter()))?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        genres
            .entry(row.get(0)?)
            .or_default()
            .push(json!({ "name": name }));
    }
    let mut song_rows = conn.prepare(&format!(
        "SELECT s.sk, s.id, s.title, s.artist, s.album, coalesce(al.id, ''), s.album_artist, s.year,
                s.track_number, s.disc_number, s.duration, s.created_utc, s.cover_v, s.bit_rate,
                s.bit_depth, s.sample_rate, s.suffix, s.genre, s.generation, s.mtime_ns, s.size,
                s.missing_since, s.read_error, coalesce(s.rel_path, s.last_rel_path)
         FROM song s LEFT JOIN album al ON al.ak = s.album_fk
         WHERE s.sk IN ({marks})"
    ))?;
    let mut found: HashMap<i64, Value> = HashMap::with_capacity(keys.len());
    let mut rows = song_rows.query(params_from_iter(keys.iter()))?;
    while let Some(row) = rows.next()? {
        let sk: i64 = row.get(0)?;
        let id: String = row.get(1)?;
        let artist: String = row.get(3)?;
        let album_artist: String = row.get(6)?;
        let display_album_artist = if album_artist.is_empty() {
            artist.clone()
        } else {
            album_artist.clone()
        };
        let duration: f64 = row.get(10)?;
        let cover: Option<String> = row.get(12)?;
        let bit_depth: Option<i64> = row.get(14)?;
        let generation: i64 = row.get(18)?;
        let mtime_ns: i64 = row.get(19)?;
        let size: i64 = row.get(20)?;
        let missing_since: Option<i64> = row.get(21)?;
        let read_error: Option<String> = row.get(22)?;
        let rel_path: Option<Vec<u8>> = row.get(23)?;
        let mut item = Map::new();
        put(&mut item, "id", id.as_str());
        put(&mut item, "title", row.get::<_, String>(2)?);
        put(&mut item, "artist", artist);
        put(&mut item, "album", row.get::<_, String>(4)?);
        put(&mut item, "albumId", row.get::<_, String>(5)?);
        put(&mut item, "albumArtist", album_artist);
        put(&mut item, "displayAlbumArtist", display_album_artist);
        put(&mut item, "year", row.get::<_, i64>(7)?);
        put(&mut item, "track", row.get::<_, i64>(8)?);
        put(&mut item, "discNumber", row.get::<_, i64>(9)?);
        put(&mut item, "duration", seconds(duration));
        put(&mut item, "created", format_ms_utc(row.get(11)?));
        put(
            &mut item,
            "coverArt",
            cover_v::versioned("mf", &id, cover.as_deref()),
        );
        put(&mut item, "bitRate", row.get::<_, i64>(13)?);
        if let Some(depth) = bit_depth {
            put(&mut item, "bitDepth", depth);
        }
        put(&mut item, "samplingRate", row.get::<_, i64>(15)?);
        put(&mut item, "suffix", row.get::<_, String>(16)?);
        put(&mut item, "genre", row.get::<_, String>(17)?);
        put(
            &mut item,
            "genres",
            Value::Array(genres.remove(&sk).unwrap_or_default()),
        );
        put(&mut item, "stamp", format!("{generation}-{mtime_ns}-{size}"));
        put(&mut item, "missing", missing_since.is_some());
        if let Some(error) = read_error {
            put(&mut item, "readError", error);
        }
        if admin && let Some(path) = rel_path {
            put(&mut item, "path", String::from_utf8_lossy(&path).into_owned());
        }
        put_marks(&mut item, ann.songs.get(&id));
        found.insert(sk, Value::Object(item));
    }
    Ok(keys.iter().filter_map(|key| found.remove(key)).collect())
}

fn album_items(conn: &Connection, keys: &[i64], ann: &AnnCache) -> rusqlite::Result<Vec<Value>> {
    let mut statement = conn.prepare(&format!(
        "SELECT al.ak, al.id, al.name, al.album_artist, al.max_year, al.genre, al.duration, al.created_utc,
                al.cover_v, al.song_count
         FROM album al WHERE al.ak IN ({})",
        placeholders(keys.len())
    ))?;
    let mut found: HashMap<i64, Value> = HashMap::with_capacity(keys.len());
    let mut rows = statement.query(params_from_iter(keys.iter()))?;
    while let Some(row) = rows.next()? {
        let ak: i64 = row.get(0)?;
        let id: String = row.get(1)?;
        let album_artist: String = row.get(3)?;
        let duration: f64 = row.get(6)?;
        let cover: Option<String> = row.get(8)?;
        let mut item = Map::new();
        put(&mut item, "id", id.as_str());
        put(&mut item, "name", row.get::<_, String>(2)?);
        put(&mut item, "songCount", row.get::<_, i64>(9)?);
        put(&mut item, "artist", album_artist.as_str());
        put(&mut item, "albumArtist", album_artist);
        put(&mut item, "year", row.get::<_, i64>(4)?);
        put(&mut item, "genre", row.get::<_, String>(5)?);
        put(&mut item, "duration", seconds(duration));
        put(&mut item, "created", format_ms_utc(row.get(7)?));
        put(
            &mut item,
            "coverArt",
            cover_v::versioned("al", &id, cover.as_deref()),
        );
        put_marks(&mut item, ann.albums.get(&id));
        found.insert(ak, Value::Object(item));
    }
    Ok(keys.iter().filter_map(|key| found.remove(key)).collect())
}

fn artist_items(
    conn: &Connection,
    keys: &[i64],
    ann: &AnnCache,
    libs: &Option<Vec<i64>>,
) -> rusqlite::Result<Vec<Value>> {
    let mut statement = conn.prepare(&format!(
        "SELECT ar.rk, ar.id, ar.name, ar.created_utc,
                (SELECT count(*) FROM album al
                 WHERE al.album_artist_id = ar.id AND al.missing_since IS NULL AND {})
         FROM artist ar WHERE ar.rk IN ({})",
        lib_clause("al", libs),
        placeholders(keys.len())
    ))?;
    let mut found: HashMap<i64, Value> = HashMap::with_capacity(keys.len());
    let mut rows = statement.query(params_from_iter(keys.iter()))?;
    while let Some(row) = rows.next()? {
        let rk: i64 = row.get(0)?;
        let id: String = row.get(1)?;
        let mut item = Map::new();
        put(&mut item, "id", id.as_str());
        put(&mut item, "name", row.get::<_, String>(2)?);
        put(&mut item, "albumCount", row.get::<_, i64>(4)?);
        put(&mut item, "created", format_ms_utc(row.get(3)?));
        put(&mut item, "coverArt", cover_v::versioned("ar", &id, None));
        put_marks(&mut item, ann.artists.get(&id));
        found.insert(rk, Value::Object(item));
    }
    Ok(keys.iter().filter_map(|key| found.remove(key)).collect())
}
