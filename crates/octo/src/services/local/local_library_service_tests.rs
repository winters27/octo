//! Tests of the local library service and the `.mappings.json` contract. A wiremock server
//! stands in for Subsonic, answering every call with the scan status.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::sync::Arc;

use octo_core::models::domain::Song;
use octo_core::settings::{AppSettings, SettingsStore, SubsonicSettings};
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::subsonic::NavidromeIdentityService;

const SCAN_STATUS: &str =
    r#"{"subsonic-response":{"status":"ok","scanStatus":{"scanning":false,"count":100}}}"#;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/rust-migration/fixtures/state/music/.mappings.json"
);

struct Fixture {
    dir: tempfile::TempDir,
    server: MockServer,
    service: LocalLibraryService,
}

impl Fixture {
    async fn new() -> Fixture {
        Self::answering(SCAN_STATUS).await
    }

    async fn answering(body: &str) -> Fixture {
        let server = MockServer::builder().start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().expect("temp dir");
        let service = service_for(&server.uri(), dir.path());
        Fixture { dir, server, service }
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).to_string_lossy().into_owned()
    }

    fn mappings_file(&self) -> std::path::PathBuf {
        self.dir.path().join(".mappings.json")
    }
}

/// A file marked as the version Octo plays carries no proven recording, whoever kept it.
#[test]
fn a_file_kept_as_octo_plays_it_is_unproven() {
    for mark in [
        octo_core::fingerprint::verification::AS_OCTO_PLAYS_IT,
        octo_core::fingerprint::verification::KEPT_BY_YOU_AS_OCTO_PLAYS_IT,
    ] {
        let mapping = LocalSongMapping {
            proof_mark: Some(mark.to_string()),
            ..Default::default()
        };
        assert!(mapping.kept_unproven(), "{mark}");
    }
    assert!(!LocalSongMapping::default().kept_unproven());
}

fn service_for(url: &str, download_path: &std::path::Path) -> LocalLibraryService {
    let store = SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(url.to_string()),
            ..Default::default()
        },
        ..Default::default()
    });
    store.set_raw("Library:DownloadPath", Some(&download_path.to_string_lossy()));
    let settings = Arc::new(store);
    let http = crate::services::http_client_factory::default_client();
    LocalLibraryService::new(
        settings.clone(),
        http.clone(),
        Arc::new(ExternalIdRegistry::in_memory()),
        NavidromeIdentityService::new(settings, http),
    )
}

fn song(id: &str, title: &str, provider: Option<&str>, external_id: Option<&str>) -> Song {
    Song {
        id: id.into(),
        title: title.into(),
        artist: "Test Artist".into(),
        album: "Test Album".into(),
        external_provider: provider.map(str::to_string),
        external_id: external_id.map(str::to_string),
        ..Default::default()
    }
}

#[tokio::test]
async fn parse_song_id_with_external_id_returns_correct_parts() {
    let f = Fixture::new().await;
    let (is_external, provider, external_id) = f.service.parse_song_id("ext-deezer-123456");
    assert!(is_external);
    assert_eq!(provider.as_deref(), Some("deezer"));
    assert_eq!(external_id.as_deref(), Some("123456"));
}

#[tokio::test]
async fn parse_song_id_with_local_id_returns_not_external() {
    let f = Fixture::new().await;
    assert_eq!(f.service.parse_song_id("local-789"), (false, None, None));
}

#[tokio::test]
async fn parse_song_id_with_numeric_id_returns_not_external() {
    let f = Fixture::new().await;
    assert_eq!(f.service.parse_song_id("12345"), (false, None, None));
}

#[tokio::test]
async fn parse_song_id_opens_a_known_outside_songs_placeholder_album() {
    let f = Fixture::new().await;
    let song = f.service.core.id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("A".into()),
        title: Some("T".into()),
        ..Default::default()
    });
    let placeholder = format!("{song}-al");
    let (is_external, provider, kind, external_id) = f.service.parse_external_id(&placeholder);
    assert_eq!(
        (
            is_external,
            provider.as_deref(),
            kind.as_deref(),
            external_id.as_deref()
        ),
        (true, Some("soulseek"), Some("album"), Some(placeholder.as_str()))
    );
    assert_eq!(
        f.service.parse_external_id("unknown-song-al"),
        (false, None, None, None)
    );
}

#[tokio::test]
async fn get_local_path_for_external_song_when_not_registered_returns_null() {
    let f = Fixture::new().await;
    assert_eq!(
        f.service
            .get_local_path_for_external_song("deezer", "nonexistent")
            .await,
        None
    );
}

#[tokio::test]
async fn register_downloaded_song_then_get_local_path_returns_path() {
    let f = Fixture::new().await;
    let local_path = f.path("test-song.mp3");
    std::fs::write(&local_path, "fake audio content").expect("write");

    f.service
        .register_downloaded_song(
            &song("ext-deezer-123456", "Test Song", Some("deezer"), Some("123456")),
            &local_path,
        )
        .await
        .expect("registered");

    assert_eq!(
        f.service
            .get_local_path_for_external_song("deezer", "123456")
            .await,
        Some(local_path)
    );
}

#[tokio::test]
async fn get_local_path_for_external_song_when_file_deleted_returns_null() {
    let f = Fixture::new().await;
    let local_path = f.path("deleted-song.mp3");
    std::fs::write(&local_path, "fake audio content").expect("write");
    f.service
        .register_downloaded_song(
            &song(
                "ext-deezer-999999",
                "Deleted Song",
                Some("deezer"),
                Some("999999"),
            ),
            &local_path,
        )
        .await
        .expect("registered");
    std::fs::remove_file(&local_path).expect("delete");

    assert_eq!(
        f.service
            .get_local_path_for_external_song("deezer", "999999")
            .await,
        None
    );
}

#[tokio::test]
async fn register_downloaded_song_with_null_provider_does_nothing() {
    let f = Fixture::new().await;
    f.service
        .register_downloaded_song(
            &song("local-123", "Local Song", None, None),
            &f.path("local-song.mp3"),
        )
        .await
        .expect("does not fail");
    assert!(!f.mappings_file().exists());
}

#[tokio::test]
async fn trigger_library_scan_returns_true() {
    let f = Fixture::new().await;
    assert!(f.service.trigger_library_scan(false).await);
}

#[tokio::test]
async fn get_scan_status_returns_scan_status() {
    let f = Fixture::new().await;
    let status = f.service.get_scan_status().await.expect("a status");
    assert!(!status.scanning);
    assert_eq!(status.count, Some(100));
}

#[tokio::test]
async fn parse_song_id_various_inputs_returns_expected() {
    let f = Fixture::new().await;
    let cases: [(&str, bool, Option<&str>, Option<&str>); 8] = [
        ("ext-deezer-123", true, Some("deezer"), Some("123")),
        ("ext-spotify-abc123", true, Some("spotify"), Some("abc123")),
        ("ext-tidal-999-888", true, Some("tidal"), Some("999-888")),
        // New format - extracts numeric ID
        ("ext-deezer-song-123456", true, Some("deezer"), Some("123456")),
        ("123456", false, None, None),
        ("", false, None, None),
        ("ext-", false, None, None),
        ("ext-deezer", false, None, None),
    ];
    for (id, external, provider, external_id) in cases {
        let (is_external, p, e) = f.service.parse_song_id(id);
        assert_eq!(
            (is_external, p.as_deref(), e.as_deref()),
            (external, provider, external_id),
            "{id:?}"
        );
    }
}

#[tokio::test]
async fn parse_external_id_various_inputs_returns_expected() {
    let f = Fixture::new().await;
    type Case<'a> = (&'a str, bool, Option<&'a str>, Option<&'a str>, Option<&'a str>);
    let cases: [Case; 10] = [
        (
            "ext-deezer-song-123456",
            true,
            Some("deezer"),
            Some("song"),
            Some("123456"),
        ),
        (
            "ext-deezer-album-789012",
            true,
            Some("deezer"),
            Some("album"),
            Some("789012"),
        ),
        (
            "ext-deezer-artist-259",
            true,
            Some("deezer"),
            Some("artist"),
            Some("259"),
        ),
        (
            "ext-spotify-song-abc123",
            true,
            Some("spotify"),
            Some("song"),
            Some("abc123"),
        ),
        // Legacy format defaults to song
        ("ext-deezer-123", true, Some("deezer"), Some("song"), Some("123")),
        ("ext-tidal-999", true, Some("tidal"), Some("song"), Some("999")),
        ("123456", false, None, None, None),
        ("", false, None, None, None),
        ("ext-", false, None, None, None),
        ("ext-deezer", false, None, None, None),
    ];
    for (id, external, provider, kind, external_id) in cases {
        let (is_external, p, t, e) = f.service.parse_external_id(id);
        assert_eq!(
            (is_external, p.as_deref(), t.as_deref(), e.as_deref()),
            (external, provider, kind, external_id),
            "{id:?}"
        );
    }
}

// ---- One song id, several versions ------------------------------------------------------------

fn version_of(recording: &str) -> Song {
    Song {
        music_brainz_recording_id: Some(recording.into()),
        ..song("ext-soulseek-help", "Help!", Some("soulseek"), Some("help"))
    }
}

fn kept_for(user: &str) -> Option<KeptHeart> {
    Some(KeptHeart {
        users: vec![user.into()],
        ..Default::default()
    })
}

/// Two people hearted one song id and heard two mixes: each kept file is its own mapping, and
/// each person's lookup finds their own mix.
#[tokio::test]
async fn two_people_with_two_mixes_of_one_song_id_each_find_their_own() {
    let f = Fixture::new().await;
    let (mix_2009, mix_2015) = (f.path("Help 2009.flac"), f.path("Help 2015.flac"));
    std::fs::write(&mix_2009, "2009").expect("write");
    std::fs::write(&mix_2015, "2015").expect("write");
    f.service
        .register_downloaded_song_as(&version_of("rec-2009"), &mix_2009, kept_for("ana"))
        .await
        .expect("registered");
    f.service
        .register_downloaded_song_as(&version_of("rec-2015"), &mix_2015, kept_for("bo"))
        .await
        .expect("registered");

    let mine = |user: &'static str| {
        f.service
            .get_local_path_for_external_song_as(Some(user), "soulseek", "help")
    };
    assert_eq!(mine("ana").await, Some(mix_2009.clone()));
    assert_eq!(mine("bo").await, Some(mix_2015.clone()));
    // Someone who kept neither gets no other person's mix; with nobody named, the newest.
    assert_eq!(mine("cy").await, None);
    assert_eq!(
        f.service
            .get_local_path_for_external_song("soulseek", "help")
            .await,
        Some(mix_2015)
    );
    let keys: Vec<String> = f.service.mapping_keys_for_test().expect("read");
    assert_eq!(
        keys,
        [
            "soulseek:help#recording:rec-2009",
            "soulseek:help#recording:rec-2015"
        ]
    );
}

/// A version kept for nobody in particular (an import, a download before hearts kept versions)
/// is anyone's: a person with no version of their own finds it, and their own wins when there is
/// one.
#[tokio::test]
async fn a_version_kept_for_nobody_is_anyones_and_a_persons_own_comes_first() {
    let f = Fixture::new().await;
    let (plain, theirs) = (f.path("Help.mp3"), f.path("Help heard.m4a"));
    std::fs::write(&plain, "plain").expect("write");
    std::fs::write(&theirs, "theirs").expect("write");
    f.service
        .register_downloaded_song(&version_of("rec-2009"), &plain)
        .await
        .expect("registered");
    f.service
        .register_downloaded_song_as(&version_of("rec-2015"), &theirs, kept_for("ana"))
        .await
        .expect("registered");

    let mine = |user: &'static str| {
        f.service
            .get_local_path_for_external_song_as(Some(user), "soulseek", "help")
    };
    assert_eq!(mine("ana").await, Some(theirs));
    assert_eq!(mine("bo").await, Some(plain));
}

/// The same version downloaded again replaces its own mapping, whatever key it was saved under,
/// and a file that took another mapping's place on disk takes its mapping too: no song keeps two
/// mappings of one file or one version.
#[tokio::test]
async fn the_same_version_again_replaces_its_mapping_and_never_doubles_it() {
    let f = Fixture::new().await;
    let (first, again) = (f.path("Help.mp3"), f.path("Help.flac"));
    std::fs::write(&first, "mp3").expect("write");
    std::fs::write(&again, "flac").expect("write");
    // Saved as today's code saves it: the plain key, with its recording.
    f.service
        .insert_raw_for_test(
            "soulseek:help".to_string(),
            LocalSongMapping {
                external_provider: "soulseek".into(),
                external_id: "help".into(),
                local_path: first.clone(),
                music_brainz_recording_id: Some("rec-2009".into()),
                ..Default::default()
            },
        )
        .await;
    f.service
        .register_downloaded_song(&version_of("REC-2009"), &again)
        .await
        .expect("registered");

    let mappings = f.service.get_mappings().await;
    assert_eq!(mappings.len(), 1, "{mappings:?}");
    assert_eq!(mappings[0].local_path, again);

    // An unproven copy placed over that very file takes its place, mapping and all.
    f.service
        .register_downloaded_song(&song("x", "Help!", Some("soulseek"), Some("help")), &again)
        .await
        .expect("registered");
    let mappings = f.service.get_mappings().await;
    assert_eq!(mappings.len(), 1, "{mappings:?}");
    assert_eq!(mappings[0].music_brainz_recording_id, None);
}

/// Today's mappings file loads as it is, every mapping under its own key: a second version of one
/// of its songs is added beside it, and the file's own entries are written back unchanged.
#[tokio::test]
async fn todays_mappings_file_loads_unchanged_beside_a_second_version() {
    let text = std::fs::read_to_string(FIXTURE).expect("the fixture is in the repo");
    let f = Fixture::new().await;
    std::fs::write(f.mappings_file(), &text).expect("copy the fixture");
    assert_eq!(f.service.load_now_for_test().await, LoadState::Loaded);
    let other = f.path("Svefn-g-englar (live).flac");
    std::fs::write(&other, "live").expect("write");

    f.service
        .register_downloaded_song_as(
            &Song {
                music_brainz_recording_id: Some("live-take".into()),
                ..song(
                    "ext-soulseek-7YzXwVu6TsRq5PoN4mLk3J",
                    "Svefn-g-englar",
                    Some("soulseek"),
                    Some("7YzXwVu6TsRq5PoN4mLk3J"),
                )
            },
            &other,
            kept_for("ana"),
        )
        .await
        .expect("registered");

    let before: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&text).expect("the fixture parses");
    let after: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(f.mappings_file()).expect("written")).expect("parses");
    for (key, entry) in &before {
        assert_eq!(after.get(key), Some(entry), "{key} is written as it was");
    }
    assert!(after.contains_key("soulseek:7YzXwVu6TsRq5PoN4mLk3J#recording:live-take"));
    assert_eq!(after.len(), before.len() + 1);
}

// ---- The .mappings.json contract and the rest of the interface -----------------------------

/// The fixture is read and written back byte for byte, in its own key order.
#[tokio::test]
async fn the_mappings_fixture_round_trips_byte_for_byte() {
    let text = std::fs::read_to_string(FIXTURE).expect("the fixture is in the repo");
    let f = Fixture::new().await;
    std::fs::write(f.mappings_file(), &text).expect("copy the fixture");
    assert_eq!(f.service.load_now_for_test().await, LoadState::Loaded);

    let mappings = f.service.get_mappings().await;
    assert_eq!(mappings.len(), 2);
    assert_eq!(mappings[0].artist, "Sigur Rós");
    assert_eq!(mappings[1].source_peer, None);

    // A forget of a path nobody has writes nothing; saving again writes the same file.
    assert!(
        f.service
            .forget_mapping("/nowhere.flac")
            .await
            .expect("no write")
            .is_empty()
    );
    f.service.save_now_for_test().await.expect("saved");
    assert_eq!(
        std::fs::read_to_string(f.mappings_file()).expect("written"),
        text.trim_end_matches('\n')
    );
}

/// A file kept for Octo's own imitation of a play: an older build reads it under the same key and
/// mark, and when that build writes it back without the heart's own field, this build reads the
/// mark as Octo's record again. A file this build wrote says so by the field alone.
#[tokio::test]
async fn kept_hearts_survive_a_rollback() {
    use chrono::{TimeZone, Utc};
    use octo_core::fingerprint::heart_gate::{HeardRecord, HeardRecording, HeardSource};
    use octo_core::fingerprint::verification::AS_OCTO_PLAYS_IT;

    use crate::services::v2026_11_15 as old;

    let mapping = LocalSongMapping {
        external_provider: "soulseek".into(),
        external_id: "teardrop".into(),
        local_path: "/music/Massive Attack/Mezzanine/03 - Teardrop.m4a".into(),
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
        proof_mark: Some(AS_OCTO_PLAYS_IT.into()),
        heart: Some(KeptHeart {
            users: vec!["brandon".into()],
            recording: Some(HeardRecording {
                ids: vec!["rec-1".into()],
                title: "Teardrop".into(),
                artist: "Massive Attack".into(),
                ..Default::default()
            }),
            heard: Some(HeardRecord {
                heard_at: Utc.with_ymd_and_hms(2026, 11, 15, 9, 30, 0).unwrap(),
                source: HeardSource::Video {
                    id: "vid-2".into(),
                    size: Some(5_000_000),
                    content_type: "audio/webm".into(),
                    itag: Some(251),
                },
                sample_id: Some("sample-made".into()),
                seconds: None,
                server_made: true,
            }),
            as_heard: true,
            print: Some("AQADtEqk".into()),
            seconds: Some(330),
            server_made: true,
        }),
        ..Default::default()
    };
    let key = mapping.key();
    assert_eq!(key, "soulseek:teardrop#video:vid-2");
    let written = octo_core::json::to_string(&mapping);
    assert!(written.contains(r#""ServerMade":true"#), "{written}");
    assert!(written.contains(r#""Heard":{"#), "{written}");

    let older: old::LocalSongMapping = serde_json::from_str(&written).expect("an older build reads it");
    assert_eq!(older.key(), key);
    assert_eq!(older.proof_mark.as_deref(), Some("as Octo plays it"));
    let rewritten = serde_json::to_string(&older).expect("an older build writes it back");
    assert!(!rewritten.contains("ServerMade"), "{rewritten}");

    let f = Fixture::new().await;
    std::fs::write(f.mappings_file(), format!(r#"{{"{key}":{rewritten}}}"#)).expect("writes");
    assert_eq!(f.service.load_now_for_test().await, LoadState::Loaded);
    let loaded = f.service.get_mappings().await;
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].key(), key);
    assert_eq!(loaded[0].proof_mark.as_deref(), Some(AS_OCTO_PLAYS_IT));
    let heart = loaded[0].heart.as_ref().expect("the kept heart");
    assert!(heart.server_made, "the mark says Octo made the record");
    assert!(heart.heard.as_ref().is_some_and(|heard| heard.server_made));

    let mut unmarked = mapping.clone();
    unmarked.proof_mark = None;
    let f = Fixture::new().await;
    std::fs::write(
        f.mappings_file(),
        format!(r#"{{"{key}":{}}}"#, octo_core::json::to_string(&unmarked)),
    )
    .expect("writes");
    assert_eq!(f.service.load_now_for_test().await, LoadState::Loaded);
    let loaded = f.service.get_mappings().await;
    let heart = loaded[0].heart.as_ref().expect("the kept heart");
    assert!(heart.server_made, "the field says Octo made the record");
    assert!(heart.heard.as_ref().is_some_and(|heard| heard.server_made));
}

/// A forgotten path's slot is taken by the next download, as `Dictionary` reused it, and the
/// path matches ignoring case.
#[tokio::test]
async fn forget_mapping_drops_the_path_ignoring_case() {
    let f = Fixture::new().await;
    for (id, name) in [("1", "one.flac"), ("2", "two.flac"), ("3", "three.flac")] {
        f.service
            .register_downloaded_song(&song(id, name, Some("soulseek"), Some(id)), &f.path(name))
            .await
            .expect("registered");
    }

    let forgotten = f
        .service
        .forget_mapping(&f.path("TWO.FLAC"))
        .await
        .expect("written");
    assert_eq!(
        forgotten
            .iter()
            .map(|m| m.external_id.as_str())
            .collect::<Vec<_>>(),
        ["2"]
    );
    assert!(f.service.forget_mapping("  ").await.expect("nothing").is_empty());
    f.service
        .register_downloaded_song(
            &song("4", "four", Some("soulseek"), Some("4")),
            &f.path("four.flac"),
        )
        .await
        .expect("registered");

    let written = std::fs::read_to_string(f.mappings_file()).expect("written");
    let keys: Vec<&str> = written
        .lines()
        .filter(|line| line.starts_with("  \""))
        .map(|line| line.trim().split('"').nth(1).unwrap_or_default())
        .collect();
    assert_eq!(keys, ["soulseek:1", "soulseek:4", "soulseek:3"]);
}

/// One match by tags, however they are written; none when two files match, or when the file
/// is gone; the album only narrows when both sides have one.
#[tokio::test]
async fn find_mapping_by_tags_answers_only_an_unambiguous_file() {
    let f = Fixture::new().await;
    let first = f.path("Too Good.flac");
    std::fs::write(&first, [1]).expect("write");
    let mut too_good = song("1", "Too Good (feat. Rihanna)", Some("soulseek"), Some("1"));
    too_good.artist = "Drake".into();
    too_good.album = "Views".into();
    f.service
        .register_downloaded_song(&too_good, &first)
        .await
        .expect("registered");

    let found = f
        .service
        .find_mapping_by_tags(Some("Drake feat. Rihanna"), Some("Too Good"), None)
        .await
        .expect("found");
    assert_eq!(found.local_path, first);
    assert!(
        f.service
            .find_mapping_by_tags(Some("Drake"), Some("Too Good (feat. Rihanna)"), Some("Views"))
            .await
            .is_some()
    );
    assert!(
        f.service
            .find_mapping_by_tags(Some("Drake"), Some("Too Good (feat. Rihanna)"), Some("Scorpion"))
            .await
            .is_none()
    );
    assert!(
        f.service
            .find_mapping_by_tags(None, Some("Too Good"), None)
            .await
            .is_none()
    );

    // A second copy under another id makes it ambiguous.
    let second = f.path("Too Good (2).flac");
    std::fs::write(&second, [1]).expect("write");
    f.service
        .register_downloaded_song(
            &song("2", "Too Good (feat. Rihanna)", Some("youtube"), Some("2")),
            &second,
        )
        .await
        .expect("registered");
    let mut by_drake = song("2", "Too Good (feat. Rihanna)", Some("youtube"), Some("2"));
    by_drake.artist = "Drake".into();
    f.service
        .register_downloaded_song(&by_drake, &second)
        .await
        .expect("registered");
    assert!(
        f.service
            .find_mapping_by_tags(Some("Drake"), Some("Too Good"), None)
            .await
            .is_none()
    );
    std::fs::remove_file(&second).expect("delete");
    assert!(
        f.service
            .find_mapping_by_tags(Some("Drake"), Some("Too Good"), None)
            .await
            .is_some()
    );
}

/// A file that does not parse is moved aside, and the service starts empty rather than failing
/// every caller.
#[tokio::test]
async fn a_corrupt_mappings_file_is_moved_aside() {
    let f = Fixture::new().await;
    std::fs::write(f.mappings_file(), "{ not json").expect("write");
    assert_eq!(f.service.load_now_for_test().await, LoadState::Loaded);

    assert!(f.service.get_mappings().await.is_empty());
    assert!(!f.mappings_file().exists());
    let aside: Vec<String> = std::fs::read_dir(f.dir.path())
        .expect("list")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".mappings.json.corrupt-"))
        .collect();
    assert_eq!(aside.len(), 1, "{aside:?}");
}

/// A JSON `null` file is no mappings, as `?? new Dictionary` made it.
#[tokio::test]
async fn a_null_mappings_file_is_empty() {
    let f = Fixture::new().await;
    std::fs::write(f.mappings_file(), "null").expect("write");
    assert_eq!(f.service.load_now_for_test().await, LoadState::Loaded);
    assert!(f.service.get_mappings().await.is_empty());
    assert!(f.mappings_file().exists());
}

/// The second scan within 30 s is debounced (and reported as triggered); a forced one is not.
#[tokio::test]
async fn a_scan_soon_after_another_is_debounced_unless_forced() {
    let f = Fixture::new().await;
    assert!(f.service.trigger_library_scan(false).await);
    assert!(f.service.trigger_library_scan(false).await);
    assert_eq!(
        crate::services::test_support::received(&f.server)
            .await
            .iter()
            .filter(|r| r.url.path() == "/rest/startScan")
            .count(),
        1
    );
    assert!(f.service.trigger_library_scan(true).await);
    assert_eq!(
        crate::services::test_support::received(&f.server)
            .await
            .iter()
            .filter(|r| r.url.path() == "/rest/startScan")
            .count(),
        2
    );
}

/// A refused scan is false; a status of the wrong shape is none.
#[tokio::test]
async fn a_refused_scan_and_an_odd_status() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().expect("temp dir");
    let service = service_for(&server.uri(), dir.path());
    assert!(!service.trigger_library_scan(true).await);
    assert!(service.get_scan_status().await.is_none());

    let odd = Fixture::answering(r#"{"subsonic-response":{"scanStatus":{"scanning":"no"}}}"#).await;
    assert!(odd.service.get_scan_status().await.is_none());
    let bare = Fixture::answering(r#"{"subsonic-response":{"status":"ok"}}"#).await;
    assert!(bare.service.get_scan_status().await.is_none());
}

/// Navidrome answers getScanStatus only with a sign-in, so it carries the admin identity
/// startScan uses; without one it is the bare call.
#[tokio::test]
async fn get_scan_status_signs_in_as_the_admin_identity() {
    let f = Fixture::new().await;
    let store = SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(f.server.uri()),
            ..Default::default()
        },
        ..Default::default()
    });
    store.set_raw("Library:DownloadPath", Some(&f.dir.path().to_string_lossy()));
    let settings = Arc::new(store);
    let http = crate::services::http_client_factory::default_client();
    let identity = NavidromeIdentityService::new(settings.clone(), http.clone());
    identity.capture_login(
        br#"{"token":"jwt-1","isAdmin":true,"username":"the admin","subsonicToken":"tok","subsonicSalt":"salt"}"#,
    );
    let service = LocalLibraryService::new(
        settings,
        http,
        Arc::new(ExternalIdRegistry::in_memory()),
        identity,
    );
    assert_eq!(
        service.get_scan_status().await.expect("a status").count,
        Some(100)
    );
    assert!(f.service.get_scan_status().await.is_some());

    let asked: Vec<String> = crate::services::test_support::received(&f.server)
        .await
        .iter()
        .filter(|r| r.url.path() == "/rest/getScanStatus")
        .map(|r| r.url.query().unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        asked,
        ["f=json&c=octo&v=1.16.1&u=the%20admin&t=tok&s=salt", "f=json"]
    );
}

/// `TryGetInt32`: a count past an Int32 or with a fraction is none, the scan still read; a
/// count that is not a number at all fails the read.
#[tokio::test]
async fn a_scan_count_that_is_not_an_int32_is_none() {
    for body in [
        r#"{"subsonic-response":{"scanStatus":{"scanning":true,"count":3000000000}}}"#,
        r#"{"subsonic-response":{"scanStatus":{"scanning":true,"count":1.5}}}"#,
    ] {
        let f = Fixture::answering(body).await;
        let status = f.service.get_scan_status().await.expect("a status");
        assert!(status.scanning, "{body}");
        assert_eq!(status.count, None, "{body}");
    }
    let f = Fixture::answering(r#"{"subsonic-response":{"scanStatus":{"scanning":true,"count":"5"}}}"#).await;
    assert!(f.service.get_scan_status().await.is_none());
}

/// A ping names the server even when Navidrome refused the sign-in; nothing answering is none.
#[tokio::test]
async fn get_server_info_reads_the_ping_envelope() {
    let f = Fixture::answering(
        r#"{"subsonic-response":{"status":"failed","version":"1.16.1","type":"navidrome","serverVersion":"0.64.2 (abc)","error":{"code":40}}}"#,
    )
    .await;
    let info = f.service.get_server_info().await.expect("an answer");
    assert!(info.is_navidrome());
    assert_eq!(info.version(), Some((0, 64, 2)));
    assert!(
        crate::services::test_support::received(&f.server)
            .await
            .iter()
            .any(|r| r.url.path() == "/rest/ping")
    );

    let not_subsonic = Fixture::answering("<html>not here</html>").await;
    assert!(not_subsonic.service.get_server_info().await.is_none());
}

/// A 200 whose envelope says "failed" (a sign-in Navidrome refused) started no scan.
#[tokio::test]
async fn a_scan_answer_that_failed_is_no_scan() {
    let f = Fixture::answering(r#"{"subsonic-response":{"status":"failed","error":{"code":40}}}"#).await;
    assert!(!f.service.trigger_library_scan(true).await);
    let not_json = Fixture::answering("<html>ok</html>").await;
    assert!(!not_json.service.trigger_library_scan(true).await);
}

/// Navidrome's last scan time and length, which say when that scan started.
#[tokio::test]
async fn scan_status_reads_when_the_last_scan_ran() {
    let f = Fixture::answering(
        r#"{"subsonic-response":{"status":"ok","scanStatus":{"scanning":false,"count":12,"folderCount":3,"lastScan":"2026-10-09T10:15:30+02:00","elapsedTime":30000000000}}}"#,
    )
    .await;
    let status = f.service.get_scan_status().await.expect("a status");
    assert_eq!(status.count, Some(12));
    assert_eq!(status.folder_count, Some(3));
    assert_eq!(status.elapsed_time, Some(30_000_000_000));
    assert_eq!(
        status.last_scan_started_at().expect("a start").to_rfc3339(),
        "2026-10-09T08:15:00+00:00"
    );
}

/// While the tidy holds scans, Octo's own triggers wait; the holder's own scan goes, and the
/// last release says a held one is owed.
#[tokio::test]
async fn held_scans_wait_and_the_holder_still_scans() {
    async fn starts(f: &Fixture) -> usize {
        crate::services::test_support::received(&f.server)
            .await
            .iter()
            .filter(|r| r.url.path() == "/rest/startScan")
            .count()
    }
    let f = Fixture::new().await;
    let hold = f.service.scan_hold().expect("a hold").hold();

    assert!(f.service.trigger_library_scan(true).await);
    assert_eq!(starts(&f).await, 0);
    assert!(f.service.start_scan().await);
    assert_eq!(starts(&f).await, 1);
    assert!(hold.release());
    assert!(f.service.trigger_library_scan(true).await);
    assert_eq!(starts(&f).await, 2);
}

/// The tidy moves a folder; every mapping inside it follows, on disk too, so the existing-file
/// check still finds the song after a restart.
#[tokio::test]
async fn update_local_path_the_mapping_follows_a_moved_folder() {
    let f = Fixture::new().await;
    let song = Song {
        title: "Session".into(),
        artist: "Bizarrap, Rauw Alejandro".into(),
        external_provider: Some("deezer".into()),
        external_id: Some("4242".into()),
        ..Song::default()
    };
    let from = f.path("Bizarrap, Rauw Alejandro/Album");
    let to = f.path("Bizarrap/Album");
    std::fs::create_dir_all(&to).expect("made");
    std::fs::write(format!("{to}/Session.flac"), "moved").expect("written");
    f.service
        .register_downloaded_song(&song, &format!("{from}/Session.flac"))
        .await
        .expect("registered");

    assert_eq!(f.service.update_local_path(&from, &to).await.expect("saved"), 1);
    assert_eq!(f.service.update_local_path(&from, &to).await.expect("saved"), 0);

    assert_eq!(
        f.service.get_local_path_for_external_song("deezer", "4242").await,
        Some(format!("{to}/Session.flac"))
    );
    let on_disk = std::fs::read_to_string(f.mappings_file()).expect("written");
    assert!(on_disk.contains("Bizarrap/Album/Session.flac"), "{on_disk}");
}

/// A batch of moves writes the mappings once, and each move sees the ones before it: a song
/// moved from `A` to `B` and then on to `C` is found in `C`.
#[tokio::test]
async fn update_local_paths_saves_once_and_follows_each_move_in_order() {
    let f = Fixture::new().await;
    let song = |id: &str| Song {
        title: format!("Song {id}"),
        artist: "Artist".into(),
        external_provider: Some("deezer".into()),
        external_id: Some(id.into()),
        ..Song::default()
    };
    let (a, b, c) = (f.path("Artist/A"), f.path("Artist/B"), f.path("Artist/C"));
    // The files are where the moves put them.
    std::fs::create_dir_all(&c).expect("made");
    std::fs::create_dir_all(f.path("Other")).expect("made");
    std::fs::write(format!("{c}/1.flac"), "moved").expect("written");
    std::fs::write(f.path("Other/Two.flac"), "moved").expect("written");
    f.service
        .register_downloaded_song(&song("1"), &format!("{a}/1.flac"))
        .await
        .expect("registered");
    f.service
        .register_downloaded_song(&song("2"), &f.path("Other/2.flac"))
        .await
        .expect("registered");
    let before = f.service.saves();

    let moved = f
        .service
        .update_local_paths(&[
            (a.clone(), b.clone()),
            (b.clone(), c.clone()),
            (f.path("Other/2.flac"), f.path("Other/Two.flac")),
        ])
        .await
        .expect("saved");

    assert_eq!(moved, 3);
    assert_eq!(f.service.saves(), before + 1, "one write for the whole batch");
    assert_eq!(
        f.service.get_local_path_for_external_song("deezer", "1").await,
        Some(format!("{c}/1.flac"))
    );
    assert_eq!(
        f.service.get_local_path_for_external_song("deezer", "2").await,
        Some(f.path("Other/Two.flac"))
    );
    let on_disk = std::fs::read_to_string(f.mappings_file()).expect("written");
    assert!(on_disk.contains("Artist/C/1.flac"), "{on_disk}");
    assert_eq!(f.service.update_local_paths(&[]).await.expect("nothing"), 0);
    assert_eq!(f.service.saves(), before + 1);
}

// ---- Scans of one library ----

/// A Navidrome that signs the admin in and counts `startScan` calls per library.
async fn scanning_navidrome() -> MockServer {
    use wiremock::matchers::{method, path};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"token":"jwt","isAdmin":true,"username":"admin","subsonicToken":"tok","subsonicSalt":"salt"}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/startScan"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SCAN_STATUS))
        .mount(&server)
        .await;
    server
}

async fn scans_of(server: &MockServer, library: &str) -> usize {
    server
        .received_requests()
        .await
        .expect("recorded")
        .iter()
        .filter(|r| r.url.path() == "/rest/startScan")
        .filter(|r| r.url.query_pairs().any(|(k, v)| k == "target" && v == library))
        .count()
}

fn admin_service(url: &str, dir: &std::path::Path) -> LocalLibraryService {
    let store = SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(url.to_string()),
            admin_username: Some("admin".into()),
            admin_password: Some("pw".into()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    });
    store.set_raw("Library:DownloadPath", Some(&dir.to_string_lossy()));
    let settings = Arc::new(store);
    let http = crate::services::http_client_factory::default_client();
    LocalLibraryService::new(
        settings.clone(),
        http.clone(),
        Arc::new(ExternalIdRegistry::new(None::<std::path::PathBuf>)),
        NavidromeIdentityService::new(settings, http),
    )
}

#[tokio::test]
async fn targeted_scan_is_debounced_per_library() {
    let server = scanning_navidrome().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let notice = Arc::new(tokio::sync::Notify::new());
    let service = admin_service(&server.uri(), dir.path())
        .with_scan_window(std::time::Duration::from_millis(300))
        .with_scan_notice(notice.clone());

    // The first call for a library scans at once; another library is not held up by it.
    assert!(service.trigger_library_scan_of(3).await);
    assert!(service.trigger_library_scan_of(4).await);
    assert_eq!(scans_of(&server, "3:").await, 1);
    assert_eq!(scans_of(&server, "4:").await, 1);
    // The scan told the library index.
    tokio::time::timeout(std::time::Duration::from_secs(1), notice.notified())
        .await
        .expect("notified");

    // Calls inside the window are never dropped: they fold into one more scan after it.
    assert!(service.trigger_library_scan_of(3).await);
    assert!(service.trigger_library_scan_of(3).await);
    assert_eq!(
        scans_of(&server, "3:").await,
        1,
        "nothing more before the window ends"
    );
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert_eq!(
        scans_of(&server, "3:").await,
        2,
        "one trailing scan for both calls"
    );
    assert_eq!(scans_of(&server, "4:").await, 1);

    // After the trailing scan the window starts again from it.
    assert!(service.trigger_library_scan_of(3).await);
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert_eq!(scans_of(&server, "3:").await, 3);
}

#[tokio::test]
async fn a_full_scan_tells_the_library_index() {
    let f = Fixture::new().await;
    let notice = Arc::new(tokio::sync::Notify::new());
    let service = service_for(&f.server.uri(), f.dir.path()).with_scan_notice(notice.clone());
    assert!(service.trigger_library_scan(true).await);
    tokio::time::timeout(std::time::Duration::from_secs(1), notice.notified())
        .await
        .expect("notified");
}

/// One scan Octo starts reaches every notice, the library index's and the
/// own library's, whether it is a full scan or one library's.
#[tokio::test]
async fn a_scan_tells_the_library_index_and_the_own_library() {
    let f = Fixture::new().await;
    let family = Arc::new(tokio::sync::Notify::new());
    let own = Arc::new(tokio::sync::Notify::new());
    let service = service_for(&f.server.uri(), f.dir.path())
        .with_scan_notice(family.clone())
        .with_scan_notice(own.clone());
    assert!(service.trigger_library_scan(true).await);
    tokio::time::timeout(std::time::Duration::from_secs(1), family.notified())
        .await
        .expect("the library index heard it");
    tokio::time::timeout(std::time::Duration::from_secs(1), own.notified())
        .await
        .expect("the own library heard it");

    let server = scanning_navidrome().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let family = Arc::new(tokio::sync::Notify::new());
    let own = Arc::new(tokio::sync::Notify::new());
    let service = admin_service(&server.uri(), dir.path())
        .with_scan_notice(family.clone())
        .with_scan_notice(own.clone());
    assert!(service.trigger_library_scan_of(3).await);
    tokio::time::timeout(std::time::Duration::from_secs(1), family.notified())
        .await
        .expect("the library index heard the targeted scan");
    tokio::time::timeout(std::time::Duration::from_secs(1), own.notified())
        .await
        .expect("the own library heard the targeted scan");
}

#[tokio::test]
async fn the_mapping_paths_hook_hears_every_path_a_mapping_write_touches_after_the_lock() {
    let f = Fixture::new().await;
    let service = Arc::new(service_for(&f.server.uri(), f.dir.path()));
    let told: Arc<parking_lot::Mutex<Vec<String>>> = Arc::default();
    let (into, weak) = (told.clone(), Arc::downgrade(&service));
    service.on_mapping_paths(Arc::new(move |paths: &[String]| {
        if let Some(service) = weak.upgrade() {
            assert!(service.is_mappings_lock_free(), "told after the mappings' lock");
        }
        into.lock().extend_from_slice(paths);
    }));
    assert!(service.has_mapping_paths());
    let one = f.path("hook-one.flac");
    std::fs::write(&one, b"x").expect("written");
    service
        .register_downloaded_song(&song("s", "Title", Some("soulseek"), Some("hook-1")), &one)
        .await
        .expect("registered");
    let moved = f.path("hook-moved.flac");
    std::fs::rename(&one, &moved).expect("moved");
    service.update_local_path(&one, &moved).await.expect("updated");
    service.forget_mapping(&moved).await.expect("forgotten");
    assert_eq!(*told.lock(), [one.clone(), one, moved.clone(), moved]);

    // A mapped file found gone is stamped and told once, however often the song is read.
    let gone = f.path("hook-gone.flac");
    std::fs::write(&gone, b"x").expect("written");
    service
        .register_downloaded_song(&song("s", "Gone", Some("soulseek"), Some("hook-2")), &gone)
        .await
        .expect("registered");
    std::fs::remove_file(&gone).expect("removed");
    told.lock().clear();
    assert!(service.kept_version(None, "soulseek", "hook-2", true).is_none());
    assert!(service.kept_version(None, "soulseek", "hook-2", true).is_none());
    assert_eq!(*told.lock(), [gone]);
}

#[tokio::test]
async fn every_mapping_writer_reaches_the_by_song_index_and_stamps_the_song() {
    let f = Fixture::new().await;
    let one = f.path("one.flac");
    std::fs::write(&one, b"x").expect("written");
    let kept = |f: &Fixture| f.service.kept_version(None, "soulseek", "ext-1", false);
    // register
    f.service
        .register_downloaded_song(&song("s", "Title", Some("soulseek"), Some("ext-1")), &one)
        .await
        .expect("registered");
    assert_eq!(kept(&f).map(|file| file.path), Some(one.clone()));
    // update_local_paths
    let moved = f.path("moved.flac");
    std::fs::rename(&one, &moved).expect("moved");
    f.service.update_local_path(&one, &moved).await.expect("updated");
    assert_eq!(kept(&f).map(|file| file.path), Some(moved.clone()));
    assert_eq!(kept(&f).map(|file| file.suffix), Some("flac".to_string()));
    // forget_mapping
    let dropped = f.service.forget_mapping(&moved).await.expect("forgotten");
    assert!(kept(&f).is_none());
    // restore_mappings
    f.service
        .restore_mappings(&dropped, &moved)
        .await
        .expect("restored");
    assert!(kept(&f).is_some());
    // forget_mapping_keyed
    let key = f.service.get_mappings().await[0].key();
    assert!(f.service.forget_mapping_keyed(&key).await.expect("forgotten"));
    assert!(kept(&f).is_none());
    // load: a service over the same file reads the index from it.
    f.service
        .register_downloaded_song(&song("s", "Title", Some("soulseek"), Some("ext-1")), &moved)
        .await
        .expect("registered");
    let again = service_for(&f.server.uri(), f.dir.path());
    assert_eq!(again.load_now_for_test().await, LoadState::Loaded);
    assert!(again.kept_version(None, "soulseek", "ext-1", false).is_some());
    // With the disk looked at, a file gone is left out; without, the index answers as it is.
    std::fs::remove_file(&moved).expect("removed");
    assert!(again.kept_version(None, "soulseek", "ext-1", false).is_some());
    assert!(again.kept_version(None, "soulseek", "ext-1", true).is_none());
}

#[tokio::test]
async fn a_listeners_own_version_comes_first_then_one_kept_for_nobody() {
    let f = Fixture::new().await;
    let plain = f.path("plain.flac");
    let theirs = f.path("theirs.flac");
    std::fs::write(&plain, b"x").expect("written");
    std::fs::write(&theirs, b"x").expect("written");
    let s = song("s", "Title", Some("soulseek"), Some("ext-2"));
    f.service
        .register_downloaded_song(&s, &plain)
        .await
        .expect("registered");
    // A version of its own (a proven recording), kept beside the plain one.
    let proven = Song {
        music_brainz_recording_id: Some("mbid-ann".into()),
        ..s.clone()
    };
    f.service
        .register_downloaded_song_as(
            &proven,
            &theirs,
            Some(KeptHeart {
                users: vec!["ann".into()],
                recording: Some(octo_core::fingerprint::heart_gate::HeardRecording {
                    ids: vec!["mbid-ann".into()],
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await
        .expect("registered");
    let pick = |user: Option<&str>| {
        f.service
            .kept_version(user, "soulseek", "ext-2", true)
            .map(|file| file.path)
    };
    assert_eq!(pick(Some("Ann")), Some(theirs.clone()));
    assert_eq!(pick(Some("bob")), Some(plain.clone()), "one kept for nobody");
    assert_eq!(pick(None), Some(plain));
}

#[tokio::test]
async fn a_mapping_change_stamps_the_registered_song_after_the_lock_goes() {
    let f = Fixture::new().await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = registry.register(octo_core::soulseek::SoulseekRouting {
        kind: octo_core::soulseek::RoutingKind::Song,
        artist: Some("Test Artist".into()),
        title: Some("Title".into()),
        ..Default::default()
    });
    let settings = Arc::new({
        let store = SettingsStore::for_tests(AppSettings::default());
        store.set_raw("Library:DownloadPath", Some(&f.dir.path().to_string_lossy()));
        store
    });
    let http = crate::services::http_client_factory::default_client();
    let service = LocalLibraryService::new(
        settings.clone(),
        http.clone(),
        Arc::clone(&registry),
        NavidromeIdentityService::new(settings, http),
    );
    let path = f.path("stamped.flac");
    std::fs::write(&path, b"x").expect("written");
    assert!(
        registry
            .lookup(&id)
            .expect("known")
            .snapshot()
            .facts_changed_at
            .is_none()
    );
    service
        .register_downloaded_song(&song("s", "Title", Some("soulseek"), Some(&id)), &path)
        .await
        .expect("registered");
    assert!(
        registry
            .lookup(&id)
            .expect("known")
            .snapshot()
            .facts_changed_at
            .is_some()
    );
}

// ---- Lock-free I/O, first-load outer loop, save coalescing, and failed-load reload ----------

/// Blocking gate used by tests to hold a blocking-thread hook until released without wall-clock
/// sleeps.
struct SyncGate {
    entered: tokio::sync::Notify,
    entered_count: std::sync::atomic::AtomicUsize,
    release: (std::sync::Mutex<bool>, std::sync::Condvar),
}

impl SyncGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: tokio::sync::Notify::new(),
            entered_count: std::sync::atomic::AtomicUsize::new(0),
            release: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
        })
    }

    fn enter_and_wait(&self) {
        self.entered_count
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.entered.notify_waiters();
        let (lock, cv) = &self.release;
        let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
        while !*released {
            released = cv.wait(released).unwrap_or_else(|p| p.into_inner());
        }
    }

    async fn wait_entered(&self, count: usize) {
        loop {
            let notified = self.entered.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.entered_count.load(std::sync::atomic::Ordering::Acquire) >= count {
                return;
            }
            notified.await;
        }
    }

    fn release(&self) {
        let (lock, cv) = &self.release;
        let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
        *released = true;
        cv.notify_all();
    }
}

fn gated_service(tg: &crate::services::gate::test_kit::TestGate) -> Arc<LocalLibraryService> {
    let http = crate::services::http_client_factory::default_client();
    let nav_identity = NavidromeIdentityService::new(Arc::clone(&tg.settings), http.clone());
    Arc::new(LocalLibraryService::with_music_folder(
        Arc::clone(&tg.settings),
        http,
        Arc::new(ExternalIdRegistry::in_memory()),
        nav_identity,
        tg.music_folder.clone(),
    ))
}

#[tokio::test]
async fn first_load_waits_on_closed_root_while_readers_return_and_writers_error() {
    use crate::services::gate::Target;
    use crate::services::gate::test_kit::{ManualProbeSleeper, TestGate};

    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let track = music.path().join("kept.flac");
    std::fs::write(&track, b"audio").expect("write track");
    let track_str = track.to_string_lossy().into_owned();

    // Seed `.mappings.json` on disk before startup.
    let seeded = LocalSongMapping {
        external_provider: "soulseek".into(),
        external_id: "song-1".into(),
        local_path: track_str.clone(),
        title: "Kept Song".into(),
        artist: "Kept Artist".into(),
        album: "Kept Album".into(),
        ..Default::default()
    };
    let seeded_json = format!(
        r#"{{"{}":{}}}"#,
        seeded.key(),
        octo_core::json::to_string(&seeded)
    );
    std::fs::write(music.path().join(".mappings.json"), seeded_json).expect("write mappings");

    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker
        .set_wait(Target::MusicRoot, "Music folder offline at boot.", false);

    let service = gated_service(&tg);
    service.start_initial_load(tg.parts());

    // Wait until the first-load outer loop checks the root and parks on the probe loop.
    sleeper.wait_next_sleep().await;
    assert_eq!(service.loaded().current(), LoadState::Loading);
    assert_eq!(tg.gate.parked(Target::MusicRoot), 1);

    // Readers never wait while Loading.
    assert!(service.get_mappings().await.is_empty());
    assert_eq!(
        service
            .get_local_path_for_external_song("soulseek", "song-1")
            .await,
        None
    );
    assert_eq!(
        service
            .find_mapping_by_tags(Some("Kept Artist"), Some("Kept Song"), None)
            .await,
        None
    );
    assert_eq!(service.kept_version(None, "soulseek", "song-1", true), None);

    // Writers return Err immediately while Loading.
    let err = service
        .register_downloaded_song(&song("s", "Other", Some("soulseek"), Some("song-2")), &track_str)
        .await
        .expect_err("writer refuses while loading");
    assert!(
        err.to_string().contains("could not be written"),
        "unexpected error: {err}"
    );
    assert!(service.forget_mapping(&track_str).await.is_err());
    assert!(service.forget_mapping_keyed("soulseek:song-1").await.is_err());
    assert!(service.restore_mappings(&[seeded], &track_str).await.is_err());
    assert!(service.update_local_path(&track_str, &track_str).await.is_err());

    // A deciding outer loop awaits the load holding no locks (Unlocked is borrowed mutably).
    let waiting_service = Arc::clone(&service);
    let mut waiter_unlocked = tg.mint_unlocked();
    let waiter = tokio::spawn(async move {
        let state = waiting_service.await_loaded(&mut waiter_unlocked).await;
        (state, waiter_unlocked)
    });
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());

    // Zero gated locks are held while the deciding loop waits.
    let probe_u = tg.mint_unlocked();
    let lref = crate::services::gate::LocksRef::from_unlocked(&probe_u);
    assert!(lref.try_download_permit().is_ok());
    assert!(lref.try_write_share().is_some());
    assert!(lref.try_placement_lock().is_some());

    // Root returns: probe loop wakes the parked first load, which finishes and unblocks the waiter.
    tg.checker.set_pass(Target::MusicRoot);
    tg.gate.watch_event(Target::MusicRoot);

    let (final_state, _u) = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("waiter unblocked")
        .expect("waiter joined");
    assert_eq!(final_state, LoadState::Loaded);
    assert_eq!(service.loaded().current(), LoadState::Loaded);
    assert_eq!(
        service
            .get_local_path_for_external_song("soulseek", "song-1")
            .await,
        Some(track_str)
    );
}

#[tokio::test]
async fn held_save_frees_readers_and_coalesces_queued_writers_after_save_lock() {
    let f = Fixture::new().await;
    let service = Arc::new(service_for(&f.server.uri(), f.dir.path()));
    assert_eq!(service.load_now_for_test().await, LoadState::Loaded);

    let one = f.path("one.flac");
    let two = f.path("two.flac");
    let three = f.path("three.flac");
    let four = f.path("four.flac");
    for p in [&one, &two, &three, &four] {
        std::fs::write(p, b"audio").expect("write");
    }
    for (id, p) in [("1", &one), ("2", &two), ("3", &three), ("4", &four)] {
        service
            .register_downloaded_song(&song(id, &format!("Song {id}"), Some("soulseek"), Some(id)), p)
            .await
            .expect("seeded");
    }

    let saves_before = service.saves();
    let save_gate = SyncGate::new();
    let events: Arc<parking_lot::Mutex<Vec<String>>> = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let hold_first = Arc::new(std::sync::atomic::AtomicBool::new(true));

    {
        let events_lock = Arc::clone(&events);
        let events_snap = Arc::clone(&events);
        let gate_ref = Arc::clone(&save_gate);
        let hold_flag = Arc::clone(&hold_first);
        service.set_seams(MappingsSeams {
            on_save_lock: Some(Arc::new(move || {
                events_lock.lock().push("save_lock".to_string());
            })),
            on_snapshot: Some(Arc::new(move |generation| {
                events_snap.lock().push(format!("snapshot:{generation}"));
            })),
            before_save_io: Some(Arc::new(move |_gen| {
                if hold_flag.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    gate_ref.enter_and_wait();
                }
            })),
            ..Default::default()
        });
    }

    // Writer 1 starts saving and is held inside disk I/O.
    let s1 = Arc::clone(&service);
    let one_clone = one.clone();
    let w1 = tokio::spawn(async move { s1.forget_mapping(&one_clone).await });
    save_gate.wait_entered(1).await;

    // While Writer 1's save is held, every reader returns immediately with the data lock free.
    assert!(service.is_mappings_lock_free());
    let live = service.get_mappings().await;
    assert_eq!(live.len(), 3);
    assert_eq!(
        service.get_local_path_for_external_song("soulseek", "4").await,
        Some(four.clone())
    );
    assert!(
        service
            .find_mapping_by_tags(Some("Test Artist"), Some("Song 4"), None)
            .await
            .is_some()
    );

    // Writers 2 and 3 mutate memory and queue behind save_lock without taking any JSON snapshot yet.
    let s2 = Arc::clone(&service);
    let two_clone = two.clone();
    let w2 = tokio::spawn(async move { s2.forget_mapping(&two_clone).await });
    let s3 = Arc::clone(&service);
    let three_clone = three.clone();
    let w3 = tokio::spawn(async move { s3.forget_mapping(&three_clone).await });

    // Wait until both mutations have landed in memory (showing both queued behind save_lock).
    tokio::time::timeout(Duration::from_secs(2), async {
        while service.get_mappings().await.len() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both queued writers mutated memory");
    assert!(!w2.is_finished());
    assert!(!w3.is_finished());

    // Only Writer 1 has snapshotted so far; neither queued writer took a snapshot before save_lock.
    {
        let log = events.lock();
        let snap_count = log.iter().filter(|e| e.starts_with("snapshot:")).count();
        assert_eq!(
            snap_count, 1,
            "queued writers must not snapshot before save_lock: {log:?}"
        );
    }

    // Release Writer 1's held save; one more save covers both Writer 2 and Writer 3, and the
    // third writer sees its generation already saved and skips writing.
    save_gate.release();
    w1.await.expect("w1 join").expect("w1 ok");
    w2.await.expect("w2 join").expect("w2 ok");
    w3.await.expect("w3 join").expect("w3 ok");

    assert_eq!(
        service.saves(),
        saves_before + 2,
        "one save for writer 1 and one coalesced save for writers 2 and 3"
    );
    let log = events.lock().clone();
    let snap_positions: Vec<usize> = log
        .iter()
        .enumerate()
        .filter_map(|(i, e)| e.starts_with("snapshot:").then_some(i))
        .collect();
    assert_eq!(snap_positions.len(), 2, "exactly two snapshots: {log:?}");
    assert_eq!(
        log[snap_positions[1] - 1],
        "save_lock",
        "second snapshot must follow acquiring save_lock: {log:?}"
    );

    // The file on disk holds all three removals and keeps only song 4.
    let on_disk = std::fs::read_to_string(f.mappings_file()).expect("read mappings");
    assert!(!on_disk.contains("one.flac"), "{on_disk}");
    assert!(!on_disk.contains("two.flac"), "{on_disk}");
    assert!(!on_disk.contains("three.flac"), "{on_disk}");
    assert!(on_disk.contains("four.flac"), "{on_disk}");
}

#[tokio::test]
async fn restore_mappings_stats_off_lock_restores_removed_and_skips_replaced() {
    let f = Fixture::new().await;
    let service = Arc::new(service_for(&f.server.uri(), f.dir.path()));
    assert_eq!(service.load_now_for_test().await, LoadState::Loaded);

    let orig_a = f.path("orig-a.flac");
    let newer_a = f.path("newer-a.flac");
    let orig_b = f.path("orig-b.flac");
    let newer_b = f.path("newer-b.flac");
    let replaced_b = f.path("replaced-b.flac");
    for p in [&orig_a, &newer_a, &orig_b, &newer_b, &replaced_b] {
        std::fs::write(p, b"audio").expect("write");
    }

    let song_a = song("a", "Song A", Some("soulseek"), Some("id-a"));
    let song_b = song("b", "Song B", Some("soulseek"), Some("id-b"));
    service
        .register_downloaded_song(&song_a, &orig_a)
        .await
        .expect("reg orig a");
    let dropped_a = service.forget_mapping(&orig_a).await.expect("forget orig a");
    service
        .register_downloaded_song(&song_b, &orig_b)
        .await
        .expect("reg orig b");
    let dropped_b = service.forget_mapping(&orig_b).await.expect("forget orig b");

    // Newer copies land for both keys before restore_mappings runs.
    service
        .register_downloaded_song(&song_a, &newer_a)
        .await
        .expect("reg newer a");
    service
        .register_downloaded_song(&song_b, &newer_b)
        .await
        .expect("reg newer b");

    // Hold restore_mappings inside its blocking stat pass on the first path.
    let stat_gate = SyncGate::new();
    let hold_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let gate_ref = Arc::clone(&stat_gate);
        let hold_flag = Arc::clone(&hold_once);
        service.set_seams(MappingsSeams {
            before_stat_restore: Some(Arc::new(move |_path| {
                if hold_flag.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    gate_ref.enter_and_wait();
                }
            })),
            ..Default::default()
        });
    }

    let mut to_restore = dropped_a;
    to_restore.extend(dropped_b);
    let restore_svc = Arc::clone(&service);
    let restore_path = orig_a.clone();
    let restore_task =
        tokio::spawn(async move { restore_svc.restore_mappings(&to_restore, &restore_path).await });

    stat_gate.wait_entered(1).await;

    // Data lock is free during the stat: get_mappings returns at once.
    assert!(service.is_mappings_lock_free());
    assert_eq!(service.get_mappings().await.len(), 2);

    // Key A's newer mapping is removed during the stat -> key A must be restored.
    service.forget_mapping(&newer_a).await.expect("remove newer a");
    // Key B's newer mapping is replaced with a different mapping during the stat -> key B must be skipped.
    service
        .register_downloaded_song(&song_b, &replaced_b)
        .await
        .expect("replace newer b");

    stat_gate.release();
    restore_task.await.expect("restore joined").expect("restore ok");

    assert_eq!(
        service.get_local_path_for_external_song("soulseek", "id-a").await,
        Some(orig_a),
        "key removed during stat is restored"
    );
    assert_eq!(
        service.get_local_path_for_external_song("soulseek", "id-b").await,
        Some(replaced_b),
        "key replaced with another mapping during stat is skipped"
    );
}

#[tokio::test]
async fn failed_load_returns_at_once_reloads_single_flight_and_recovers() {
    use crate::services::gate::test_kit::TestGate;

    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let tg = TestGate::new(music.path(), pool.path());
    let service = gated_service(&tg);

    let fail_reads = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let read_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hold_reload_gate = Arc::new(parking_lot::Mutex::new(None::<Arc<SyncGate>>));
    let reload_done = Arc::new(tokio::sync::Notify::new());
    let reload_done_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    {
        let fail_flag = Arc::clone(&fail_reads);
        let reads = Arc::clone(&read_count);
        let hold_gate = Arc::clone(&hold_reload_gate);
        let done_notify = Arc::clone(&reload_done);
        let done_count = Arc::clone(&reload_done_count);
        service.set_seams(MappingsSeams {
            read_hook: Some(Arc::new(move |_path| {
                reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                let gate = hold_gate.lock().clone();
                if let Some(gate) = gate {
                    gate.enter_and_wait();
                }
                if fail_flag.load(std::sync::atomic::Ordering::Acquire) {
                    Some(Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "EACCES",
                    )))
                } else {
                    None
                }
            })),
            on_reload_done: Some(Arc::new(move |_state| {
                done_count.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                done_notify.notify_waiters();
            })),
            ..Default::default()
        });
    }

    let wait_done_count = |target: usize| {
        let notify = Arc::clone(&reload_done);
        let count = Arc::clone(&reload_done_count);
        async move {
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if count.load(std::sync::atomic::Ordering::Acquire) >= target {
                    return;
                }
                notified.await;
            }
        }
    };

    service.start_initial_load(tg.parts());
    wait_done_count(1).await;
    assert_eq!(service.loaded().current(), LoadState::Failed);
    assert_eq!(read_count.load(std::sync::atomic::Ordering::Acquire), 1);

    // An outer loop's await_loaded returns Failed immediately (never hangs), and starts one reload.
    let mut unlocked = tg.mint_unlocked();
    let first_await = service.await_loaded(&mut unlocked).await;
    assert_eq!(first_await, LoadState::Failed);
    wait_done_count(2).await;
    assert_eq!(read_count.load(std::sync::atomic::Ordering::Acquire), 2);
    assert_eq!(service.loaded().current(), LoadState::Failed);

    // While Failed, readers answer empty and writers return Err.
    assert!(service.get_mappings().await.is_empty());
    let track = music.path().join("placed.flac");
    std::fs::write(&track, b"audio").expect("write track");
    let track_str = track.to_string_lossy().into_owned();
    let write_err = service
        .register_downloaded_song(&song("s", "Placed", Some("soulseek"), Some("p1")), &track_str)
        .await
        .expect_err("writer errors while Failed");
    assert!(
        write_err.to_string().contains("could not be written"),
        "unexpected error: {write_err}"
    );

    // Single-flight reload: hold one reload in read_hook and call await_loaded four times;
    // all four return Failed immediately and start only one reload read.
    let gate = SyncGate::new();
    *hold_reload_gate.lock() = Some(Arc::clone(&gate));
    assert_eq!(service.await_loaded(&mut unlocked).await, LoadState::Failed);
    gate.wait_entered(1).await;
    for _ in 0..3 {
        assert_eq!(service.await_loaded(&mut unlocked).await, LoadState::Failed);
    }
    assert_eq!(read_count.load(std::sync::atomic::Ordering::Acquire), 3);
    *hold_reload_gate.lock() = None;
    gate.release();
    wait_done_count(3).await;
    assert_eq!(service.loaded().current(), LoadState::Failed);

    // File becomes readable again: the next await triggers a reload that lands as Loaded.
    fail_reads.store(false, std::sync::atomic::Ordering::Release);
    assert_eq!(service.await_loaded(&mut unlocked).await, LoadState::Failed);
    wait_done_count(4).await;
    assert_eq!(service.loaded().current(), LoadState::Loaded);
    assert_eq!(service.await_loaded(&mut unlocked).await, LoadState::Loaded);

    // Subsequent download registration now succeeds and writes `.mappings.json` to disk.
    service
        .register_downloaded_song(&song("s", "Placed", Some("soulseek"), Some("p1")), &track_str)
        .await
        .expect("registered after recovery");
    let on_disk =
        std::fs::read_to_string(music.path().join(".mappings.json")).expect("mappings file written");
    assert!(on_disk.contains("placed.flac"), "{on_disk}");
}

#[test]
fn create_download_directory_skips_when_own_library_enabled() {
    let dir = tempfile::tempdir().expect("temp dir");
    let missing_root = dir.path().join("unmounted-music");

    let store = SettingsStore::for_tests(AppSettings {
        own_library: octo_core::settings::OwnLibrarySettings {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    });
    store.set_raw("Library:DownloadPath", Some(&missing_root.to_string_lossy()));
    let settings = Arc::new(store);
    let http = crate::services::http_client_factory::default_client();
    let service = LocalLibraryService::new(
        Arc::clone(&settings),
        http.clone(),
        Arc::new(ExternalIdRegistry::in_memory()),
        NavidromeIdentityService::new(settings, http),
    );

    service.create_download_directory();
    assert!(
        !missing_root.exists(),
        "root directory must not be created while own library is enabled"
    );
}

#[tokio::test]
async fn excluding_lookups_skip_the_excluded_path_and_keep_distinct_paths() {
    let f = Fixture::new().await;
    let first = f.path("Hold On.flac");
    let alt = f.path("Hold On (Alt).flac");
    std::fs::write(&first, b"first").expect("written");
    std::fs::write(&alt, b"alt").expect("written");

    let mut s = song("s1", "Hold On", Some("deezer"), Some("9001"));
    s.artist = "Artist".into();
    s.album = "Album".into();
    f.service
        .register_downloaded_song(&s, &first)
        .await
        .expect("registered first");
    let alt_song = Song {
        music_brainz_recording_id: Some("mbid-alt".into()),
        ..s.clone()
    };
    f.service
        .register_downloaded_song_as(
            &alt_song,
            &alt,
            Some(KeptHeart {
                users: vec!["ann".into()],
                recording: Some(octo_core::fingerprint::heart_gate::HeardRecording {
                    ids: vec!["mbid-alt".into()],
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await
        .expect("registered alt");

    let by_ext = f
        .service
        .get_local_path_for_external_song_excluding("deezer", "9001", Some(&alt))
        .await;
    assert_eq!(
        by_ext.as_deref(),
        Some(first.as_str()),
        "excluding one path must still return the other existing mapping"
    );

    let by_tags = f
        .service
        .find_mapping_by_tags_excluding(Some("Artist"), Some("Hold On"), Some("Album"), Some(&alt))
        .await;
    assert_eq!(
        by_tags.as_ref().map(|m| m.local_path.as_str()),
        Some(first.as_str()),
        "tag exclusion must skip only the excluded path and return the sole remaining match"
    );

    #[cfg(unix)]
    {
        // Case-only difference on a case-sensitive filesystem is a distinct file:
        // excluding the lowercase variant must not exclude `Case Song.flac` in either lookup.
        let mut s_case = song("s2", "Case Song", Some("deezer"), Some("9002"));
        s_case.artist = "Case Artist".into();
        s_case.album = "Case Album".into();
        let upper = f.path("Case Song.flac");
        let lower_case = f.path("Case song.flac");
        std::fs::write(&upper, b"upper").expect("written");
        std::fs::write(&lower_case, b"lower_case").expect("written");
        f.service
            .register_downloaded_song(&s_case, &upper)
            .await
            .expect("registered upper");
        let mut s_case_lower = song("s3", "Case Song", Some("deezer"), Some("9003"));
        s_case_lower.artist = "Case Artist".into();
        s_case_lower.album = "Case Album".into();
        f.service
            .register_downloaded_song(&s_case_lower, &lower_case)
            .await
            .expect("registered lower_case");

        let by_ext_case = f
            .service
            .get_local_path_for_external_song_excluding("deezer", "9002", Some(&lower_case))
            .await;
        assert_eq!(
            by_ext_case.as_deref(),
            Some(upper.as_str()),
            "case-only differing path on Unix must not exclude the distinct external-id mapping"
        );

        let by_tags_case = f
            .service
            .find_mapping_by_tags_excluding(
                Some("Case Artist"),
                Some("Case Song"),
                Some("Case Album"),
                Some(&lower_case),
            )
            .await;
        assert_eq!(
            by_tags_case.as_ref().map(|m| m.local_path.as_str()),
            Some(upper.as_str()),
            "case-only differing path on Unix must exclude only the exact path in tag lookup"
        );
    }
}

#[tokio::test]
async fn find_mapping_by_tags_excluding_returns_none_when_two_other_files_remain() {
    let f = Fixture::new().await;
    let excluded = f.path("Ambiguous_0.flac");
    let keep_a = f.path("Ambiguous_1.flac");
    let keep_b = f.path("Ambiguous_2.flac");
    for p in [&excluded, &keep_a, &keep_b] {
        std::fs::write(p, b"audio").expect("written");
    }

    for (idx, p) in [&excluded, &keep_a, &keep_b].into_iter().enumerate() {
        let mut s = song(
            &format!("a{idx}"),
            "Echo",
            Some("deezer"),
            Some(&format!("910{idx}")),
        );
        s.artist = "Band".into();
        s.album = "Record".into();
        f.service
            .register_downloaded_song(&s, p)
            .await
            .expect("registered");
    }

    let found = f
        .service
        .find_mapping_by_tags_excluding(Some("Band"), Some("Echo"), Some("Record"), Some(&excluded))
        .await;
    assert!(
        found.is_none(),
        "two remaining live files after exclusion must stay ambiguous and return None"
    );
}

#[tokio::test]
async fn catalog_names_round_trip_and_survive_replacement() {
    use octo_core::common::CatalogNames;

    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("周杰倫/魔杰座/01 - 稻香.flac");
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    std::fs::write(&file, b"audio").expect("written");
    let file_str = file.to_string_lossy().into_owned();

    let mut first = Song {
        id: "s1".into(),
        title: "稻香".into(),
        artist: "周杰倫".into(),
        album: "魔杰座".into(),
        external_provider: Some("soulseek".into()),
        external_id: Some("rice-1".into()),
        catalog_names: Some(Box::new(CatalogNames {
            title: "Rice Field".into(),
            artist: "Jay Chou".into(),
            album: "Capricorn".into(),
            album_artist: "Jay Chou".into(),
            artist_sort: "Chou, Jay".into(),
            album_artist_sort: "Chou, Jay".into(),
        })),
        ..Default::default()
    };

    let service = service_for("http://127.0.0.1:0", dir.path());
    service
        .register_downloaded_song(&first, &file_str)
        .await
        .expect("registered");

    let by_catalog = service.filed_in_its_own_language("Jay Chou", "Rice Field");
    assert_eq!(by_catalog.len(), 1);
    assert_eq!(by_catalog[0].title, "稻香");
    assert_eq!(by_catalog[0].artist, "周杰倫");

    let reloaded = service_for("http://127.0.0.1:0", dir.path());
    assert_eq!(reloaded.load_now_for_test().await, LoadState::Loaded);
    let after_restart = reloaded.filed_in_its_own_language("Jay Chou", "Rice Field");
    assert_eq!(after_restart.len(), 1);
    assert_eq!(after_restart[0].catalog_album(), "Capricorn");

    first.catalog_names = None;
    reloaded
        .register_downloaded_song(&first, &file_str)
        .await
        .expect("replaced");
    let kept = reloaded.filed_in_its_own_language("Jay Chou", "Rice Field");
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].catalog_title(), "Rice Field");
    assert_eq!(kept[0].catalog_artist(), "Jay Chou");

    first.catalog_names = Some(Box::default());
    reloaded
        .register_downloaded_song(&first, &file_str)
        .await
        .expect("replaced with empty catalog_names");
    let still_kept = reloaded.filed_in_its_own_language("Jay Chou", "Rice Field");
    assert_eq!(still_kept.len(), 1);
    assert_eq!(still_kept[0].catalog_title(), "Rice Field");

    let plain_path = dir.path().join("Taylor Swift/1989/02 - Blank Space.flac");
    std::fs::create_dir_all(plain_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&plain_path, b"audio").expect("written");
    let plain = Song {
        id: "s2".into(),
        title: "Blank Space".into(),
        artist: "Taylor Swift".into(),
        album: "1989".into(),
        external_provider: Some("soulseek".into()),
        external_id: Some("blank-1".into()),
        catalog_names: Some(Box::default()),
        ..Default::default()
    };
    reloaded
        .register_downloaded_song(&plain, &plain_path.to_string_lossy())
        .await
        .expect("register plain");
    let own_mappings = reloaded.mappings_in_their_own_language();
    assert_eq!(own_mappings.len(), 1);
    assert_eq!(own_mappings[0].title, "稻香");
}
