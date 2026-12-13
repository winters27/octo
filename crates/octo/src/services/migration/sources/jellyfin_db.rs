//! Jellyfin's and Emby's own database files, for a server that is already shut down. Three
//! layouts: Jellyfin 10.11 and later keeps all in `jellyfin.db`; earlier ones keep the music and
//! marks in `library.db` and the people in `jellyfin.db`; Emby keeps its people in `users.db`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde_json::Value;

use super::fetch::{flag, text};
use super::jellyfin::report_partly_shared;
use super::{
    BundleBuilder, READ_WHILE_RUNNING, counted, names_list, open_sqlite_readonly, stars_of_ten, table,
};
use crate::services::migration::model::{
    AnnotationKind, MigrationBundle, SourceAnnotation, SourceItem, SourceKind, SourcePlaylist, SourceTrack,
};
use crate::services::migration::reader::MigrationError;
use crate::services::user_data::format_utc;

const EMBY_SONG: i64 = 11;
const EMBY_ALBUM: i64 = 12;
const EMBY_PLAYLIST: i64 = 16;
/// The share level Emby gives the person who made a playlist.
const EMBY_OWNER_SHARE: i64 = 10_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// `BaseItems`, with the people beside it.
    OneFile,
    /// `TypedBaseItems`, with the people in `jellyfin.db`.
    TwoFiles,
    /// Emby's `MediaItems`, with the people in `users.db`.
    Emby,
}

fn layout(conn: &Connection) -> Option<Layout> {
    [
        ("BaseItems", Layout::OneFile),
        ("TypedBaseItems", Layout::TwoFiles),
        ("MediaItems", Layout::Emby),
    ]
    .into_iter()
    .find(|(name, _)| table::has_table(conn, name))
    .map(|(_, layout)| layout)
}

/// Opens the file with the music in it. A file that only holds the people leads to the
/// `library.db` next to it.
fn open_library(
    db_path: &str,
    source: &str,
) -> Result<(super::ReadOnlySqlite, Layout, String), MigrationError> {
    let conn = open_sqlite_readonly(db_path)?;
    if let Some(layout) = layout(&conn) {
        return Ok((conn, layout, db_path.to_string()));
    }
    let beside = Path::new(db_path.trim()).with_file_name("library.db");
    if beside.is_file() {
        let beside = beside.to_string_lossy().into_owned();
        let conn = open_sqlite_readonly(&beside)?;
        if let Some(layout) = layout(&conn) {
            return Ok((conn, layout, beside));
        }
    }
    Err(MigrationError::InvalidInput(format!(
        "That file holds no {source} music library. Point to jellyfin.db (Jellyfin 10.11 or later) or library.db (earlier Jellyfin, and Emby)."
    )))
}

/// The people in the database, for the connection test.
pub(super) fn people_in(db_path: &str, kind: SourceKind) -> Result<Vec<String>, MigrationError> {
    let (conn, layout, path) = open_library(db_path, kind.display_name())?;
    let mut b = BundleBuilder::new(kind, "");
    Ok(read_people(&conn, layout, &path, kind.display_name(), &mut b).names)
}

pub(super) fn from_database(db_path: &str, kind: SourceKind) -> Result<MigrationBundle, MigrationError> {
    let source = kind.display_name();
    let (conn, layout, path) = open_library(db_path, source)?;
    let mut b = BundleBuilder::new(kind, format!("{source} DB ({path})"));
    if conn.had_wal {
        b.warn(format!("{source} {READ_WHILE_RUNNING}"));
    }
    let mut library = Library {
        conn: &conn,
        source,
        people: read_people(&conn, layout, &path, source, &mut b),
        songs: HashMap::new(),
        songs_by_path: HashMap::new(),
        by_key: HashMap::new(),
        partly_shared: Vec::new(),
        b,
    };
    library.b.bundle.source_users = library.people.names.clone();
    match layout {
        Layout::Emby => library.read_emby(),
        Layout::OneFile => library.read_jellyfin("BaseItems"),
        Layout::TwoFiles => library.read_jellyfin("TypedBaseItems"),
    }
    Ok(library.b.finish())
}

/// Everyone in the database. Earlier Jellyfin marks songs under a person's number and playlists
/// under their long id, so both lead to the name.
#[derive(Default)]
struct People {
    names: Vec<String>,
    by_id: HashMap<String, String>,
}

impl People {
    fn add(&mut self, ids: impl IntoIterator<Item = String>, name: Option<String>) {
        if let Some(name) = name {
            self.by_id.extend(ids.into_iter().map(|id| (id, name.clone())));
            self.names.push(name);
        }
    }
}

fn read_people(conn: &Connection, layout: Layout, path: &str, source: &str, b: &mut BundleBuilder) -> People {
    let mut people = People::default();
    let failed = match layout {
        Layout::OneFile => read_jellyfin_users(conn, &mut people),
        Layout::TwoFiles => match open_beside(path, "jellyfin.db") {
            Ok(users) => read_jellyfin_users(&users, &mut people),
            Err(why) => Some(why),
        },
        Layout::Emby => match open_beside(path, "users.db") {
            Ok(users) => table::each_row(&users, "SELECT Id, data FROM LocalUsersv2", [], |row| {
                let name = table::text(row, 1)
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .and_then(|data| text(&data, "Name"));
                people.add(table::text(row, 0), name);
            }),
            Err(why) => Some(why),
        },
    };
    if let Some(why) = failed {
        b.warn(format!(
            "The names of the people in {source} couldn't be read, so they show by number: {why}."
        ));
    }
    people
}

fn read_jellyfin_users(conn: &Connection, people: &mut People) -> Option<String> {
    let number = table::column_or_null(conn, "Users", "InternalId");
    let sql = format!("SELECT Id, {number}, Username FROM Users ORDER BY {number}, Username");
    table::each_row(conn, &sql, [], |row| {
        let ids = [table::guid(row, 0), table::text(row, 1)];
        people.add(ids.into_iter().flatten(), table::text(row, 2));
    })
}

fn open_beside(path: &str, name: &str) -> Result<super::ReadOnlySqlite, String> {
    let file = Path::new(path.trim()).with_file_name(name);
    if !file.is_file() {
        return Err(format!("{name} isn't next to library.db"));
    }
    open_sqlite_readonly(&file.to_string_lossy()).map_err(|e| e.to_string())
}

#[derive(Default)]
struct Mark {
    starred: bool,
    starred_at: Option<DateTime<Utc>>,
    rating: Option<f64>,
    plays: i64,
    played: Option<DateTime<Utc>>,
}

impl Mark {
    /// One item can hold several rows for one person, under the names it went by over time.
    fn join(&mut self, other: Mark) {
        self.starred |= other.starred;
        self.starred_at = self.starred_at.max(other.starred_at);
        self.rating = self.rating.or(other.rating);
        self.plays = self.plays.max(other.plays);
        self.played = self.played.max(other.played);
    }
}

#[derive(Clone)]
enum Found {
    Song(usize),
    Item(SourceItem),
}

struct PlaylistRow {
    id: String,
    name: String,
    comment: Option<String>,
    data: Value,
    public: bool,
    /// How many people besides the owner it is shared with.
    shared_with: usize,
    created_utc: Option<String>,
    changed_utc: Option<String>,
}

struct Library<'a> {
    conn: &'a Connection,
    source: &'static str,
    people: People,
    songs: HashMap<String, usize>,
    songs_by_path: HashMap<String, usize>,
    /// What each key a mark is kept under names.
    by_key: HashMap<String, Vec<Found>>,
    partly_shared: Vec<String>,
    b: BundleBuilder,
}

impl Library<'_> {
    fn person(&self, id: &str) -> String {
        self.people
            .by_id
            .get(id)
            .cloned()
            .unwrap_or_else(|| format!("{} person {id}", self.source))
    }

    fn report(&mut self, what: &str, failed: Option<String>) {
        if let Some(why) = failed {
            self.b
                .warn(format!("{}'s {what} couldn't all be read: {why}", self.source));
        }
    }

    fn add_song(&mut self, id: Option<String>, keys: Vec<String>, track: SourceTrack) {
        let path = track.file_path.clone();
        let idx = self.b.intern_track(track);
        if let Some(path) = path {
            self.songs_by_path.insert(path, idx);
        }
        for key in keys {
            self.by_key.entry(key).or_default().push(Found::Song(idx));
        }
        if let Some(id) = id {
            self.songs.insert(id, idx);
        }
    }

    fn add_item(&mut self, keys: Vec<String>, item: SourceItem) {
        for key in keys {
            self.by_key
                .entry(key)
                .or_default()
                .push(Found::Item(item.clone()));
        }
        self.b.bundle.items.push(item);
    }

    fn read_jellyfin(&mut self, items: &str) {
        self.read_jellyfin_items(items);
        let marks = if items == "BaseItems" {
            let sql = "SELECT UserId, ItemId, IsFavorite, Rating, PlayCount, LastPlayedDate FROM UserData";
            self.read_marks(sql, false)
        } else {
            let sql = "SELECT userId, key, isFavorite, rating, playCount, lastPlayedDate FROM UserDatas";
            self.read_marks(sql, false)
        };
        self.report("favorites, ratings and plays", marks);
        if self
            .b
            .bundle
            .annotations
            .iter()
            .any(|a| a.starred && a.last_played_utc.is_none())
        {
            self.b.warn(format!(
                "{} doesn't keep the day something became a favorite, so favorites line up by when they were last played.",
                self.source
            ));
        }
        self.read_jellyfin_playlists(items);
    }

    fn read_jellyfin_items(&mut self, items: &str) {
        let col = |column: &str| table::column_or_null(self.conn, items, column);
        let id = if items == "BaseItems" {
            col("Id")
        } else {
            col("guid")
        };
        let sql = format!(
            "SELECT {id}, {items}.Type, {items}.Name, {album}, {artists}, {album_artists}, {items}.Path,
                    {ticks}, {track}, {year}, {created}, {providers}, {key}
             FROM {items}
             WHERE {items}.Type LIKE '%.Audio' OR {items}.Type LIKE '%.MusicAlbum' OR {items}.Type LIKE '%.MusicArtist'",
            album = col("Album"),
            artists = col("Artists"),
            album_artists = col("AlbumArtists"),
            ticks = col("RunTimeTicks"),
            track = col("IndexNumber"),
            year = col("ProductionYear"),
            created = col("DateCreated"),
            providers = col("ProviderIds"),
            key = col("UserDataKey"),
        );
        let mut recordings = self.jellyfin_recordings();
        let conn = self.conn;
        let failed = table::each_row(conn, &sql, [], |row| {
            let id = table::guid(row, 0);
            let name = table::text(row, 2).unwrap_or_default();
            let first = |column| {
                table::text(row, column)
                    .and_then(|all| all.split('|').next().map(|one| one.trim().to_string()))
            };
            let album_artist = first(5);
            let year = table::int(row, 9)
                .and_then(|y| i32::try_from(y).ok())
                .filter(|y| *y > 0);
            let added_ms = table::when(row, 10).map(|date| date.timestamp_millis());
            let keys: Vec<String> = [table::guid(row, 12), id.clone()].into_iter().flatten().collect();
            let kind = table::text(row, 1).unwrap_or_default();
            if kind.ends_with(".Audio") {
                let recording = id
                    .as_ref()
                    .and_then(|id| recordings.remove(id))
                    .or_else(|| table::text(row, 11).and_then(|all| recording_id(&all)));
                let track = SourceTrack {
                    source_id: id.clone(),
                    file_path: table::text(row, 6),
                    mbz_recording_id: recording,
                    title: name,
                    artist: first(4).or_else(|| album_artist.clone()).unwrap_or_default(),
                    album: table::text(row, 3),
                    album_artist,
                    duration_secs: table::int(row, 7)
                        .filter(|ticks| *ticks > 0)
                        .and_then(|ticks| i32::try_from(ticks / 10_000_000).ok()),
                    track_number: table::int(row, 8).and_then(|n| i32::try_from(n).ok()),
                    year,
                    added_ms,
                    ..Default::default()
                };
                self.add_song(id, keys, track);
                return;
            }
            let Some(source_id) = id.filter(|_| !name.is_empty()) else {
                return;
            };
            let kind = if kind.ends_with(".MusicArtist") {
                AnnotationKind::Artist { name }
            } else {
                AnnotationKind::Album {
                    title: name,
                    album_artist: album_artist.unwrap_or_default(),
                    year,
                }
            };
            self.add_item(
                keys,
                SourceItem {
                    source_id,
                    kind,
                    added_ms,
                },
            );
        });
        self.report("songs, albums and artists", failed);
    }

    /// MusicBrainz ids of songs, which Jellyfin 10.11 moved out of the items' own table.
    fn jellyfin_recordings(&mut self) -> HashMap<String, String> {
        let mut found = HashMap::new();
        if !table::has_table(self.conn, "BaseItemProviders") {
            return found;
        }
        let failed = table::each_row(
            self.conn,
            "SELECT ItemId, ProviderValue FROM BaseItemProviders
             WHERE ProviderId IN ('MusicBrainzTrack', 'MusicBrainzRecording') ORDER BY ProviderId DESC",
            [],
            |row| {
                if let (Some(id), Some(value)) = (table::guid(row, 0), table::text(row, 1)) {
                    found.insert(id, value);
                }
            },
        );
        self.report("MusicBrainz ids", failed);
        found
    }

    /// `sql` answers person, key, favorite, rating, plays, last played and, when
    /// `with_favorite_day`, the day the favorite was set.
    fn read_marks(&mut self, sql: &str, with_favorite_day: bool) -> Option<String> {
        let mut marks: BTreeMap<(String, String), Mark> = BTreeMap::new();
        let mut held: HashMap<String, Found> = HashMap::new();
        let by_key = &self.by_key;
        let failed = table::each_row(self.conn, sql, [], |row| {
            let (Some(person), Some(key)) = (table::guid(row, 0), table::guid(row, 1)) else {
                return;
            };
            for found in by_key.get(&key).into_iter().flatten() {
                let slot = match found {
                    Found::Song(idx) => format!("song {idx}"),
                    Found::Item(item) => item.source_id.clone(),
                };
                held.entry(slot.clone()).or_insert_with(|| found.clone());
                let starred = table::flag(row, 2);
                marks.entry((person.clone(), slot)).or_default().join(Mark {
                    starred,
                    starred_at: (with_favorite_day && starred)
                        .then(|| table::when(row, 6))
                        .flatten(),
                    rating: table::real(row, 3),
                    plays: table::int(row, 4).unwrap_or(0),
                    played: table::when(row, 5),
                });
            }
        });
        for ((person, slot), mark) in marks {
            let rating = stars_of_ten(mark.rating);
            if !mark.starred && rating == 0 && mark.plays <= 0 && mark.played.is_none() {
                continue;
            }
            let annotation = SourceAnnotation {
                username: Some(self.person(&person)),
                starred: mark.starred,
                starred_utc: mark
                    .starred_at
                    .or(mark.played)
                    .filter(|_| mark.starred)
                    .map(format_utc),
                rating,
                play_count: mark.plays.max(0),
                last_played_utc: mark.played.map(format_utc),
                ..Default::default()
            };
            match held.get(&slot) {
                Some(Found::Song(track_idx)) => self.b.bundle.annotations.push(SourceAnnotation {
                    track_idx: *track_idx,
                    ..annotation
                }),
                Some(Found::Item(item)) => self.b.mark_item(&item.source_id, item.kind.clone(), annotation),
                None => {}
            }
        }
        failed
    }

    /// Jellyfin before 10.11 forgets when a playlist was made once its sharing is edited, but keeps
    /// the moment as `DateModified`. Its `DateLastSaved` is no change: every library scan moves it.
    fn read_jellyfin_playlists(&mut self, items: &str) {
        let created = table::column_or_null(self.conn, items, "DateCreated");
        let first_written = table::column_or_null(self.conn, items, "DateModified");
        let changed = table::column_or_null(self.conn, items, "DateLastMediaAdded");
        let id = table::column_or_null(self.conn, items, if items == "BaseItems" { "Id" } else { "guid" });
        let data = table::column_or_null(self.conn, items, "Data");
        let overview = table::column_or_null(self.conn, items, "Overview");
        let mut lists = Vec::new();
        let failed = table::each_row(
            self.conn,
            &format!(
                "SELECT {id}, Name, {overview}, {data}, {created}, {first_written}, {changed}
                 FROM {items} WHERE Type LIKE '%.Playlist' ORDER BY Name"
            ),
            [],
            |row| {
                let data = table::text(row, 3)
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .unwrap_or_default();
                if let Some(id) = table::guid(row, 0) {
                    lists.push(PlaylistRow {
                        id,
                        name: table::text(row, 1).unwrap_or_else(|| "Playlist".to_string()),
                        comment: table::text(row, 2),
                        public: flag(&data, "OpenAccess"),
                        shared_with: data.get("Shares").and_then(Value::as_array).map_or(0, Vec::len),
                        created_utc: table::when(row, 4)
                            .or_else(|| table::when(row, 5))
                            .map(format_utc),
                        changed_utc: table::when(row, 6).map(format_utc),
                        data,
                    });
                }
            },
        );
        self.report("playlists", failed);

        let children = self.jellyfin_children();
        let other_media = self.jellyfin_other_media(items);
        for list in lists {
            let mut entries = children.get(&list.id).cloned().unwrap_or_default();
            if entries.is_empty() {
                entries = list
                    .data
                    .get("LinkedChildren")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|child| Child {
                        id: text(child, "ItemId").map(|id| table::guid_text(&id)),
                        path: text(child, "Path"),
                    })
                    .collect();
            }
            let owner = text(&list.data, "OwnerUserId")
                .map(|id| table::guid_text(&id))
                .filter(|id| id.bytes().any(|b| b != b'0'));
            let owner = owner.map(|id| self.person(&id));
            self.add_playlist(list, owner, entries, &other_media);
        }
        report_partly_shared(&mut self.b, &self.partly_shared);
    }

    fn jellyfin_children(&mut self) -> HashMap<String, Vec<Child>> {
        let mut children: HashMap<String, Vec<Child>> = HashMap::new();
        if !table::has_table(self.conn, "LinkedChildren") {
            return children;
        }
        let failed = table::each_row(
            self.conn,
            "SELECT ParentId, ChildId FROM LinkedChildren ORDER BY ParentId, SortOrder",
            [],
            |row| {
                if let Some(list) = table::guid(row, 0) {
                    children.entry(list).or_default().push(Child {
                        id: table::guid(row, 1),
                        path: None,
                    });
                }
            },
        );
        self.report("playlist entries", failed);
        children
    }

    /// Ids of everything that is no song, so a video in a playlist isn't called a missing song.
    fn jellyfin_other_media(&mut self, items: &str) -> HashSet<String> {
        let id = table::column_or_null(self.conn, items, if items == "BaseItems" { "Id" } else { "guid" });
        let mut others = HashSet::new();
        let failed = table::each_row(
            self.conn,
            &format!("SELECT {id} FROM {items} WHERE Type NOT LIKE '%.Audio'"),
            [],
            |row| others.extend(table::guid(row, 0)),
        );
        self.report("other media", failed);
        others
    }

    fn add_playlist(
        &mut self,
        list: PlaylistRow,
        owner: Option<String>,
        entries: Vec<Child>,
        other_media: &HashSet<String>,
    ) {
        let mut track_indices = Vec::new();
        let mut gone = 0usize;
        let mut others = 0usize;
        for child in entries {
            let by_id = child.id.as_ref().and_then(|id| self.songs.get(id));
            let by_path = || child.path.as_ref().and_then(|path| self.songs_by_path.get(path));
            match by_id.or_else(by_path) {
                Some(&idx) => track_indices.push(idx),
                None if child.id.as_ref().is_some_and(|id| other_media.contains(id)) => others += 1,
                None => gone += 1,
            }
        }
        if track_indices.is_empty() && others > 0 {
            return;
        }
        if gone > 0 {
            self.b.warn(format!(
                "The playlist \"{}\" arrives without {} that {} no longer has.",
                list.name,
                counted(gone, "song", "songs"),
                self.source
            ));
        }
        let others = self.people.names.len().saturating_sub(1);
        let public = list.public || (others > 0 && list.shared_with >= others);
        if list.shared_with > 0 && !public {
            self.partly_shared.push(list.name.clone());
        }
        self.b.bundle.playlists.push(SourcePlaylist {
            source_playlist_id: format!("jf-{}", list.id),
            visible_to: if owner.is_none() {
                self.people.names.clone()
            } else {
                Vec::new()
            },
            public,
            owner_username: owner,
            name: list.name,
            comment: list
                .comment
                .unwrap_or_else(|| format!("Imported from {}", self.source)),
            created_utc: list.created_utc,
            changed_utc: list.changed_utc,
            track_indices,
            ..Default::default()
        });
    }

    fn read_emby(&mut self) {
        self.read_emby_items();
        let failed = self.read_marks(
            "SELECT userId, UserDataKeyId, isFavorite, rating, playCount, LastPlayedDateInt, RatingLastModified
             FROM UserDatas",
            true,
        );
        self.report("favorites, ratings and plays", failed);
        self.read_emby_playlists();
    }

    fn read_emby_items(&mut self) {
        let links = if table::has_table(self.conn, "ItemLinks2") {
            "ItemLinks2"
        } else {
            "ItemLinks"
        };
        let artist = |link: u8| {
            format!(
                "(SELECT a.Name FROM {links} l JOIN MediaItems a ON a.Id = l.LinkedId
                  WHERE l.ItemId = i.Id AND l.Type = {link} ORDER BY l.LinkOrder LIMIT 1)"
            )
        };
        let sql = format!(
            "SELECT i.Id, i.type, i.Name, al.Name, {artists}, {album_artists}, i.Path, i.RunTimeTicks,
                    i.IndexNumber, i.ProductionYear, i.DateCreated, i.ProviderIds, i.UserDataKeyId, i.AlbumId
             FROM MediaItems i
             LEFT JOIN MediaItems al ON al.Id = i.AlbumId
             WHERE i.type IN (11, 12, 13)",
            artists = artist(0),
            album_artists = artist(1),
        );
        let conn = self.conn;
        let failed = table::each_row(conn, &sql, [], |row| {
            let id = table::text(row, 0);
            let name = table::text(row, 2).unwrap_or_default();
            let album_artist = table::text(row, 5);
            let year = table::int(row, 9)
                .and_then(|y| i32::try_from(y).ok())
                .filter(|y| *y > 0);
            let added_ms = table::when(row, 10).map(|date| date.timestamp_millis());
            let keys: Vec<String> = table::text(row, 12).into_iter().collect();
            match table::int(row, 1) {
                Some(EMBY_SONG) => {
                    let track = SourceTrack {
                        source_id: id.clone(),
                        file_path: table::text(row, 6),
                        mbz_recording_id: table::text(row, 11).and_then(|all| recording_id(&all)),
                        title: name,
                        artist: table::text(row, 4)
                            .or_else(|| album_artist.clone())
                            .unwrap_or_default(),
                        album: table::text(row, 3),
                        album_artist,
                        duration_secs: table::int(row, 7)
                            .filter(|ticks| *ticks > 0)
                            .and_then(|ticks| i32::try_from(ticks / 10_000_000).ok()),
                        track_number: table::int(row, 8).and_then(|n| i32::try_from(n).ok()),
                        year,
                        added_ms,
                        album_source_id: table::text(row, 13),
                        ..Default::default()
                    };
                    self.add_song(id, keys, track);
                }
                Some(kind) => {
                    let Some(source_id) = id.filter(|_| !name.is_empty()) else {
                        return;
                    };
                    let kind = if kind == EMBY_ALBUM {
                        AnnotationKind::Album {
                            title: name,
                            album_artist: album_artist.unwrap_or_default(),
                            year,
                        }
                    } else {
                        AnnotationKind::Artist { name }
                    };
                    let item = SourceItem {
                        source_id,
                        kind,
                        added_ms,
                    };
                    self.add_item(keys, item);
                }
                None => {}
            }
        });
        self.report("songs, albums and artists", failed);
    }

    fn read_emby_playlists(&mut self) {
        let shares = table::has_table(self.conn, "UserItemShares");
        let (owner, others) = if shares {
            let held = "FROM UserItemShares s WHERE s.ItemId = MediaItems.Id AND s.ShareLevel";
            (
                format!("(SELECT MIN(UserId) {held} >= {EMBY_OWNER_SHARE})"),
                format!("(SELECT COUNT(*) {held} BETWEEN 1 AND {EMBY_OWNER_SHARE} - 1)"),
            )
        } else {
            ("NULL".to_string(), "0".to_string())
        };
        let public = table::column_or_null(self.conn, "MediaItems", "IsPublic");
        let overview = table::column_or_null(self.conn, "MediaItems", "Overview");
        let created = table::column_or_null(self.conn, "MediaItems", "DateCreated");
        let changed = table::column_or_null(self.conn, "MediaItems", "DateModified");
        let mut lists: Vec<(PlaylistRow, Option<String>)> = Vec::new();
        let failed = table::each_row(
            self.conn,
            &format!(
                "SELECT Id, Name, {overview}, {public}, {owner}, {others}, {created}, {changed}
                 FROM MediaItems WHERE type = {EMBY_PLAYLIST} ORDER BY Id"
            ),
            [],
            |row| {
                if let Some(id) = table::text(row, 0) {
                    let list = PlaylistRow {
                        id,
                        name: table::text(row, 1).unwrap_or_else(|| "Playlist".to_string()),
                        comment: table::text(row, 2),
                        public: table::flag(row, 3) || !shares,
                        shared_with: table::int(row, 5)
                            .and_then(|n| usize::try_from(n).ok())
                            .unwrap_or(0),
                        created_utc: table::when(row, 6).map(format_utc),
                        changed_utc: table::when(row, 7).map(format_utc),
                        data: Value::Null,
                    };
                    lists.push((list, table::text(row, 4)));
                }
            },
        );
        self.report("playlists", failed);

        let mut children: HashMap<String, Vec<Child>> = HashMap::new();
        let mut others = HashSet::new();
        let failed = table::each_row(
            self.conn,
            "SELECT e.ListId, e.ListItemId, m.type FROM ListItems e
             LEFT JOIN MediaItems m ON m.Id = e.ListItemId
             ORDER BY e.ListId, e.ListItemOrder, e.ListItemEntryId",
            [],
            |row| {
                let child = table::text(row, 1);
                if table::int(row, 2).is_some_and(|kind| kind != EMBY_SONG) {
                    others.extend(child.clone());
                }
                if let Some(list) = table::text(row, 0) {
                    children.entry(list).or_default().push(Child {
                        id: child,
                        path: None,
                    });
                }
            },
        );
        self.report("playlist entries", failed);

        let mut unowned = Vec::new();
        for (list, owner) in lists {
            if owner.is_none() && self.people.names.len() > 1 {
                unowned.push(list.name.clone());
            }
            let owner = owner.map(|id| self.person(&id));
            let entries = children.remove(&list.id).unwrap_or_default();
            self.add_playlist(list, owner, entries, &others);
        }
        report_partly_shared(&mut self.b, &self.partly_shared);
        if !unowned.is_empty() {
            self.b.warn(format!(
                "{} doesn't say who made these shared playlists, so each goes to the first person brought over: {}.",
                self.source,
                names_list(&unowned)
            ));
        }
    }
}

#[derive(Clone)]
struct Child {
    id: Option<String>,
    path: Option<String>,
}

/// The MusicBrainz recording in a list like `AudioDbTrack=1|MusicBrainzTrack=...`.
fn recording_id(providers: &str) -> Option<String> {
    let value = |wanted: &str| {
        providers.split('|').find_map(|pair| {
            pair.split_once('=')
                .filter(|(name, value)| name.eq_ignore_ascii_case(wanted) && !value.is_empty())
                .map(|(_, value)| value.to_string())
        })
    };
    value("MusicBrainzRecording").or_else(|| value("MusicBrainzTrack"))
}
