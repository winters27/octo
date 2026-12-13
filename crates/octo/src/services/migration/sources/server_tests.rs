//! Moves from real servers: the databases they wrote, and their answers as they came. Each held
//! the same eight songs; on Jellyfin and Emby two people had their own marks and playlists.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::Connection;
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::{UniversalInspectRequest, extract_bundle};
use crate::services::migration::model::{AnnotationKind, MigrationBundle, SourceKind};

const OPENING_ADDED_MS: i64 = 1_551_675_967_000;

macro_rules! taken {
    ($name:literal) => {
        include_str!(concat!("testdata/", $name))
    };
}

/// Writes a database as its program left it and answers where it is.
fn database(dir: &Path, name: &str, sql: &str) -> PathBuf {
    let path = dir.join(name);
    let conn = Connection::open(&path).expect("create the database");
    conn.pragma_update(None, "foreign_keys", false)
        .expect("take the tables in any order");
    conn.execute_batch(sql).expect("fill the database");
    path
}

async fn read_database(kind: SourceKind, path: &Path) -> MigrationBundle {
    extract_bundle(&UniversalInspectRequest {
        source_kind: Some(kind),
        db_path: Some(path.to_string_lossy().into_owned()),
        treat_high_ratings_as_loved: true,
        ..Default::default()
    })
    .await
    .expect("the database is read")
}

/// Answers as the real server did to the same question. Asked for something it never was, or in
/// a way the real server refuses, it fails.
struct Recorded {
    answers: Vec<Value>,
    /// Questions from this one on are met with a broken connection's error.
    breaks_at: usize,
    asked: AtomicUsize,
}

impl Recorded {
    fn refusal(&self, request: &Request) -> Option<ResponseTemplate> {
        let path = request.url.path();
        let header = |name: &str| request.headers.get(name).and_then(|value| value.to_str().ok());
        if path.starts_with("/rest/") {
            let version = request.url.query_pairs().find(|(name, _)| name == "v");
            let too_new = version.is_none_or(|(_, version)| version.as_ref() > "1.15.0");
            return too_new.then(|| {
                let error = json!({"code": 30, "message": "Incompatible Airsonic REST protocol version. Server must upgrade."});
                ResponseTemplate::new(200).set_body_json(
                    json!({"subsonic-response": {"status": "failed", "version": "1.15.0", "error": error}}),
                )
            });
        }
        let signed_in = match path.split('/').nth(1) {
            Some("emby") => header("X-Emby-Token") == Some("key"),
            Some("library" | "playlists" | "accounts") => header("X-Plex-Token") == Some("key"),
            _ => header("Authorization") == Some("MediaBrowser Token=\"key\""),
        };
        (!signed_in).then(|| ResponseTemplate::new(401))
    }
}

impl Respond for Recorded {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if let Some(refusal) = self.refusal(request) {
            return refusal;
        }
        if self.asked.fetch_add(1, Ordering::SeqCst) >= self.breaks_at {
            return ResponseTemplate::new(503);
        }
        let mut question: Vec<[String; 2]> = request
            .url
            .query_pairs()
            .map(|(name, value)| [name.into_owned(), value.into_owned()])
            .filter(|[name, _]| {
                !(request.url.path().starts_with("/rest/")
                    && matches!(name.as_str(), "u" | "t" | "s" | "v" | "c" | "f"))
            })
            .collect();
        question.sort();
        let path = percent_encoding::percent_decode_str(request.url.path()).decode_utf8_lossy();
        let answer = self
            .answers
            .iter()
            .find(|taken| taken["path"] == path.as_ref() && taken["query"] == json!(question));
        match answer {
            Some(taken) if taken["body"].is_null() => {
                ResponseTemplate::new(taken["status"].as_u64().unwrap_or(500) as u16)
            }
            Some(taken) => ResponseTemplate::new(taken["status"].as_u64().unwrap_or(500) as u16)
                .set_body_json(&taken["body"]),
            None => ResponseTemplate::new(501),
        }
    }
}

async fn server(taken: &str, breaks_at: usize) -> MockServer {
    let answers: Vec<Value> = taken
        .lines()
        .map(|line| serde_json::from_str(line).expect("a recorded answer"))
        .collect();
    assert!(!answers.is_empty());
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(Recorded {
            answers,
            breaks_at,
            asked: AtomicUsize::new(0),
        })
        .mount(&server)
        .await;
    server
}

fn request(kind: SourceKind, server: &MockServer) -> UniversalInspectRequest {
    UniversalInspectRequest {
        source_kind: Some(kind),
        server_url: Some(if kind == SourceKind::Emby {
            format!("{}/emby", server.uri())
        } else {
            server.uri()
        }),
        api_token: Some("key".to_string()),
        username: Some("admin".to_string()),
        password: Some("admin".to_string()),
        treat_high_ratings_as_loved: true,
        ..Default::default()
    }
}

async fn read_server(kind: SourceKind, taken: &str) -> MigrationBundle {
    let server = server(taken, usize::MAX).await;
    extract_bundle(&request(kind, &server))
        .await
        .expect("the server is read")
}

/// What one person holds, a line each and in order, so every way of reading it can be compared.
fn held_by(bundle: &MigrationBundle, person: &str) -> Vec<String> {
    let is_theirs = |name: &Option<String>| name.as_deref() == Some(person);
    let title = |idx: usize| bundle.tracks[idx].title.clone();
    let marks = bundle
        .annotations
        .iter()
        .filter(|ann| is_theirs(&ann.username))
        .map(|ann| {
            let name = match &ann.kind {
                AnnotationKind::Song => format!("song {}", title(ann.track_idx)),
                AnnotationKind::Album {
                    title, album_artist, ..
                } => format!("album {title} by {album_artist}"),
                AnnotationKind::Artist { name } => format!("artist {name}"),
            };
            let star = if ann.starred { "starred" } else { "plain" };
            let last = ann.last_played_utc.as_deref().unwrap_or("never");
            format!(
                "{name}: {star}, {} stars, {} plays, {last}",
                ann.rating, ann.play_count
            )
        });
    let lists = bundle
        .playlists
        .iter()
        .filter(|list| is_theirs(&list.owner_username))
        .map(|list| {
            let songs: Vec<String> = list.track_indices.iter().map(|&idx| title(idx)).collect();
            let seen = if list.public { "shared" } else { "private" };
            format!("playlist {}, {seen}: {}", list.name, songs.join(", "))
        });
    let mut lines: Vec<String> = marks.chain(lists).collect();
    lines.sort();
    lines
}

fn added_ms(bundle: &MigrationBundle, title: &str) -> Option<i64> {
    bundle.tracks.iter().find(|track| track.title == title)?.added_ms
}

/// Owner's and Anna's things on Jellyfin. `mix` is what the long "Mix" holds, since Jellyfin
/// before 12 refuses to add a song a playlist already has.
fn assert_jellyfin(bundle: &MigrationBundle, mix: &str, version: &str) {
    assert_eq!(
        held_by(bundle, "owner"),
        [
            "album Second Wind by Beta Band: starred, 0 stars, 0 plays, never",
            "artist Alpha Artist: starred, 0 stars, 0 plays, never",
            "playlist Empty one, shared: ",
            &format!("playlist Mix, private: {mix}"),
            "playlist Mix, shared: Solo",
            "song Lied Eins: starred, 0 stars, 0 plays, never",
            "song Middle Song: plain, 4 stars, 0 plays, never",
            "song Opening: starred, 0 stars, 2 plays, 2025-02-03T04:05:06.000Z",
            "song Windy: plain, 0 stars, 1 plays, 2023-01-01T00:00:00.000Z",
        ],
        "{version}"
    );
    assert_eq!(
        held_by(bundle, "anna"),
        [
            "album Lonely by Delta: starred, 0 stars, 0 plays, never",
            "playlist Anna list, shared: Calm, Lied Zwei",
            "playlist Anna private, private: Solo",
            "song Calm: starred, 0 stars, 0 plays, never",
            "song Solo: plain, 0 stars, 1 plays, 2022-02-02T02:02:02.000Z",
        ],
        "{version}"
    );
    assert_eq!(added_ms(bundle, "Opening"), Some(OPENING_ADDED_MS), "{version}");
    assert_eq!(bundle.tracks.len(), 8, "{version}");
    let dated = bundle
        .items
        .iter()
        .filter(|item| matches!(item.kind, AnnotationKind::Album { .. }) && item.added_ms.is_some());
    assert_eq!(dated.count(), 4, "{version}");
}

const MIX_ONCE: &str = "Closing, Opening, Windy";
const MIX_WHOLE: &str = "Closing, Opening, Windy, Closing";

#[tokio::test]
async fn jellyfins_database_brings_every_person_whatever_its_version() {
    let dir = tempfile::tempdir().expect("a folder");
    let early = database(dir.path(), "library.db", taken!("jellyfin-10.10-library.sql"));
    let people = database(dir.path(), "jellyfin.db", taken!("jellyfin-10.10-users.sql"));
    let bundle = read_database(SourceKind::Jellyfin, &early).await;
    assert_jellyfin(&bundle, MIX_ONCE, "10.10");
    let by_the_other_file = read_database(SourceKind::Jellyfin, &people).await;
    assert_jellyfin(&by_the_other_file, MIX_ONCE, "10.10 by jellyfin.db");

    for (version, sql) in [
        ("10.11", taken!("jellyfin-10.11.sql")),
        ("12.4", taken!("jellyfin-12.4.sql")),
    ] {
        let path = database(dir.path(), &format!("{version}.db"), sql);
        let bundle = read_database(SourceKind::Jellyfin, &path).await;
        assert_jellyfin(&bundle, MIX_WHOLE, version);
    }
}

#[tokio::test]
async fn a_jellyfin_library_without_its_people_says_so_and_keeps_them_apart() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = database(dir.path(), "library.db", taken!("jellyfin-10.10-library.sql"));
    let bundle = read_database(SourceKind::Jellyfin, &path).await;
    assert!(
        bundle
            .warnings
            .iter()
            .any(|words| words.contains("The names of the people in Jellyfin couldn't be read")),
        "{:?}",
        bundle.warnings
    );
    let owners: std::collections::BTreeSet<&str> = bundle
        .annotations
        .iter()
        .filter_map(|ann| ann.username.as_deref())
        .collect();
    assert_eq!(owners.len(), 2, "{owners:?}");
    let lists = bundle
        .playlists
        .iter()
        .filter_map(|list| list.owner_username.as_deref());
    let holding: std::collections::BTreeSet<&str> = owners.into_iter().chain(lists).collect();
    let offered = bundle.source_users.iter().map(String::as_str).collect();
    assert_eq!(holding, offered, "everyone who holds something can be moved");
}

#[tokio::test]
async fn jellyfins_address_tells_the_same_as_its_database() {
    let early = read_server(SourceKind::Jellyfin, taken!("jellyfin-10.10.jsonl")).await;
    assert_jellyfin(&early, MIX_ONCE, "10.10");
    let later = read_server(SourceKind::Jellyfin, taken!("jellyfin-10.11.jsonl")).await;
    assert_jellyfin(&later, MIX_ONCE, "10.11");
}

#[tokio::test]
async fn jellyfin_12_keeps_a_playlists_owner_to_itself_and_the_move_says_so() {
    let bundle = read_server(SourceKind::Jellyfin, taken!("jellyfin-12.4.jsonl")).await;
    let owner_of = |name: &str| {
        bundle
            .playlists
            .iter()
            .find(|list| list.name == name)
            .expect("the playlist")
            .owner_username
            .clone()
    };
    assert_eq!(owner_of("Anna private").as_deref(), Some("anna"));
    assert_eq!(owner_of("Anna list"), None);
    let mix = format!("playlist Mix, private: {MIX_WHOLE}");
    assert!(held_by(&bundle, "owner").contains(&mix));
    let words = bundle
        .warnings
        .iter()
        .find(|words| words.contains("doesn't say who made these shared playlists"))
        .expect("the move says whose it can't tell");
    assert!(words.contains("\"Anna list\""), "{words}");
    let shared = bundle.playlists.iter().find(|list| list.name == "Anna list");
    assert_eq!(shared.expect("the playlist").visible_to.len(), 2);
}

/// Owner's and Anna's things on Emby, which keeps a day for every favorite in its database.
fn assert_emby(bundle: &MigrationBundle, version: &str) {
    assert_eq!(
        held_by(bundle, "owner"),
        [
            "album Second Wind by Beta Band: starred, 0 stars, 0 plays, never",
            "artist Alpha Artist: starred, 0 stars, 0 plays, never",
            "playlist Empty one, shared: ",
            "playlist Mix, private: Closing, Opening, Windy, Closing",
            "playlist Mix, shared: Solo",
            "song Lied Eins: starred, 0 stars, 0 plays, never",
            "song Opening: starred, 0 stars, 2 plays, 2025-02-03T04:05:06.000Z",
            "song Windy: plain, 0 stars, 1 plays, 2023-01-01T00:00:00.000Z",
        ],
        "{version}"
    );
    assert_eq!(
        held_by(bundle, "anna"),
        [
            "album Lonely by Delta: starred, 0 stars, 0 plays, never",
            "playlist Anna list, private: Calm, Lied Zwei",
            "playlist Anna private, private: Solo",
            "song Calm: starred, 0 stars, 0 plays, never",
            "song Solo: plain, 0 stars, 1 plays, 2022-02-02T02:02:02.000Z",
        ],
        "{version}"
    );
    assert_eq!(added_ms(bundle, "Opening"), Some(OPENING_ADDED_MS), "{version}");
}

#[tokio::test]
async fn embys_database_and_address_tell_the_same() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = database(dir.path(), "library.db", taken!("emby-4.10-library.sql"));
    database(dir.path(), "users.db", taken!("emby-4.10-users.sql"));
    let bundle = read_database(SourceKind::Emby, &path).await;
    assert_emby(&bundle, "4.10 database");
    assert!(
        bundle.annotations.iter().filter(|ann| ann.starred).all(|ann| ann
            .starred_utc
            .as_deref()
            .is_some_and(|day| day.starts_with("2026-12-13T"))),
        "every favorite has the day it was set"
    );
    let by_address = read_server(SourceKind::Emby, taken!("emby-4.10.jsonl")).await;
    assert_emby(&by_address, "4.10 address");
}

#[tokio::test]
async fn an_emby_before_playlists_had_owners_gives_them_to_whoever_moves_first() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = database(dir.path(), "library.db", taken!("emby-4.7-library.sql"));
    database(dir.path(), "users.db", taken!("emby-4.7-users.sql"));
    let bundle = read_database(SourceKind::Emby, &path).await;
    assert_eq!(bundle.source_users, ["owner", "anna"]);
    assert!(bundle.playlists.iter().all(|list| list.owner_username.is_none()));
    assert_eq!(bundle.playlists.len(), 5);
    assert!(
        bundle
            .warnings
            .iter()
            .any(|words| words.starts_with("Emby doesn't say who made these shared playlists")),
        "{:?}",
        bundle.warnings
    );
}

/// The administrator's things on Plex, where a person's own name is the account's.
const ON_PLEX: [&str; 5] = [
    "album First Album by Alpha Artist: plain, 4 stars, 0 plays, never",
    "artist The Beta Band: starred, 5 stars, 0 plays, never",
    "song Lied Eins: plain, 2 stars, 0 plays, never",
    "song Middle Song: plain, 4 stars, 0 plays, never",
    "song Opening: starred, 5 stars, 2 plays, 2026-12-13T11:07:05.000Z",
];

#[tokio::test]
async fn plexs_database_brings_ratings_of_albums_and_artists_and_names_what_it_lacks() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = database(dir.path(), "plex.db", taken!("plex-1.43.sql"));
    let bundle = read_database(SourceKind::Plex, &path).await;
    let held = held_by(&bundle, "Administrator");
    for line in ON_PLEX {
        assert!(held.iter().any(|held| held == line), "{line} is not in {held:?}");
    }
    assert!(held.contains(&"playlist Mix, private: Closing, Opening, Windy".to_string()));
    assert!(held.contains(&"playlist Mix, private: Solo".to_string()));
    assert_eq!(bundle.play_events.len(), 3, "each play with its day");
    assert_eq!(added_ms(&bundle, "Opening"), Some(OPENING_ADDED_MS));
    assert_eq!(bundle.tracks[0].duration_secs, Some(41));
    assert_eq!(bundle.source_roots, ["/music"]);
    assert_eq!(
        bundle.warnings,
        [
            "Plex's database file doesn't hold the songs of smart playlists, so this one is left out: \"Rated high\". To bring them, use Plex's address and token instead."
        ]
    );
}

#[tokio::test]
async fn two_people_in_plexs_database_keep_their_own_marks_and_playlists() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = database(dir.path(), "plex.db", taken!("plex-1.43.sql"));
    Connection::open(&path)
        .expect("open the database")
        .execute_batch(
            "INSERT INTO accounts (id, name, created_at, updated_at) VALUES (4711, 'anna', 1797159700, 1797159700);
             INSERT INTO metadata_item_settings (account_id, guid, rating, view_count, last_viewed_at, updated_at)
                 SELECT 4711, guid, 6.0, 7, 1797160025, 1797160025 FROM metadata_items WHERE title = 'Solo';
             INSERT INTO metadata_item_settings (account_id, guid, view_count, last_viewed_at, updated_at)
                 SELECT 12, guid, 1, 1797160025, 1797160025 FROM metadata_items WHERE title = 'Calm';
             UPDATE metadata_item_accounts SET account_id = 4711 WHERE metadata_item_id = 18;",
        )
        .expect("add the second person");
    let bundle = read_database(SourceKind::Plex, &path).await;
    assert_eq!(bundle.source_users, ["Administrator", "anna", "Plex account 12"]);
    assert_eq!(
        held_by(&bundle, "anna"),
        [
            "playlist Mix, private: Solo",
            "song Solo: plain, 3 stars, 7 plays, 2026-12-13T11:07:05.000Z",
        ]
    );
    let owners = held_by(&bundle, "Administrator");
    assert!(!owners.iter().any(|line| line.contains("Solo")), "{owners:?}");
}

#[tokio::test]
async fn plexs_address_brings_last_plays_album_ratings_and_smart_playlists() {
    let bundle = read_server(SourceKind::Plex, taken!("plex-1.43.jsonl")).await;
    let mut unnamed = bundle.clone();
    for ann in &mut unnamed.annotations {
        ann.username = Some("me".to_string());
    }
    let held = held_by(&unnamed, "me");
    for line in ON_PLEX {
        assert!(held.iter().any(|held| held == line), "{line} is not in {held:?}");
    }
    let lists: Vec<(&str, usize)> = bundle
        .playlists
        .iter()
        .map(|list| (list.name.as_str(), list.track_indices.len()))
        .collect();
    assert!(lists.contains(&("Rated high", 8)), "{lists:?}");
    assert_eq!(lists.iter().filter(|(name, _)| *name == "Mix").count(), 2);
    assert_eq!(
        bundle.warnings,
        ["Plex's smart playlists arrive as regular ones, with the songs they hold now: \"Rated high\"."]
    );
    assert_eq!(added_ms(&bundle, "Opening"), Some(OPENING_ADDED_MS));
}

#[tokio::test]
async fn plexs_address_names_the_people_it_tells_nothing_of() {
    let own = r#"{"id":1,"key":"/accounts/1","name":"Administrator""#;
    let others = format!(r#"{{"id":4711,"key":"/accounts/4711","name":"anna"}},{own}"#);
    let taken = taken!("plex-1.43.jsonl");
    assert!(taken.contains(own));
    let bundle = read_server(SourceKind::Plex, &taken.replace(own, &others)).await;
    let words = "Plex tells a token only what belongs to its own account, so nothing of \"anna\" is here. To bring everyone, use Plex's database file.";
    assert!(
        bundle.warnings.iter().any(|warning| warning == words),
        "{:?}",
        bundle.warnings
    );
}

#[tokio::test]
async fn every_subsonic_server_brings_marks_of_songs_that_are_no_favorites() {
    for (name, taken, dated_plays) in [
        ("Gonic", taken!("gonic-0.23.jsonl"), true),
        ("Navidrome", taken!("navidrome-0.65.jsonl"), true),
        ("Airsonic", taken!("airsonic-11.jsonl"), false),
    ] {
        let bundle = read_server(SourceKind::OpenSubsonic, taken).await;
        let held = held_by(&bundle, "admin");
        let has = |start: &str| held.iter().any(|line| line.starts_with(start));
        assert_eq!(bundle.tracks.len(), 8, "{name}");
        assert!(has("song Opening: starred, 0 stars"), "{name}: {held:?}");
        assert!(has("song Middle Song: plain, 4 stars"), "{name}: {held:?}");
        assert!(has("song Windy: plain, 0 stars, 2 plays"), "{name}: {held:?}");
        assert!(has("album Second Wind by Beta Band: starred"), "{name}: {held:?}");
        assert!(has("artist Alpha Artist: starred"), "{name}: {held:?}");
        assert!(
            has("playlist Mix, private: Closing, Opening, Closing"),
            "{name}: {held:?}"
        );
        assert!(has("playlist Mix, private: Solo"), "{name}: {held:?}");
        let windy = held
            .iter()
            .find(|line| line.starts_with("song Windy"))
            .expect("Windy");
        assert_eq!(!windy.ends_with("never"), dated_plays, "{name}: {windy}");
        let shared_counts = bundle
            .warnings
            .iter()
            .any(|words| words.starts_with("This server doesn't say when songs were last played"));
        assert_eq!(shared_counts, !dated_plays, "{name}: {:?}", bundle.warnings);

        // Airsonic drops a bookmark in the last minute of a song, and these songs are shorter.
        if name != "Airsonic" {
            assert_eq!(bundle.bookmarks.len(), 1, "{name}");
            assert_eq!(bundle.bookmarks[0].position_ms, 12_000, "{name}");
            assert_eq!(bundle.bookmarks[0].comment, "here", "{name}");
        }
        let queue = &bundle.queues[0];
        let songs: Vec<&str> = queue
            .track_indices
            .iter()
            .map(|&idx| bundle.tracks[idx].title.as_str())
            .collect();
        assert_eq!((songs, queue.current), (vec!["Calm", "Solo"], Some(1)), "{name}");
        assert_eq!(queue.position_ms, 5_000, "{name}");
        assert!(
            bundle.tracks.iter().all(|track| track.added_ms.is_some()),
            "{name}"
        );
    }
}

#[tokio::test]
async fn airsonics_bookmark_in_a_long_song_comes_along() {
    let bookmark = taken!("airsonic-11-bookmark.jsonl");
    let others = taken!("airsonic-11.jsonl")
        .lines()
        .filter(|line| !line.contains("/rest/getBookmarks.view"));
    let taken: Vec<&str> = others.chain(bookmark.lines()).collect();
    let bundle = read_server(SourceKind::OpenSubsonic, &taken.join("\n")).await;
    let marks: Vec<(&str, i64, &str)> = bundle
        .bookmarks
        .iter()
        .map(|mark| {
            let title = bundle.tracks[mark.track_idx].title.as_str();
            (title, mark.position_ms, mark.comment.as_str())
        })
        .collect();
    assert_eq!(marks, [("Chapter One", 90_000, "here")]);
}

/// When each playlist was made and last changed, as the source tells it.
fn playlist_days(bundle: &MigrationBundle) -> Vec<String> {
    let mut days: Vec<String> = bundle
        .playlists
        .iter()
        .map(|list| {
            let day = |day: &Option<String>| day.clone().unwrap_or_else(|| "unknown".to_string());
            format!(
                "{}: {}, {}",
                list.name,
                day(&list.created_utc),
                day(&list.changed_utc)
            )
        })
        .collect();
    days.sort();
    days
}

#[tokio::test]
async fn every_database_tells_when_its_playlists_were_made_and_changed() {
    let dir = tempfile::tempdir().expect("a folder");
    let read = async |kind, name: &str, sql| {
        let path = database(dir.path(), &format!("{name}.db"), sql);
        playlist_days(&read_database(kind, &path).await)
    };
    assert_eq!(
        read(
            SourceKind::Jellyfin,
            "library",
            taken!("jellyfin-10.10-library.sql")
        )
        .await,
        [
            "Anna list: 2026-12-13T11:03:20.279Z, unknown",
            "Anna private: 2026-12-13T11:03:20.283Z, unknown",
            "Empty one: 2026-12-13T11:03:20.285Z, unknown",
            "Mix: 2026-12-13T11:03:20.244Z, unknown",
            "Mix: 2026-12-13T11:03:20.276Z, unknown",
        ]
    );
    assert_eq!(
        read(SourceKind::Jellyfin, "jellyfin-12", taken!("jellyfin-12.4.sql")).await,
        [
            "Anna list: 2026-12-13T11:03:20.000Z, 2026-12-13T11:03:20.990Z",
            "Anna private: 2026-12-13T11:03:20.000Z, 2026-12-13T11:03:21.005Z",
            "Empty one: 2026-12-13T11:03:21.000Z, unknown",
            "Mix: 2026-12-13T11:03:20.000Z, 2026-12-13T11:03:20.939Z",
            "Mix: 2026-12-13T11:03:20.000Z, 2026-12-13T11:03:20.960Z",
        ]
    );
    assert_eq!(
        read(SourceKind::Emby, "emby", taken!("emby-4.10-library.sql")).await,
        [
            "Anna list: 2026-12-13T11:03:21.000Z, 2026-12-13T11:03:21.000Z",
            "Anna private: 2026-12-13T11:03:21.000Z, 2026-12-13T11:03:21.000Z",
            "Empty one: 2026-12-13T11:03:21.000Z, unknown",
            "Mix: 2026-12-13T11:03:21.000Z, 2026-12-13T11:03:21.000Z",
            "Mix: 2026-12-13T11:03:21.000Z, 2026-12-13T11:03:21.000Z",
        ]
    );
    assert_eq!(
        read(SourceKind::Plex, "plex", taken!("plex-1.43.sql")).await,
        ["Mix: 2026-12-13T11:07:05.000Z, 2026-12-13T11:07:05.000Z"; 2]
    );
}

#[tokio::test]
async fn every_address_tells_when_its_playlists_were_made_and_changed() {
    use SourceKind::{Emby, Jellyfin, OpenSubsonic, Plex};
    for (kind, taken, days) in [
        (
            Jellyfin,
            taken!("jellyfin-12.4.jsonl"),
            [
                "Anna list: 2026-12-13T14:12:13.000Z, 2026-12-13T14:12:13.845Z",
                "Anna private: 2026-12-13T14:12:13.000Z, 2026-12-13T14:12:13.862Z",
                "Empty one: 2026-12-13T14:12:13.000Z, unknown",
                "Mix: 2026-12-13T14:12:05.000Z, 2026-12-13T14:12:13.807Z",
                "Mix: 2026-12-13T14:12:13.000Z, 2026-12-13T14:12:13.824Z",
            ]
            .as_slice(),
        ),
        (
            Emby,
            taken!("emby-4.10.jsonl"),
            [
                "Anna list: 2026-12-13T14:12:22.000Z, 2026-12-13T14:12:22.000Z",
                "Anna private: 2026-12-13T14:12:22.000Z, 2026-12-13T14:12:22.000Z",
                "Empty one: 2026-12-13T14:12:22.000Z, 2026-12-13T14:12:22.000Z",
                "Mix: 2026-12-13T14:12:14.000Z, 2026-12-13T14:12:22.000Z",
                "Mix: 2026-12-13T14:12:22.000Z, 2026-12-13T14:12:22.000Z",
            ]
            .as_slice(),
        ),
        (
            Plex,
            taken!("plex-1.43.jsonl"),
            [
                "Mix: 2026-12-13T11:07:05.000Z, 2026-12-13T11:07:05.000Z",
                "Mix: 2026-12-13T11:07:05.000Z, 2026-12-13T11:07:05.000Z",
                "Rated high: 2026-12-13T11:07:05.000Z, 2026-12-13T11:07:05.000Z",
            ]
            .as_slice(),
        ),
        (
            OpenSubsonic,
            taken!("navidrome-0.65.jsonl"),
            [
                "Empty one: 2026-12-13T11:07:58.436Z, 2026-12-13T11:07:58.437Z",
                "Mix: 2026-12-13T11:07:58.432Z, 2026-12-13T11:07:58.433Z",
                "Mix: 2026-12-13T11:07:58.435Z, 2026-12-13T11:07:58.435Z",
            ]
            .as_slice(),
        ),
        (
            OpenSubsonic,
            taken!("airsonic-11.jsonl"),
            [
                "Empty one: 2026-12-13T11:07:55.859Z, 2026-12-13T11:07:55.860Z",
                "Mix: 2026-12-13T11:07:55.836Z, 2026-12-13T11:07:55.848Z",
                "Mix: 2026-12-13T11:07:55.854Z, 2026-12-13T11:07:55.855Z",
            ]
            .as_slice(),
        ),
    ] {
        assert_eq!(playlist_days(&read_server(kind, taken).await), days, "{kind:?}");
    }
}

#[tokio::test]
async fn a_jellyfin_that_forgot_when_a_playlist_was_made_says_so() {
    let bundle = read_server(SourceKind::Jellyfin, taken!("jellyfin-10.10.jsonl")).await;
    assert_eq!(
        playlist_days(&bundle),
        [
            "Anna list: 2026-12-13T14:12:05.315Z, unknown",
            "Anna private: 2026-12-13T14:12:05.317Z, unknown",
            "Empty one: unknown, unknown",
            "Mix: 2026-12-13T14:11:57.277Z, unknown",
            "Mix: unknown, unknown",
        ]
    );
    let words = "Jellyfin doesn't say when these playlists were made, so they show the day of this move: \"Empty one\", \"Mix\".";
    assert!(
        bundle.warnings.iter().any(|warning| warning == words),
        "{:?}",
        bundle.warnings
    );
}

#[tokio::test]
async fn a_share_link_that_cant_come_along_is_named() {
    let bundle = read_server(SourceKind::OpenSubsonic, taken!("navidrome-0.65.jsonl")).await;
    assert_eq!(
        bundle.warnings,
        [
            "Share links lead to the old server's address, so 1 share link can't be brought over. Share those songs again from Octo."
        ]
    );
}

#[tokio::test]
async fn a_wrong_password_is_never_an_empty_library() {
    let server = server(taken!("gonic-0.23-wrong-password.jsonl"), usize::MAX).await;
    let error = extract_bundle(&request(SourceKind::OpenSubsonic, &server))
        .await
        .expect_err("a refused sign-in fails the scan")
        .to_string();
    assert!(
        error.starts_with("Could not sign in to http://127.0.0.1"),
        "{error}"
    );
    assert!(error.ends_with(": invalid password."), "{error}");
}

/// Cuts each server off after some of its answers. Whatever the cut takes is named, and a scan
/// that can't even start fails.
#[tokio::test]
async fn a_server_that_drops_out_partway_is_never_read_as_whole() {
    for (kind, taken) in [
        (SourceKind::Plex, taken!("plex-1.43.jsonl")),
        (SourceKind::Jellyfin, taken!("jellyfin-10.11.jsonl")),
        (SourceKind::Emby, taken!("emby-4.10.jsonl")),
        (SourceKind::OpenSubsonic, taken!("gonic-0.23.jsonl")),
    ] {
        let whole = read_server(kind, taken).await;
        for breaks_at in [0, 1, 2, 3, 5, 8, 13] {
            let server = server(taken, breaks_at).await;
            match extract_bundle(&request(kind, &server)).await {
                Ok(part) => {
                    let read = |bundle: &MigrationBundle| {
                        (
                            bundle.tracks.len(),
                            bundle.annotations.len(),
                            bundle
                                .playlists
                                .iter()
                                .map(|list| list.track_indices.len())
                                .sum::<usize>(),
                        )
                    };
                    let news = part.warnings.iter().any(|words| !whole.warnings.contains(words));
                    assert!(
                        read(&part) == read(&whole) || news,
                        "{kind:?} cut at {breaks_at} lost something in silence: {:?}",
                        part.warnings
                    );
                }
                Err(error) => assert!(breaks_at < 2, "{kind:?} cut at {breaks_at}: {error}"),
            }
        }
    }
}
