//! Plex and Plexamp: the library database, which holds every person's data, and the live server,
//! which tells only what belongs to the token's owner.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde_json::Value;

use super::fetch::{Paging, ReadFailure, SourceServer, flag, number, page_size, text};
use super::{
    BundleBuilder, READ_WHILE_RUNNING, counted, dates, names_list, open_sqlite_readonly, stars_of_ten, table,
    validate_remote_url,
};
use crate::services::migration::model::{
    AnnotationKind, MigrationBundle, SourceAnnotation, SourceItem, SourceKind, SourcePlayEvent,
    SourcePlaylist, SourceTrack,
};
use crate::services::migration::reader::MigrationError;
use crate::services::user_data::format_utc;

const ARTIST: i64 = 8;
const ALBUM: i64 = 9;
const TRACK: i64 = 10;
/// The account Plex gives the person who owns the server.
const OWNER_ACCOUNT: i64 = 1;
/// Plex rates to 10; its heart in Plexamp gives the full 10.
const LOVED_FROM: f64 = 9.0;

const PAGES: Paging = Paging {
    start_key: "X-Plex-Container-Start",
    size_key: "X-Plex-Container-Size",
    size: page_size(1000),
    items: "/MediaContainer/Metadata",
    total: Some("/MediaContainer/totalSize"),
};

#[derive(Default)]
struct Mark {
    rating: Option<f64>,
    rated: Option<DateTime<Utc>>,
    plays: i64,
    played: Option<DateTime<Utc>>,
}

impl Mark {
    fn annotation(self, high_ratings_loved: bool) -> Option<SourceAnnotation> {
        let rating = stars_of_ten(self.rating);
        let starred = high_ratings_loved && self.rating.is_some_and(|r| r >= LOVED_FROM);
        let play_count = self.plays.max(0);
        if rating == 0 && play_count == 0 && self.played.is_none() {
            return None;
        }
        Some(SourceAnnotation {
            starred,
            starred_utc: starred
                .then(|| self.rated.or(self.played).map(format_utc))
                .flatten(),
            rating,
            play_count,
            last_played_utc: self.played.map(format_utc),
            ..Default::default()
        })
    }
}

/// What a Plex guid names in this library. Copies of one release share a guid.
#[derive(Default)]
struct Guids {
    tracks: HashMap<String, Vec<usize>>,
    items: HashMap<String, Vec<SourceItem>>,
}

pub(super) fn from_database(
    db_path: &str,
    high_ratings_loved: bool,
) -> Result<MigrationBundle, MigrationError> {
    let conn = open_sqlite_readonly(db_path)?;
    let mut b = BundleBuilder::new(SourceKind::Plex, format!("Plex DB ({db_path})"));
    if conn.had_wal {
        b.warn(format!("Plex {READ_WHILE_RUNNING}"));
    }
    read_roots(&conn, &mut b);
    let accounts = read_accounts(&conn, &mut b);
    let mut guids = Guids::default();
    read_albums_and_artists(&conn, &mut b, &mut guids);
    let tracks = read_tracks(&conn, &mut b, &mut guids)?;
    read_marks(&conn, &mut b, &guids, &accounts, high_ratings_loved);
    read_plays(&conn, &mut b, &guids, &accounts);
    read_playlists(&conn, &mut b, &tracks, &accounts);
    list_people(&mut b, &accounts);
    Ok(b.finish())
}

fn read_roots(conn: &Connection, b: &mut BundleBuilder) {
    let mut roots = Vec::new();
    let failed = table::each_row(
        conn,
        "SELECT sl.root_path FROM section_locations sl
         JOIN library_sections ls ON ls.id = sl.library_section_id
         WHERE ls.section_type = 8",
        [],
        |row| roots.extend(table::text(row, 0)),
    );
    b.bundle.source_roots = roots;
    if let Some(why) = failed {
        b.warn(format!("Plex's music folders couldn't be read: {why}"));
    }
}

/// People by account number. One Plex keeps data for but doesn't name goes by the number.
fn read_accounts(conn: &Connection, b: &mut BundleBuilder) -> BTreeMap<i64, String> {
    let mut accounts = BTreeMap::new();
    let failed = table::each_row(conn, "SELECT id, name FROM accounts", [], |row| {
        if let (Some(id), Some(name)) = (table::int(row, 0), table::text(row, 1)) {
            accounts.insert(id, name);
        }
    });
    if let Some(why) = failed {
        b.warn(format!(
            "The names of the people in Plex couldn't be read, so they show by number: {why}"
        ));
    }
    accounts
}

fn account_name(accounts: &BTreeMap<i64, String>, id: i64) -> String {
    accounts
        .get(&id)
        .cloned()
        .unwrap_or_else(|| format!("Plex account {id}"))
}

fn read_albums_and_artists(conn: &Connection, b: &mut BundleBuilder, guids: &mut Guids) {
    let added = table::column_or_null(conn, "metadata_items", "added_at").replace("metadata_items.", "i.");
    let year = table::column_or_null(conn, "metadata_items", "year").replace("metadata_items.", "i.");
    let sql = format!(
        "SELECT i.id, i.guid, i.metadata_type, i.title, ar.title, {year}, {added}
         FROM metadata_items i
         LEFT JOIN metadata_items ar ON ar.id = i.parent_id
         WHERE i.metadata_type IN (8, 9)"
    );
    let mut items = Vec::new();
    let failed = table::each_row(conn, &sql, [], |row| {
        let (Some(id), Some(title)) = (table::int(row, 0), table::text(row, 3)) else {
            return;
        };
        let kind = if table::int(row, 2) == Some(ARTIST) {
            AnnotationKind::Artist { name: title }
        } else {
            AnnotationKind::Album {
                title,
                album_artist: table::text(row, 4).unwrap_or_default(),
                year: table::int(row, 5)
                    .and_then(|y| i32::try_from(y).ok())
                    .filter(|y| *y > 0),
            }
        };
        let item = SourceItem {
            source_id: id.to_string(),
            added_ms: table::when(row, 6).map(|date| date.timestamp_millis()),
            kind,
        };
        items.push((table::text(row, 1), item));
    });
    for (guid, item) in items {
        if let Some(guid) = guid {
            guids.items.entry(guid).or_default().push(item.clone());
        }
        b.bundle.items.push(item);
    }
    if let Some(why) = failed {
        b.warn(format!(
            "Plex's albums and artists couldn't all be read, so some of their ratings and dates are missing: {why}"
        ));
    }
}

/// Every song with the first of its files that isn't in Plex's trash.
fn read_tracks(
    conn: &Connection,
    b: &mut BundleBuilder,
    guids: &mut Guids,
) -> Result<HashMap<i64, usize>, MigrationError> {
    let on_track =
        |column: &str| table::column_or_null(conn, "metadata_items", column).replace("metadata_items.", "t.");
    let trashed = table::column_or_null(conn, "media_parts", "deleted_at").replace("media_parts.", "mp.");
    let length = table::column_or_null(conn, "media_items", "duration").replace("media_items.", "mi.");
    let sql = format!(
        "SELECT t.id, t.guid, t.title, ar.title, al.title, COALESCE(t.duration, {length}), mp.file,
                {original}, {added}, {track}, t.parent_id, al.parent_id
         FROM metadata_items t
         LEFT JOIN metadata_items al ON al.id = t.parent_id
         LEFT JOIN metadata_items ar ON ar.id = al.parent_id
         LEFT JOIN media_items mi ON mi.metadata_item_id = t.id
         LEFT JOIN media_parts mp ON mp.media_item_id = mi.id
         WHERE t.metadata_type = 10
         ORDER BY t.id, {trashed} IS NOT NULL, mi.id, mp.id",
        original = on_track("original_title"),
        added = on_track("added_at"),
        track = on_track("index"),
    );
    let mut tracks: HashMap<i64, usize> = HashMap::new();
    let failed = table::each_row(conn, &sql, [], |row| {
        let Some(id) = table::int(row, 0) else {
            return;
        };
        if tracks.contains_key(&id) {
            return;
        }
        let album_artist = table::text(row, 3);
        let idx = b.intern_track(SourceTrack {
            source_id: Some(id.to_string()),
            file_path: table::text(row, 6),
            title: table::text(row, 2).unwrap_or_default(),
            artist: table::text(row, 7)
                .or_else(|| album_artist.clone())
                .unwrap_or_default(),
            album: table::text(row, 4),
            album_artist,
            duration_secs: seconds(table::int(row, 5)),
            track_number: table::int(row, 9).and_then(|n| i32::try_from(n).ok()),
            added_ms: table::when(row, 8).map(|date| date.timestamp_millis()),
            album_source_id: table::text(row, 10),
            artist_source_id: table::text(row, 11),
            ..Default::default()
        });
        tracks.insert(id, idx);
        if let Some(guid) = table::text(row, 1) {
            guids.tracks.entry(guid).or_default().push(idx);
        }
    });
    match failed {
        Some(why) if tracks.is_empty() => Err(MigrationError::Failed(format!(
            "Could not read Plex tracks: {why}"
        ))),
        Some(why) => {
            b.warn(format!(
                "Only {} songs could be read from Plex's database, so others are missing: {why}",
                tracks.len()
            ));
            Ok(tracks)
        }
        None => Ok(tracks),
    }
}

fn seconds(milliseconds: Option<i64>) -> Option<i32> {
    milliseconds
        .filter(|ms| *ms > 0)
        .and_then(|ms| i32::try_from(ms / 1000).ok())
}

fn read_marks(
    conn: &Connection,
    b: &mut BundleBuilder,
    guids: &Guids,
    accounts: &BTreeMap<i64, String>,
    high_ratings_loved: bool,
) {
    let rated = table::column_or_null(conn, "metadata_item_settings", "last_rated_at");
    let sql = format!(
        "SELECT account_id, guid, rating, {rated}, view_count, last_viewed_at
         FROM metadata_item_settings
         WHERE rating > 0 OR view_count > 0"
    );
    let failed = table::each_row(conn, &sql, [], |row| {
        let (Some(account), Some(guid)) = (table::int(row, 0), table::text(row, 1)) else {
            return;
        };
        let mark = Mark {
            rating: table::real(row, 2),
            rated: table::when(row, 3),
            plays: table::int(row, 4).unwrap_or(0),
            played: table::when(row, 5),
        };
        let Some(mut found) = mark.annotation(high_ratings_loved) else {
            return;
        };
        found.username = Some(account_name(accounts, account));
        let copies = guids.tracks.get(&guid).map(Vec::as_slice).unwrap_or_default();
        for &track_idx in copies {
            b.bundle.annotations.push(SourceAnnotation {
                track_idx,
                source_item_id: Some(guid.clone()),
                ..found.clone()
            });
        }
        for item in guids.items.get(&guid).map(Vec::as_slice).unwrap_or_default() {
            b.mark_item(&item.source_id, item.kind.clone(), found.clone());
        }
    });
    if let Some(why) = failed {
        b.warn(format!(
            "Plex's ratings and play counts couldn't all be read: {why}"
        ));
    }
}

/// The dated plays Plex keeps. The counts above stay the truth, since Plex forgets old plays.
fn read_plays(conn: &Connection, b: &mut BundleBuilder, guids: &Guids, accounts: &BTreeMap<i64, String>) {
    if !table::has_table(conn, "metadata_item_views") {
        return;
    }
    let failed = table::each_row(
        conn,
        "SELECT account_id, guid, viewed_at FROM metadata_item_views WHERE metadata_type = 10",
        [],
        |row| {
            if let (Some(account), Some(guid), Some(played)) =
                (table::int(row, 0), table::text(row, 1), table::when(row, 2))
                && let Some(&track_idx) = guids.tracks.get(&guid).and_then(|copies| copies.first())
            {
                b.bundle.play_events.push(SourcePlayEvent {
                    username: Some(account_name(accounts, account)),
                    track_idx,
                    played_utc: format_utc(played),
                });
            }
        },
    );
    if let Some(why) = failed {
        b.warn(format!("Plex's dated play history couldn't all be read: {why}"));
    }
}

struct PlaylistRow {
    id: i64,
    name: String,
    comment: Option<String>,
    owner: Option<i64>,
    created_utc: Option<String>,
    changed_utc: Option<String>,
}

fn read_playlists(
    conn: &Connection,
    b: &mut BundleBuilder,
    tracks: &HashMap<i64, usize>,
    accounts: &BTreeMap<i64, String>,
) {
    let owner = if table::has_table(conn, "metadata_item_accounts") {
        "(SELECT MIN(account_id) FROM metadata_item_accounts a WHERE a.metadata_item_id = metadata_items.id)"
    } else {
        "NULL"
    };
    let summary = table::column_or_null(conn, "metadata_items", "summary");
    let created = table::column_or_null(conn, "metadata_items", "added_at");
    let changed = table::column_or_null(conn, "metadata_items", "updated_at");
    let mut lists: Vec<PlaylistRow> = Vec::new();
    let failed = table::each_row(
        conn,
        &format!(
            "SELECT id, title, {summary}, {owner}, {created}, {changed}
             FROM metadata_items WHERE metadata_type = 15 ORDER BY id"
        ),
        [],
        |row| {
            if let Some(id) = table::int(row, 0) {
                lists.push(PlaylistRow {
                    id,
                    name: table::text(row, 1).unwrap_or_else(|| format!("Plex Playlist {id}")),
                    comment: table::text(row, 2),
                    owner: table::int(row, 3),
                    created_utc: table::when(row, 4).map(format_utc),
                    changed_utc: table::when(row, 5).map(format_utc),
                });
            }
        },
    );
    if let Some(why) = failed {
        b.warn(format!("Plex's playlists couldn't all be read: {why}"));
    }

    let uri = table::column_or_null(conn, "play_queue_generators", "uri");
    let entries_sql = format!(
        "SELECT g.metadata_item_id, {uri}, m.metadata_type FROM play_queue_generators g
         LEFT JOIN metadata_items m ON m.id = g.metadata_item_id
         WHERE g.playlist_id = ?1 ORDER BY g.\"order\", g.rowid",
        uri = uri.replace("play_queue_generators.", "g.")
    );
    let mut smart = Vec::new();
    let mut ownerless = Vec::new();
    for list in lists {
        let mut track_indices = Vec::new();
        let mut gone = 0usize;
        let mut by_rule = false;
        let mut other_media = 0usize;
        let failed = table::each_row(conn, &entries_sql, [list.id], |row| match table::int(row, 0) {
            Some(item) => match (tracks.get(&item), table::int(row, 2)) {
                (Some(&idx), _) => track_indices.push(idx),
                (None, Some(kind)) if kind != TRACK => other_media += 1,
                _ => gone += 1,
            },
            None => by_rule |= table::text(row, 1).is_some(),
        });
        if let Some(why) = failed {
            b.warn(format!(
                "The playlist \"{}\" couldn't all be read: {why}",
                list.name
            ));
        }
        if by_rule {
            smart.push(list.name);
            continue;
        }
        if track_indices.is_empty() && other_media > 0 {
            continue;
        }
        if gone > 0 {
            b.warn(format!(
                "The playlist \"{}\" arrives without {} that Plex no longer has.",
                list.name,
                counted(gone, "song", "songs")
            ));
        }
        if list.owner.is_none() {
            ownerless.push(list.name.clone());
        }
        b.bundle.playlists.push(SourcePlaylist {
            source_playlist_id: format!("plex-{}", list.id),
            owner_username: Some(account_name(accounts, list.owner.unwrap_or(OWNER_ACCOUNT))),
            name: list.name,
            comment: list.comment.unwrap_or_else(|| "Imported from Plex".to_string()),
            created_utc: list.created_utc,
            changed_utc: list.changed_utc,
            track_indices,
            ..Default::default()
        });
    }
    if !smart.is_empty() {
        b.warn(format!(
            "Plex's database file doesn't hold the songs of smart playlists, so {} left out: {}. To bring them, use Plex's address and token instead.",
            if smart.len() == 1 { "this one is" } else { "these are" },
            names_list(&smart)
        ));
    }
    if !ownerless.is_empty() && accounts.len() > 1 {
        b.warn(format!(
            "Plex doesn't say whose these playlists are, so they go with the server's owner: {}.",
            names_list(&ownerless)
        ));
    }
}

/// Everyone who has something in this library, the server's owner first.
fn list_people(b: &mut BundleBuilder, accounts: &BTreeMap<i64, String>) {
    let holding: HashSet<&str> = b
        .bundle
        .annotations
        .iter()
        .filter_map(|a| a.username.as_deref())
        .chain(
            b.bundle
                .playlists
                .iter()
                .filter_map(|p| p.owner_username.as_deref()),
        )
        .collect();
    let mut people: Vec<String> = accounts
        .values()
        .filter(|name| holding.contains(name.as_str()))
        .cloned()
        .collect();
    if let Some(owner) = accounts.get(&OWNER_ACCOUNT)
        && let Some(at) = people.iter().position(|name| name == owner)
    {
        people[..=at].rotate_right(1);
    }
    b.bundle.source_users = people;
}

pub(super) async fn from_server(
    url: &str,
    token: &str,
    high_ratings_loved: bool,
) -> Result<MigrationBundle, MigrationError> {
    let base = validate_remote_url(url)?;
    let token = token.trim();
    if token.is_empty() {
        return Err(MigrationError::InvalidInput(
            "Enter your Plex URL and X-Plex-Token, or switch to Plex Database file mode.".to_string(),
        ));
    }
    let server = SourceServer::new(
        base.clone(),
        vec![
            ("Accept", "application/json".to_string()),
            ("X-Plex-Token", token.to_string()),
        ],
    )?;
    let mut b = BundleBuilder::new(SourceKind::Plex, format!("Plex Server ({base})"));
    let sections = server
        .json("/library/sections", &[])
        .await
        .map_err(|e| MigrationError::InvalidInput(format!("Could not read Plex's libraries: {e}.")))?;

    let mut songs: HashMap<String, usize> = HashMap::new();
    for section in music_sections(&sections) {
        read_section(&server, &section, high_ratings_loved, &mut b, &mut songs).await;
    }
    read_server_playlists(&server, &mut b, &mut songs).await;
    name_other_accounts(&server, &mut b).await;
    if b.bundle.tracks.is_empty() && b.bundle.warnings.is_empty() {
        b.warn("Plex showed no music library to this token.");
    }
    Ok(b.finish())
}

/// A token opens one account. The others on the server are named, since nothing of theirs shows.
async fn name_other_accounts(server: &SourceServer, b: &mut BundleBuilder) {
    let Ok(answer) = server.json("/accounts", &[]).await else {
        return;
    };
    let accounts = answer
        .pointer("/MediaContainer/Account")
        .and_then(Value::as_array);
    let others: Vec<String> = accounts
        .into_iter()
        .flatten()
        .filter(|account| number(account, "id").is_some_and(|id| id > OWNER_ACCOUNT))
        .filter_map(|account| text(account, "name"))
        .collect();
    if !others.is_empty() {
        b.warn(format!(
            "Plex tells a token only what belongs to its own account, so nothing of {} is here. To bring everyone, use Plex's database file.",
            names_list(&others)
        ));
    }
}

struct Section {
    key: String,
    name: String,
    roots: Vec<String>,
}

fn music_sections(answer: &Value) -> Vec<Section> {
    let listed = answer
        .pointer("/MediaContainer/Directory")
        .and_then(Value::as_array);
    listed
        .into_iter()
        .flatten()
        .filter(|dir| dir.get("type").and_then(Value::as_str) == Some("artist"))
        .filter_map(|dir| {
            Some(Section {
                key: text(dir, "key")?,
                name: text(dir, "title").unwrap_or_else(|| "Music".to_string()),
                roots: dir
                    .get("Location")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|location| text(location, "path"))
                    .collect(),
            })
        })
        .collect()
}

async fn read_section(
    server: &SourceServer,
    section: &Section,
    high_ratings_loved: bool,
    b: &mut BundleBuilder,
    songs: &mut HashMap<String, usize>,
) {
    b.bundle.source_roots.extend(section.roots.iter().cloned());
    let path = format!("/library/sections/{}/all", section.key);
    for (kind, what) in [(TRACK, "songs"), (ALBUM, "albums"), (ARTIST, "artists")] {
        let query = [("type", kind.to_string())];
        let mut each = |item: &Value| {
            let mark = server_mark(item).annotation(high_ratings_loved);
            if kind == TRACK {
                let idx = intern_server_track(b, songs, item);
                if let Some(mark) = mark {
                    b.bundle.annotations.push(SourceAnnotation {
                        track_idx: idx,
                        ..mark
                    });
                }
            } else if let Some(found) = server_item(item, kind) {
                if let Some(mark) = mark {
                    b.mark_item(&found.source_id, found.kind.clone(), mark);
                }
                b.bundle.items.push(found);
            }
        };
        let read = server.list(&path, &query, PAGES, &mut each).await;
        if let Some(missing) = read.shortfall() {
            b.warn(format!(
                "Plex's \"{}\" library is incomplete: of its {what}, {missing}. Scan again before importing.",
                section.name
            ));
        }
    }
}

fn server_mark(item: &Value) -> Mark {
    Mark {
        rating: item.get("userRating").and_then(Value::as_f64),
        rated: day(item, "lastRatedAt"),
        plays: number(item, "viewCount").unwrap_or(0),
        played: day(item, "lastViewedAt"),
    }
}

fn day(item: &Value, key: &str) -> Option<DateTime<Utc>> {
    number(item, key).and_then(dates::from_epoch)
}

fn added_ms(item: &Value) -> Option<i64> {
    day(item, "addedAt").map(|date| date.timestamp_millis())
}

fn server_item(item: &Value, kind: i64) -> Option<SourceItem> {
    let title = text(item, "title")?;
    Some(SourceItem {
        source_id: text(item, "ratingKey")?,
        added_ms: added_ms(item),
        kind: if kind == ARTIST {
            AnnotationKind::Artist { name: title }
        } else {
            AnnotationKind::Album {
                title,
                album_artist: text(item, "parentTitle").unwrap_or_default(),
                year: number(item, "year")
                    .and_then(|y| i32::try_from(y).ok())
                    .filter(|y| *y > 0),
            }
        },
    })
}

fn intern_server_track(b: &mut BundleBuilder, songs: &mut HashMap<String, usize>, item: &Value) -> usize {
    let key = text(item, "ratingKey");
    if let Some(&known) = key.as_ref().and_then(|key| songs.get(key)) {
        return known;
    }
    let album_artist = text(item, "grandparentTitle");
    let idx = b.intern_track(SourceTrack {
        source_id: key.clone(),
        file_path: item
            .pointer("/Media/0/Part/0")
            .and_then(|part| text(part, "file")),
        title: text(item, "title").unwrap_or_default(),
        artist: text(item, "originalTitle")
            .or_else(|| album_artist.clone())
            .unwrap_or_default(),
        album: text(item, "parentTitle"),
        album_artist,
        duration_secs: seconds(number(item, "duration")),
        track_number: number(item, "index").and_then(|n| i32::try_from(n).ok()),
        added_ms: added_ms(item),
        album_source_id: text(item, "parentRatingKey"),
        artist_source_id: text(item, "grandparentRatingKey"),
        ..Default::default()
    });
    if let Some(key) = key {
        songs.insert(key, idx);
    }
    idx
}

async fn read_server_playlists(
    server: &SourceServer,
    b: &mut BundleBuilder,
    songs: &mut HashMap<String, usize>,
) {
    let mut lists = Vec::new();
    let read = server
        .list(
            "/playlists",
            &[("playlistType", "audio".to_string())],
            PAGES,
            &mut |item| lists.push(item.clone()),
        )
        .await;
    if let Some(missing) = read.shortfall() {
        b.warn(format!("Plex's playlists are incomplete: {missing}."));
    }
    let mut smart = Vec::new();
    for list in lists {
        let name = text(&list, "title").unwrap_or_else(|| "Plex Playlist".to_string());
        let Some(key) = text(&list, "ratingKey") else {
            b.warn(unreadable_playlist(
                &name,
                &ReadFailure::new("Plex gave it no number"),
            ));
            continue;
        };
        let mut track_indices = Vec::new();
        let path = format!("/playlists/{key}/items");
        let read = server
            .list(&path, &[], PAGES, &mut |item| {
                track_indices.push(intern_server_track(b, songs, item));
            })
            .await;
        if let Some(missing) = read.shortfall() {
            b.warn(format!("The playlist \"{name}\" is incomplete: {missing}."));
        }
        if flag(&list, "smart") {
            smart.push(name.clone());
        }
        b.bundle.playlists.push(SourcePlaylist {
            source_playlist_id: format!("plex-{key}"),
            name,
            comment: text(&list, "summary").unwrap_or_else(|| "Imported from Plex".to_string()),
            created_utc: day(&list, "addedAt").map(format_utc),
            changed_utc: day(&list, "updatedAt").map(format_utc),
            track_indices,
            ..Default::default()
        });
    }
    if !smart.is_empty() {
        b.warn(format!(
            "Plex's smart playlists arrive as regular ones, with the songs they hold now: {}.",
            names_list(&smart)
        ));
    }
}

fn unreadable_playlist(name: &str, why: &ReadFailure) -> String {
    format!("The playlist \"{name}\" couldn't be read: {why}.")
}
