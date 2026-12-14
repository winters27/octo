//! The native catalog: `/api/song`, `/api/album`, `/api/artist`, `/api/genre` and `/api/tag`,
//! with Navidrome's filters, sorts and pages over Octo's `library.db`. A list call asks the
//! library for the page's ids in the caller's libraries and the count of the whole list; the
//! rows are then read [`super::CHUNK`] at a time through the library server's own song reads
//! and the caller's annotations as the answer is written.

use std::collections::{HashMap, HashSet};

use axum::http::{Method, StatusCode};
use octo_store::Store;
use rusqlite::Connection;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value, json};

use super::super::query::search::{self, Wanted};
use super::super::query::{
    ALBUM_ADDED, ALBUM_FIRST_YEAR, ALBUM_YEAR, ALBUM_YEAR_ORDER, LibraryQuery, LibraryScope, SONG_ADDED,
    SongItem, artist_album_count_sql, format_ms_utc,
};
use super::super::{LibraryServer, os_fields};
use super::{Call, Page, Reply, RowPlan, Viewer, flag, sort_of, value, values};
use crate::services::accounts::Principal;
use crate::services::user_data::{ItemType, UserAnnotation};

fn read_failed(error: impl std::fmt::Display) -> Reply {
    Reply::error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string())
}

/// A present, readable song row, as every Subsonic song read requires: a row has a path exactly
/// while it is not missing, and the `song_present` index holds these rows.
pub(super) const PRESENT_SONG: &str = "s.missing_since IS NULL AND s.outside_root = 0";
const IN_LIST: &str = "(SELECT value FROM json_each(?))";

/// `<alias>.lib` held to `scope`, or none when the scope sees no library.
pub(super) fn scope_sql(scope: &LibraryScope, alias: &str) -> Option<String> {
    match scope {
        LibraryScope::All => Some("1 = 1".to_string()),
        LibraryScope::Only(ids) if ids.is_empty() => None,
        LibraryScope::Only(ids) => Some(format!(
            "+{alias}.lib IN ({})",
            ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
        )),
    }
}

fn json_list(ids: &[String]) -> SqlValue {
    SqlValue::Text(serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_string()))
}

fn json_numbers(keys: &[i64]) -> SqlValue {
    SqlValue::Text(serde_json::to_string(keys).unwrap_or_else(|_| "[]".to_string()))
}

/// The `WHERE` of one list query and its bound values, in order.
#[derive(Default)]
struct Filter {
    conditions: Vec<String>,
    binds: Vec<SqlValue>,
    empty: bool,
}

impl Filter {
    fn when(&mut self, condition: impl Into<String>) {
        self.conditions.push(condition.into());
    }

    /// `template` with `{list}` standing for the ids.
    fn in_list(&mut self, template: &str, ids: &[String]) {
        self.conditions.push(template.replace("{list}", IN_LIST));
        self.binds.push(json_list(ids));
    }

    /// The rows a search for `text` finds (Navidrome's full-text filter), by `key`.
    fn words(&mut self, wanted: Wanted, key: &str, haystack: &str, text: &str) {
        let (condition, binds) = search::condition(wanted, key, haystack, text);
        self.conditions.push(condition);
        self.binds.extend(binds);
    }

    fn sql(&self) -> String {
        if self.conditions.is_empty() {
            "1 = 1".to_string()
        } else {
            self.conditions.join(" AND ")
        }
    }

    /// Annotation filters (`starred`, `has_rating`, `played`, `recently_played`): in or out of
    /// the ids the caller's annotations pick.
    fn annotations(
        &mut self,
        params: &[(String, String)],
        column: &str,
        annotations: &HashMap<String, UserAnnotation>,
        keys: &[AnnotationFilter],
    ) {
        for (key, pick) in keys {
            let Some(wanted) = flag(params, key) else {
                continue;
            };
            let ids: Vec<String> = annotations
                .values()
                .filter(|ann| pick(ann))
                .map(|ann| ann.item_id.clone())
                .collect();
            if wanted {
                self.in_list(&format!("{column} IN {{list}}"), &ids);
            } else {
                self.in_list(&format!("{column} NOT IN {{list}}"), &ids);
            }
        }
        if flag(params, "missing") == Some(true) {
            self.empty = true;
        }
    }
}

fn is_starred(ann: &UserAnnotation) -> bool {
    ann.starred
}

fn is_rated(ann: &UserAnnotation) -> bool {
    ann.rating > 0
}

fn is_played(ann: &UserAnnotation) -> bool {
    ann.play_count > 0
}

fn was_played(ann: &UserAnnotation) -> bool {
    ann.last_played_utc.is_some()
}

type AnnotationFilter = (&'static str, fn(&UserAnnotation) -> bool);

const ANNOTATION_FILTERS: [AnnotationFilter; 4] = [
    ("starred", is_starred),
    ("has_rating", is_rated),
    ("played", is_played),
    ("recently_played", was_played),
];

/// A sort read from annotations rather than the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnnSort {
    Starred,
    Rating,
    PlayCount,
    PlayDate,
}

fn annotation_sort(sort: &str) -> Option<AnnSort> {
    match sort {
        "starred_at" | "starred" => Some(AnnSort::Starred),
        "rating" | "rated_at" => Some(AnnSort::Rating),
        "play_count" => Some(AnnSort::PlayCount),
        "play_date" | "recently_played" => Some(AnnSort::PlayDate),
        _ => None,
    }
}

/// Orders `ids` (already in the library's order) by an annotation, keeping the library order
/// among equals; unannotated rows sort as zero and never.
fn sort_by_annotation(
    ids: Vec<String>,
    sort: AnnSort,
    desc: bool,
    annotations: &HashMap<String, UserAnnotation>,
) -> Vec<String> {
    let mut keyed: Vec<((i64, String), String)> = ids
        .into_iter()
        .map(|id| {
            let ann = annotations.get(&id);
            let key = match sort {
                AnnSort::Starred => (
                    i64::from(ann.is_some_and(|a| a.starred)),
                    ann.filter(|a| a.starred)
                        .and_then(|a| a.starred_utc.clone())
                        .unwrap_or_default(),
                ),
                AnnSort::Rating => (i64::from(ann.map_or(0, |a| a.rating)), String::new()),
                AnnSort::PlayCount => (ann.map_or(0, |a| a.play_count), String::new()),
                AnnSort::PlayDate => (0, ann.and_then(|a| a.last_played_utc.clone()).unwrap_or_default()),
            };
            (key, id)
        })
        .collect();
    keyed.sort_by(|a, b| if desc { b.0.cmp(&a.0) } else { a.0.cmp(&b.0) });
    keyed.into_iter().map(|(_, id)| id).collect()
}

fn order_terms(terms: &[&str], desc: bool, tie: &str) -> String {
    let dir = if desc { " DESC" } else { "" };
    let mut out: Vec<String> = terms.iter().map(|term| format!("{term}{dir}")).collect();
    out.push(tie.to_string());
    out.join(", ")
}

/// Where a list reads its rows: the `FROM` clause, the key and id it pages, and the table they
/// are in.
struct Source {
    from: &'static str,
    key: &'static str,
    id: &'static str,
    table: &'static str,
}

const SONGS: Source = Source {
    from: "FROM song s LEFT JOIN album a ON a.ak = s.album_fk",
    key: "s.sk",
    id: "s.id",
    table: "song s",
};
const ALBUMS: Source = Source {
    from: "FROM album a",
    key: "a.ak",
    id: "a.id",
    table: "album a",
};
const ARTISTS: Source = Source {
    from: "FROM artist ar",
    key: "ar.rk",
    id: "ar.id",
    table: "artist ar",
};

/// One page of ids from `source` matching `filter`, in `order`, and the count of all of them;
/// or, with no page, every matching id in that order. Ids are a few dozen bytes each: the rows
/// they name are read [`super::CHUNK`] at a time as the answer is written.
async fn page_ids(
    store: &Store,
    source: &Source,
    filter: Filter,
    order: String,
    page: Option<Page>,
) -> Result<(Vec<String>, usize), Reply> {
    if filter.empty {
        return Ok((Vec::new(), 0));
    }
    let where_sql = filter.sql();
    let binds = filter.binds;
    let Source { from, key, id, table } = *source;
    store
        .read(move |conn| {
            let count_sql = format!("SELECT COUNT(*) {from} WHERE {where_sql}");
            let total: i64 = conn.query_row(&count_sql, rusqlite::params_from_iter(binds.iter()), |row| {
                row.get(0)
            })?;
            let mut list_binds = binds;
            let limit_sql = match page {
                Some(page) => {
                    let limit = page
                        .limit()
                        .map_or(-1, |limit| i64::try_from(limit).unwrap_or(i64::MAX));
                    list_binds.push(SqlValue::Integer(limit));
                    list_binds.push(SqlValue::Integer(
                        i64::try_from(page.offset()).unwrap_or(i64::MAX),
                    ));
                    " LIMIT ? OFFSET ?"
                }
                None => "",
            };
            let keys_sql = format!("SELECT {key} {from} WHERE {where_sql} ORDER BY {order}{limit_sql}");
            let keys: Vec<i64> = conn
                .prepare(&keys_sql)?
                .query_map(rusqlite::params_from_iter(list_binds.iter()), |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let ids_sql = format!(
                "SELECT {id} FROM json_each(?) k CROSS JOIN {table} ON {key} = k.value ORDER BY k.key"
            );
            let ids = select_ids(conn, &ids_sql, vec![json_numbers(&keys)])?;
            Ok((ids, usize::try_from(total).unwrap_or(0)))
        })
        .await
        .map_err(read_failed)
}

fn select_ids(conn: &Connection, sql: &str, binds: Vec<SqlValue>) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(binds.iter()), |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// One page of every present song's ids in library order and the count of all of them, the
/// song list with no filter.
#[cfg(test)]
pub(super) async fn present_song_page(store: &Store, page: Page) -> (Vec<String>, usize) {
    let mut filter = Filter::default();
    filter.when(PRESENT_SONG);
    page_ids(store, &SONGS, filter, "s.sk".to_string(), Some(page))
        .await
        .unwrap_or_else(|_| (Vec::new(), 0))
}

/// Pages ids, sorting by an annotation first when the sort asks for one.
async fn sorted_page(
    store: &Store,
    source: &Source,
    list: (Filter, String, Option<(AnnSort, bool)>),
    page: Page,
    annotations: &HashMap<String, UserAnnotation>,
) -> Result<(Vec<String>, usize), Reply> {
    let (filter, order, sort) = list;
    match sort {
        None => page_ids(store, source, filter, order, Some(page)).await,
        Some((sort, desc)) => {
            let (ids, total) = page_ids(store, source, filter, order, None).await?;
            Ok((
                page.apply(sort_by_annotation(ids, sort, desc, annotations)),
                total,
            ))
        }
    }
}

/// The library and genre lookups a page of rows is written with.
pub(super) struct Lookups {
    libraries: HashMap<i64, String>,
    genre_ids: HashMap<String, String>,
}

impl Lookups {
    fn library_name(&self, lib: i64) -> &str {
        self.libraries.get(&lib).map_or("", String::as_str)
    }

    fn genre(&self, name: &str) -> Value {
        let id = self
            .genre_ids
            .get(&name.to_lowercase())
            .cloned()
            .unwrap_or_else(|| name.to_string());
        json!({ "id": id, "name": name })
    }
}

/// What a song row holds beyond the Subsonic song: names for sorting, the album artist id,
/// dates, its library and the artists credited on it.
#[derive(Debug, Clone, Default)]
pub(super) struct SongExtras {
    album_artist_id: String,
    lib: i64,
    folder_id: String,
    codec: String,
    disc_subtitle: String,
    has_cover_art: bool,
    order_title: String,
    order_album_name: String,
    order_artist_name: String,
    order_album_artist_name: String,
    sort_album_name: String,
    sort_artist_name: String,
    sort_album_artist_name: String,
    date: String,
    original_year: i64,
    original_date: String,
    release_year: i64,
    release_date: String,
    catalog_num: String,
    mbz_release_track_id: String,
    mbz_album_id: String,
    mbz_release_group_id: String,
    mbz_artist_id: String,
    mbz_album_artist_id: String,
    mbz_album_type: String,
    updated: String,
    birth: String,
    participants: Map<String, Value>,
}

/// Octo's library store and its query facade, or none before the library opens.
pub(super) struct Library {
    pub store: Store,
    pub query: LibraryQuery,
}

impl LibraryServer {
    pub(super) fn native_library(&self) -> Option<Library> {
        let store = self.own_library.live_store()?;
        Some(Library {
            query: LibraryQuery::new(store.clone()),
            store,
        })
    }

    /// The lookups for writing rows, read once per answer.
    pub(super) async fn native_lookups(&self, library: &Library) -> Lookups {
        let libraries = library
            .query
            .list_music_folders(LibraryScope::All)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|folder| (folder.id, folder.name))
            .collect();
        let genre_ids = library
            .store
            .read(|conn| {
                let mut stmt = conn.prepare("SELECT name, id FROM genre")?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?.to_lowercase(), row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<HashMap<_, _>>>()?;
                Ok(rows)
            })
            .await
            .unwrap_or_default();
        Lookups { libraries, genre_ids }
    }

    /// The extras of songs by their live ids.
    pub(super) async fn song_extras(
        &self,
        library: &Library,
        ids: Vec<String>,
    ) -> HashMap<String, SongExtras> {
        if ids.is_empty() {
            return HashMap::new();
        }
        let list = json_list(&ids);
        library
            .store
            .read(move |conn| {
                let sql = format!(
                    "SELECT s.id, s.album_artist_id, s.lib, COALESCE(f.id, ''), s.codec, s.disc_subtitle,
                            s.has_cover_art, s.order_title, s.order_album_name, s.order_artist_name,
                            s.order_album_artist_name, s.sort_album_name, s.sort_artist_name,
                            s.sort_album_artist_name, s.date, s.original_year, s.original_date,
                            s.release_year, s.release_date, s.catalog_num, s.mbz_release_track_id,
                            s.mbz_album_id, s.mbz_release_group_id, s.mbz_artist_id,
                            s.mbz_album_artist_id, s.mbz_album_type, s.updated_utc, s.birth_utc
                     FROM song s LEFT JOIN folder f ON f.fk = s.folder_fk
                     WHERE s.id IN {IN_LIST}"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut out: HashMap<String, SongExtras> = stmt
                    .query_map([&list], |row| {
                        let text = |i: usize| row.get::<_, String>(i);
                        Ok((
                            text(0)?,
                            SongExtras {
                                album_artist_id: text(1)?,
                                lib: row.get(2)?,
                                folder_id: text(3)?,
                                codec: text(4)?,
                                disc_subtitle: text(5)?,
                                has_cover_art: row.get::<_, i64>(6)? != 0,
                                order_title: text(7)?,
                                order_album_name: text(8)?,
                                order_artist_name: text(9)?,
                                order_album_artist_name: text(10)?,
                                sort_album_name: text(11)?,
                                sort_artist_name: text(12)?,
                                sort_album_artist_name: text(13)?,
                                date: text(14)?,
                                original_year: row.get(15)?,
                                original_date: text(16)?,
                                release_year: row.get(17)?,
                                release_date: text(18)?,
                                catalog_num: text(19)?,
                                mbz_release_track_id: text(20)?,
                                mbz_album_id: text(21)?,
                                mbz_release_group_id: text(22)?,
                                mbz_artist_id: text(23)?,
                                mbz_album_artist_id: text(24)?,
                                mbz_album_type: text(25)?,
                                updated: format_ms_utc(row.get(26)?),
                                birth: format_ms_utc(row.get(27)?),
                                participants: Map::new(),
                            },
                        ))
                    })?
                    .collect::<rusqlite::Result<HashMap<_, _>>>()?;
                let credits_sql = format!(
                    "SELECT s.id, sa.role, sa.sub_role, ar.id, ar.name
                     FROM song_artist sa JOIN song s ON s.sk = sa.sk JOIN artist ar ON ar.rk = sa.rk
                     WHERE s.id IN {IN_LIST}
                     ORDER BY s.sk, sa.role, sa.position"
                );
                let mut stmt = conn.prepare(&credits_sql)?;
                let mut rows = stmt.query([&list])?;
                while let Some(row) = rows.next()? {
                    let song: String = row.get(0)?;
                    let role: String = row.get(1)?;
                    let sub_role: String = row.get(2)?;
                    let mut credit =
                        json!({ "id": row.get::<_, String>(3)?, "name": row.get::<_, String>(4)? });
                    if !sub_role.is_empty() {
                        credit["subRole"] = json!(sub_role);
                    }
                    if let Some(extras) = out.get_mut(&song)
                        && let Value::Array(list) = extras
                            .participants
                            .entry(role)
                            .or_insert_with(|| Value::Array(Vec::new()))
                    {
                        list.push(credit);
                    }
                }
                Ok(out)
            })
            .await
            .unwrap_or_default()
    }

    /// Songs in Navidrome's shape, filled with their extras and the caller's annotations.
    pub(super) async fn native_song_values(
        &self,
        principal: &Principal,
        library: &Library,
        mut songs: Vec<SongItem>,
    ) -> Vec<Value> {
        self.enrich_songs(principal, &mut songs).await;
        let lookups = self.native_lookups(library).await;
        let extras = self
            .song_extras(library, songs.iter().map(|song| song.id.clone()).collect())
            .await;
        songs
            .iter()
            .map(|song| song_value(song, extras.get(&song.id), &lookups))
            .collect()
    }

    pub(super) async fn native_songs(&self, call: &Call<'_>) -> Reply {
        if call.method != Method::GET {
            return Reply::not_allowed();
        }
        if let [_, id, playlists] = call.path
            && playlists.eq_ignore_ascii_case("playlists")
        {
            return self.native_song_playlists(call, id).await;
        }
        let Some(library) = self.native_library() else {
            return match call.path {
                [_] => Reply::list(Vec::new(), 0),
                _ => Reply::not_found(),
            };
        };
        let scope = call.scope();
        match call.path {
            [_] => self.native_song_list(call, &library, &scope).await,
            [_, id] => match self.get_song_for(&library.query, id, &scope).await {
                Ok(Some(song)) => {
                    let mut values = self
                        .native_song_values(&call.principal, &library, vec![song])
                        .await;
                    values.pop().map_or_else(Reply::not_found, Reply::json)
                }
                Ok(None) => Reply::not_found(),
                Err(error) => read_failed(error),
            },
            _ => Reply::not_found(),
        }
    }

    async fn native_song_list(&self, call: &Call<'_>, library: &Library, scope: &LibraryScope) -> Reply {
        let Some(s_lib) = scope_sql(scope, "s") else {
            return Reply::list(Vec::new(), 0);
        };
        let annotations = self
            .user_data
            .annotations_map(call.username(), ItemType::Song)
            .await
            .unwrap_or_default();
        let params = call.params;
        let mut filter = Filter::default();
        filter.when(PRESENT_SONG);
        filter.when(s_lib);
        let ids = values(params, "id");
        if !ids.is_empty() {
            filter.in_list("s.id IN {list}", &ids);
        }
        let albums = values(params, "album_id");
        if !albums.is_empty() {
            filter.in_list("COALESCE(a.id, s.album_id) IN {list}", &albums);
        }
        let credited = values(params, "artists_id");
        if !credited.is_empty() {
            filter.in_list(
                "s.sk IN (SELECT sa.sk FROM song_artist sa JOIN artist ar ON ar.rk = sa.rk
                          WHERE ar.id IN {list} AND sa.role IN ('albumartist', 'artist'))",
                &credited,
            );
        }
        let artists = values(params, "artist_id");
        if !artists.is_empty() {
            filter.in_list("s.artist_id IN {list}", &artists);
        }
        let album_artists = values(params, "album_artist_id");
        if !album_artists.is_empty() {
            filter.in_list("s.album_artist_id IN {list}", &album_artists);
        }
        let genres = values(params, "genre_id");
        if !genres.is_empty() {
            filter.in_list(
                "s.sk IN (SELECT sg.sk FROM song_genre sg JOIN genre g ON g.gk = sg.gk WHERE g.id IN {list})",
                &genres,
            );
        }
        if let Some(year) = value(params, "year").and_then(|y| y.parse::<i64>().ok()) {
            filter.when("s.year = ?");
            filter.binds.push(SqlValue::Integer(year));
        }
        if let Some(text) = value(params, "title") {
            filter.words(
                Wanted::Song,
                "s.sk",
                "(s.title || ' ' || s.artist || ' ' || s.album || ' ' || s.album_artist)",
                text,
            );
        }
        filter.annotations(params, "s.id", &annotations, &ANNOTATION_FILTERS);

        let (sort, desc) = sort_of(params);
        let list = (
            filter,
            song_order(&sort, desc),
            annotation_sort(&sort).map(|s| (s, desc)),
        );
        let found = sorted_page(&library.store, &SONGS, list, Page::of(params), &annotations).await;
        match found {
            Ok((ids, total)) => Reply::rows(call.viewer(), RowPlan::Songs(ids), total),
            Err(reply) => reply,
        }
    }

    /// Songs by their ids, in that order, written for `viewer`.
    pub(super) async fn song_chunk(&self, viewer: &Viewer, ids: Vec<String>) -> Vec<Value> {
        let Some(library) = self.native_library() else {
            return Vec::new();
        };
        let songs = library
            .query
            .get_songs_by_ids(ids, viewer.scope.clone())
            .await
            .unwrap_or_default();
        self.native_song_values(&viewer.principal, &library, songs).await
    }

    /// Albums by their ids, in that order, written for `viewer`.
    pub(super) async fn album_chunk(
        &self,
        viewer: &Viewer,
        ids: Vec<String>,
        annotations: &HashMap<String, UserAnnotation>,
    ) -> Vec<Value> {
        let (Some(library), Some(a_lib)) = (self.native_library(), scope_sql(&viewer.scope, "a")) else {
            return Vec::new();
        };
        let lookups = self.native_lookups(&library).await;
        let averages = self
            .average_ratings(ItemType::Album, ids.iter().map(String::as_str))
            .await;
        album_rows(&library.store, ids, a_lib, false)
            .await
            .iter()
            .map(|row| album_value(row, annotations.get(&row.id), &averages, &lookups))
            .collect()
    }

    /// Artists by their ids, in that order, written for `viewer`.
    pub(super) async fn artist_chunk(
        &self,
        viewer: &Viewer,
        ids: Vec<String>,
        annotations: &HashMap<String, UserAnnotation>,
    ) -> Vec<Value> {
        let (Some(library), Some(a_lib), Some(s_lib)) = (
            self.native_library(),
            scope_sql(&viewer.scope, "a"),
            scope_sql(&viewer.scope, "s"),
        ) else {
            return Vec::new();
        };
        let averages = self
            .average_ratings(ItemType::Artist, ids.iter().map(String::as_str))
            .await;
        artist_rows(&library.store, ids, a_lib, s_lib, false)
            .await
            .iter()
            .map(|row| artist_value(row, annotations.get(&row.id), &averages))
            .collect()
    }

    /// `GET /api/song/{id}/playlists`: the playlists the caller sees that hold the song.
    async fn native_song_playlists(&self, call: &Call<'_>, id: &str) -> Reply {
        let live = match self.query_engine() {
            Some(query) => query
                .resolve_entity_id(id.to_string(), Some(ItemType::Song))
                .await
                .ok()
                .flatten()
                .map_or_else(|| id.to_string(), |(_, live)| live),
            None => id.to_string(),
        };
        let records = match self.user_data.list_visible_playlists(call.username(), None).await {
            Ok(records) => records,
            Err(error) => return super::user_data_reply(&error),
        };
        let mut out = Vec::new();
        for record in records.iter().filter(|pl| !pl.is_smart()) {
            if record.song_ids.iter().any(|song| song == id || *song == live) {
                out.push(json!({ "id": record.id, "name": record.name }));
            }
        }
        Reply::json(Value::Array(out))
    }

    pub(super) async fn native_albums(&self, call: &Call<'_>) -> Reply {
        if call.method != Method::GET {
            return Reply::not_allowed();
        }
        let scope = call.scope();
        let (Some(library), Some(a_lib), Some(s_lib)) = (
            self.native_library(),
            scope_sql(&scope, "a"),
            scope_sql(&scope, "s"),
        ) else {
            return match call.path {
                [_] => Reply::list(Vec::new(), 0),
                _ => Reply::not_found(),
            };
        };
        let annotations = self
            .user_data
            .annotations_map(call.username(), ItemType::Album)
            .await
            .unwrap_or_default();
        match call.path {
            [_] => {
                let list = album_filter(call.params, &a_lib, &s_lib, &annotations);
                let page = Page::of(call.params);
                let found = sorted_page(&library.store, &ALBUMS, list, page, &annotations).await;
                match found {
                    Ok((ids, total)) => {
                        Reply::rows(call.viewer(), RowPlan::Albums { ids, annotations }, total)
                    }
                    Err(reply) => reply,
                }
            }
            [_, id] => {
                let lookups = self.native_lookups(&library).await;
                let averages = self
                    .average_ratings(ItemType::Album, std::iter::once(id.as_str()))
                    .await;
                album_rows(&library.store, vec![id.clone()], a_lib, true)
                    .await
                    .first()
                    .map(|row| album_value(row, annotations.get(&row.id), &averages, &lookups))
                    .map_or_else(Reply::not_found, Reply::json)
            }
            _ => Reply::not_found(),
        }
    }

    pub(super) async fn native_artists(&self, call: &Call<'_>) -> Reply {
        if call.method != Method::GET {
            return Reply::not_allowed();
        }
        let scope = call.scope();
        let (Some(library), Some(a_lib), Some(s_lib)) = (
            self.native_library(),
            scope_sql(&scope, "a"),
            scope_sql(&scope, "s"),
        ) else {
            return match call.path {
                [_] => Reply::list(Vec::new(), 0),
                _ => Reply::not_found(),
            };
        };
        let annotations = self
            .user_data
            .annotations_map(call.username(), ItemType::Artist)
            .await
            .unwrap_or_default();
        let role = value(call.params, "role").map(str::to_ascii_lowercase);
        match call.path {
            [_] => {
                let list = artist_filter(call.params, role.as_deref(), &a_lib, &s_lib, &annotations);
                let page = Page::of(call.params);
                let found = sorted_page(&library.store, &ARTISTS, list, page, &annotations).await;
                match found {
                    Ok((ids, total)) => {
                        Reply::rows(call.viewer(), RowPlan::Artists { ids, annotations }, total)
                    }
                    Err(reply) => reply,
                }
            }
            [_, id] => {
                let averages = self
                    .average_ratings(ItemType::Artist, std::iter::once(id.as_str()))
                    .await;
                artist_rows(&library.store, vec![id.clone()], a_lib, s_lib, true)
                    .await
                    .first()
                    .map(|row| artist_value(row, annotations.get(&row.id), &averages))
                    .map_or_else(Reply::not_found, Reply::json)
            }
            _ => Reply::not_found(),
        }
    }

    pub(super) async fn native_genres(&self, call: &Call<'_>) -> Reply {
        self.native_genre_rows(call, false).await
    }

    pub(super) async fn native_tags(&self, call: &Call<'_>) -> Reply {
        self.native_genre_rows(call, true).await
    }

    /// `/api/genre` (`{id, name}`) and `/api/tag` (`{id, tagName, tagValue, albumCount,
    /// songCount}`). Octo's tags list holds its genres.
    async fn native_genre_rows(&self, call: &Call<'_>, as_tags: bool) -> Reply {
        if call.method != Method::GET {
            return Reply::not_allowed();
        }
        let scope = call.scope();
        let (Some(library), Some(s_lib), Some(a_lib)) = (
            self.native_library(),
            scope_sql(&scope, "s"),
            scope_sql(&scope, "a"),
        ) else {
            return Reply::list(Vec::new(), 0);
        };
        let params = call.params;
        if as_tags && value(params, "tag_name").is_some_and(|name| !name.eq_ignore_ascii_case("genre")) {
            return Reply::list(Vec::new(), 0);
        }
        let only = match call.path {
            [_] => None,
            [_, id] => Some(id.clone()),
            _ => return Reply::not_found(),
        };
        let search = value(params, if as_tags { "tag_value" } else { "name" }).map(str::to_lowercase);
        let rows = match genre_rows(&library.store, s_lib, a_lib).await {
            Ok(rows) => rows,
            Err(reply) => return reply,
        };
        let mut rows: Vec<GenreRow> = rows
            .into_iter()
            .filter(|row| only.as_ref().is_none_or(|id| *id == row.id))
            .filter(|row| {
                search
                    .as_ref()
                    .is_none_or(|text| row.name.to_lowercase().contains(text.as_str()))
            })
            .collect();
        let (sort, desc) = sort_of(params);
        match sort.as_str() {
            "song_count" => rows.sort_by_key(|row| row.song_count),
            "album_count" => rows.sort_by_key(|row| row.album_count),
            _ => rows.sort_by_key(|row| row.name.to_lowercase()),
        }
        if desc {
            rows.reverse();
        }
        let write = |row: &GenreRow| {
            if as_tags {
                json!({
                    "id": row.id,
                    "tagName": "genre",
                    "tagValue": row.name,
                    "albumCount": row.album_count,
                    "songCount": row.song_count,
                })
            } else {
                json!({ "id": row.id, "name": row.name })
            }
        };
        if only.is_some() {
            return rows.first().map(write).map_or_else(Reply::not_found, Reply::json);
        }
        let total = rows.len();
        Reply::list(Page::of(params).apply(rows).iter().map(write).collect(), total)
    }
}

fn song_order(sort: &str, desc: bool) -> String {
    let tie = "s.sk";
    let title = "LOWER(COALESCE(NULLIF(s.order_title, ''), s.title))";
    let album = "LOWER(COALESCE(NULLIF(s.order_album_name, ''), s.album))";
    let artist = "LOWER(COALESCE(NULLIF(s.order_artist_name, ''), s.artist))";
    let album_artist = "LOWER(COALESCE(NULLIF(s.order_album_artist_name, ''), s.album_artist))";
    let terms: Vec<&str> = match sort {
        "title" => vec![title],
        "artist" => vec![artist, album, "s.release_date", "s.disc_number", "s.track_number"],
        "album_artist" | "order_album_artist_name" => {
            vec![
                album_artist,
                album,
                "s.release_date",
                "s.disc_number",
                "s.track_number",
            ]
        }
        "album" => vec![
            album,
            "COALESCE(a.id, s.album_id)",
            "s.disc_number",
            "s.track_number",
            artist,
            title,
        ],
        "random" => vec!["RANDOM()"],
        "created_at" => vec!["s.created_utc"],
        "recently_added" => vec![SONG_ADDED],
        "year" => vec!["s.year"],
        "release_year" => vec!["s.release_year"],
        "genre" => vec!["LOWER(s.genre)"],
        "duration" => vec!["s.duration"],
        "channels" => vec!["s.channels"],
        "bpm" => vec!["s.bpm"],
        "comment" => vec!["s.comment"],
        "track" | "track_number" => vec!["s.disc_number", "s.track_number"],
        "explicit_status" => vec!["s.explicit_status"],
        _ => Vec::new(),
    };
    order_terms(&terms, desc, tie)
}

fn album_filter(
    params: &[(String, String)],
    a_lib: &str,
    s_lib: &str,
    annotations: &HashMap<String, UserAnnotation>,
) -> (Filter, String, Option<(AnnSort, bool)>) {
    let mut filter = Filter::default();
    filter.when("a.missing_since IS NULL");
    filter.when(a_lib.to_string());
    let ids = values(params, "id");
    if !ids.is_empty() {
        filter.in_list("a.id IN {list}", &ids);
    }
    if let Some(text) = value(params, "name") {
        filter.words(Wanted::Album, "a.ak", "(a.name || ' ' || a.album_artist)", text);
    }
    if let Some(compilation) = flag(params, "compilation") {
        filter.when(if compilation {
            "a.compilation = 1"
        } else {
            "a.compilation = 0"
        });
    }
    let artists = values(params, "artist_id");
    if !artists.is_empty() {
        let credited = format!(
            "(a.album_artist_id IN {{list}} OR a.ak IN (
                 SELECT s.album_fk FROM song_artist sa JOIN song s ON s.sk = sa.sk
                 JOIN artist ar ON ar.rk = sa.rk
                 WHERE ar.id IN {{list}} AND sa.role IN ('albumartist', 'artist')
                   AND {PRESENT_SONG} AND {s_lib}))"
        );
        filter.in_list(&credited, &artists);
        filter.binds.push(json_list(&artists));
    }
    if let Some(year) = value(params, "year").and_then(|y| y.parse::<i64>().ok()) {
        filter.when(format!(
            "(({ALBUM_FIRST_YEAR} > 0 AND ? BETWEEN {ALBUM_FIRST_YEAR} AND {ALBUM_YEAR}) OR {ALBUM_YEAR} = ?)"
        ));
        filter.binds.push(SqlValue::Integer(year));
        filter.binds.push(SqlValue::Integer(year));
    }
    let genres = values(params, "genre_id");
    if !genres.is_empty() {
        filter.in_list(
            "a.ak IN (SELECT ag.ak FROM album_genre ag JOIN genre g ON g.gk = ag.gk WHERE g.id IN {list})",
            &genres,
        );
    }
    filter.annotations(params, "a.id", annotations, &ANNOTATION_FILTERS);
    let (sort, desc) = sort_of(params);
    let name = "LOWER(COALESCE(NULLIF(a.order_album_name, ''), a.name))";
    let artist = "LOWER(COALESCE(NULLIF(a.order_album_artist_name, ''), a.album_artist))";
    let terms: Vec<&str> = match sort.as_str() {
        "name" => vec![name, artist],
        "artist" | "album_artist" => vec!["a.compilation", artist, name],
        "max_year" | "year" => vec![ALBUM_YEAR_ORDER, "a.release_date", name],
        "min_year" => vec!["a.min_year", name],
        "random" => vec!["RANDOM()"],
        "created_at" => vec!["a.created_utc"],
        "recently_added" => vec![ALBUM_ADDED],
        "duration" => vec!["a.duration"],
        "song_count" => vec!["a.song_count"],
        "explicit_status" => vec!["a.explicit_status"],
        _ => Vec::new(),
    };
    let mut ann_sort = annotation_sort(&sort).map(|s| (s, desc));
    if ann_sort.is_none() && flag(params, "recently_played") == Some(true) && sort.is_empty() {
        ann_sort = Some((AnnSort::PlayDate, true));
    }
    (filter, order_terms(&terms, desc, "a.ak"), ann_sort)
}

fn artist_filter(
    params: &[(String, String)],
    role: Option<&str>,
    a_lib: &str,
    s_lib: &str,
    annotations: &HashMap<String, UserAnnotation>,
) -> (Filter, String, Option<(AnnSort, bool)>) {
    let mut filter = Filter::default();
    filter.when("ar.missing_since IS NULL");
    let credited = format!(
        "SELECT sa.rk FROM song_artist sa JOIN song s ON s.sk = sa.sk WHERE {PRESENT_SONG} AND {s_lib}"
    );
    match role.filter(|role| !role.is_empty()) {
        None => filter.when(format!("ar.rk IN ({credited})")),
        Some(role) => {
            let mut set = format!("{credited} AND sa.role = ?");
            if role == "albumartist" {
                set.push_str(&format!(
                    " UNION SELECT ar2.rk FROM album a JOIN artist ar2 ON ar2.id = a.album_artist_id
                      WHERE a.missing_since IS NULL AND {a_lib}"
                ));
            }
            filter.when(format!("ar.rk IN ({set})"));
            filter.binds.push(SqlValue::Text(role.to_string()));
        }
    }
    let ids = values(params, "id");
    if !ids.is_empty() {
        filter.in_list("ar.id IN {list}", &ids);
    }
    if let Some(text) = value(params, "name") {
        filter.words(Wanted::Artist, "ar.rk", "ar.name", text);
    }
    filter.annotations(params, "ar.id", annotations, &ANNOTATION_FILTERS);
    let (sort, desc) = sort_of(params);
    let album_count = artist_album_count(a_lib, s_lib);
    let song_count = format!(
        "(SELECT COUNT(DISTINCT s.sk) FROM song_artist sa JOIN song s ON s.sk = sa.sk
          WHERE sa.rk = ar.rk AND sa.role IN ('albumartist', 'artist') AND {PRESENT_SONG} AND {s_lib})"
    );
    let size = format!(
        "(SELECT COALESCE(SUM(s.size), 0) FROM song s WHERE s.sk IN (
             SELECT sa.sk FROM song_artist sa WHERE sa.rk = ar.rk AND sa.role IN ('albumartist', 'artist'))
           AND {PRESENT_SONG} AND {s_lib})"
    );
    let name = "LOWER(COALESCE(NULLIF(ar.order_artist_name, ''), ar.name))".to_string();
    let terms: Vec<String> = match sort.as_str() {
        "name" | "" => vec![name],
        "album_count" => vec![album_count],
        "song_count" => vec![song_count],
        "size" => vec![size],
        "random" => vec!["RANDOM()".to_string()],
        _ => Vec::new(),
    };
    let term_refs: Vec<&str> = terms.iter().map(String::as_str).collect();
    (
        filter,
        order_terms(&term_refs, desc, "ar.rk"),
        annotation_sort(&sort).map(|s| (s, desc)),
    )
}

/// How many albums artist `ar` is album artist of or sings on, as the Subsonic routes count them,
/// as an expression a sort can use.
fn artist_album_count(a_lib: &str, s_lib: &str) -> String {
    let counted = artist_album_count_sql(a_lib, s_lib);
    let counted = counted.trim();
    counted
        .strip_suffix("AS album_count")
        .map_or(counted, str::trim_end)
        .to_string()
}

/// An album row as the native API writes it.
struct AlbumRow {
    id: String,
    ak: i64,
    name: String,
    album_artist: String,
    album_artist_id: String,
    lib: i64,
    max_year: i64,
    min_year: i64,
    date: String,
    max_original_year: i64,
    min_original_year: i64,
    original_date: String,
    release_date: String,
    compilation: bool,
    comment: String,
    song_count: i64,
    duration: f64,
    size: i64,
    discs: String,
    sort_album_name: String,
    sort_album_artist_name: String,
    order_album_name: String,
    order_album_artist_name: String,
    catalog_num: String,
    mbz_album_id: String,
    mbz_album_artist_id: String,
    mbz_album_type: String,
    mbz_release_group_id: String,
    explicit_status: String,
    rg_album_gain: Option<f64>,
    rg_album_peak: Option<f64>,
    genre: String,
    tags: String,
    created: i64,
    updated: i64,
    genres: Vec<String>,
}

/// The album rows for `ids`, in their order, held to the caller's libraries. `resolve`: an id may
/// be one a merge left (album detail).
async fn album_rows(store: &Store, ids: Vec<String>, a_lib: String, resolve: bool) -> Vec<AlbumRow> {
    if ids.is_empty() {
        return Vec::new();
    }
    let list = json_list(&ids);
    store
        .read(move |conn| {
            let matcher = if resolve {
                format!("(a.id IN {IN_LIST} OR a.ak IN (SELECT ak FROM album_alias WHERE id IN {IN_LIST}))")
            } else {
                format!("a.id IN {IN_LIST}")
            };
            let sql = format!(
                "SELECT a.id, a.ak, a.name, a.album_artist, a.album_artist_id, a.lib, a.max_year, a.min_year,
                        a.date, a.max_original_year, a.min_original_year, a.original_date, a.release_date,
                        a.compilation, a.comment, a.song_count, a.duration, a.size, a.discs,
                        a.sort_album_name, a.sort_album_artist_name, a.order_album_name,
                        a.order_album_artist_name, a.catalog_num, a.mbz_album_id, a.mbz_album_artist_id,
                        a.mbz_album_type, a.mbz_release_group_id, a.explicit_status, a.rg_album_gain,
                        a.rg_album_peak, a.genre, a.tags, a.created_utc, a.updated_utc
                 FROM album a WHERE {matcher} AND a.missing_since IS NULL AND {a_lib}"
            );
            let mut stmt = conn.prepare(&sql)?;
            let binds: Vec<&SqlValue> = if resolve { vec![&list, &list] } else { vec![&list] };
            let mut rows: Vec<AlbumRow> = stmt
                .query_map(rusqlite::params_from_iter(binds), |row| {
                    let text = |i: usize| row.get::<_, String>(i);
                    Ok(AlbumRow {
                        id: text(0)?,
                        ak: row.get(1)?,
                        name: text(2)?,
                        album_artist: text(3)?,
                        album_artist_id: text(4)?,
                        lib: row.get(5)?,
                        max_year: row.get(6)?,
                        min_year: row.get(7)?,
                        date: text(8)?,
                        max_original_year: row.get(9)?,
                        min_original_year: row.get(10)?,
                        original_date: text(11)?,
                        release_date: text(12)?,
                        compilation: row.get::<_, i64>(13)? != 0,
                        comment: text(14)?,
                        song_count: row.get(15)?,
                        duration: row.get(16)?,
                        size: row.get(17)?,
                        discs: text(18)?,
                        sort_album_name: text(19)?,
                        sort_album_artist_name: text(20)?,
                        order_album_name: text(21)?,
                        order_album_artist_name: text(22)?,
                        catalog_num: text(23)?,
                        mbz_album_id: text(24)?,
                        mbz_album_artist_id: text(25)?,
                        mbz_album_type: text(26)?,
                        mbz_release_group_id: text(27)?,
                        explicit_status: text(28)?,
                        rg_album_gain: row.get(29)?,
                        rg_album_peak: row.get(30)?,
                        genre: text(31)?,
                        tags: text(32)?,
                        created: row.get(33)?,
                        updated: row.get(34)?,
                        genres: Vec::new(),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let aks: Vec<i64> = rows.iter().map(|row| row.ak).collect();
            let genre_sql = format!(
                "SELECT ag.ak, g.name FROM album_genre ag JOIN genre g ON g.gk = ag.gk
                 WHERE ag.ak IN {IN_LIST} ORDER BY ag.ak, ag.position"
            );
            let mut stmt = conn.prepare(&genre_sql)?;
            let mut found = stmt.query([json_numbers(&aks)])?;
            let mut by_ak: HashMap<i64, Vec<String>> = HashMap::new();
            while let Some(row) = found.next()? {
                by_ak.entry(row.get(0)?).or_default().push(row.get(1)?);
            }
            for row in &mut rows {
                row.genres = by_ak.remove(&row.ak).unwrap_or_default();
            }
            let place: HashMap<&str, usize> =
                ids.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
            rows.sort_by_key(|row| place.get(row.id.as_str()).copied().unwrap_or(usize::MAX));
            Ok(rows)
        })
        .await
        .unwrap_or_default()
}

/// An artist row as the native API writes it.
struct ArtistRow {
    id: String,
    name: String,
    sort_artist_name: String,
    order_artist_name: String,
    mbz_artist_id: String,
    album_count: i64,
    song_count: i64,
    size: i64,
    created: i64,
    updated: i64,
}

/// The artist rows for `ids`, in their order, each credited on a song in the caller's libraries.
async fn artist_rows(
    store: &Store,
    ids: Vec<String>,
    a_lib: String,
    s_lib: String,
    resolve: bool,
) -> Vec<ArtistRow> {
    if ids.is_empty() {
        return Vec::new();
    }
    let list = json_list(&ids);
    store
        .read(move |conn| {
            let matcher = if resolve {
                format!(
                    "(ar.id IN {IN_LIST} OR ar.rk IN (SELECT rk FROM artist_alias WHERE id IN {IN_LIST}))"
                )
            } else {
                format!("ar.id IN {IN_LIST}")
            };
            let album_count = artist_album_count_sql(&a_lib, &s_lib);
            let sql = format!(
                "SELECT ar.id, ar.name, ar.sort_artist_name, ar.order_artist_name, ar.mbz_artist_id,
                        {album_count},
                        (SELECT COUNT(DISTINCT s.sk) FROM song_artist sa JOIN song s ON s.sk = sa.sk
                         WHERE sa.rk = ar.rk AND sa.role IN ('albumartist', 'artist')
                           AND {PRESENT_SONG} AND {s_lib}) AS song_count,
                        (SELECT COALESCE(SUM(s.size), 0) FROM song s WHERE s.sk IN (
                             SELECT sa.sk FROM song_artist sa
                             WHERE sa.rk = ar.rk AND sa.role IN ('albumartist', 'artist'))
                           AND {PRESENT_SONG} AND {s_lib}) AS size,
                        ar.created_utc, ar.updated_utc
                 FROM artist ar
                 WHERE {matcher} AND ar.missing_since IS NULL
                   AND ar.rk IN (SELECT sa.rk FROM song_artist sa JOIN song s ON s.sk = sa.sk
                                 WHERE {PRESENT_SONG} AND {s_lib})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let binds: Vec<&SqlValue> = if resolve { vec![&list, &list] } else { vec![&list] };
            let mut rows: Vec<ArtistRow> = stmt
                .query_map(rusqlite::params_from_iter(binds), |row| {
                    Ok(ArtistRow {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        sort_artist_name: row.get(2)?,
                        order_artist_name: row.get(3)?,
                        mbz_artist_id: row.get(4)?,
                        album_count: row.get(5)?,
                        song_count: row.get(6)?,
                        size: row.get(7)?,
                        created: row.get(8)?,
                        updated: row.get(9)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let place: HashMap<&str, usize> =
                ids.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
            rows.sort_by_key(|row| place.get(row.id.as_str()).copied().unwrap_or(usize::MAX));
            Ok(rows)
        })
        .await
        .unwrap_or_default()
}

struct GenreRow {
    id: String,
    name: String,
    song_count: i64,
    album_count: i64,
}

async fn genre_rows(store: &Store, s_lib: String, a_lib: String) -> Result<Vec<GenreRow>, Reply> {
    store
        .read(move |conn| {
            let sql = format!(
                "SELECT g.id, g.name,
                        (SELECT COUNT(*) FROM song_genre sg JOIN song s ON s.sk = sg.sk
                         WHERE sg.gk = g.gk AND {PRESENT_SONG} AND {s_lib}),
                        (SELECT COUNT(*) FROM album_genre ag JOIN album a ON a.ak = ag.ak
                         WHERE ag.gk = g.gk AND a.missing_since IS NULL AND {a_lib})
                 FROM genre g"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(GenreRow {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        song_count: row.get(2)?,
                        album_count: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows.into_iter().filter(|row| row.song_count > 0).collect())
        })
        .await
        .map_err(read_failed)
}

/// Navidrome's `explicitStatus`: `e`, `c` or empty.
fn explicit_letter(status: &str) -> &'static str {
    match crate::services::family::audio_gate::ExplicitMark::normalize_status(status) {
        "explicit" => "e",
        "clean" => "c",
        _ => "",
    }
}

fn insert_annotation(
    out: &mut Map<String, Value>,
    starred: Option<&str>,
    rating: i32,
    plays: i64,
    played: Option<&str>,
) {
    if plays > 0 {
        out.insert("playCount".into(), json!(plays));
    }
    if let Some(played) = played {
        out.insert("playDate".into(), json!(played));
    }
    if rating > 0 {
        out.insert("rating".into(), json!(rating));
    }
    if let Some(starred) = starred {
        out.insert("starred".into(), json!(true));
        out.insert("starredAt".into(), json!(starred));
    }
}

fn non_empty(out: &mut Map<String, Value>, key: &str, text: &str) {
    if !text.is_empty() {
        out.insert(key.into(), json!(text));
    }
}

/// A song in Navidrome's `model.MediaFile` shape.
pub(super) fn song_value(song: &SongItem, extras: Option<&SongExtras>, lookups: &Lookups) -> Value {
    let fallback = SongExtras::default();
    let extras = extras.unwrap_or(&fallback);
    let mut out = Map::new();
    let created = if song.created.is_empty() {
        format_ms_utc(0)
    } else {
        song.created.clone()
    };
    out.insert("id".into(), json!(song.id));
    out.insert("libraryId".into(), json!(extras.lib));
    out.insert("libraryName".into(), json!(lookups.library_name(extras.lib)));
    out.insert("libraryPath".into(), json!(""));
    out.insert("folderId".into(), json!(extras.folder_id));
    out.insert("path".into(), json!(song.path));
    out.insert("title".into(), json!(song.title));
    out.insert("album".into(), json!(song.album));
    out.insert("albumId".into(), json!(song.album_id));
    out.insert("artist".into(), json!(song.artist));
    out.insert("artistId".into(), json!(song.artist_id));
    out.insert("albumArtist".into(), json!(song.album_artist));
    out.insert("albumArtistId".into(), json!(extras.album_artist_id));
    out.insert("hasCoverArt".into(), json!(extras.has_cover_art));
    out.insert("trackNumber".into(), json!(song.track));
    out.insert("discNumber".into(), json!(song.disc_number));
    non_empty(&mut out, "discSubtitle", &extras.disc_subtitle);
    out.insert("year".into(), json!(song.year));
    non_empty(&mut out, "date", &extras.date);
    out.insert("originalYear".into(), json!(extras.original_year));
    non_empty(&mut out, "originalDate", &extras.original_date);
    out.insert("releaseYear".into(), json!(extras.release_year));
    non_empty(&mut out, "releaseDate", &extras.release_date);
    out.insert("size".into(), json!(song.size));
    out.insert("suffix".into(), json!(song.suffix));
    out.insert("duration".into(), json!(song.duration as f64));
    out.insert("bitRate".into(), json!(song.bit_rate));
    out.insert("sampleRate".into(), json!(song.sampling_rate));
    if let Some(depth) = song.bit_depth {
        out.insert("bitDepth".into(), json!(depth));
    }
    out.insert("channels".into(), json!(song.channel_count));
    out.insert("codec".into(), json!(extras.codec));
    out.insert("genre".into(), json!(song.genre));
    out.insert(
        "genres".into(),
        Value::Array(song.genres.iter().map(|name| lookups.genre(name)).collect()),
    );
    non_empty(&mut out, "sortTitle", &song.sort_name);
    non_empty(&mut out, "sortAlbumName", &extras.sort_album_name);
    non_empty(&mut out, "sortArtistName", &extras.sort_artist_name);
    non_empty(&mut out, "sortAlbumArtistName", &extras.sort_album_artist_name);
    out.insert("orderTitle".into(), json!(extras.order_title));
    out.insert("orderAlbumName".into(), json!(extras.order_album_name));
    out.insert("orderArtistName".into(), json!(extras.order_artist_name));
    out.insert(
        "orderAlbumArtistName".into(),
        json!(extras.order_album_artist_name),
    );
    out.insert("compilation".into(), json!(song.compilation));
    non_empty(&mut out, "comment", &song.comment);
    out.insert("lyrics".into(), json!(""));
    if let Some(bpm) = song.bpm {
        out.insert("bpm".into(), json!(bpm));
    }
    out.insert(
        "explicitStatus".into(),
        json!(explicit_letter(&song.explicit_status)),
    );
    non_empty(&mut out, "catalogNum", &extras.catalog_num);
    non_empty(&mut out, "mbzRecordingID", &song.mbz_recording_id);
    non_empty(&mut out, "mbzReleaseTrackId", &extras.mbz_release_track_id);
    non_empty(&mut out, "mbzAlbumId", &extras.mbz_album_id);
    non_empty(&mut out, "mbzReleaseGroupId", &extras.mbz_release_group_id);
    non_empty(&mut out, "mbzArtistId", &extras.mbz_artist_id);
    non_empty(&mut out, "mbzAlbumArtistId", &extras.mbz_album_artist_id);
    non_empty(&mut out, "mbzAlbumType", &extras.mbz_album_type);
    out.insert("rgAlbumGain".into(), json!(song.replay_gain.album_gain));
    out.insert("rgAlbumPeak".into(), json!(song.replay_gain.album_peak));
    out.insert("rgTrackGain".into(), json!(song.replay_gain.track_gain));
    out.insert("rgTrackPeak".into(), json!(song.replay_gain.track_peak));
    out.insert("participants".into(), Value::Object(extras.participants.clone()));
    out.insert("missing".into(), json!(false));
    out.insert(
        "birthTime".into(),
        json!(if extras.birth.is_empty() {
            &created
        } else {
            &extras.birth
        }),
    );
    out.insert("createdAt".into(), json!(created));
    out.insert(
        "updatedAt".into(),
        json!(if extras.updated.is_empty() {
            &created
        } else {
            &extras.updated
        }),
    );
    out.insert("bookmarkPosition".into(), json!(song.os.bookmark_ms));
    if let Some(average) = song.os.average_rating {
        out.insert("averageRating".into(), json!(average));
    }
    insert_annotation(
        &mut out,
        song.starred.as_deref(),
        song.user_rating,
        song.play_count,
        song.played.as_deref(),
    );
    Value::Object(out)
}

fn album_value(
    row: &AlbumRow,
    ann: Option<&UserAnnotation>,
    averages: &HashMap<String, f64>,
    lookups: &Lookups,
) -> Value {
    let mut out = Map::new();
    if let Some(average) = averages.get(&row.id) {
        out.insert("averageRating".into(), json!(average));
    }
    let created = format_ms_utc(row.created);
    out.insert("id".into(), json!(row.id));
    out.insert("name".into(), json!(row.name));
    out.insert("albumArtist".into(), json!(row.album_artist));
    out.insert("albumArtistId".into(), json!(row.album_artist_id));
    out.insert("artist".into(), json!(row.album_artist));
    out.insert("artistId".into(), json!(row.album_artist_id));
    out.insert("libraryId".into(), json!(row.lib));
    out.insert("libraryName".into(), json!(lookups.library_name(row.lib)));
    out.insert("libraryPath".into(), json!(""));
    out.insert("maxYear".into(), json!(row.max_year));
    out.insert("minYear".into(), json!(row.min_year));
    out.insert("maxOriginalYear".into(), json!(row.max_original_year));
    out.insert("minOriginalYear".into(), json!(row.min_original_year));
    non_empty(&mut out, "date", &row.date);
    non_empty(&mut out, "originalDate", &row.original_date);
    non_empty(&mut out, "releaseDate", &row.release_date);
    out.insert("compilation".into(), json!(row.compilation));
    non_empty(&mut out, "comment", &row.comment);
    out.insert("songCount".into(), json!(row.song_count));
    out.insert("duration".into(), json!(row.duration));
    out.insert("size".into(), json!(row.size));
    let discs = serde_json::from_str::<Value>(&row.discs)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    out.insert("discs".into(), discs);
    non_empty(&mut out, "sortAlbumName", &row.sort_album_name);
    non_empty(&mut out, "sortAlbumArtistName", &row.sort_album_artist_name);
    out.insert("orderAlbumName".into(), json!(row.order_album_name));
    out.insert("orderAlbumArtistName".into(), json!(row.order_album_artist_name));
    non_empty(&mut out, "catalogNum", &row.catalog_num);
    non_empty(&mut out, "mbzAlbumId", &row.mbz_album_id);
    non_empty(&mut out, "mbzAlbumArtistId", &row.mbz_album_artist_id);
    non_empty(&mut out, "mbzAlbumType", &row.mbz_album_type);
    non_empty(&mut out, "mbzReleaseGroupId", &row.mbz_release_group_id);
    out.insert(
        "explicitStatus".into(),
        json!(explicit_letter(&row.explicit_status)),
    );
    if let Some(gain) = row.rg_album_gain {
        out.insert("rgAlbumGain".into(), json!(gain));
    }
    if let Some(peak) = row.rg_album_peak {
        out.insert("rgAlbumPeak".into(), json!(peak));
    }
    out.insert("genre".into(), json!(row.genre));
    let genres = os_fields::own_genres(
        &os_fields::album_tags_of(&row.tags),
        Some(row.genres.clone()),
        &row.genre,
    );
    out.insert(
        "genres".into(),
        Value::Array(genres.iter().map(|name| lookups.genre(name)).collect()),
    );
    let tags = serde_json::from_str::<Value>(&row.tags).ok().filter(|tags| {
        tags.as_object()
            .is_some_and(|map| map.values().all(Value::is_array))
    });
    if let Some(tags) = tags {
        out.insert("tags".into(), tags);
    }
    out.insert(
        "participants".into(),
        json!({ "albumartist": [{ "id": row.album_artist_id, "name": row.album_artist }] }),
    );
    out.insert("missing".into(), json!(false));
    out.insert("externalInfoUpdatedAt".into(), Value::Null);
    out.insert("createdAt".into(), json!(created));
    out.insert("importedAt".into(), json!(created));
    out.insert("updatedAt".into(), json!(format_ms_utc(row.updated)));
    if let Some(ann) = ann {
        insert_annotation(
            &mut out,
            ann.starred_utc.as_deref().filter(|_| ann.starred),
            ann.rating,
            ann.play_count,
            ann.last_played_utc.as_deref(),
        );
    }
    Value::Object(out)
}

fn artist_value(row: &ArtistRow, ann: Option<&UserAnnotation>, averages: &HashMap<String, f64>) -> Value {
    let mut out = Map::new();
    if let Some(average) = averages.get(&row.id) {
        out.insert("averageRating".into(), json!(average));
    }
    out.insert("id".into(), json!(row.id));
    out.insert("name".into(), json!(row.name));
    out.insert("albumCount".into(), json!(row.album_count));
    out.insert("songCount".into(), json!(row.song_count));
    out.insert("size".into(), json!(row.size));
    non_empty(&mut out, "sortArtistName", &row.sort_artist_name);
    out.insert("orderArtistName".into(), json!(row.order_artist_name));
    non_empty(&mut out, "mbzArtistId", &row.mbz_artist_id);
    out.insert("missing".into(), json!(false));
    out.insert("createdAt".into(), json!(format_ms_utc(row.created)));
    out.insert("updatedAt".into(), json!(format_ms_utc(row.updated)));
    if let Some(ann) = ann {
        insert_annotation(
            &mut out,
            ann.starred_utc.as_deref().filter(|_| ann.starred),
            ann.rating,
            ann.play_count,
            ann.last_played_utc.as_deref(),
        );
    }
    Value::Object(out)
}

/// Unique ids, first use first.
pub(super) fn unique(ids: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.into_iter().filter(|id| seen.insert(id.clone())).collect()
}
