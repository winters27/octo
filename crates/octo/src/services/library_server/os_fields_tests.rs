//! The OpenSubsonic fields of song and album rows, through the real `/rest` routes of Octo's own
//! library server over tagged files it scanned, and the pure field rules on their own.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use octo_media::tags::TagFile;
use octo_media::tags::edit_fields::set_lyricists;
use octo_media::tags::tag_writer_extras::{set_artists_with_multi, set_multi_value};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::{Credit, album_json, song_json};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with};
use crate::http::static_files::StaticAssets;
use crate::services::library_server::query::{AlbumItem, ReplayGainItem, SongItem};

const AUTH: &str = "u=owner&p=OwnerPass123!&v=1.16.1&c=test";
const DSUB_AUTH: &str = "u=owner&p=OwnerPass123!&v=1.16.1&c=DSub";

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn write_silent_mp3(path: &Path) {
    std::fs::create_dir_all(path.parent().expect("a folder")).expect("create folder");
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(path, bytes).expect("write mp3");
}

/// One song of "Twin Suns" by Alpha, crediting Alpha and Beta, composed by Carol, with lyrics by
/// Dana and produced by Evan, on the disc and side given.
fn write_song(path: &Path, title: &str, track: u32, disc: u32, side: &str) {
    write_silent_mp3(path);
    let mut file = TagFile::open(path).expect("open tags");
    file.set_title(Some(title));
    set_artists_with_multi(&mut file, &strings(&["Alpha", "Beta"]));
    file.set_album_artists(&strings(&["Alpha"]));
    file.set_album(Some("Twin Suns"));
    file.set_track(track);
    file.set_disc(disc);
    file.set_disc_count(2);
    file.set_year(2020);
    file.set_genres(&strings(&["Ambient"]));
    file.set_composers(&strings(&["Carol"]));
    set_lyricists(&mut file, &strings(&["Dana"]));
    set_multi_value(&mut file, "PRODUCER", &strings(&["Evan"]));
    set_multi_value(&mut file, "MOOD", &strings(&["Calm", "Night"]));
    set_multi_value(&mut file, "LABEL", &strings(&["Warp"]));
    set_multi_value(&mut file, "RELEASETYPE", &strings(&["album"]));
    set_multi_value(&mut file, "ALBUMVERSION", &strings(&["Deluxe"]));
    set_multi_value(&mut file, "DISCSUBTITLE", &strings(&[side]));
    set_multi_value(&mut file, "GROUPING", &strings(&["Focus"]));
    set_multi_value(&mut file, "ISRC", &strings(&["GBAAA2000001"]));
    file.save_fixture().expect("save tags");
}

struct Harness {
    _temp: TempDir,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    stop: CancellationToken,
    runner: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    music: std::path::PathBuf,
}

impl Harness {
    async fn start() -> Harness {
        let temp = tempfile::tempdir().expect("temp dir");
        let config = temp.path().join("config");
        let music = temp.path().join("music");
        std::fs::create_dir_all(&config).expect("config folder");
        let album = music.join("Alpha").join("Twin Suns");
        write_song(&album.join("1-01 Dawn.mp3"), "Dawn", 1, 1, "Side A");
        write_song(&album.join("2-01 Dusk.mp3"), "Dusk", 1, 2, "Side B");

        let settings = AppSettings {
            server: ServerSettings {
                mode: ServerMode::Octo,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                url: Some(String::new()),
                auto_detect_download_path: false,
                enable_search_discovery: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let overrides = TestServices {
            config_dir: Some(config),
            deezer_base_url: Some("http://127.0.0.1:1".to_string()),
            last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
            raw_settings: vec![(
                "Library:DownloadPath".to_string(),
                music.to_string_lossy().into_owned(),
            )],
            ..Default::default()
        };
        let state = AppState::for_tests_with(settings, overrides);
        state
            .accounts
            .bootstrap_owner("owner", "OwnerPass123!", Some("Owner"), Some("owner@octo.local"))
            .await
            .expect("bootstrap owner");
        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        tokio::time::timeout(
            Duration::from_secs(20),
            state
                .own_library
                .state()
                .wait_for(|s| s.counts.present >= 2 && s.pass.is_none()),
        )
        .await
        .expect("the first scan finished");
        let app = build_with((*state).clone(), app_routes(&StaticAssets::default()));
        Harness {
            _temp: temp,
            state,
            app,
            stop,
            runner: Some(runner),
            music,
        }
    }

    async fn get(&self, uri: &str) -> (StatusCode, String) {
        let request = Request::builder().uri(uri).body(Body::empty()).expect("request");
        let response = self.app.clone().oneshot(request).await.expect("an answer");
        let status = response.status();
        let body = response.into_body().collect().await.expect("a body").to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn json(&self, uri: &str) -> Value {
        let (status, body) = self.get(uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        let value: Value = serde_json::from_str(&body).unwrap_or_else(|_| panic!("JSON: {body}"));
        let envelope = value["subsonic-response"].clone();
        assert_eq!(envelope["status"], "ok", "{uri}: {body}");
        envelope
    }

    async fn album_id(&self) -> String {
        let list = self
            .json(&format!(
                "/rest/getAlbumList2?{AUTH}&f=json&type=alphabeticalByName"
            ))
            .await;
        list["albumList2"]["album"][0]["id"]
            .as_str()
            .expect("an album")
            .to_string()
    }

    async fn shutdown(mut self) {
        self.stop.cancel();
        if let Some(runner) = self.runner.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
        }
        self.state
            .own_library
            .close_after_drain(std::future::ready(()), Duration::from_secs(5))
            .await;
        self.state.accounts.close().await;
        self.state.user_data.close().await;
    }
}

fn names(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap_or_else(|| panic!("a list: {list}"))
        .iter()
        .map(|item| item["name"].as_str().expect("a name").to_string())
        .collect()
}

#[tokio::test]
async fn library_rows_carry_every_credit_mood_label_release_type_and_disc_title() {
    let harness = Harness::start().await;
    let album_id = harness.album_id().await;

    let album = harness
        .json(&format!("/rest/getAlbum?{AUTH}&f=json&id={album_id}"))
        .await["album"]
        .clone();
    assert_eq!(names(&album["artists"]), ["Alpha"]);
    assert_eq!(album["displayArtist"], "Alpha");
    assert_eq!(album["moods"], json!(["Calm", "Night"]));
    assert_eq!(album["recordLabels"], json!([{ "name": "Warp" }]));
    assert_eq!(album["releaseTypes"], json!(["album"]));
    assert_eq!(album["version"], "Deluxe");
    assert_eq!(album["isCompilation"], false);
    assert_eq!(album["userRating"], 0);
    assert_eq!(album["releaseDate"], json!({}));
    assert_eq!(
        album["discTitles"],
        json!([{ "disc": 1, "title": "Side A" }, { "disc": 2, "title": "Side B" }])
    );
    assert_eq!(album["artist"], "Alpha", "the plain Subsonic field is as it was");

    let song = album["song"][0].clone();
    assert_eq!(song["title"], "Dawn");
    assert_eq!(names(&song["artists"]), ["Alpha", "Beta"]);
    assert_eq!(names(&song["albumArtists"]), ["Alpha"]);
    assert_eq!(song["displayAlbumArtist"], "Alpha");
    assert_eq!(song["displayComposer"], "Carol");
    let contributors: BTreeMap<String, String> = song["contributors"]
        .as_array()
        .expect("contributors")
        .iter()
        .map(|item| {
            (
                item["role"].as_str().expect("a role").to_string(),
                item["artist"]["name"].as_str().expect("a name").to_string(),
            )
        })
        .collect();
    assert_eq!(
        contributors,
        BTreeMap::from([
            ("composer".to_string(), "Carol".to_string()),
            ("lyricist".to_string(), "Dana".to_string()),
            ("producer".to_string(), "Evan".to_string()),
        ])
    );
    assert!(
        song["contributors"][0]["artist"]["id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(song["moods"], json!(["Calm", "Night"]));
    assert_eq!(song["isrc"], json!(["GBAAA2000001"]));
    assert_eq!(song["groupings"], json!(["Focus"]));
    assert_eq!(song["works"], json!([]));
    assert_eq!(song["movements"], json!([]));
    assert_eq!(song["bpm"], 0);
    assert_eq!(song["comment"], "");
    assert_eq!(
        song["sortName"], "dawn",
        "Navidrome's order name without PreferSortTags"
    );
    assert_eq!(song["replayGain"], json!({}));
    assert_eq!(song["mediaType"], "song");
    let plain_artist = song["artist"]
        .as_str()
        .expect("the plain Subsonic artist")
        .to_string();
    assert!(plain_artist.starts_with("Alpha"), "{plain_artist}");

    let song_id = song["id"].as_str().expect("a song id").to_string();
    let single = harness
        .json(&format!("/rest/getSong?{AUTH}&f=json&id={song_id}"))
        .await["song"]
        .clone();
    assert_eq!(single["contributors"], song["contributors"]);
    assert_eq!(single["artists"], song["artists"]);

    let (_, xml) = harness.get(&format!("/rest/getAlbum?{AUTH}&id={album_id}")).await;
    for part in [
        r#"<discTitles disc="1" title="Side A" />"#,
        r#"<discTitles disc="2" title="Side B" />"#,
        "<releaseTypes>album</releaseTypes>",
        r#"<recordLabels name="Warp" />"#,
        "<moods>Calm</moods>",
        r#"version="Deluxe""#,
        r#"displayComposer="Carol""#,
        r#"<contributors role="lyricist">"#,
        r#"name="Dana" />"#,
        "<isrc>GBAAA2000001</isrc>",
    ] {
        assert!(xml.contains(part), "XML lacks {part}: {xml}");
    }
    assert!(!xml.contains("<works"), "an empty list stays out of XML: {xml}");

    let child = harness
        .json(&format!(
            "/rest/getAlbumList?{AUTH}&f=json&type=alphabeticalByName"
        ))
        .await["albumList"]["album"][0]
        .clone();
    assert_eq!(child["mediaType"], "album");
    assert_eq!(names(&child["albumArtists"]), ["Alpha"]);
    assert_eq!(child["moods"], json!(["Calm", "Night"]));
    assert_eq!(child["contributors"], json!([]));

    harness.shutdown().await;
}

#[tokio::test]
async fn a_legacy_client_gets_the_plain_subsonic_fields_only() {
    let harness = Harness::start().await;
    let album_id = harness.album_id().await;

    let album = harness
        .json(&format!("/rest/getAlbum?{DSUB_AUTH}&f=json&id={album_id}"))
        .await["album"]
        .clone();
    for field in [
        "discTitles",
        "moods",
        "recordLabels",
        "artists",
        "displayArtist",
        "isCompilation",
    ] {
        assert!(album.get(field).is_none(), "DSub got album {field}: {album}");
    }
    assert_eq!(album["artist"], "Alpha");
    let song = &album["song"][0];
    for field in [
        "contributors",
        "artists",
        "moods",
        "mediaType",
        "replayGain",
        "displayArtist",
    ] {
        assert!(song.get(field).is_none(), "DSub got song {field}: {song}");
    }
    assert_eq!(song["title"], "Dawn");
    assert!(
        song["artist"]
            .as_str()
            .is_some_and(|artist| artist.starts_with("Alpha"))
    );
    assert_eq!(song["suffix"], "mp3");

    harness.shutdown().await;
}

#[tokio::test]
async fn a_changed_file_shows_its_new_tags_after_the_next_scan() {
    let harness = Harness::start().await;
    let album_id = harness.album_id().await;
    let before = harness
        .json(&format!("/rest/getAlbum?{AUTH}&f=json&id={album_id}"))
        .await["album"]
        .clone();
    assert_eq!(before["recordLabels"], json!([{ "name": "Warp" }]));

    let changed = harness
        .music
        .join("Alpha")
        .join("Twin Suns")
        .join("2-01 Dusk.mp3");
    let mut file = TagFile::open(&changed).expect("open tags");
    set_multi_value(&mut file, "MOOD", &strings(&["Bright"]));
    set_multi_value(&mut file, "LABEL", &strings(&["Ninja Tune"]));
    file.save_fixture().expect("save tags");
    let last = harness
        .state
        .own_library
        .state()
        .get()
        .last_pass
        .as_ref()
        .map_or(0, |pass| pass.pass);
    harness.state.own_library.scan(false).expect("a scan starts");
    tokio::time::timeout(
        Duration::from_secs(20),
        harness
            .state
            .own_library
            .state()
            .wait_for(|s| s.pass.is_none() && s.last_pass.as_ref().is_some_and(|pass| pass.pass > last)),
    )
    .await
    .expect("the scan finished");

    let after = harness
        .json(&format!("/rest/getAlbum?{AUTH}&f=json&id={album_id}"))
        .await["album"]
        .clone();
    let dusk = after["song"]
        .as_array()
        .expect("songs")
        .iter()
        .find(|song| song["title"] == "Dusk")
        .expect("Dusk")
        .clone();
    assert_eq!(dusk["moods"], json!(["Bright"]));
    assert_eq!(names(&after["recordLabels"]), ["Warp", "Ninja Tune"]);

    harness.shutdown().await;
}

fn song(credits: &[(&str, &str, &str)]) -> SongItem {
    SongItem {
        id: "s1".into(),
        parent: String::new(),
        title: "Song".into(),
        album: "Album".into(),
        artist: "Alpha".into(),
        album_artist: "Alpha".into(),
        track: 1,
        disc_number: 1,
        year: 0,
        genre: String::new(),
        genres: Vec::new(),
        cover_art: String::new(),
        size: 0,
        content_type: String::new(),
        suffix: String::new(),
        duration: 0,
        bit_rate: 0,
        bit_depth: None,
        sampling_rate: 0,
        channel_count: 0,
        path: String::new(),
        created: String::new(),
        album_id: String::new(),
        artist_id: "ar1".into(),
        explicit_status: String::new(),
        mbz_recording_id: String::new(),
        replay_gain: ReplayGainItem::default(),
        bpm: None,
        comment: String::new(),
        sort_name: String::new(),
        compilation: false,
        starred: None,
        user_rating: 0,
        play_count: 0,
        played: None,
        os: super::SongOs {
            credits: credits
                .iter()
                .map(|(role, sub_role, name)| Credit {
                    role: (*role).into(),
                    sub_role: (*sub_role).into(),
                    id: format!("id-{name}"),
                    name: (*name).into(),
                })
                .collect(),
            tags: BTreeMap::from([
                ("work".to_string(), strings(&["Suite", "Prelude"])),
                ("musicbrainz_workid".to_string(), strings(&["w1"])),
                ("movementname".to_string(), strings(&["Allegro"])),
                ("movement".to_string(), strings(&["2"])),
                ("movementtotal".to_string(), strings(&["x"])),
            ]),
            shown: super::Shown::default(),
            average_rating: None,
            bookmark_ms: 0,
        },
    }
}

#[test]
fn a_composer_with_a_sub_role_shows_it_and_performers_are_contributors() {
    let item = song(&[
        ("artist", "", "Alpha"),
        ("composer", "", "Carol"),
        ("composer", "piano", "Dana"),
        ("performer", "bass", "Evan"),
    ]);
    let mut obj = serde_json::Map::new();
    song_json(&mut obj, &item);
    assert_eq!(obj["displayComposer"], "Carol \u{2022} Dana (piano)");
    assert_eq!(
        obj["contributors"],
        json!([
            { "role": "composer", "artist": { "id": "id-Carol", "name": "Carol" } },
            { "role": "composer", "subRole": "piano", "artist": { "id": "id-Dana", "name": "Dana" } },
            { "role": "performer", "subRole": "bass", "artist": { "id": "id-Evan", "name": "Evan" } },
        ])
    );
    assert_eq!(
        obj["works"],
        json!([{ "name": "Suite", "musicBrainzId": "w1" }, { "name": "Prelude" }])
    );
    assert_eq!(obj["movements"], json!([{ "name": "Allegro", "number": 2 }]));
    assert_eq!(obj["albumArtists"], json!([]));
}

#[test]
fn a_song_without_stored_credits_still_names_its_artist() {
    let mut obj = serde_json::Map::new();
    song_json(&mut obj, &song(&[]));
    assert_eq!(obj["artists"], json!([{ "id": "ar1", "name": "Alpha" }]));
}

fn album(discs: &[(i64, &str)]) -> AlbumItem {
    AlbumItem {
        id: "al1".into(),
        name: "Album".into(),
        artist: "Alpha".into(),
        artist_id: "ar1".into(),
        cover_art: String::new(),
        song_count: 1,
        duration: 1,
        created: String::new(),
        year: 0,
        genre: String::new(),
        genres: Vec::new(),
        compilation: false,
        explicit_status: String::new(),
        mbz_album_id: String::new(),
        sort_name: String::new(),
        release_date: "2020-13".into(),
        original_date: String::new(),
        starred: None,
        user_rating: 0,
        play_count: 0,
        played: None,
        os: super::AlbumOs {
            album_artists: Vec::new(),
            tags: BTreeMap::new(),
            discs: discs
                .iter()
                .map(|(disc, title)| (*disc, (*title).to_string()))
                .collect(),
            shown: super::Shown::default(),
            average_rating: None,
        },
    }
}

#[test]
fn genres_are_spelled_as_the_file_spells_them_and_two_spellings_are_one() {
    let tags = BTreeMap::from([("genre".to_string(), strings(&["pop", "Jazz", "Pop"]))]);
    let rows = || Some(strings(&["Pop"]));
    assert_eq!(super::own_genres(&tags, rows(), "pop"), ["pop", "Jazz"]);
    assert_eq!(super::own_genres(&BTreeMap::new(), rows(), "pop"), ["Pop"]);
    assert_eq!(super::own_genres(&BTreeMap::new(), None, "pop"), ["pop"]);
    assert!(super::own_genres(&BTreeMap::new(), None, "").is_empty());
}

#[test]
fn one_untitled_disc_lists_no_disc_titles_and_two_list_both() {
    let mut obj = serde_json::Map::new();
    album_json(&mut obj, &album(&[(1, "")]), false);
    assert_eq!(obj["discTitles"], json!([]));
    assert_eq!(obj["releaseDate"], json!({ "year": 2020 }));
    assert_eq!(obj["artists"], json!([{ "id": "ar1", "name": "Alpha" }]));

    let mut obj = serde_json::Map::new();
    album_json(&mut obj, &album(&[(1, ""), (2, "Bonus")]), false);
    assert_eq!(
        obj["discTitles"],
        json!([{ "disc": 1, "title": "" }, { "disc": 2, "title": "Bonus" }])
    );
}

#[test]
fn stored_text_that_is_not_json_reads_as_empty() {
    assert!(super::song_tags_of("not json").is_empty());
    assert!(super::album_artists_of("{").is_empty());
    assert!(super::discs_of("").is_empty());
    assert_eq!(
        super::album_tags_of(r#"{"mood":["Calm"],"catalognumber":["X1"],"recordlabel":[]}"#),
        BTreeMap::from([("mood".to_string(), strings(&["Calm"]))])
    );
}
