//! octoLibraryActions version 3, as the apps' Library health uses it. Removing needs an admin and
//! can be put back from the trash, tags are written in place and can be undone, a split album is
//! joined by copying the album's own tags, and a cover goes only into a file that has none. Real
//! files in a temporary music folder, a real resolver and quarantine, Navidrome faked.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use chrono::Utc;
use octo_core::models::domain::Song;
use octo_core::settings::{
    AppSettings, LibraryAction, LibraryActionDefinition, LibraryActionSettings, SoulseekSettings,
    SubsonicSettings,
};
use octo_media::tags::TagFile;
use octo_media::tags::kept_identity::{KeptIdentity, KeptIdentityTags};
use octo_media::tags::tag_writer_extras::{self as extras, TagFields};
use parking_lot::Mutex;
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

use super::test_app::*;
use crate::app::{AppState, TestServices};
use crate::http::pipeline::App;
use crate::services::cover_art::{AlbumCoverQuery, FoundCover, IAlbumCoverFinder};
use crate::services::library::album_rule::{LibraryRule, RuleSource, classify};
use crate::services::library::library_action_test_support::slash_root;
use crate::services::library::library_tag_edits::{self as tag_edits, TagValues};
use crate::services::library::navidrome_song_path_resolver::get_full_path;
use crate::services::library::{LibrarySnapshot, LibrarySongRow, QuarantineManifest, StoredActionState};

#[derive(Clone)]
struct FakeSong {
    id: String,
    relative_path: String,
    size: u64,
    title: String,
    artist: String,
    album: String,
    album_artist: Option<String>,
    /// The library Navidrome files the song under (it sends one from 0.55).
    library_id: Option<i64>,
}

/// Navidrome as these calls need it. Each song's size is the one it had when Navidrome last
/// scanned, so after a write it reports the old size, as the real one does until it scans.
struct FakeNavidrome {
    library_path: String,
    admin: AtomicBool,
    songs: Mutex<HashMap<String, FakeSong>>,
}

struct Answers(Arc<FakeNavidrome>);

impl Respond for Answers {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let fake = &self.0;
        let path = request.url.path();
        let query = query_of(request);
        if path.ends_with("/rest/ping") {
            return navidrome_json(if query.get("t").map(String::as_str) == Some("good") {
                NAVIDROME_OK
            } else {
                NAVIDROME_WRONG_PASSWORD
            });
        }
        if path.ends_with("/rest/getUser") {
            return navidrome_json(
                &json!({"subsonic-response": {"status": "ok", "version": "1.16.1", "user": {
                    "username": query.get("username"),
                    "adminRole": fake.admin.load(Ordering::SeqCst),
                }}})
                .to_string(),
            );
        }
        if path == "/auth/login" {
            return navidrome_json(
                r#"{"token":"admin-jwt","isAdmin":true,"username":"admin","subsonicToken":"st","subsonicSalt":"ss"}"#,
            );
        }
        if let Some(id) = path.strip_prefix("/api/song/")
            && let Some(song) = fake.songs.lock().get(id)
        {
            return navidrome_json(
                &json!({
                    "id": song.id, "path": song.relative_path, "libraryPath": fake.library_path,
                    "size": song.size,
                    "suffix": Path::new(&song.relative_path).extension().map_or_else(String::new, |e| e.to_string_lossy().into_owned()),
                    "title": song.title, "artist": song.artist,
                    "album": song.album, "albumArtist": song.album_artist, "duration": 2,
                    "libraryId": song.library_id,
                })
                .to_string(),
            );
        }
        if path.ends_with("/rest/startScan") {
            return navidrome_json(NAVIDROME_OK);
        }
        ResponseTemplate::new(404)
    }
}

/// `FixedFinder`: the same cover (or none) for every album, counting the asks.
struct FixedFinder {
    cover: Option<FoundCover>,
    asked: AtomicUsize,
}

#[async_trait]
impl IAlbumCoverFinder for FixedFinder {
    async fn find(&self, _query: &AlbumCoverQuery) -> Option<FoundCover> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.cover.clone()
    }
}

struct Factory {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    navidrome: Arc<FakeNavidrome>,
    finder: Arc<FixedFinder>,
    root: PathBuf,
    _server: MockServer,
    _dir: tempfile::TempDir,
}

impl Factory {
    async fn new() -> Factory {
        Self::with(|_| {}, None).await
    }

    async fn with(change: impl FnOnce(&mut AppSettings), cover: Option<FoundCover>) -> Factory {
        Self::with_library(change, cover, None).await
    }

    /// [`Self::with`], with the library's songs listed from `snapshot` instead of by Navidrome.
    async fn with_library(
        change: impl FnOnce(&mut AppSettings),
        cover: Option<FoundCover>,
        snapshot: Option<Arc<LibrarySnapshot>>,
    ) -> Factory {
        let dir = tempfile::tempdir().expect("a temp dir");
        let root = dir.path().join("music");
        std::fs::create_dir_all(&root).expect("the music folder");
        let navidrome = Arc::new(FakeNavidrome {
            library_path: slash_root(&root),
            admin: AtomicBool::new(true),
            songs: Mutex::new(HashMap::new()),
        });
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(Answers(Arc::clone(&navidrome)))
            .mount(&server)
            .await;
        let mut settings = AppSettings {
            subsonic: SubsonicSettings {
                url: Some(server.uri()),
                auto_detect_download_path: false,
                admin_username: Some("admin".into()),
                admin_password: Some("admin-password".into()),
                ..Default::default()
            },
            soulseek: SoulseekSettings {
                base_url: Some("http://127.0.0.1:1".into()),
                ..Default::default()
            },
            library_actions: LibraryActionSettings {
                enabled: true,
                dry_run: false,
                allowed_users: vec!["alice".into()],
                actions: vec![LibraryActionDefinition {
                    action: LibraryAction::Delete,
                    enabled: true,
                    ..Default::default()
                }],
                quarantine_retention_days: 14,
                ..Default::default()
            },
            ..Default::default()
        };
        change(&mut settings);
        let finder = Arc::new(FixedFinder {
            cover,
            asked: AtomicUsize::new(0),
        });
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(dir.path().join("config")),
                raw_settings: vec![("Library:DownloadPath".into(), slash_root(&root))],
                album_cover_finder: Some(finder.clone() as Arc<dyn IAlbumCoverFinder>),
                library_snapshot: snapshot,
                ..Default::default()
            },
        );
        Factory {
            app: app(&state),
            state,
            navidrome,
            finder,
            root,
            _server: server,
            _dir: dir,
        }
    }

    fn trash(&self) -> PathBuf {
        self.root.join(".octo-trash")
    }

    /// A FLAC in the music folder with these tags, known to Navidrome by id.
    #[allow(clippy::too_many_arguments)]
    fn song_with(
        &self,
        id: &str,
        relative: &str,
        title: &str,
        artist: &str,
        album: &str,
        album_artist: Option<&str>,
        year: u32,
        genre: Option<&str>,
    ) -> PathBuf {
        let path = self.root.join(relative);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("folders");
        std::fs::write(&path, crate::services::test_support::flac()).expect("written");
        {
            let mut file = TagFile::open(&path).expect("opens");
            file.set_title(Some(title));
            file.set_performers(&[artist.to_string()]);
            file.set_album(Some(album));
            if let Some(album_artist) = album_artist {
                file.set_album_artists(&[album_artist.to_string()]);
            }
            file.set_year(year);
            if let Some(genre) = genre {
                file.set_genres(&[genre.to_string()]);
            }
            file.save_fixture().expect("saved");
        }
        self.navidrome.songs.lock().insert(
            id.to_string(),
            FakeSong {
                id: id.to_string(),
                relative_path: relative.to_string(),
                size: std::fs::metadata(&path).expect("written").len(),
                title: title.into(),
                artist: artist.into(),
                album: album.into(),
                album_artist: album_artist.map(str::to_string),
                library_id: None,
            },
        );
        path
    }

    fn song(&self, id: &str, relative: &str, title: &str, artist: &str, album: &str) -> PathBuf {
        self.song_with(id, relative, title, artist, album, None, 0, None)
    }

    /// Navidrome scanned the file again: it reports this size now.
    fn rescanned(&self, id: &str, size: u64) {
        if let Some(song) = self.navidrome.songs.lock().get_mut(id) {
            song.size = size;
        }
    }

    /// Navidrome files this song under that library.
    fn in_library(&self, id: &str, library: i64) {
        if let Some(song) = self.navidrome.songs.lock().get_mut(id) {
            song.library_id = Some(library);
        }
    }

    /// The server groups albums by this setting (and reads it as the setting).
    fn groups_albums_by(&self, setting: &str) {
        self.state
            .album_rule
            .set_fixed(LibraryRule::Spec(classify(setting)), RuleSource::Setting);
    }

    async fn get(&self, url: &str) -> Value {
        get(&self.app, url).await.json()
    }

    async fn call(&self, query: &str) -> Value {
        let doc = self
            .get(&format!("/rest/libraryAction.view?{AUTH}&{query}"))
            .await;
        let envelope = &doc["subsonic-response"];
        assert_eq!(envelope["status"], "ok", "{query}: {doc}");
        envelope["libraryAction"].clone()
    }

    fn removals(&self) -> Vec<crate::services::library::LibraryActionEntry> {
        self.state.library_action_journal.recent(200)
    }
}

const AUTH: &str = "u=alice&t=good&s=salt&v=1.16.1&c=octo";

fn state(action: &Value) -> &str {
    action["state"].as_str().expect("a state")
}

fn tags(path: &Path) -> TagValues {
    tag_edits::read(path).expect("the tags read")
}

fn tag(path: &Path, name: &str) -> Option<String> {
    tags(path).get(name).cloned().flatten()
}

fn kept(path: &Path) -> KeptIdentity {
    KeptIdentityTags::read(path, None).expect("the tags read")
}

fn size(path: &Path) -> u64 {
    std::fs::metadata(path).expect("there").len()
}

/// A lead on "Mezzanine" and a stray on "Mezzanine (2)" in `stray_folder`, both Massive Attack's.
fn album_pair(f: &Factory, stray_folder: &str) -> (PathBuf, PathBuf) {
    let lead = f.song_with(
        "lead",
        "Massive Attack/Mezzanine/01 Angel.flac",
        "Angel",
        "Massive Attack",
        "Mezzanine",
        Some("Massive Attack"),
        1998,
        None,
    );
    let stray = f.song_with(
        "stray",
        &format!("Massive Attack/{stray_folder}/03 Teardrop.flac"),
        "Teardrop",
        "Massive Attack",
        "Mezzanine (2)",
        None,
        0,
        None,
    );
    (lead, stray)
}

/// Two songs of one album where a peer's tagger left a release id, date and version on one: the
/// lead has none of them.
fn peer_with_a_stray_release(f: &Factory) -> (PathBuf, PathBuf) {
    let lead = f.song_with(
        "lead",
        "Uzi/Eternal Atake/01 Baby Pluto.flac",
        "Baby Pluto",
        "Lil Uzi Vert",
        "Eternal Atake",
        Some("Lil Uzi Vert"),
        2020,
        None,
    );
    let stray = f.song_with(
        "stray",
        "Uzi/Eternal Atake/02 Lo Mein.flac",
        "Lo Mein",
        "Lil Uzi Vert",
        "Eternal Atake",
        Some("Lil Uzi Vert"),
        2020,
        None,
    );
    let mut file = TagFile::open(&stray).expect("opens");
    extras::set_text(
        &mut file,
        TagFields::ALBUM_ID,
        Some("4c6d8f8a-77a5-4a3b-9b49-6ac41a2b3e2c"),
    );
    extras::set_text(&mut file, TagFields::RELEASE_DATE, Some("2020-03-06"));
    extras::set_exact(&mut file, TagFields::ALBUM_VERSION, &["Deluxe".to_string()]);
    file.save_fixture().expect("saved");
    f.rescanned("stray", size(&stray));
    (lead, stray)
}

// ---- Removing, the trash and putting back --------------------------------------------------

#[tokio::test]
async fn remove_someone_who_is_not_an_admin_is_turned_away_and_the_file_stays() {
    let f = Factory::new().await;
    let path = f.song(
        "s1",
        "Massive Attack/Mezzanine/Teardrop.flac",
        "Teardrop",
        "Massive Attack",
        "Mezzanine",
    );
    f.navidrome.admin.store(false, Ordering::SeqCst);

    let action = f.call("id=s1&action=remove").await;

    assert_eq!(state(&action), "skipped");
    assert!(action["detail"].as_str().expect("words").contains("admin"));
    assert!(path.exists());
    assert!(!f.trash().exists());
    assert!(f.removals().is_empty());

    let doc = f.get(&format!("/rest/getLibraryActions.view?{AUTH}")).await;
    assert_eq!(doc["subsonic-response"]["libraryActions"]["admin"], false);
}

#[tokio::test]
async fn remove_goes_to_the_trash_asks_for_a_scan_is_listed_and_can_be_put_back_then_removed_again() {
    let f = Factory::new().await;
    let path = f.song(
        "s1",
        "Massive Attack/Mezzanine/Teardrop.flac",
        "Teardrop",
        "Massive Attack",
        "Mezzanine",
    );
    let bytes = std::fs::read(&path).expect("there");
    let rescan = &f.state.library_rescan;
    let (asked, scheduled) = (rescan.asked(), rescan.scheduled());

    assert_eq!(state(&f.call("id=s1&action=remove").await), "applied");
    assert!(!path.exists());
    assert_eq!(rescan.scheduled(), scheduled + 1, "one scan for the removal");
    assert!(rescan.asked() > asked, "the removal asked for a scan");

    let doc = f.get(&format!("/rest/getLibraryTrash.view?{AUTH}")).await;
    let trash = &doc["subsonic-response"]["libraryTrash"];
    assert_eq!(trash["keepDays"], 14);
    let songs = trash["songs"].as_array().expect("songs");
    assert_eq!(songs.len(), 1, "{doc}");
    assert_eq!(songs[0]["id"], "s1");
    assert_eq!(songs[0]["title"], "Teardrop");
    assert_eq!(songs[0]["removedBy"], "alice");
    assert!(songs[0]["goneAt"].is_string());

    let (asked, scheduled) = (rescan.asked(), rescan.scheduled());
    let restored = f.call("id=s1&action=restore").await;
    assert_eq!(state(&restored), "applied", "{restored}");
    assert_eq!(std::fs::read(&path).expect("back"), bytes);
    let removals = f.removals();
    assert_eq!(removals.len(), 1);
    assert_eq!(removals[0].state, StoredActionState::Restored);
    assert_eq!(rescan.scheduled(), scheduled + 1, "one scan for the put back");
    assert!(rescan.asked() > asked, "the put back asked for a scan");
    // Put back, so no longer a song the person said they never want again.
    assert!(
        !f.state
            .library_action_journal
            .is_never_requested(Some("Massive Attack"), Some("Teardrop"))
    );

    let doc = f.get(&format!("/rest/getLibraryTrash.view?{AUTH}")).await;
    assert_eq!(doc["subsonic-response"]["libraryTrash"]["songs"], json!([]));

    // The same file, the same size and time: a second remove is a real one, not "Already done".
    assert_eq!(state(&f.call("id=s1&action=remove").await), "applied");
    assert!(!path.exists());
}

#[tokio::test]
async fn remove_takes_the_songs_lyrics_with_it_and_put_back_returns_them_leaving_the_albums_cover() {
    let f = Factory::new().await;
    let path = f.song(
        "s1",
        "Daft Punk/Discovery/03 - Digital Love.flac",
        "Digital Love",
        "Daft Punk",
        "Discovery",
    );
    let folder = path.parent().expect("a folder").to_path_buf();
    let lyrics = folder.join("03 - Digital Love.lrc");
    let plain = folder.join("03 - Digital Love.txt");
    let cover = folder.join("cover.jpg");
    let other = folder.join("04 - Harder Better Faster Stronger.lrc");
    for file in [&lyrics, &plain, &cover, &other] {
        std::fs::write(
            file,
            file.file_name().expect("a name").to_string_lossy().as_bytes(),
        )
        .expect("written");
    }

    assert_eq!(state(&f.call("id=s1&action=remove").await), "applied");

    assert!(!lyrics.exists());
    assert!(!plain.exists());
    assert!(cover.exists());
    assert!(other.exists());
    let trashed = f.removals()[0].quarantine_path.clone().expect("in the trash");
    assert!(Path::new(&trashed).with_extension("lrc").exists());
    assert!(
        std::fs::read_to_string(format!("{trashed}.octo-action.json"))
            .expect("the note")
            .contains("03 - Digital Love.lrc")
    );

    assert_eq!(state(&f.call("id=s1&action=restore").await), "applied");

    assert_eq!(
        std::fs::read_to_string(&lyrics).expect("back"),
        "03 - Digital Love.lrc"
    );
    assert_eq!(
        std::fs::read_to_string(&plain).expect("back"),
        "03 - Digital Love.txt"
    );
    assert!(!Path::new(&trashed).with_extension("lrc").exists());
}

#[tokio::test]
async fn put_back_links_the_outside_song_to_the_file_again() {
    let f = Factory::new().await;
    let path = f.song(
        "s1",
        "Daft Punk/Discovery/03 - Digital Love.flac",
        "Digital Love",
        "Daft Punk",
        "Discovery",
    );
    let library = f.state.local_library.clone();
    library
        .register_downloaded_song(
            &Song {
                external_provider: Some("soulseek".into()),
                external_id: Some("4H0vAhIr2YJ67Riz3Uv6wG".into()),
                title: "Digital Love".into(),
                artist: "Daft Punk".into(),
                album: "Discovery".into(),
                source_peer: Some("peer1".into()),
                ..Song::default()
            },
            &slash_root(&path),
        )
        .await
        .expect("registered");

    assert_eq!(state(&f.call("id=s1&action=remove").await), "applied");
    assert_eq!(
        library
            .get_local_path_for_external_song("soulseek", "4H0vAhIr2YJ67Riz3Uv6wG")
            .await,
        None
    );
    assert!(library.get_mappings().await.is_empty());
    // The link waits in the trash note beside the file, which is all Put back reads.
    let trashed = f.removals()[0].quarantine_path.clone().expect("in the trash");
    let note: QuarantineManifest = serde_json::from_str(
        &std::fs::read_to_string(format!("{trashed}.octo-action.json")).expect("the note"),
    )
    .expect("reads");
    let mappings = note.mappings.expect("the links");
    assert_eq!(mappings.len(), 1);
    assert_eq!(mappings[0].external_id, "4H0vAhIr2YJ67Riz3Uv6wG");

    assert_eq!(state(&f.call("id=s1&action=restore").await), "applied");

    assert_eq!(
        library
            .get_local_path_for_external_song("soulseek", "4H0vAhIr2YJ67Riz3Uv6wG")
            .await
            .as_deref(),
        Some(get_full_path(&slash_root(&path)).as_str())
    );
    let mappings = library.get_mappings().await;
    assert_eq!(mappings.len(), 1);
    assert_eq!(mappings[0].source_peer.as_deref(), Some("peer1"));
}

#[tokio::test]
async fn removing_one_format_of_a_song_leaves_the_lyrics_the_other_copy_shares() {
    let f = Factory::new().await;
    let flac = f.song(
        "s1",
        "Daft Punk/Discovery/03 - Digital Love.flac",
        "Digital Love",
        "Daft Punk",
        "Discovery",
    );
    let folder = flac.parent().expect("a folder");
    std::fs::write(folder.join("03 - Digital Love.mp3"), "the other copy").expect("written");
    let lyrics = folder.join("03 - Digital Love.lrc");
    std::fs::write(&lyrics, "shared").expect("written");

    assert_eq!(state(&f.call("id=s1&action=remove&copy=true").await), "applied");

    assert!(lyrics.exists());
}

#[tokio::test]
async fn removing_a_second_copy_leaves_the_song_wanted_but_deleting_the_song_does_not() {
    let f = Factory::new().await;
    let copy = f.song(
        "copy",
        "Bon Iver/Holocene/Holocene.flac",
        "Holocene",
        "Bon Iver",
        "Holocene",
    );
    f.song(
        "song",
        "Bon Iver/Bon Iver/Towers.flac",
        "Towers",
        "Bon Iver",
        "Bon Iver",
    );

    let removed = f.call("id=copy&action=remove&copy=true").await;
    assert_eq!(state(&removed), "applied");
    assert!(
        removed["detail"]
            .as_str()
            .expect("words")
            .contains("stays in the library")
    );
    assert!(!copy.exists());
    // The kept copy can still be upgraded, or the song hearted, later.
    let journal = &f.state.library_action_journal;
    assert!(!journal.is_never_requested(Some("Bon Iver"), Some("Holocene")));

    assert_eq!(state(&f.call("id=song&action=remove").await), "applied");
    assert!(journal.is_never_requested(Some("Bon Iver"), Some("Towers")));
}

#[tokio::test]
async fn restore_a_song_not_in_the_trash_changes_nothing() {
    let f = Factory::new().await;
    f.song("s1", "A/B/Song.flac", "Song", "A", "B");

    assert_eq!(state(&f.call("id=s1&action=restore").await), "skipped");
}

#[tokio::test]
async fn restore_never_puts_a_file_outside_the_music_folder_whatever_its_manifest_says() {
    let f = Factory::new().await;
    f.song("s1", "A/B/Song.flac", "Song", "A", "B");
    assert_eq!(state(&f.call("id=s1&action=remove").await), "applied");

    // Someone edits the note beside the trashed file to point somewhere else.
    let trashed = f.removals()[0].quarantine_path.clone().expect("in the trash");
    let elsewhere = f._dir.path().join("elsewhere").join("Song.flac");
    let note = QuarantineManifest {
        original_path: slash_root(&elsewhere),
        navidrome_id: "s1".into(),
        action: "Delete".into(),
        username: "alice".into(),
        at_utc: Utc::now(),
        sidecars: None,
        mappings: None,
        ..Default::default()
    };
    std::fs::write(
        format!("{trashed}.octo-action.json"),
        octo_core::json::to_string(&note),
    )
    .expect("written");

    let action = f.call("id=s1&action=restore").await;

    assert_eq!(state(&action), "failed");
    assert!(!elsewhere.exists());
    assert!(Path::new(&trashed).exists());
}

// ---- Tags ----------------------------------------------------------------------------------

#[tokio::test]
async fn retag_writes_only_what_was_sent_and_answers_before_and_after() {
    let f = Factory::new().await;
    let path = f.song_with(
        "s1",
        "Massive Attack/Mezzanine/Teardrop.flac",
        "Teardrop",
        "Massive Attack",
        "Mezzanine",
        None,
        1998,
        None,
    );
    let rescan = &f.state.library_rescan;
    let (asked, scheduled) = (rescan.asked(), rescan.scheduled());

    let action = f.call("id=s1&action=retag&genre=Trip%20Hop&track=3").await;

    assert_eq!(state(&action), "applied", "{action}");
    assert_eq!(action["detail"], "Changed the genre and track number.");
    assert_eq!(action["before"]["genre"], Value::Null);
    assert_eq!(action["after"]["genre"], "Trip Hop");
    assert_eq!(tag(&path, "genre").as_deref(), Some("Trip Hop"));
    assert_eq!(tag(&path, "track").as_deref(), Some("3"));
    assert_eq!(tag(&path, "year").as_deref(), Some("1998"));
    assert_eq!(tag(&path, "title").as_deref(), Some("Teardrop"));
    assert_eq!(rescan.scheduled(), scheduled + 1, "one scan for the retag");
    assert!(rescan.asked() > asked, "the retag asked for a scan");
    assert_eq!(f.state.tag_edit_journal.recent(200).len(), 1);
}

/// A retag still running past the scan delay asks for one scan, at its end: the tag write's own
/// ask and the edit's ask fold into it, and nothing is scheduled while the retag runs. The retag
/// is stopped at its stamp, after its tag write, until the test lets it go. Fails if the edit runs
/// outside the scan hold: one scan mid-edit and a second at its end.
#[tokio::test]
async fn a_retag_that_outlasts_the_scan_delay_still_asks_for_one_scan() {
    let f = Factory::new().await;
    let path = f.song_with(
        "s1",
        "Massive Attack/Mezzanine/Teardrop.flac",
        "Teardrop",
        "Massive Attack",
        "Mezzanine",
        None,
        1998,
        None,
    );
    let rescan = &f.state.library_rescan;
    // With no delay, any wait inside the retag outlasts it.
    rescan.set_delay(Duration::ZERO);
    let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let reached = Mutex::new(reached_tx);
    let release = Mutex::new(release_rx);
    f.state.library_edits.use_stamper(
        crate::services::library::stamp_written::Stamper::default().setting_with(Arc::new(
            move |file: &std::fs::File, time| {
                let _ = reached.lock().send(());
                // Once the test has let go, the sender is gone and this returns at once.
                let _ = release.lock().recv();
                file.set_modified(time)
            },
        )),
    );
    let (asked, scheduled) = (rescan.asked(), rescan.scheduled());

    let (action, mid_edit) = tokio::join!(f.call("id=s1&action=retag&genre=Trip%20Hop"), async move {
        tokio::task::spawn_blocking(move || reached_rx.recv())
            .await
            .expect("the wait ran")
            .expect("the retag reached its stamp");
        let mid_edit = rescan.scheduled();
        release_tx.send(()).expect("the retag waits");
        drop(release_tx);
        mid_edit
    });

    assert_eq!(state(&action), "applied", "{action}");
    assert_eq!(rescan.scheduled(), scheduled + 1, "one scan for the whole retag");
    assert_eq!(mid_edit, scheduled, "nothing is scheduled while the retag runs");
    assert!(
        rescan.asked() >= asked + 2,
        "the tag write and the edit both asked"
    );
    assert_eq!(tag(&path, "genre").as_deref(), Some("Trip Hop"));
}

#[tokio::test]
async fn retag_a_second_edit_before_navidrome_scans_still_finds_the_file_and_undo_puts_back_only_the_last() {
    let f = Factory::new().await;
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "B");

    assert_eq!(state(&f.call("id=s1&action=retag&year=2001").await), "applied");
    // A tag that outgrew the file's padding: Navidrome reports the size from before the write
    // until it scans, so the resolver no longer recognizes the file.
    f.rescanned("s1", size(&path) + 4096);
    assert_eq!(state(&f.call("id=s1&action=retag&genre=Rock").await), "applied");

    let undo = f.call("id=s1&action=undo").await;

    assert_eq!(state(&undo), "applied", "{undo}");
    assert_eq!(tag(&path, "genre"), None);
    assert_eq!(tag(&path, "year").as_deref(), Some("2001"));
}

#[tokio::test]
async fn undo_a_left_alone_file_changed_since_is_left_alone() {
    let f = Factory::new().await;
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "B");
    assert_eq!(state(&f.call("id=s1&action=retag&year=2001").await), "applied");

    {
        let mut file = TagFile::open(&path).expect("opens");
        file.set_genres(&["someone else was here".to_string()]);
        file.save_fixture().expect("saved");
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("opens")
        .set_modified(SystemTime::now() + Duration::from_secs(300))
        .expect("the time set");

    assert_eq!(state(&f.call("id=s1&action=undo").await), "failed");
    assert_eq!(tag(&path, "year").as_deref(), Some("2001"));
}

#[tokio::test]
async fn retag_a_stray_space_is_a_change_so_a_split_album_can_be_mended() {
    let f = Factory::new().await;
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "Mezzanine ");

    assert_eq!(
        state(&f.call("id=s1&action=retag&album=Mezzanine").await),
        "applied"
    );
    assert_eq!(tag(&path, "album").as_deref(), Some("Mezzanine"));
}

#[tokio::test]
async fn retag_from_a_file_replaced_since_its_tags_were_read_writes_nothing() {
    use crate::services::library::library_edit_service::CHANGED_SINCE_TEXT;
    use crate::services::library::library_identity_sweep::stamp_of;

    let f = Factory::new().await;
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "Mezzanine ");
    let read = stamp_of(&path.to_string_lossy()).expect("a stamp");
    let changes = || indexmap::IndexMap::from([("album".to_string(), Some("Mezzanine".to_string()))]);

    // A replace lands after the tags were read: same tags, a newer file.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("opens")
        .set_modified(SystemTime::now() + Duration::from_secs(300))
        .expect("the time set");
    let refused = f
        .state
        .library_edits
        .app_retag_unchanged("s1", "alice", changes(), Some(&read))
        .await;
    assert_eq!(refused.state, "skipped");
    assert_eq!(refused.detail.as_deref(), Some(CHANGED_SINCE_TEXT));
    assert_eq!(tag(&path, "album").as_deref(), Some("Mezzanine "));

    // Read again, the file is written.
    let now = stamp_of(&path.to_string_lossy()).expect("a stamp");
    let written = f
        .state
        .library_edits
        .app_retag_unchanged("s1", "alice", changes(), Some(&now))
        .await;
    assert_eq!(written.state, "applied", "{:?}", written.detail);
    assert_eq!(tag(&path, "album").as_deref(), Some("Mezzanine"));
}

#[tokio::test]
async fn retag_from_tags_read_before_the_mount_cut_the_files_time_to_the_second_is_written() {
    use crate::services::library::library_identity_sweep::stamp_of;

    let f = Factory::new().await;
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "Mezzanine ");
    let whole = std::time::UNIX_EPOCH + Duration::from_secs(1_795_760_551);
    set_time(&path, whole + Duration::from_millis(570));
    let read = stamp_of(&path.to_string_lossy()).expect("a stamp");
    // Uploaded since the tags were read: the same file, its time now the whole second.
    set_time(&path, whole);
    let changes = indexmap::IndexMap::from([("album".to_string(), Some("Mezzanine".to_string()))]);

    let written = f
        .state
        .library_edits
        .app_retag_unchanged("s1", "alice", changes, Some(&read))
        .await;

    assert_eq!(written.state, "applied", "{:?}", written.detail);
    assert_eq!(tag(&path, "album").as_deref(), Some("Mezzanine"));
}

#[tokio::test]
async fn retag_a_value_a_tag_cannot_hold_writes_nothing() {
    for query in ["year=abc", "title=", "track=0", "isrc=nope"] {
        let f = Factory::new().await;
        let path = f.song_with("s1", "A/B/Song.flac", "Song", "A", "B", None, 1999, None);
        let before = std::fs::read(&path).expect("there");

        assert_eq!(
            state(&f.call(&format!("id=s1&action=retag&{query}")).await),
            "failed",
            "{query}"
        );
        assert_eq!(std::fs::read(&path).expect("there"), before, "{query}");
        assert!(f.state.tag_edit_journal.recent(200).is_empty(), "{query}");
    }
}

#[tokio::test]
async fn retag_in_a_dry_run_is_rehearsed_and_writes_nothing() {
    let f = Factory::with(|s| s.library_actions.dry_run = true, None).await;
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "B");
    let before = std::fs::read(&path).expect("there");

    assert_eq!(state(&f.call("id=s1&action=retag&year=2001").await), "rehearsed");
    assert_eq!(std::fs::read(&path).expect("there"), before);
}

#[tokio::test]
async fn retag_someone_not_on_the_allowed_list_is_turned_away() {
    let f = Factory::new().await;
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "B");
    let before = std::fs::read(&path).expect("there");

    let body = get(
        &f.app,
        "/rest/libraryAction.view?u=bob&t=good&s=salt&v=1.16.1&c=octo&id=s1&action=retag&year=2001",
    )
    .await
    .text();

    assert!(body.contains("\"skipped\""), "{body}");
    assert_eq!(std::fs::read(&path).expect("there"), before);
}

// ---- Albums --------------------------------------------------------------------------------

#[tokio::test]
async fn join_album_gives_the_song_the_leads_album_tags_and_year_keeps_its_own_title_and_undoes() {
    let f = Factory::new().await;
    let lead = f.song_with(
        "lead",
        "Massive Attack/Mezzanine/01 Angel.flac",
        "Angel",
        "Massive Attack",
        "Mezzanine",
        Some("Massive Attack"),
        1998,
        None,
    );
    let stray = f.song_with(
        "stray",
        "Massive Attack/Mezzanine (2)/03 Teardrop.flac",
        "Teardrop",
        "Massive Attack",
        "Mezzanine ",
        None,
        0,
        None,
    );

    let action = f.call("id=stray&action=joinAlbum&like=lead&merges=1").await;

    assert_eq!(state(&action), "applied", "{action}");
    assert_eq!(action["detail"], "Moved onto Mezzanine.");
    assert_eq!(action["merges"], "yes");
    assert!(action.get("mergeReason").is_none(), "{action}");
    assert!(action.get("unchanged").is_none(), "{action}");
    let joined = kept(&stray);
    let leading = kept(&lead);
    assert_eq!(joined.album, leading.album);
    assert_eq!(joined.album_artist, leading.album_artist);
    assert_eq!(joined.release_date, leading.release_date);
    assert_eq!(joined.title, "Teardrop");
    assert_eq!(tag(&stray, "year").as_deref(), Some("1998"));

    assert_eq!(state(&f.call("id=stray&action=undo").await), "applied");
    assert_eq!(kept(&stray).album.as_deref(), Some("Mezzanine "));
    assert_eq!(tag(&stray, "year"), None);
}

#[tokio::test]
async fn join_album_across_album_artists_gives_the_song_the_leads_album_artist_keeps_its_own_artist_and_undoes()
 {
    // One album filed under each of its artists, as the live library had it: Drake's songs on a
    // part of their own, with no year, beside PARTYNEXTDOOR's.
    let f = Factory::new().await;
    let lead = f.song_with(
        "lead",
        "PARTYNEXTDOOR/$ome $exy $ongs 4 U/CELIBACY.flac",
        "CELIBACY",
        "PARTYNEXTDOOR",
        "$ome $exy $ongs 4 U",
        Some("PARTYNEXTDOOR"),
        2025,
        None,
    );
    let stray = f.song_with(
        "stray",
        "Drake/$ome $exy $ongs 4 U/GIMME A HUG.flac",
        "GIMME A HUG",
        "Drake",
        "$ome $exy $ongs 4 U",
        Some("Drake"),
        0,
        None,
    );

    assert_eq!(
        state(&f.call("id=stray&action=joinAlbum&like=lead&merges=1").await),
        "applied"
    );

    let joined = kept(&stray);
    let leading = kept(&lead);
    assert_eq!(joined.album_artist, leading.album_artist);
    assert_eq!(joined.album_artists, leading.album_artists);
    let untitled = |identity: &KeptIdentity| {
        KeptIdentityTags::pid_inputs(&KeptIdentity {
            title: String::new(),
            ..identity.clone()
        })
    };
    assert_eq!(untitled(&leading), untitled(&joined));
    assert_eq!(tag(&stray, "artist").as_deref(), Some("Drake"));
    assert_eq!(tag(&stray, "year").as_deref(), Some("2025"));

    assert_eq!(state(&f.call("id=stray&action=undo").await), "applied");
    assert_eq!(kept(&stray).album_artist, ["Drake"]);
    assert_eq!(tag(&stray, "year"), None);
}

#[tokio::test]
async fn join_album_keeps_a_peers_stray_album_id_and_takes_the_albums_release_date_and_version() {
    let f = Factory::new().await;
    let lead = f.song_with(
        "lead",
        "Uzi/Eternal Atake/01 Baby Pluto.flac",
        "Baby Pluto",
        "Lil Uzi Vert",
        "Eternal Atake",
        Some("Lil Uzi Vert"),
        2020,
        None,
    );
    let stray = f.song_with(
        "stray",
        "Uzi/Eternal Atake/02 Lo Mein.flac",
        "Lo Mein",
        "Lil Uzi Vert",
        "Eternal Atake",
        Some("Lil Uzi Vert"),
        2020,
        None,
    );
    // What a Soulseek peer's tagger left on one song, and its album-mates lack: Navidrome groups
    // albums by these, so this song shows as an album of its own.
    {
        let mut file = TagFile::open(&stray).expect("opens");
        extras::set_text(
            &mut file,
            TagFields::ALBUM_ID,
            Some("4c6d8f8a-77a5-4a3b-9b49-6ac41a2b3e2c"),
        );
        extras::set_text(&mut file, TagFields::RELEASE_DATE, Some("2020-03-06"));
        extras::set_exact(&mut file, TagFields::ALBUM_VERSION, &["Deluxe".to_string()]);
        file.save_fixture().expect("saved");
    }
    f.rescanned("stray", size(&stray));

    let action = f.call("id=stray&action=joinAlbum&like=lead&merges=1").await;

    assert_eq!(state(&action), "applied", "{action}");
    let joined = kept(&stray);
    let lead = kept(&lead);
    assert_eq!(
        joined.album_id.as_deref(),
        Some("4c6d8f8a-77a5-4a3b-9b49-6ac41a2b3e2c"),
        "the song's own release id stays"
    );
    assert_eq!(joined.album_version, None);
    assert_eq!(joined.release_date, lead.release_date);
    // The song carries a release id the album does not, so the library server shows it apart.
    assert_eq!(action["merges"], "no");
    assert_eq!(action["mergeReason"], "releaseIds");
    assert_eq!(
        action["detail"],
        "Gave it the album tags of Eternal Atake. It and the album do not have the same MusicBrainz release id, so it still shows apart."
    );
    let untitled = |identity: &KeptIdentity| {
        KeptIdentityTags::pid_inputs(&KeptIdentity {
            title: String::new(),
            album_id: None,
            ..identity.clone()
        })
    };
    assert_eq!(untitled(&lead), untitled(&joined));
}

#[tokio::test]
async fn a_join_onto_a_lead_with_a_release_id_the_song_lacks_says_they_do_not_have_the_same_id() {
    let f = Factory::new().await;
    let lead = f.song_with(
        "lead",
        "Uzi/Eternal Atake/01 Baby Pluto.flac",
        "Baby Pluto",
        "Lil Uzi Vert",
        "Eternal Atake",
        Some("Lil Uzi Vert"),
        2020,
        None,
    );
    let stray = f.song_with(
        "stray",
        "Uzi/Eternal Atake/02 Lo Mein.flac",
        "Lo Mein",
        "Lil Uzi Vert",
        "Eternal Atake",
        Some("Lil Uzi Vert"),
        2020,
        None,
    );
    {
        let mut file = TagFile::open(&lead).expect("opens");
        extras::set_text(
            &mut file,
            TagFields::ALBUM_ID,
            Some("4c6d8f8a-77a5-4a3b-9b49-6ac41a2b3e2c"),
        );
        // A release date the song lacks, so the join has a tag to write.
        extras::set_text(&mut file, TagFields::RELEASE_DATE, Some("2020-03-06"));
        file.save_fixture().expect("saved");
    }
    f.rescanned("lead", size(&lead));

    let action = f.call("id=stray&action=joinAlbum&like=lead&merges=1").await;

    assert_eq!(state(&action), "applied", "{action}");
    assert_eq!(kept(&stray).album_id, None, "the song keeps having no release id");
    assert_eq!(action["merges"], "no");
    assert_eq!(action["mergeReason"], "releaseIds");
    assert_eq!(
        action["detail"],
        "Gave it the album tags of Eternal Atake. It and the album do not have the same MusicBrainz release id, so it still shows apart."
    );
}

#[tokio::test]
async fn join_album_without_the_marker_gives_the_leads_album_tags_and_year_where_that_merges() {
    let f = Factory::new().await;
    let (lead, stray) = album_pair(&f, "Mezzanine (2)");

    let action = f.call("id=stray&action=joinAlbum&like=lead").await;

    assert_eq!(state(&action), "applied", "{action}");
    assert_eq!(action["detail"], "Moved onto Mezzanine.");
    assert_eq!(action["merges"], "yes");
    assert_eq!(kept(&stray).album, kept(&lead).album);
    assert_eq!(tag(&stray, "year").as_deref(), Some("1998"));
    assert_eq!(tag(&stray, "title").as_deref(), Some("Teardrop"));
}

#[tokio::test]
async fn join_album_without_the_marker_across_album_artists_gives_the_leads_album_artist() {
    let f = Factory::new().await;
    let lead = f.song_with(
        "lead",
        "PARTYNEXTDOOR/$ome $exy $ongs 4 U/CELIBACY.flac",
        "CELIBACY",
        "PARTYNEXTDOOR",
        "$ome $exy $ongs 4 U",
        Some("PARTYNEXTDOOR"),
        2025,
        None,
    );
    let stray = f.song_with(
        "stray",
        "Drake/$ome $exy $ongs 4 U/GIMME A HUG.flac",
        "GIMME A HUG",
        "Drake",
        "$ome $exy $ongs 4 U",
        Some("Drake"),
        0,
        None,
    );

    let action = f.call("id=stray&action=joinAlbum&like=lead").await;

    assert_eq!(state(&action), "applied", "{action}");
    assert_eq!(action["merges"], "yes");
    assert_eq!(kept(&stray).album_artist, kept(&lead).album_artist);
    assert_eq!(tag(&stray, "artist").as_deref(), Some("Drake"));
}

#[tokio::test]
async fn join_album_without_the_marker_takes_a_peers_stray_release_id_away_where_that_merges() {
    let f = Factory::new().await;
    let (lead, stray) = peer_with_a_stray_release(&f);

    let action = f.call("id=stray&action=joinAlbum&like=lead").await;

    assert_eq!(state(&action), "applied", "{action}");
    let joined = kept(&stray);
    assert_eq!(
        joined.album_id, None,
        "today's join gives the song the lead's release id: none"
    );
    assert_eq!(joined.album_version, None);
    assert_eq!(joined.release_date, kept(&lead).release_date);
    assert_eq!(action["merges"], "yes");
    assert_eq!(action["detail"], "Moved onto Eternal Atake.");
}

#[tokio::test]
async fn join_album_without_the_marker_skips_what_the_old_join_would_leave_apart_and_writes_nothing() {
    let f = Factory::new().await;
    f.groups_albums_by("musicbrainz_albumid|folder");
    let (lead, stray) = album_pair(&f, "Mezzanine (2)");
    let near = f.song_with(
        "near",
        "Massive Attack/Mezzanine/05 Karmacoma.flac",
        "Karmacoma",
        "Massive Attack",
        "Mezzanine (3)",
        None,
        0,
        None,
    );
    let before = std::fs::read(&stray).expect("there");

    let action = f.call("id=stray&action=joinAlbum&like=lead").await;

    assert_eq!(state(&action), "skipped", "{action}");
    assert_eq!(action["detail"], "Join it on Octo's dashboard.");
    assert_eq!(action["merges"], "no");
    assert_eq!(action["mergeReason"], "folder");
    assert!(action.get("unchanged").is_none(), "{action}");
    assert_eq!(
        std::fs::read(&stray).expect("there"),
        before,
        "nothing was written"
    );
    assert!(f.state.tag_edit_journal.recent(10).is_empty());

    // The twin: a song in the lead's own folder is joined as today, under the same rule.
    let action = f.call("id=near&action=joinAlbum&like=lead").await;
    assert_eq!(state(&action), "applied", "{action}");
    assert_eq!(action["merges"], "yes");
    assert_eq!(kept(&near).album, kept(&lead).album);
}

#[tokio::test]
async fn join_album_without_the_marker_under_no_known_rule_joins_only_songs_in_one_folder() {
    let f = Factory::new().await;
    f.state
        .album_rule
        .set_fixed(LibraryRule::Unknown, RuleSource::None);
    let (lead, stray) = album_pair(&f, "Mezzanine (2)");
    let near = f.song_with(
        "near",
        "Massive Attack/Mezzanine/05 Karmacoma.flac",
        "Karmacoma",
        "Massive Attack",
        "Mezzanine (3)",
        None,
        0,
        None,
    );
    let before = std::fs::read(&stray).expect("there");

    let apart = f.call("id=stray&action=joinAlbum&like=lead").await;
    assert_eq!(state(&apart), "skipped", "{apart}");
    assert_eq!(apart["detail"], "Join it on Octo's dashboard.");
    assert_eq!(apart["merges"], "unknown");
    assert!(apart.get("mergeReason").is_none(), "{apart}");
    assert_eq!(std::fs::read(&stray).expect("there"), before);

    let together = f.call("id=near&action=joinAlbum&like=lead").await;
    assert_eq!(state(&together), "applied", "{together}");
    assert_eq!(together["merges"], "unknown");
    assert_eq!(together["detail"], "Gave it the album tags of Mezzanine.");
    assert_eq!(kept(&near).album, kept(&lead).album);

    // A new app is not held back: it asks for the join by tags and is told it cannot say.
    let marked = f.call("id=stray&action=joinAlbum&like=lead&merges=1").await;
    assert_eq!(state(&marked), "applied", "{marked}");
    assert_eq!(marked["merges"], "unknown");
}

#[tokio::test]
async fn join_album_by_tags_under_a_folder_rule_gives_the_album_tags_and_says_it_still_shows_apart() {
    let f = Factory::new().await;
    f.groups_albums_by("musicbrainz_albumid|folder");
    let (lead, stray) = album_pair(&f, "Mezzanine (2)");

    let action = f.call("id=stray&action=joinAlbum&like=lead&merges=1").await;

    assert_eq!(state(&action), "applied", "{action}");
    assert_eq!(kept(&stray).album, kept(&lead).album, "the tags were written");
    assert_eq!(action["merges"], "no");
    assert_eq!(action["mergeReason"], "folder");
    assert_eq!(
        action["detail"],
        "Gave it the album tags of Mezzanine. Your library server groups albums by folder, so it still shows apart."
    );
}

#[tokio::test]
async fn join_album_of_a_song_that_already_has_the_albums_tags_changes_nothing_and_says_so() {
    let f = Factory::new().await;
    let (_, stray) = album_pair(&f, "Mezzanine (2)");
    assert_eq!(
        state(&f.call("id=stray&action=joinAlbum&like=lead&merges=1").await),
        "applied"
    );
    let after_first = std::fs::read(&stray).expect("there");

    // The second join finds the file Octo wrote through its memory: Navidrome still has the old size.
    let again = f.call("id=stray&action=joinAlbum&like=lead&merges=1").await;

    assert_eq!(state(&again), "skipped", "{again}");
    assert_eq!(again["unchanged"], true);
    assert_eq!(again["merges"], "yes");
    assert_eq!(
        again["detail"],
        "Nothing to change: its album tags match the album's."
    );
    assert_eq!(std::fs::read(&stray).expect("there"), after_first);

    // Under a folder rule the same answer says why the song still shows apart.
    f.groups_albums_by("musicbrainz_albumid|folder");
    let apart = f.call("id=stray&action=joinAlbum&like=lead&merges=1").await;
    assert_eq!(state(&apart), "skipped", "{apart}");
    assert_eq!(apart["unchanged"], true);
    assert_eq!(apart["merges"], "no");
    assert_eq!(apart["mergeReason"], "folder");
    assert_eq!(
        apart["detail"],
        "Nothing to change: its album tags match the album's. Your library server groups albums by folder, so it still shows apart."
    );
}

#[tokio::test]
async fn an_old_apps_join_is_refused_before_it_is_called_nothing_to_change() {
    let f = Factory::new().await;
    f.groups_albums_by("musicbrainz_albumid|folder");
    album_pair(&f, "Mezzanine (2)");
    assert_eq!(
        state(&f.call("id=stray&action=joinAlbum&like=lead&merges=1").await),
        "applied"
    );

    // The song has the album's tags now, and still shows apart: an old app is not told it is done.
    let old = f.call("id=stray&action=joinAlbum&like=lead").await;

    assert_eq!(state(&old), "skipped", "{old}");
    assert_eq!(old["detail"], "Join it on Octo's dashboard.");
    assert!(old.get("unchanged").is_none(), "{old}");
}

#[tokio::test]
async fn join_album_across_libraries_is_never_done_for_any_caller() {
    let f = Factory::new().await;
    let (_, stray) = album_pair(&f, "Mezzanine (2)");
    f.in_library("lead", 1);
    f.in_library("stray", 2);
    let before = std::fs::read(&stray).expect("there");

    for query in [
        "id=stray&action=joinAlbum&like=lead&merges=1",
        "id=stray&action=joinAlbum&like=lead",
    ] {
        let action = f.call(query).await;
        assert_eq!(state(&action), "skipped", "{query}: {action}");
        assert_eq!(
            action["detail"], "Not joined: these songs are in different libraries on your server.",
            "{query}"
        );
        assert_eq!(action["merges"], "no", "{query}");
        assert_eq!(action["mergeReason"], "libraries", "{query}");
        assert!(action.get("unchanged").is_none(), "{query}: {action}");
        assert_eq!(std::fs::read(&stray).expect("there"), before, "{query}");
    }
    assert!(f.state.tag_edit_journal.recent(10).is_empty());

    // The twin: the same two songs in one library are joined.
    f.in_library("stray", 1);
    let action = f.call("id=stray&action=joinAlbum&like=lead&merges=1").await;
    assert_eq!(state(&action), "applied", "{action}");
    assert_eq!(action["merges"], "yes");
}

#[tokio::test]
async fn join_album_in_a_dry_run_is_rehearsed_and_a_cross_library_one_is_still_said_to_be_skipped() {
    let f = Factory::with(|s| s.library_actions.dry_run = true, None).await;
    let (_, stray) = album_pair(&f, "Mezzanine (2)");
    let before = std::fs::read(&stray).expect("there");

    let rehearsed = f.call("id=stray&action=joinAlbum&like=lead&merges=1").await;
    assert_eq!(state(&rehearsed), "rehearsed", "{rehearsed}");
    assert_eq!(std::fs::read(&stray).expect("there"), before);

    f.in_library("lead", 1);
    f.in_library("stray", 2);
    let apart = f.call("id=stray&action=joinAlbum&like=lead&merges=1").await;
    assert_eq!(state(&apart), "skipped", "{apart}");
}

#[tokio::test]
async fn a_join_keeps_its_lead_and_both_stamps_in_the_journal() {
    let f = Factory::new().await;
    let (lead, stray) = album_pair(&f, "Mezzanine (2)");

    assert_eq!(
        state(&f.call("id=stray&action=joinAlbum&like=lead&merges=1").await),
        "applied"
    );

    let entry = f.state.tag_edit_journal.last("stray").expect("the join");
    assert_eq!(entry.lead_id.as_deref(), Some("lead"));
    assert!(
        entry
            .lead_path
            .as_deref()
            .is_some_and(|path| path.ends_with("Massive Attack/Mezzanine/01 Angel.flac"))
    );
    assert_eq!(entry.lead_size, size(&lead) as i64);
    assert_eq!(entry.size_after, size(&stray) as i64);
    // A retag has no lead.
    assert_eq!(state(&f.call("id=stray&action=retag&year=2001").await), "applied");
    assert_eq!(
        f.state.tag_edit_journal.last("stray").expect("the retag").lead_id,
        None
    );
}

#[tokio::test]
async fn a_second_edit_before_the_scan_finds_the_file_octo_wrote_and_not_a_guess_from_the_tags() {
    let f = Factory::new().await;
    let path = f.song("s1", "A/B/One.flac", "One", "A", "B");
    // Another file Octo placed for a song with the very same tags: what a guess from tags finds.
    let decoy = f.song("decoy", "downloads/One.flac", "One", "A", "B");
    f.navidrome.songs.lock().remove("decoy");
    f.state
        .local_library
        .register_downloaded_song(
            &Song {
                external_provider: Some("soulseek".into()),
                external_id: Some("4H0vAhIr2YJ67Riz3Uv6wG".into()),
                title: "One".into(),
                artist: "A".into(),
                album: "B".into(),
                ..Song::default()
            },
            &slash_root(&decoy),
        )
        .await
        .expect("registered");
    let navidrome_size = size(&path);
    let long = "x".repeat(500);

    // The first edit, which Navidrome has not read yet.
    let first = f
        .call(&format!(
            "id=s1&action=retag&title={long}&artist={long}&album={long}&genre={long}"
        ))
        .await;
    assert_eq!(state(&first), "applied", "{first}");
    assert!(f.state.edit_written.holds("s1"), "Octo remembers what it wrote");
    // The writer keeps a file's size inside its padding where it can; Navidrome's row tells the
    // file apart by size until it scans, so it is made to report a size the file no longer has.
    f.rescanned("s1", navidrome_size + 4096);

    let second = f.call("id=s1&action=retag&year=2001").await;

    assert_eq!(state(&second), "applied", "{second}");
    assert_eq!(tag(&path, "year").as_deref(), Some("2001"), "the file Octo wrote");
    assert_eq!(
        tag(&decoy, "year"),
        None,
        "never the other file with the same tags"
    );
}

#[tokio::test]
async fn get_library_actions_sends_split_notes_only_from_a_finished_check_and_only_to_an_admin() {
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    let row = |id: &str, album_id: &str, library: i64| LibrarySongRow {
        id: id.into(),
        path: format!("{id}.flac"),
        size: 1,
        suffix: "flac".into(),
        bit_rate: 900,
        title: format!("Song {id}"),
        artist: "Artist".into(),
        duration: Some(200),
        album: Some("Dummy".into()),
        album_id: Some(album_id.into()),
        album_artist: Some("Artist".into()),
        seconds: Some(200.0),
        year: Some(1994),
        genres: vec!["Trip hop".into()],
        track: Some(1),
        library_id: Some(library),
        ..Default::default()
    };
    let rows = vec![row("a1", "x", 1), row("a2", "y", 2)];
    let snapshot = Arc::new(LibrarySnapshot::with(
        Arc::new(move |start, _| {
            if start == 0 {
                counted.fetch_add(1, Ordering::SeqCst);
            }
            let page = if start == 0 { rows.clone() } else { Vec::new() };
            let held = page.len();
            Box::pin(async move { Some((page, held)) })
        }),
        octo_core::common::Clock::system(),
    ));
    let f = Factory::with_library(|_| {}, None, Some(snapshot)).await;
    async fn actions(f: &Factory) -> Value {
        f.get(&format!("/rest/getLibraryActions.view?{AUTH}")).await["subsonic-response"]["libraryActions"]
            .clone()
    }

    // No check has finished: nothing is said, and asking does not start one.
    let reads_before = reads.load(Ordering::SeqCst);
    let none = actions(&f).await;
    tokio::task::yield_now().await;
    assert!(none.get("splitNotes").is_none(), "{none}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        reads_before,
        "no read of the library was started"
    );

    // A check finishes: the album in two libraries is named.
    f.state.library_health.report(false).await.expect("a report");
    let named = actions(&f).await;
    let notes = named["splitNotes"].as_array().expect("notes");
    assert_eq!(notes.len(), 1, "{named}");
    assert_eq!(notes[0]["reason"], "crossLibrary");
    let mut songs: Vec<&str> = notes[0]["songs"]
        .as_array()
        .expect("songs")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    songs.sort_unstable();
    assert_eq!(songs, ["a1", "a2"]);

    // Someone who may not change files is told nothing of the albums.
    f.navidrome.admin.store(false, Ordering::SeqCst);
    let listener = actions(&f).await;
    assert!(listener.get("splitNotes").is_none(), "{listener}");

    // A managed family member with personalEdits receives splitNotes explaining cross-library
    // splits, without needing server admin rights.
    {
        use crate::services::family::{FamilyCaller, Member, SharedLibraries};
        use axum::body::Body;
        use axum::extract::State;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use octo_core::family::abilities::{Abilities, Preset};

        f.state.settings.set_raw("Family:Enabled", Some("true"));
        f.state.family_store.upsert_member(Member {
            username: "alice".into(),
            display_name: "Alice".into(),
            preset: Preset::Member,
            edits: serde_json::Map::new(),
            navidrome_user_id: "nd-alice".into(),
            navidrome_password: String::new(),
            personal_library_id: Some(2),
            shared_libraries: SharedLibraries::All,
            account_password: String::new(),
            created: chrono::Utc::now(),
            suspended: false,
            ntfy_topic: String::new(),
        });
        let mut req = Request::builder()
            .uri(format!("/rest/getLibraryActions.view?{AUTH}"))
            .body(Body::empty())
            .expect("req");
        req.extensions_mut().insert(FamilyCaller::member(
            "alice",
            Preset::Member,
            Abilities::preset(Preset::Member),
        ));
        let resp = super::extensions::get_library_actions(State(f.state.clone()), req).await;
        let body = resp.into_body().collect().await.expect("body").to_bytes();
        let doc: Value = serde_json::from_slice(&body).expect("json");
        let member_actions = &doc["subsonic-response"]["libraryActions"];
        assert_eq!(member_actions["personalEdits"], true, "{member_actions}");
        let member_notes = member_actions["splitNotes"].as_array().expect("splitNotes");
        assert_eq!(member_notes.len(), 1, "{member_actions}");
        assert_eq!(member_notes[0]["reason"], "crossLibrary");
    }
}

// ---- Covers --------------------------------------------------------------------------------

fn jpeg(side: u32) -> Vec<u8> {
    let image = image::RgbImage::from_pixel(side, side, image::Rgb([40, 80, 120]));
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Jpeg)
        .expect("encodes");
    bytes
}

#[tokio::test]
async fn cover_goes_only_into_a_file_with_no_picture_one_lookup_per_album_and_undo_takes_it_out() {
    let f = Factory::with(|_| {}, Some(FoundCover::new(jpeg(600), "Apple Music", 600))).await;
    let one = f.song_with("s1", "A/B/One.flac", "One", "A", "B", Some("A"), 0, None);
    let two = f.song_with("s2", "A/B/Two.flac", "Two", "A", "B", Some("A"), 0, None);

    let preview = f.call("id=s1&action=cover&preview=true").await;
    assert_eq!(state(&preview), "found", "{preview}");
    assert!(!tag_edits::has_picture(&one));

    assert_eq!(state(&f.call("id=s1&action=cover").await), "applied");
    assert_eq!(state(&f.call("id=s2&action=cover").await), "applied");
    assert!(tag_edits::has_picture(&one));
    assert!(tag_edits::has_picture(&two));
    assert_eq!(f.finder.asked.load(Ordering::SeqCst), 1);

    // A picture of its own already: left alone.
    assert_eq!(state(&f.call("id=s1&action=cover").await), "skipped");

    assert_eq!(state(&f.call("id=s1&action=undo").await), "applied");
    assert!(!tag_edits::has_picture(&one));
    assert!(tag_edits::has_picture(&two));
}

#[tokio::test]
async fn cover_nothing_found_says_so_and_writes_nothing() {
    let f = Factory::new().await;
    let one = f.song("s1", "A/B/One.flac", "One", "A", "B");

    assert_eq!(state(&f.call("id=s1&action=cover").await), "failed");
    assert!(!tag_edits::has_picture(&one));
}

// ---- Lookup --------------------------------------------------------------------------------

#[tokio::test]
async fn lookup_an_unknown_song_is_unresolved_with_the_lookup_shape() {
    let f = Factory::new().await;

    let action = f.call("id=nope&action=lookup").await;

    assert_eq!(state(&action), "unresolved");
    assert!(action["current"].is_object());
    assert!(action["suggested"].is_object());
}

// ---- The dashboard's trash, and undoing a cleared tag ------------------------------------

/// The dashboard's Recently removed list, which answers from the same trash:
/// signed out it is refused, signed in it lists the song with its own files and puts it back.
#[tokio::test]
async fn the_dashboard_lists_the_trash_and_puts_a_song_back() {
    use crate::controllers::admin::test_app::{app as admin_app, send};
    use axum::http::{Method, StatusCode};

    let f = Factory::new().await;
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "B");
    std::fs::write(path.with_extension("lrc"), "words").expect("written");
    assert_eq!(state(&f.call("id=s1&action=remove").await), "applied");
    let app = admin_app((*f.state).clone());

    let anonymous = send(&app, Method::GET, "/api/admin/trash", &[], None).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

    let token = f.state.browse_sessions.create("alice");
    let signed = [("X-Octo-Admin", "1"), ("X-Octo-Browse-Token", token.as_str())];
    let listed = send(&app, Method::GET, "/api/admin/trash", &signed, None).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.text());
    let doc = listed.json();
    assert_eq!(doc["keepDays"], 14);
    assert_eq!(doc["dryRun"], false);
    let song = &doc["songs"][0];
    assert_eq!(song["id"], "s1");
    assert_eq!(song["removedBy"], "alice");
    assert_eq!(song["sidecars"], json!(["Song.lrc"]));
    assert_eq!(song["blocksDownloads"], true);
    assert!(song["key"].is_string());

    let missing = send(
        &app,
        Method::POST,
        "/api/admin/trash/restore",
        &signed,
        Some("{}"),
    )
    .await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    assert_eq!(missing.text(), r#"{"error":"Which song? The id is missing."}"#);

    let put_back = send(
        &app,
        Method::POST,
        "/api/admin/trash/restore",
        &signed,
        Some(r#"{"id":"s1"}"#),
    )
    .await;
    assert_eq!(
        put_back.text(),
        r#"{"state":"applied","detail":"Put back in your library."}"#
    );
    assert!(path.exists());
    assert!(path.with_extension("lrc").exists());

    let bob = f.state.browse_sessions.create("bob");
    let allowed = send(
        &app,
        Method::GET,
        "/api/admin/trash",
        &[("X-Octo-Browse-Token", bob.as_str())],
        None,
    )
    .await;
    assert_eq!(allowed.status, StatusCode::OK, "{}", allowed.text());
    assert_eq!(allowed.json()["dryRun"], false);
}

/// The undo of an ISRC retag takes the code off the file, as its answer says.
#[tokio::test]
async fn undoing_an_isrc_retag_takes_the_code_off_the_file() {
    let f = Factory::new().await;
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "B");

    let retag = f.call("id=s1&action=retag&isrc=qz-par-20-00001").await;
    assert_eq!(retag["after"]["isrc"], "QZPAR2000001");
    assert_eq!(tag(&path, "isrc").as_deref(), Some("QZPAR2000001"));

    let undo = f.call("id=s1&action=undo").await;

    assert_eq!(state(&undo), "applied", "{undo}");
    assert_eq!(undo["after"]["isrc"], Value::Null);
    let file = TagFile::open(&path).expect("opens");
    assert_eq!(extras::read_text(&file, TagFields::ISRC), None);
}

#[tokio::test]
async fn retag_waits_while_a_job_writes_the_music_folder() {
    let f = Factory::new().await;
    let path = f.song(
        "s1",
        "Massive Attack/Mezzanine/Teardrop.flac",
        "Teardrop",
        "Massive Attack",
        "Mezzanine",
    );
    let tidy = f
        .state
        .library_write_gate
        .begin_job(crate::services::gate::test_kit::leaked_unlocked(), "Tidy artists")
        .await
        .expect("free");

    let edits = f.state.library_edits.clone();
    let editing = tokio::spawn(async move {
        let changes = indexmap::IndexMap::from([("genre".to_string(), Some("Trip Hop".to_string()))]);
        edits.app_retag("s1", "alice", changes).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!editing.is_finished(), "the tags were written during a job");
    assert_eq!(tag(&path, "genre"), None);

    drop(tidy);
    let outcome = editing.await.expect("joined");
    assert_eq!(outcome.state, "applied", "{outcome:?}");
    assert_eq!(tag(&path, "genre").as_deref(), Some("Trip Hop"));
}

// ---- The time Octo gives what it writes ----------------------------------------------------------

/// The file's time, in whole seconds since 1970 and the nanoseconds past it.
fn time_parts(path: &Path) -> (u64, u32) {
    let since = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .expect("a time")
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970");
    (since.as_secs(), since.subsec_nanos())
}

/// Puts a file's time back to the one Octo left: someone else's edit in the same second.
fn set_time(path: &Path, time: SystemTime) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("opens")
        .set_modified(time)
        .expect("the time set");
}

fn modified(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .expect("a time")
}

/// The edit journal's joins, as the album rule reads them: whether each still holds.
fn joins_hold(f: &Factory) -> Vec<bool> {
    use crate::services::library::album_rule::JoinSource;
    crate::services::library::join_evidence::JournalJoins::new(f.state.tag_edit_journal.clone())
        .joins()
        .into_iter()
        .map(|record| record.holds)
        .collect()
}

#[tokio::test]
async fn an_edit_is_stamped_at_a_whole_second_remembered_with_that_stamp_and_undone() {
    let f = Factory::new().await;
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "B");

    assert_eq!(state(&f.call("id=s1&action=retag&year=2001").await), "applied");

    assert_eq!(time_parts(&path).1, 0, "a whole second");
    let entry = f.state.tag_edit_journal.last("s1").expect("the edit");
    assert_eq!(entry.write_ticks_after % 10_000_000, 0);
    assert_eq!(
        entry
            .read_back
            .as_ref()
            .and_then(|back| back.get("year").cloned().flatten())
            .as_deref(),
        Some("2001")
    );
    assert!(f.state.edit_written.holds("s1"));
    assert_eq!(state(&f.call("id=s1&action=undo").await), "applied");
    assert_eq!(tag(&path, "year"), None);
}

#[tokio::test]
async fn a_join_is_stamped_and_its_journal_entries_hold_until_the_files_change() {
    let f = Factory::new().await;
    let (_lead, stray) = album_pair(&f, "Mezzanine (2)");

    assert_eq!(
        state(&f.call("id=stray&action=joinAlbum&like=lead&merges=1").await),
        "applied"
    );

    assert_eq!(time_parts(&stray).1, 0);
    assert_eq!(joins_hold(&f), [true]);
    assert_eq!(state(&f.call("id=stray&action=undo").await), "applied");
}

#[tokio::test]
async fn with_the_time_not_set_an_edit_and_its_undo_still_work_and_the_memory_takes_nothing() {
    let f = Factory::new().await;
    f.state.library_edits.use_stamper(
        crate::services::library::stamp_written::Stamper::default().setting_with(Arc::new(
            |_: &std::fs::File, _| Err(std::io::Error::other("refused")),
        )),
    );
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "B");

    assert_eq!(state(&f.call("id=s1&action=retag&year=2001").await), "applied");
    assert!(
        !f.state.edit_written.holds("s1"),
        "an unstamped write feeds nothing"
    );
    let entry = f.state.tag_edit_journal.last("s1").expect("the edit");
    assert_eq!(entry.size_after, size(&path) as i64);
    assert_eq!(state(&f.call("id=s1&action=undo").await), "applied");

    let (_lead, _stray) = album_pair(&f, "Mezzanine (2)");
    assert_eq!(
        state(&f.call("id=stray&action=joinAlbum&like=lead&merges=1").await),
        "applied"
    );
    assert_eq!(joins_hold(&f), [true]);
}

/// Changes a file the way someone else might within the second Octo stamped: the same size and
/// time, other tag values.
fn edited_alike(path: &Path, change: impl FnOnce(&mut TagFile)) {
    let (size_before, time) = (size(path), modified(path));
    let mut file = TagFile::open(path).expect("opens");
    change(&mut file);
    file.save_fixture().expect("saved");
    set_time(path, time);
    assert_eq!(size(path), size_before, "the same size, so only the values tell");
}

#[tokio::test]
async fn an_undo_leaves_alone_a_file_of_the_same_size_and_stamp_whose_values_changed() {
    // A tag edit: another year of the same length.
    let f = Factory::new().await;
    let path = f.song("s1", "A/B/Song.flac", "Song", "A", "B");
    assert_eq!(state(&f.call("id=s1&action=retag&year=2001").await), "applied");
    edited_alike(&path, |file| file.set_year(2002));
    assert_eq!(state(&f.call("id=s1&action=undo").await), "failed");
    assert_eq!(tag(&path, "year").as_deref(), Some("2002"));

    // A join: another album title of the same length.
    let (_lead, stray) = album_pair(&f, "Mezzanine (2)");
    assert_eq!(
        state(&f.call("id=stray&action=joinAlbum&like=lead&merges=1").await),
        "applied"
    );
    assert_eq!(kept(&stray).album.as_deref(), Some("Mezzanine"));
    edited_alike(&stray, |file| file.set_album(Some("Mezzanina")));
    let undo = f.call("id=stray&action=undo").await;
    assert_eq!(state(&undo), "failed", "{undo}");
}

#[tokio::test]
async fn an_undo_of_a_cover_leaves_alone_a_file_whose_picture_changed_in_the_same_second() {
    let f = Factory::with(|_| {}, Some(FoundCover::new(jpeg(600), "Apple Music", 600))).await;
    let path = f.song_with("s1", "A/B/One.flac", "One", "A", "B", Some("A"), 0, None);
    assert_eq!(state(&f.call("id=s1&action=cover").await), "applied");
    let ours = TagFile::open(&path).expect("opens").pictures()[0].data.clone();
    // Another picture of the very same size.
    let mut theirs = ours.clone();
    let last = theirs.len() - 3;
    theirs[last] ^= 0x5a;
    edited_alike(&path, |file| {
        file.set_pictures(&[octo_media::tags::TagPicture::front_cover(theirs, "image/jpeg")]);
    });
    assert_eq!(state(&f.call("id=s1&action=undo").await), "failed");
    assert!(!TagFile::open(&path).expect("opens").pictures().is_empty());
}

/// A file of `kind` (`flac`, `mp3`, `mp3v23`, `m4a`, `ogg`) at `relative`, known to Navidrome.
fn song_of_kind(f: &Factory, id: &str, relative: &str, kind: &str) -> PathBuf {
    let path = f.root.join(relative);
    let dir = path.parent().expect("a folder");
    std::fs::create_dir_all(dir).expect("folders");
    let name = path.file_name().expect("a name").to_string_lossy().into_owned();
    match kind {
        "flac" => std::fs::write(&path, crate::services::test_support::flac()).expect("written"),
        "mp3" => std::fs::write(&path, crate::services::test_support::mp3()).expect("written"),
        "mp3v23" => {
            // An ID3v2.3 tag with one title frame, then the audio: saves keep version 2.3.
            let frame_body = [&[0u8][..], b"x"].concat();
            let mut frame = b"TIT2".to_vec();
            frame.extend_from_slice(&(frame_body.len() as u32).to_be_bytes());
            frame.extend_from_slice(&[0, 0]);
            frame.extend_from_slice(&frame_body);
            let mut bytes = b"ID3".to_vec();
            bytes.extend_from_slice(&[3, 0, 0]);
            let n = frame.len() as u32;
            bytes.extend_from_slice(&[
                (n >> 21) as u8 & 0x7f,
                (n >> 14) as u8 & 0x7f,
                (n >> 7) as u8 & 0x7f,
                n as u8 & 0x7f,
            ]);
            bytes.extend_from_slice(&frame);
            bytes.extend_from_slice(&crate::services::test_support::mp3());
            std::fs::write(&path, bytes).expect("written");
        }
        "m4a" => crate::services::test_support::run_ffmpeg(
            dir,
            &format!("-f lavfi -i sine=frequency=440:duration=1 -c:a aac -b:a 64k {name}"),
        ),
        "ogg" => crate::services::test_support::run_ffmpeg(
            dir,
            &format!("-f lavfi -i sine=frequency=440:duration=1 -c:a vorbis -strict -2 -ac 2 {name}"),
        ),
        other => panic!("no kind {other}"),
    }
    {
        let mut file = TagFile::open(&path).expect("opens");
        file.set_title(Some("Song"));
        file.set_performers(&["Artist One".to_string(), "Artist Two".to_string()]);
        file.set_album(Some("Album"));
        file.set_album_artists(&["Artist One".to_string()]);
        file.set_year(1999);
        if kind != "m4a" {
            // A year that is not a whole number: a full date where the year lives.
            let date = octo_media::tags::tag_writer_extras::TagField {
                id3_frame: Some("TDRC"),
                id3_description: None,
                vorbis: "DATE",
                mp4: "DATE",
            };
            extras::set_text(&mut file, date, Some("1999-05-01"));
        }
        file.save_fixture().expect("saved");
    }
    if kind != "m4a" {
        assert_eq!(
            tag(&path, "year").as_deref(),
            Some("1999"),
            "{kind}: the year read from a date"
        );
    }
    f.navidrome.songs.lock().insert(
        id.to_string(),
        FakeSong {
            id: id.to_string(),
            relative_path: relative.to_string(),
            size: size(&path),
            title: "Song".into(),
            artist: "Artist One".into(),
            album: "Album".into(),
            album_artist: Some("Artist One".into()),
            library_id: None,
        },
    );
    path
}

#[tokio::test]
async fn every_untouched_write_undoes_in_every_format_whatever_form_the_tag_library_keeps() {
    if !crate::services::test_support::ffmpeg_available() {
        assert!(
            std::env::var_os("OCTO_TESTS_NEED_FFMPEG").is_none(),
            "ffmpeg is needed"
        );
        return;
    }
    let f = Factory::new().await;
    // The lead of every join: a compilation with a release date.
    let lead = f.song_with(
        "lead",
        "Various/Mixes/01 Lead.flac",
        "Lead",
        "Artist One",
        "Mixes",
        Some("Various Artists"),
        2004,
        None,
    );
    {
        let mut identity = kept(&lead);
        identity.compilation = true;
        identity.release_date = Some("2004-05-06".into());
        KeptIdentityTags::apply(&octo_media::tags::FixtureCommitter, &lead, &identity).expect("written");
    }
    f.rescanned("lead", size(&lead));
    for kind in ["flac", "mp3", "mp3v23", "m4a", "ogg"] {
        let extension = match kind {
            "mp3v23" => "mp3",
            other => other,
        };
        let id = format!("s-{kind}");
        let path = song_of_kind(&f, &id, &format!("Artist One/Album/{kind}.{extension}"), kind);

        // A genre the library joins its own way, a track number with a leading zero.
        let retag = f
            .call(&format!("id={id}&action=retag&genre=Rock%3BPop&track=03"))
            .await;
        assert_eq!(state(&retag), "applied", "{kind}: {retag}");
        let undo = f.call(&format!("id={id}&action=undo")).await;
        assert_eq!(state(&undo), "applied", "{kind}: {undo}");
        assert_eq!(tag(&path, "genre"), None, "{kind}");

        // A join copies the compilation flag and the release date in the file's own form.
        let join = f
            .call(&format!("id={id}&action=joinAlbum&like=lead&merges=1"))
            .await;
        assert_eq!(state(&join), "applied", "{kind}: {join}");
        assert!(kept(&path).compilation, "{kind}");
        let undo = f.call(&format!("id={id}&action=undo")).await;
        assert_eq!(state(&undo), "applied", "{kind}: {undo}");
    }
}

#[tokio::test]
async fn restore_and_swap_back_refuse_closed_root_and_route_mappings_with_pass() {
    use crate::services::gate::Target;
    use crate::services::gate::test_kit::ScriptedChecker;
    use crate::services::library::library_action_test_support::slash_root;
    use crate::services::library::{LibraryActionEntry, LibraryActionJournal, PathSource, ResolvedSongFile};

    let f = Factory::new().await;
    let song_path = f.song("s-closed", "A/B/Closed.flac", "Closed", "A", "B");
    let song_str = slash_root(&song_path);
    let music = slash_root(&f.root);

    // Move the song to the trash while the root is open so restore has a real trashed file.
    let moved = f.state.library_action_quarantine.move_file(
        &ResolvedSongFile {
            navidrome_id: "s-closed".into(),
            absolute_path: song_str.clone(),
            size_bytes: size(&song_path) as i64,
            title: "Closed".into(),
            artist: "A".into(),
            album: "B".into(),
            suffix: "flac".into(),
            duration_seconds: Some(180),
            source: PathSource::NativeApi,
            album_artist: None,
            raw_path: None,
            library_id: None,
        },
        &music,
        octo_core::settings::LibraryAction::Delete,
        "alice",
    );
    assert!(moved.moved, "{:?}", moved.error);
    let trash_path = moved.quarantine_path.expect("trash path");
    f.state.library_action_journal.record(LibraryActionEntry {
        key: LibraryActionJournal::make_key(octo_core::settings::LibraryAction::Delete, "s-closed", "1:1"),
        action: octo_core::settings::LibraryAction::Delete,
        navidrome_id: "s-closed".into(),
        username: "alice".into(),
        title: "Closed".into(),
        artist: "A".into(),
        album: "B".into(),
        source_path: Some(song_str.clone()),
        quarantine_path: Some(trash_path.clone()),
        resolution: Some(PathSource::NativeApi),
        state: StoredActionState::Applied,
        detail: Some("Removed.".into()),
        dry_run: false,
        at_utc: chrono::Utc::now(),
        history_kept: None,
        revealed_path: None,
        copy: false,
        download_allowed: false,
        denied_source: None,
        ..Default::default()
    });

    // Close the music root: both tag edits and restore refuse with folderunavailable.
    let checker = Arc::new(ScriptedChecker::new(f.root.clone(), f._dir.path().join("pool")));
    checker.set_wait(Target::MusicRoot, "The music folder is not answering.", false);
    f.state.placement_gate.set_checker(checker.clone());

    let edit_path = f.song("s-edit", "A/B/Edit.flac", "Edit", "A", "B");
    let edit_closed = f.call("id=s-edit&action=retag&year=2005").await;
    assert_eq!(state(&edit_closed), "folderunavailable", "{edit_closed}");
    assert_eq!(tag(&edit_path, "year"), None);

    let restore_closed = f.state.library_edits.app_restore("s-closed", "alice").await;
    assert_eq!(restore_closed.state, "folderunavailable", "{restore_closed:?}");
    assert!(!song_path.exists());
    assert!(Path::new(&trash_path).exists());

    // Reopen the music root: both tag edits and restore succeed through outer_loop.
    checker.set_pass(Target::MusicRoot);
    let restored = f.state.library_edits.app_restore("s-closed", "alice").await;
    assert_eq!(restored.state, "applied", "{restored:?}");
    assert!(song_path.exists());
    assert!(!Path::new(&trash_path).exists());
}
