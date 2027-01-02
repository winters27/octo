//! The catalog clip runner: which Deezer track, the clip fetch, the heard print and the reading.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{TimeDelta, Utc};
use futures::FutureExt as _;
use octo_core::common::Clock;
use octo_core::fingerprint::heart_gate::{ClipReading, HeardRecord, HeardRecording, HeardSource, WaitingFor};
use octo_core::fingerprint::keyless::{self, ClipFound, FileClip, KeylessClip, KeylessClipFacts};
use octo_core::settings::{AppSettings, SettingsStore};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use octo_media::audio::RawFingerprint;
use reqwest::Url;
use wiremock::matchers::{path, path_regex, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::common::soulseek_hold_store::SoulseekHoldStore;
use crate::services::metadata::deezer_metadata_service::{DeezerMetadataService, DeezerTrack};
use crate::services::metadata::deezer_rate_limit_handler::DeezerRateLimitHandler;
use crate::services::metadata::deezer_rate_limiter::DeezerRateLimiter;
use crate::services::prefetch::heard_samples::tests::{BytePrinter, Rig, rig_in};
use crate::services::prefetch::heard_samples::{HeardPrints, ITEM_SECONDS, Printer, sample_id_of};
use crate::services::you_tube::YouTubeResolver;

const ISRC: &str = "GBAYE0601477";
const HEARD: &str = "AAAAAAAAAA1";

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../octo-core/tests/fixtures/heart_album"
    ))
    .join(name)
}

fn items_in(path: &Path) -> Vec<u32> {
    crate::services::prefetch::heard_samples::tests::items_of(path)
}

struct Setup {
    clip: CatalogClip,
    /// The MusicBrainz the clip asks, when it asks one.
    music_brainz: Option<Arc<MusicBrainzClient>>,
    rig: Rig,
    /// Deezer, the shim and the CDN.
    server: MockServer,
    /// The limiter of Deezer's two lanes (30 interactive permits, 10 background) the clip's Deezer asks
    /// through.
    limiter: Arc<DeezerRateLimiter>,
    _dir: tempfile::TempDir,
}

async fn setup() -> Setup {
    setup_with(None).await
}

/// [`setup`] with MusicBrainz on the same mock server under `/ws/2/`, keeping a channel's answers
/// `link_ttl`, when given.
async fn setup_with(link_ttl: Option<std::time::Duration>) -> Setup {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let rig = rig_in(
        dir.path(),
        &server.uri(),
        Arc::new(SoulseekHoldStore::new(None::<PathBuf>)),
        16,
        64 << 20,
    );
    let limiter = Arc::new(DeezerRateLimiter::new());
    let api_host = Url::parse(&server.uri()).unwrap().host_str().unwrap().to_string();
    let deezer = Arc::new(DeezerMetadataService::with_base_url(
        Arc::new(DeezerRateLimitHandler::with_api_host(
            Arc::clone(&limiter),
            api_host,
        )),
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        server.uri(),
    ));
    let youtube = Arc::new(YouTubeResolver::with_base_url(Some(&server.uri())));
    let music_brainz = link_ttl.map(|ttl| {
        let base = Url::parse(&format!("{}/ws/2/", server.uri())).unwrap();
        let quick = std::time::Duration::from_millis(5);
        Arc::new(
            MusicBrainzClient::with_base_url(base)
                .with_pace(quick, std::time::Duration::from_millis(500), quick)
                .with_link_ttl(ttl),
        )
    });
    let clip = CatalogClip::new(deezer, rig.samples.clone(), youtube).with_music_brainz(music_brainz.clone());
    let cdn = Url::parse(&server.uri()).unwrap();
    clip.use_clip_hosts(Arc::new(move |url: &Url| {
        url.host_str() == cdn.host_str() && url.port() == cdn.port()
    }));
    Setup {
        clip,
        music_brainz,
        rig,
        server,
        limiter,
        _dir: dir,
    }
}

fn help() -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("The Beatles".into()),
        title: Some("Help!".into()),
        duration: Some(139),
        isrc: Some(ISRC.into()),
        ..Default::default()
    }
}

/// The lengths a check of the song at `routing` reads: the heard audio and the catalog's track
/// both run its `duration` here.
fn lengths(routing: &SoulseekRouting) -> ClipLengths {
    ClipLengths {
        heard: routing.duration,
        expected: routing.duration,
    }
}

fn track(id: u64, title: &str, artist: &str, seconds: i32, preview: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(
        format!(
            r#"{{"id":{id},"title":"{title}","duration":{seconds},"isrc":"{ISRC}","preview":"{preview}","artist":{{"id":1,"name":"{artist}"}},"album":{{"id":9,"title":"Help!"}}}}"#
        ),
        "application/json",
    )
}

/// Deezer's ISRC lookup answers Help!, whose clip the CDN serves as `clip_file`'s bytes.
async fn help_on_deezer(server: &MockServer, clip_file: &Path) {
    help_on_deezer_at(server, clip_file, 139).await;
}

/// [`help_on_deezer`] with the track `seconds` long.
async fn help_on_deezer_at(server: &MockServer, clip_file: &Path, seconds: i32) {
    let preview = format!("{}/clip/help.mp3?hdnea=exp=1~hmac=x", server.uri());
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(track(
            116,
            "Help! (Remastered 2009)",
            "The Beatles",
            seconds,
            &preview,
        ))
        .mount(server)
        .await;
    Mock::given(path("/clip/help.mp3"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(std::fs::read(clip_file).unwrap(), "audio/mpeg"),
        )
        .mount(server)
        .await;
}

/// The heard video's channel, by a fresh `/facts`.
async fn channel(server: &MockServer, name: &str) {
    Mock::given(path("/facts"))
        .and(query_param("id", HEARD))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(r#"{{"fresh":true,"channel":"{name}"}}"#),
            "application/json",
        ))
        .mount(server)
        .await;
}

/// `user` heard the video, whose stored sample is `print_file`'s print.
fn heard_video(rig: &Rig, print_file: &Path) -> HeardRecord {
    let source = HeardSource::Video {
        id: HEARD.into(),
        size: Some(1000),
        content_type: "audio/mp4".into(),
        itag: None,
    };
    let id = sample_id_of(&source);
    rig.samples.store(
        &id,
        &HeardPrints {
            raw: items_in(print_file),
            compressed: "AQAD".into(),
            seconds: 240,
            whole: true,
            reaches_end: true,
        },
        Some(HEARD),
    );
    HeardRecord {
        heard_at: Utc::now(),
        source,
        sample_id: Some(id),
        seconds: None,
        server_made: false,
    }
}

async fn asked(server: &MockServer, prefix: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path().starts_with(prefix))
        .count()
}

/// Prints with [`BytePrinter`] and notes the length every `fpcalc` run was asked for (0 is the whole file).
#[derive(Default)]
struct CountingPrinter {
    asked: parking_lot::Mutex<Vec<i32>>,
}

impl CountingPrinter {
    /// How many runs printed a whole file.
    fn whole_prints(&self) -> usize {
        self.asked.lock().iter().filter(|length| **length == 0).count()
    }
}

#[async_trait::async_trait]
impl Printer for CountingPrinter {
    async fn raw(&self, file: &Path, length_seconds: i32, timeout_seconds: i32) -> Option<RawFingerprint> {
        self.asked.lock().push(length_seconds);
        BytePrinter.raw(file, length_seconds, timeout_seconds).await
    }

    async fn compressed(
        &self,
        file: &Path,
        length_seconds: i32,
        timeout_seconds: i32,
    ) -> Option<(String, i32)> {
        BytePrinter
            .compressed(file, length_seconds, timeout_seconds)
            .await
    }
}

/// `n` items that change at every step, every bit as likely set as not (xorshift): two
/// seeds are two unrelated sounds, and a stretch of one never reads near another stretch of it. The LCG of
/// `song_bytes` is not used: its items correlate with themselves.
fn varied(seed: u32, n: usize) -> Vec<u32> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        })
        .collect()
}

/// A random-looking song of `seconds` as a file a [`BytePrinter`] prints, and its raw print.
fn song_file(dir: &Path, name: &str, seconds: f64, seed: u32) -> (PathBuf, Vec<u32>) {
    let file = dir.join(name);
    let items = varied(seed, (seconds / ITEM_SECONDS) as usize);
    let bytes: Vec<u8> = items.iter().flat_map(|item| item.to_le_bytes()).collect();
    std::fs::write(&file, bytes).unwrap();
    (file, items)
}

/// The 30 s of `items` that start `from_seconds` in: the clip a catalog would serve of that stretch.
fn clip_of(items: &[u32], from_seconds: f64) -> Vec<u32> {
    let from = (from_seconds / ITEM_SECONDS) as usize;
    items[from..from + (30.0 / ITEM_SECONDS) as usize].to_vec()
}

/// The catalog's clip of Help! found by its ISRC, whose print is `print`.
fn clip_facts(print: Vec<u32>) -> KeylessClipFacts {
    KeylessClipFacts {
        print,
        found: ClipFound::Isrc,
        title: "Help! (Remastered 2009)".into(),
        version_words_match: true,
        versions: Vec::new(),
    }
}

/// `gate_clip` of Help! (139 s) for a gate whose R is `r`, on the interactive lane.
async fn gate_of(s: &Setup, r: &HeardRecording) -> Result<KeylessClip, ClipReading> {
    s.clip.gate_clip(&help(), r, Some(139), false).await
}

/// The titles of the versions a clip carries, in order.
fn version_titles(clip: &KeylessClip) -> Vec<String> {
    clip.facts()
        .map(|facts| {
            facts
                .versions
                .iter()
                .map(|version| version.title.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// One row of Deezer's plain search: a track by `artist` with `preview` as its clip (none when empty).
fn search_row(id: u64, title: &str, artist: &str, seconds: i32, preview: &str) -> String {
    format!(
        r#"{{"id":{id},"title":"{title}","duration":{seconds},"preview":"{preview}","artist":{{"id":1,"name":"{artist}"}},"album":{{"id":9,"title":"Help!"}}}}"#
    )
}

/// Deezer's plain search lists `rows` (id, title, artist, seconds, carries a clip), and the CDN serves a
/// readable clip for every `/clip/v<id>.mp3`. No rows is a search that lists nothing.
async fn versions_on_deezer(server: &MockServer, rows: &[(u64, &str, &str, i32, bool)]) {
    let rows: Vec<String> = rows
        .iter()
        .map(|(id, title, artist, seconds, clip)| {
            let preview = if *clip {
                format!("{}/clip/v{id}.mp3", server.uri())
            } else {
                String::new()
            };
            search_row(*id, title, artist, *seconds, &preview)
        })
        .collect();
    Mock::given(path("/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(format!(r#"{{"data":[{}]}}"#, rows.join(",")), "application/json"),
        )
        .mount(server)
        .await;
    Mock::given(path_regex(r"^/clip/v\d+\.mp3$"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            std::fs::read(fixture("clip/mrsrobinson-studio-clip.json")).unwrap(),
            "audio/mpeg",
        ))
        .mount(server)
        .await;
}

#[test]
fn only_https_from_the_catalogs_clip_hosts_is_ever_fetched() {
    let allowed = |url: &str| clip_url_allowed(&Url::parse(url).unwrap());
    assert!(allowed(
        "https://cdnt-preview.dzcdn.net/api/1/1/a/b/c/0/abc.mp3?hdnea=x"
    ));
    assert!(allowed(
        "https://audio-ssl.itunes.apple.com/itunes-assets/AudioPreview125/v4/a.m4a"
    ));
    assert!(
        !allowed("http://cdnt-preview.dzcdn.net/api/1/1/a.mp3"),
        "never over http"
    );
    assert!(
        !allowed("http://audio-ssl.itunes.apple.com/a.m4a"),
        "never over http"
    );
    assert!(!allowed("https://dzcdn.net.evil.com/a.mp3"));
    assert!(!allowed("https://evil-dzcdn.net/a.mp3"));
    assert!(!allowed("https://example.com/a.mp3"));
    assert!(
        !allowed("https://is1-ssl.mzstatic.com/a.m4a"),
        "Apple's other hosts are not clip hosts"
    );
    assert!(!allowed("https://audio-ssl.itunes.apple.com.evil.com/a.m4a"));
}

#[tokio::test]
async fn the_songs_own_clip_on_the_artists_channel_reads_this_song_and_its_audio_is_gone() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    channel(&s.server, "The Beatles - Topic").await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    let mut prints = ClipPrints::default();
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut prints,
                lengths(&help())
            )
            .await,
        ClipReading::ThisSong
    );
    assert_eq!(prints.clip, Some(items_in(&fixture("clip/help-2009-clip.json"))));
    assert_eq!(prints.whole_heard, None, "the stored print covers the song");
    assert_eq!(
        s.rig.samples.scratch_use().0,
        0,
        "the clip's audio went once printed"
    );
    assert_eq!(
        std::fs::read_dir(s.rig.samples.scratch_folder()).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn the_channel_guard_reads_this_song_for_discovery_refs() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    let source = HeardSource::Video {
        id: "bc:t:abc".into(),
        size: Some(1000),
        content_type: "audio/mpeg".into(),
        itag: None,
    };
    let sample_id = sample_id_of(&source);
    s.rig.samples.store(
        &sample_id,
        &HeardPrints {
            raw: items_in(&fixture("gate/prints/help-2009-240.json")),
            compressed: "AQAD".into(),
            seconds: 240,
            whole: true,
            reaches_end: true,
        },
        Some("bc:t:abc"),
    );
    let heard = HeardRecord {
        heard_at: Utc::now(),
        source,
        sample_id: Some(sample_id),
        seconds: None,
        server_made: false,
    };
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut ClipPrints::default(),
                lengths(&help())
            )
            .await,
        ClipReading::ThisSong
    );
    assert_eq!(
        asked(&s.server, "/facts").await,
        0,
        "no YouTube facts for a discovery ref"
    );
}

#[tokio::test]
async fn the_channel_guard_reads_unclear_for_another_channel() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    channel(&s.server, "Karaoke Hits").await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut ClipPrints::default(),
                lengths(&help())
            )
            .await,
        ClipReading::Unclear
    );
}

#[tokio::test]
async fn another_song_played_for_this_one_reads_another_song_or_take() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/mrsrobinson-studio-240.json"));
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut ClipPrints::default(),
                lengths(&help())
            )
            .await,
        ClipReading::AnotherSongOrTake
    );
}

#[tokio::test]
async fn a_300_second_song_whose_clip_sits_at_250_seconds_takes_a_whole_print_and_reads_this_song() {
    let s = setup().await;
    let dir = tempfile::tempdir().unwrap();
    // The heard song, 300 s, kept as the person's file; its stored sample stops at 240 s.
    let whole = dir.path().join("song.raw");
    std::fs::write(
        &whole,
        crate::services::prefetch::heard_samples::tests::song_bytes(300.0, 11),
    )
    .unwrap();
    let items = items_in(&whole);
    let source = HeardSource::Library {
        path: whole.to_string_lossy().into_owned(),
    };
    let capped = (240.0 / ITEM_SECONDS) as usize;
    s.rig.samples.store(
        &sample_id_of(&source),
        &HeardPrints {
            raw: items[..capped].to_vec(),
            compressed: "AQAD".into(),
            seconds: 300,
            whole: true,
            reaches_end: false,
        },
        None,
    );
    // The catalog's clip: 30 s from 250 s in.
    let from = (250.0 / ITEM_SECONDS) as usize;
    let clip_items = &items[from..from + (30.0 / ITEM_SECONDS) as usize];
    let clip_file = dir.path().join("clip.raw");
    std::fs::write(
        &clip_file,
        clip_items
            .iter()
            .flat_map(|i| i.to_le_bytes())
            .collect::<Vec<u8>>(),
    )
    .unwrap();
    help_on_deezer_at(&s.server, &clip_file, 300).await;
    let routing = SoulseekRouting {
        duration: Some(300),
        ..help()
    };
    let heard = HeardRecord {
        heard_at: Utc::now(),
        source,
        sample_id: None,
        seconds: None,
        server_made: false,
    };
    let mut prints = ClipPrints::default();
    assert_eq!(
        s.clip
            .read(
                &routing,
                &HeardRecording::default(),
                &heard,
                &mut prints,
                lengths(&routing)
            )
            .await,
        ClipReading::ThisSong
    );
    assert_eq!(prints.whole_heard.as_deref(), Some(items.as_slice()));
}

#[tokio::test]
async fn a_deezer_429_then_a_200_gives_a_reading_never_no_clip() {
    let s = setup().await;
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&s.server)
        .await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    channel(&s.server, "The Beatles").await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    let mut prints = ClipPrints::default();
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut prints,
                lengths(&help())
            )
            .await,
        ClipReading::Busy(WaitingFor::Deezer)
    );
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut prints,
                lengths(&help())
            )
            .await,
        ClipReading::ThisSong
    );
}

#[tokio::test]
async fn an_isrc_whose_deezer_track_is_another_song_is_skipped_for_the_title_searchs_track() {
    let s = setup().await;
    let preview = |name: &str| format!("{}/clip/{name}.mp3", s.server.uri());
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(track(7, "Yesterday", "The Beatles", 125, &preview("yesterday")))
        .mount(&s.server)
        .await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"data":[{"id":5,"title":"Help!","duration":139,"artist":{"id":1,"name":"The Beatles"},"album":{"id":9,"title":"Help!"}}]}"#,
            "application/json",
        ))
        .mount(&s.server)
        .await;
    Mock::given(path("/track/5"))
        .respond_with(track(5, "Help!", "The Beatles", 139, &preview("help")))
        .mount(&s.server)
        .await;
    Mock::given(path("/clip/help.mp3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            std::fs::read(fixture("clip/help-2009-clip.json")).unwrap(),
            "audio/mpeg",
        ))
        .mount(&s.server)
        .await;
    channel(&s.server, "The Beatles - Topic").await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut ClipPrints::default(),
                lengths(&help())
            )
            .await,
        ClipReading::ThisSong
    );
    assert_eq!(
        asked(&s.server, "/clip/yesterday").await,
        0,
        "another song's clip is never fetched"
    );
    assert_eq!(asked(&s.server, "/clip/help").await, 1);
}

#[tokio::test]
async fn a_matching_track_with_no_clip_is_passed_over_for_the_next_match() {
    let s = setup().await;
    let preview = format!("{}/clip/help.mp3", s.server.uri());
    // Where Deezer does not serve the server's country, a song's own record names no clip.
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(track(116, "Help! (Remastered 2009)", "The Beatles", 139, ""))
        .mount(&s.server)
        .await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"data":[{"id":5,"title":"Help!","duration":139,"artist":{"id":1,"name":"The Beatles"},"album":{"id":9,"title":"Help!"}}]}"#,
            "application/json",
        ))
        .mount(&s.server)
        .await;
    Mock::given(path("/track/5"))
        .respond_with(track(5, "Help!", "The Beatles", 139, &preview))
        .mount(&s.server)
        .await;
    Mock::given(path("/clip/help.mp3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            std::fs::read(fixture("clip/help-2009-clip.json")).unwrap(),
            "audio/mpeg",
        ))
        .mount(&s.server)
        .await;
    channel(&s.server, "The Beatles - Topic").await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut ClipPrints::default(),
                lengths(&help())
            )
            .await,
        ClipReading::ThisSong
    );
    assert_eq!(asked(&s.server, "/track/5").await, 1, "the next match was asked");
}

/// A song with no ISRC on a server Deezer does not serve: the title search is answered from
/// Apple's catalog, and Apple's clip of the song is the one read.
#[tokio::test]
async fn where_deezer_hides_its_catalog_apples_clip_is_read() {
    use crate::services::apple::{AppleCatalog, ApplePace, PaceConfig};
    use crate::services::metadata::{DeezerReach, DeezerStandIn, DoorInfos};

    let s = setup().await;
    let apple_server = MockServer::start().await;
    let pace = Arc::new(ApplePace::new(PaceConfig::unpaced()));
    let reach = Arc::new(DeezerReach::new(Arc::clone(&pace)));
    let apple = Arc::new(AppleCatalog::with_bases(
        pace,
        &apple_server.uri(),
        &apple_server.uri(),
        None,
    ));
    let stand_in = Arc::new(DeezerStandIn::new(Arc::clone(&reach), apple));
    let door = Arc::new(DeezerRateLimitHandler::with_api_host(
        Arc::new(DeezerRateLimiter::new()),
        "127.0.0.1",
    ));
    stand_in.set_door(Arc::downgrade(&door));
    door.set_stand_in(Arc::clone(&stand_in));
    reach.set_reader(Arc::new(DoorInfos::new(Arc::downgrade(&door), &s.server.uri())));
    let deezer = Arc::new(DeezerMetadataService::with_base_url(
        Arc::clone(&door),
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        s.server.uri(),
    ));
    let clip = CatalogClip::new(
        deezer,
        s.rig.samples.clone(),
        Arc::new(YouTubeResolver::with_base_url(Some(&s.server.uri()))),
    );
    let cdn = Url::parse(&s.server.uri()).unwrap();
    clip.use_clip_hosts(Arc::new(move |url: &Url| {
        url.host_str() == cdn.host_str() && url.port() == cdn.port()
    }));

    Mock::given(path("/infos"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"country_iso":"IN","country":"India","open":false}"#,
            "application/json",
        ))
        .mount(&s.server)
        .await;
    reach.read_infos().await;
    let song = format!(
        r#"{{"wrapperType":"track","kind":"song","trackId":1440833098,"trackName":"Help!","artistName":"The Beatles","artistId":136975,"collectionId":1441164426,"collectionName":"Help!","trackTimeMillis":139000,"trackNumber":1,"discNumber":1,"trackExplicitness":"notExplicit","previewUrl":"{}/clip/apple-help.mp3","artworkUrl100":"https://is1-ssl.mzstatic.com/image/thumb/a/100x100bb.jpg"}}"#,
        s.server.uri()
    );
    let answer = format!(r#"{{"resultCount":1,"results":[{song}]}}"#);
    for apple_path in ["/search", "/lookup"] {
        Mock::given(path(apple_path))
            .respond_with(ResponseTemplate::new(200).set_body_raw(answer.clone(), "text/javascript"))
            .mount(&apple_server)
            .await;
    }
    Mock::given(path("/clip/apple-help.mp3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            std::fs::read(fixture("clip/help-2009-clip.json")).unwrap(),
            "audio/mpeg",
        ))
        .mount(&s.server)
        .await;
    channel(&s.server, "The Beatles - Topic").await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    let routing = SoulseekRouting { isrc: None, ..help() };
    assert_eq!(
        clip.read(
            &routing,
            &HeardRecording::default(),
            &heard,
            &mut ClipPrints::default(),
            lengths(&routing)
        )
        .await,
        ClipReading::ThisSong
    );
    assert_eq!(asked(&s.server, "/clip/apple-help.mp3").await, 1, "Apple's clip");
}

#[tokio::test]
async fn a_clip_redirected_off_the_cdn_is_never_fetched() {
    let s = setup().await;
    let elsewhere = MockServer::start().await;
    let preview = format!("{}/clip/help.mp3", s.server.uri());
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(track(116, "Help!", "The Beatles", 139, &preview))
        .mount(&s.server)
        .await;
    Mock::given(path("/clip/help.mp3"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", format!("{}/clip.mp3", elsewhere.uri())),
        )
        .mount(&s.server)
        .await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut ClipPrints::default(),
                lengths(&help())
            )
            .await,
        ClipReading::NoClip
    );
    assert!(elsewhere.received_requests().await.unwrap_or_default().is_empty());
}

#[tokio::test]
async fn a_clip_over_2_mb_is_no_clip_and_leaves_nothing() {
    let s = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big.raw");
    std::fs::write(&big, vec![1u8; (MAX_CLIP_BYTES + 1) as usize]).unwrap();
    help_on_deezer(&s.server, &big).await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut ClipPrints::default(),
                lengths(&help())
            )
            .await,
        ClipReading::NoClip
    );
    assert_eq!(
        std::fs::read_dir(s.rig.samples.scratch_folder()).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn a_held_records_saved_prints_are_reused() {
    let s = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("song.raw");
    std::fs::write(&file, b"x").unwrap();
    let heard = HeardRecord {
        heard_at: Utc::now(),
        source: HeardSource::Library {
            path: file.to_string_lossy().into_owned(),
        },
        sample_id: None,
        seconds: None,
        server_made: false,
    };
    // A check before the hold took both prints, and the hold saved them.
    let holds = SoulseekHoldStore::new(None::<PathBuf>);
    let record = holds.hold(crate::services::common::soulseek_hold_store::HeldAcquisition {
        provider: "soulseek".into(),
        external_id: "help".into(),
        requested_by: Some("anna".into()),
        held_since_utc: Utc::now(),
        waiting_for: Some(WaitingFor::AcoustIdOff),
        ..Default::default()
    });
    // The holder carries the record the whole print was taken from.
    holds.update(&record.key(), |kept| kept.holders[0].heard = Some(heard.clone()));
    ClipPrints {
        clip: Some(items_in(&fixture("clip/help-2009-clip.json"))),
        whole_heard: Some(items_in(&fixture("gate/prints/help-2009-240.json"))),
        whole_of: Some(record_sample(&heard)),
        ..Default::default()
    }
    .save_to(&holds, &record.key(), "anna");
    let saved = holds.get(&record.key()).unwrap();
    assert!(saved.clip_print.is_some());
    assert!(saved.holders[0].whole_heard_print.is_some());
    assert_eq!(saved.holders[0].whole_heard_of, Some(record_sample(&heard)));

    // The hold resumes: the saved prints are read back for the holder's record's own sample, and
    // nothing is fetched twice.
    let mut prints = ClipPrints::of_hold(&saved, "Anna");
    assert_eq!(prints.whole_of, Some(record_sample(&heard)));
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut prints,
                lengths(&help())
            )
            .await,
        ClipReading::ThisSong
    );
    assert!(
        s.server.received_requests().await.unwrap_or_default().is_empty(),
        "nothing fetched twice"
    );
}

/// A shim that does not answer the channel question as asked (one older than Octo, which answers
/// from its cache) holds for the shim and its round, never Keep anyway; only a video that is gone
/// reads unclear.
#[tokio::test]
async fn an_old_shim_holds_for_the_shim_and_a_gone_video_reads_unclear() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    Mock::given(path("/facts"))
        .and(query_param("id", HEARD))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(r#"{"channel":"The Beatles - Topic"}"#, "application/json"),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&s.server)
        .await;
    Mock::given(path("/facts"))
        .and(query_param("id", HEARD))
        .respond_with(ResponseTemplate::new(410).set_body_raw(
            r#"{"error":"video_unavailable","fresh":true}"#,
            "application/json",
        ))
        .mount(&s.server)
        .await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    let mut prints = ClipPrints::default();
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut prints,
                lengths(&help())
            )
            .await,
        ClipReading::Busy(WaitingFor::Shim)
    );
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut prints,
                lengths(&help())
            )
            .await,
        ClipReading::Unclear
    );
}

/// A clip fpcalc could not print says nothing of the song: it reads as unprinted, so the heart
/// holds and runs the check again later, never reading "no clip" (which holds with Keep anyway for
/// good) nor waiting for a Deezer that answered.
#[tokio::test]
async fn a_clip_fpcalc_could_not_print_holds_rather_than_reading_no_clip() {
    let s = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let unprintable = dir.path().join("clip.raw");
    std::fs::write(&unprintable, b"ab").unwrap();
    help_on_deezer(&s.server, &unprintable).await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    let mut prints = ClipPrints::default();
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut prints,
                lengths(&help())
            )
            .await,
        ClipReading::Unprinted
    );
    assert_eq!(prints.clip, None, "nothing is kept of a clip never printed");
}

/// The clip reads every name the song goes by: Deezer's track for the routing's ISRC is the song
/// by that code and a length that fits although its names are written in another script than the
/// request; another track is the song under one of the routing's split names or R's MusicBrainz
/// names; and the heard video's channel passes under one of R's MusicBrainz names, where without
/// that name it does not name the artist.
#[tokio::test]
async fn the_clip_reads_every_name() {
    let romanized = SoulseekRouting {
        artist: Some("Yuki Chiba".into()),
        title: Some("Odoritakunaru".into()),
        ..help()
    };
    let named_r = HeardRecording {
        artist_names: vec!["千葉雄喜".into()],
        ..Default::default()
    };
    let no_r = HeardRecording::default();
    let deezer = |title: &str, artist: &str, seconds: i32| DeezerTrack {
        id: "116".into(),
        title: title.into(),
        artist: artist.into(),
        duration_seconds: Some(seconds),
        isrc: Some(ISRC.into()),
        clip_url: None,
    };
    let native = deezer("踊りたくなる", "千葉雄喜", 139);
    assert!(
        is_this_song(&native, &romanized, &no_r, Some(ISRC), romanized.duration),
        "by its code and length"
    );
    assert!(
        !is_this_song(
            &deezer("踊りたくなる", "千葉雄喜", 125),
            &romanized,
            &no_r,
            Some(ISRC),
            romanized.duration
        ),
        "a length that does not fit"
    );
    assert!(
        !is_this_song(
            &native,
            &romanized,
            &no_r,
            Some("USUM70741299"),
            romanized.duration
        ),
        "another code"
    );
    assert!(
        !is_this_song(&native, &romanized, &no_r, None, romanized.duration),
        "names in another script alone"
    );
    let no_length = SoulseekRouting {
        artist: Some("Yuki Chiba".into()),
        title: Some("Odoritakunaru".into()),
        duration: None,
        ..help()
    };
    assert!(
        !is_this_song(
            &deezer("踊りたくなる", "千葉雄喜", 139),
            &no_length,
            &no_r,
            Some(ISRC),
            no_length.duration
        ),
        "a code with the song's length unknown"
    );
    let chiba = deezer("Odoritakunaru", "千葉雄喜", 139);
    assert!(
        is_this_song(&chiba, &romanized, &named_r, None, romanized.duration),
        "one of R's MusicBrainz names"
    );
    assert!(!is_this_song(&chiba, &romanized, &no_r, None, romanized.duration));
    let duet = SoulseekRouting {
        artist: Some("Ryan Gosling & Emma Stone".into()),
        title: Some("City of Stars".into()),
        duration: Some(150),
        isrc: None,
        ..help()
    };
    assert!(
        is_this_song(
            &deezer("City of Stars", "Emma Stone", 150),
            &duet,
            &no_r,
            None,
            duet.duration
        ),
        "a split name"
    );

    for (r, reads) in [(&named_r, ClipReading::ThisSong), (&no_r, ClipReading::Unclear)] {
        let s = setup().await;
        let preview = format!("{}/clip/odoritakunaru.mp3", s.server.uri());
        Mock::given(path(format!("/track/isrc:{ISRC}")))
            .respond_with(track(116, "踊りたくなる", "千葉雄喜", 139, &preview))
            .mount(&s.server)
            .await;
        Mock::given(path("/clip/odoritakunaru.mp3"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                std::fs::read(fixture("clip/help-2009-clip.json")).unwrap(),
                "audio/mpeg",
            ))
            .mount(&s.server)
            .await;
        channel(&s.server, "千葉雄喜 - Topic").await;
        let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
        assert_eq!(
            s.clip
                .read(
                    &romanized,
                    r,
                    &heard,
                    &mut ClipPrints::default(),
                    lengths(&romanized)
                )
                .await,
            reads
        );
    }
}

/// `brandon` heard the copy of Help! fetched ahead, made from `video` when it came from YouTube;
/// its stored sample is the 2009 print.
fn heard_copy(s: &Setup, video: Option<&str>) -> HeardRecord {
    use crate::services::prefetch::{AheadSidecar, file_name, prepare_folder, write_sidecar};
    let folder = s._dir.path().join("prefetch");
    prepare_folder(&folder).unwrap();
    let file = folder.join(file_name("soulseek", "help", "m4a"));
    std::fs::write(&file, b"x").unwrap();
    let ready_at = Utc::now();
    write_sidecar(
        &file,
        &AheadSidecar {
            provider: "soulseek".into(),
            external_id: "help".into(),
            ready_at: Some(ready_at),
            video_id: video.map(str::to_string),
            ..Default::default()
        },
    )
    .unwrap();
    let source = HeardSource::Copy {
        key: "soulseek:help".into(),
        ready_at: Some(ready_at),
        source_file: None,
    };
    let id = sample_id_of(&source);
    s.rig.samples.store(
        &id,
        &HeardPrints {
            raw: items_in(&fixture("gate/prints/help-2009-240.json")),
            compressed: "AQAD".into(),
            seconds: 240,
            whole: true,
            reaches_end: true,
        },
        None,
    );
    HeardRecord {
        heard_at: Utc::now(),
        source,
        sample_id: Some(id),
        seconds: None,
        server_made: false,
    }
}

/// A copy fetched ahead from a peer has no channel to vouch for it (a peer's upload can be a cover
/// that sounds like the song): it reads unclear. One made from a YouTube video is read by that
/// video's channel, as the video itself would be.
#[tokio::test]
async fn a_copy_fetched_ahead_passes_only_by_the_channel_of_its_own_video() {
    let peer = setup().await;
    help_on_deezer(&peer.server, &fixture("clip/help-2009-clip.json")).await;
    channel(&peer.server, "The Beatles - Topic").await;
    let from_a_peer = heard_copy(&peer, None);
    assert_eq!(
        peer.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &from_a_peer,
                &mut ClipPrints::default(),
                lengths(&help())
            )
            .await,
        ClipReading::Unclear
    );

    let youtube = setup().await;
    help_on_deezer(&youtube.server, &fixture("clip/help-2009-clip.json")).await;
    channel(&youtube.server, "The Beatles - Topic").await;
    let from_youtube = heard_copy(&youtube, Some(HEARD));
    assert_eq!(
        youtube
            .clip
            .read(
                &help(),
                &HeardRecording::default(),
                &from_youtube,
                &mut ClipPrints::default(),
                lengths(&help())
            )
            .await,
        ClipReading::ThisSong
    );
    assert_eq!(
        asked(&youtube.server, "/facts").await,
        1,
        "its video's channel was read"
    );
}

// ---- The channel's links: MusicBrainz names the artist a channel is ---------------------------

const KSLV_ID: &str = "e5fcf499-cef6-41c0-ba37-20d1f2c57552";
const OTHER_ID: &str = "a3cb23fc-acd3-4ce0-8f36-1e5aa6a18432";
const CHANNEL_ID: &str = "UCFyDhQ3yNr8eYl895l7nYJw";
/// A shim that names the channel's links.
const NEW_SHIM: &str = "features=seconds,loudness,urgent,channels; shim=3; ytdlp=x; boot=b";
/// One that does not.
const OLD_SHIM: &str = "features=seconds,loudness,urgent; shim=2; ytdlp=x; boot=b";
const DAY: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Help! as the catalog credits it to an artist MusicBrainz calls "KSLV": the channel "KSLV"
/// does not name "KSLV Noh".
fn kslv_help() -> SoulseekRouting {
    SoulseekRouting {
        artist: Some("KSLV Noh".into()),
        ..help()
    }
}

/// The heard video's channel by a fresh `/facts` from a shim answering `features`, with the
/// channel's id and handle URL when given.
async fn linked_channel(
    server: &MockServer,
    name: &str,
    id: Option<&str>,
    handle: Option<&str>,
    features: &str,
) {
    let mut body = serde_json::json!({ "fresh": true, "channel": name });
    if let Some(id) = id {
        body["channel_id"] = id.into();
    }
    if let Some(handle) = handle {
        body["uploader_url"] = format!("https://www.youtube.com/{handle}").into();
    }
    Mock::given(path("/facts"))
        .and(query_param("id", HEARD))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Octo-Shim-Features", features)
                .set_body_raw(body.to_string(), "application/json"),
        )
        .mount(server)
        .await;
}

/// MusicBrainz's URL lookup relates the channel's links to these artists, each by `(type, id)`.
async fn links_to(server: &MockServer, relations: &[(&str, &str)]) {
    let relations: Vec<serde_json::Value> = relations
        .iter()
        .map(|(kind, id)| {
            serde_json::json!({
                "type": kind, "target-type": "artist", "ended": false, "direction": "backward",
                "artist": { "id": id, "name": "Someone" },
            })
        })
        .collect();
    let body = serde_json::json!({
        "resource": format!("https://www.youtube.com/channel/{CHANNEL_ID}"),
        "relations": relations,
    });
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json"))
        .mount(server)
        .await;
}

/// The search of `artist`'s recordings answers these `(title, length ms)`, each credited to them.
async fn artist_recordings(server: &MockServer, artist: &str, rows: &[(&str, i64)]) {
    let recordings: Vec<serde_json::Value> = rows
        .iter()
        .enumerate()
        .map(|(at, (title, length))| {
            serde_json::json!({
                "id": format!("0000000{at}-0000-0000-0000-000000000000"), "score": 100,
                "title": title, "length": length,
                "artist-credit": [{ "name": "KSLV", "artist": { "id": artist } }],
            })
        })
        .collect();
    Mock::given(path("/ws/2/recording/"))
        .and(wiremock::matchers::query_param_contains(
            "query",
            format!("arid:{artist}"),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            serde_json::json!({ "recordings": recordings }).to_string(),
            "application/json",
        ))
        .mount(server)
        .await;
}

/// The check of the heard video against Help! by "KSLV Noh", with R `r`, `ask` and AcoustID's
/// answer `acoust_id`.
async fn linked_read(
    s: &Setup,
    r: &HeardRecording,
    ask: ClipAsk,
    acoust_id: Option<&AcoustIdOutcome>,
) -> ClipRead {
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    s.clip
        .read_with(
            &kslv_help(),
            r,
            &heard,
            &mut ClipPrints::default(),
            lengths(&kslv_help()),
            ask,
            acoust_id,
        )
        .await
}

/// The URL lookups and the artist searches MusicBrainz was asked.
async fn music_brainz_asked(server: &MockServer) -> (usize, usize) {
    (
        asked(server, "/ws/2/url").await,
        asked(server, "/ws/2/recording/").await,
    )
}

/// What a held channel lookup came to is taken only while younger than a kept answer lasts (90 s
/// here): one older is dropped and the lookup asked now, so an old "linked to nobody" never reads
/// as new.
#[tokio::test]
async fn a_held_channel_lookup_past_its_life_is_asked_again() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};
    use crate::services::you_tube::you_tube_resolver::channel_links;
    use std::time::Duration;

    let links = channel_links(Some(CHANNEL_ID), None);
    let question = octo_core::fingerprint::music_brainz_client::url_lookup_url(&links).expect("the lookup");
    let nobody = serde_json::json!({
        "resource": format!("https://www.youtube.com/channel/{CHANNEL_ID}"),
        "relations": [],
    });
    for (age, linked, lookups) in [(70, 0, 0), (120, 1, 1)] {
        let s = setup_with(Some(Duration::from_secs(90))).await;
        links_to(&s.server, &[("youtube", KSLV_ID)]).await;
        let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
        music_brainz.leave_settled(&question, Some(nobody.clone()), Duration::from_secs(age));
        match music_brainz.channel_artists(&links, Lane::Heart).await {
            Linked::Answered(artists) => assert_eq!(artists.len(), linked, "{age} s old"),
            other => panic!("{age} s old: {other:?}"),
        }
        assert_eq!(asked(&s.server, "/ws/2/url").await, lookups, "{age} s old");
    }
}

/// "Disaster": the channel "KSLV" does not name "KSLV Noh", but MusicBrainz lists it (the live
/// answer) as the artist KSLV's own, and KSLV has the song at its length: this song. Every link
/// form the shim names goes into the one lookup.
#[tokio::test]
async fn a_channel_musicbrainz_links_to_an_artist_with_the_song_reads_this_song() {
    let s = setup_with(Some(DAY)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), Some("@KSLV"), NEW_SHIM).await;
    let live = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../octo-core/tests/fixtures/musicbrainz/url-lookup-kslv-one.json"
    ))
    .unwrap();
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(live, "application/json"))
        .mount(&s.server)
        .await;
    artist_recordings(&s.server, KSLV_ID, &[("Help!", 139_000)]).await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!(read.reading, ClipReading::ThisSong);
    assert!(!read.final_check, "a song proven is never noted");
    assert_eq!(read.video.as_deref(), Some(HEARD));
    assert!(read.shim_channels);
    assert_eq!(music_brainz_asked(&s.server).await, (1, 1));
    let lookup = s
        .server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|request| request.url.path() == "/ws/2/url")
        .expect("the lookup");
    let resources: Vec<String> = lookup
        .url
        .query_pairs()
        .filter(|(key, _)| key == "resource")
        .map(|(_, value)| value.into_owned())
        .collect();
    assert_eq!(
        resources,
        [
            format!("https://www.youtube.com/channel/{CHANNEL_ID}"),
            format!("https://music.youtube.com/channel/{CHANNEL_ID}"),
            "https://www.youtube.com/@KSLV".to_string(),
            "https://www.youtube.com/@kslv".to_string(),
        ]
    );
    assert!(lookup.url.query().unwrap_or("").contains("inc=artist-rels"));
}

/// A channel known only by its handle is asked by it, and a `youtube music` link counts.
#[tokio::test]
async fn a_handle_alone_and_a_youtube_music_link_are_enough() {
    let s = setup_with(Some(DAY)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&s.server, "KSLV", None, Some("@kslv"), NEW_SHIM).await;
    links_to(&s.server, &[("youtube music", KSLV_ID)]).await;
    artist_recordings(&s.server, KSLV_ID, &[("Help!", 140_000)]).await;
    let read = linked_read(&s, &HeardRecording::default(), ClipAsk::default(), None).await;
    assert_eq!(read.reading, ClipReading::ThisSong);
    assert_eq!(music_brainz_asked(&s.server).await, (1, 1));
}

/// A linked artist without the song (another song, or the song at another length) is unclear,
/// for good; of two linked artists the second one having it is enough.
#[tokio::test]
async fn a_linked_artist_without_the_song_is_unclear_for_good_and_the_second_artist_counts() {
    let s = setup_with(Some(DAY)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    links_to(&s.server, &[("youtube", KSLV_ID)]).await;
    artist_recordings(&s.server, KSLV_ID, &[("Help!", 90_000), ("Yesterday", 139_000)]).await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!(read.reading, ClipReading::Unclear);
    assert!(
        read.final_check,
        "every question answered, the video known, AcoustID final"
    );
    assert_eq!(
        music_brainz_asked(&s.server).await,
        (1, 1),
        "the mocks were asked"
    );

    let two = setup_with(Some(DAY)).await;
    help_on_deezer(&two.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&two.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    links_to(&two.server, &[("youtube", OTHER_ID), ("youtube", KSLV_ID)]).await;
    artist_recordings(&two.server, OTHER_ID, &[("Yesterday", 139_000)]).await;
    artist_recordings(&two.server, KSLV_ID, &[("Help!", 139_000)]).await;
    let read = linked_read(&two, &HeardRecording::default(), ClipAsk::default(), None).await;
    assert_eq!(read.reading, ClipReading::ThisSong);
    assert_eq!(music_brainz_asked(&two.server).await, (1, 2));
}

/// More than three linked artists is no one artist's channel: nothing more is asked. One of R's
/// own artists among those linked is this song at once.
#[tokio::test]
async fn four_linked_artists_ask_nothing_more_and_rs_artist_needs_no_search() {
    let s = setup_with(Some(DAY)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    let ids = [
        "11111111-1111-1111-1111-111111111111",
        "22222222-2222-2222-2222-222222222222",
        "33333333-3333-3333-3333-333333333333",
        KSLV_ID,
    ];
    links_to(&s.server, &ids.map(|id| ("youtube", id))).await;
    artist_recordings(&s.server, KSLV_ID, &[("Help!", 139_000)]).await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!(read.reading, ClipReading::Unclear);
    assert!(read.final_check);
    assert_eq!(music_brainz_asked(&s.server).await, (1, 0), "no search");

    let r = HeardRecording {
        artist_ids: vec![KSLV_ID.to_uppercase()],
        ..Default::default()
    };
    let by_r = setup_with(Some(DAY)).await;
    help_on_deezer(&by_r.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&by_r.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    links_to(&by_r.server, &ids.map(|id| ("youtube", id))).await;
    let read = linked_read(&by_r, &r, ClipAsk::default(), None).await;
    assert_eq!(read.reading, ClipReading::ThisSong);
    assert_eq!(
        music_brainz_asked(&by_r.server).await,
        (1, 0),
        "R's artist needs no search"
    );
}

/// A check that may not ask MusicBrainz (Lidarr's saved gates) reads the channel as before: no
/// call, unclear. The same check that may ask does.
#[tokio::test]
async fn a_check_that_may_not_ask_musicbrainz_asks_nothing() {
    let s = setup_with(Some(DAY)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    links_to(&s.server, &[("youtube", KSLV_ID)]).await;
    artist_recordings(&s.server, KSLV_ID, &[("Help!", 139_000)]).await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk { music_brainz: false },
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!(read.reading, ClipReading::Unclear);
    assert!(
        !read.final_check,
        "a shim that names links could be asked another time"
    );
    assert_eq!(music_brainz_asked(&s.server).await, (0, 0));
    let read = linked_read(&s, &HeardRecording::default(), ClipAsk::default(), None).await;
    assert_eq!(read.reading, ClipReading::ThisSong);
    assert_eq!(music_brainz_asked(&s.server).await, (1, 1));
}

/// A MusicBrainz that does not answer holds for MusicBrainz with the very question asked, which
/// is what a hold re-asks; one that refuses the question learns nothing and is not final.
#[tokio::test]
async fn a_busy_musicbrainz_holds_on_its_question_and_a_refusal_is_not_final() {
    let s = setup_with(Some(DAY)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&s.server)
        .await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!(read.reading, ClipReading::Busy(WaitingFor::MusicBrainz));
    assert!(!read.final_check);
    let links = crate::services::you_tube::you_tube_resolver::channel_links(Some(CHANNEL_ID), None);
    assert_eq!(
        read.question,
        octo_core::fingerprint::music_brainz_client::url_lookup_url(&links)
    );
    assert!(music_brainz_asked(&s.server).await.0 >= 1);

    let refused = setup_with(Some(DAY)).await;
    help_on_deezer(&refused.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&refused.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&refused.server)
        .await;
    let read = linked_read(
        &refused,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!(read.reading, ClipReading::Unclear);
    assert!(!read.final_check, "nothing was learned");
    assert_eq!(read.question, None);
}

/// No link known to MusicBrainz (its 404 for one link, an empty list for several) is an answer:
/// unclear, for good. A shim too old to name the links answers the same next time, so its
/// unclear is final too; a new shim that named no link is not.
#[tokio::test]
async fn no_known_link_and_an_older_shim_are_final_and_a_new_shim_with_no_link_is_not() {
    let s = setup_with(Some(DAY)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&s.server)
        .await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!((read.reading, read.final_check), (ClipReading::Unclear, true));
    assert_eq!(music_brainz_asked(&s.server).await, (1, 0));

    let old = setup_with(Some(DAY)).await;
    help_on_deezer(&old.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&old.server, "KSLV", None, None, OLD_SHIM).await;
    let read = linked_read(
        &old,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!((read.reading, read.final_check), (ClipReading::Unclear, true));
    assert!(!read.shim_channels);

    let new = setup_with(Some(DAY)).await;
    help_on_deezer(&new.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&new.server, "KSLV", None, None, NEW_SHIM).await;
    let read = linked_read(
        &new,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!((read.reading, read.final_check), (ClipReading::Unclear, false));
    assert_eq!(music_brainz_asked(&new.server).await, (0, 0));
}

/// A channel's answers are kept: a second check asks MusicBrainz nothing, until they run out.
#[tokio::test]
async fn the_channels_answers_are_kept_until_they_run_out() {
    let kept = setup_with(Some(DAY)).await;
    help_on_deezer(&kept.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&kept.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    links_to(&kept.server, &[("youtube", KSLV_ID)]).await;
    artist_recordings(&kept.server, KSLV_ID, &[("Help!", 139_000)]).await;
    for _ in 0..2 {
        let read = linked_read(&kept, &HeardRecording::default(), ClipAsk::default(), None).await;
        assert_eq!(read.reading, ClipReading::ThisSong);
    }
    assert_eq!(music_brainz_asked(&kept.server).await, (1, 1));

    let gone = setup_with(Some(std::time::Duration::ZERO)).await;
    help_on_deezer(&gone.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&gone.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    links_to(&gone.server, &[("youtube", KSLV_ID)]).await;
    artist_recordings(&gone.server, KSLV_ID, &[("Help!", 139_000)]).await;
    for _ in 0..2 {
        linked_read(&gone, &HeardRecording::default(), ClipAsk::default(), None).await;
    }
    assert_eq!(music_brainz_asked(&gone.server).await, (2, 2));
}

/// One check of Help! against the heard video printed as `print`, AcoustID off.
async fn read_once(s: &Setup, print: &str) -> ClipRead {
    let heard = heard_video(&s.rig, &fixture(print));
    s.clip
        .read_with(
            &help(),
            &HeardRecording::default(),
            &heard,
            &mut ClipPrints::default(),
            lengths(&help()),
            ClipAsk::default(),
            Some(&AcoustIdOutcome::Off),
        )
        .await
}

/// What is final: unclear by sound and another song or take from a whole heard print, and no
/// catalog track, each with AcoustID's own answer final and the video known; never a clip the CDN
/// would not give, a heard print that stops short, or an AcoustID answer that could change.
#[tokio::test]
async fn what_a_final_check_is() {
    let off = AcoustIdOutcome::Off;
    let answered = AcoustIdOutcome::Answered(Default::default());
    let invalid = AcoustIdOutcome::Unreadable { code: Some(3) };
    assert!(
        acoust_id_final(Some(&off)) && acoust_id_final(Some(&answered)) && acoust_id_final(Some(&invalid))
    );
    for open in [
        AcoustIdOutcome::Busy,
        AcoustIdOutcome::Unreadable { code: None },
        AcoustIdOutcome::Unreadable { code: Some(8) },
    ] {
        assert!(!acoust_id_final(Some(&open)), "{open:?}");
    }
    assert!(!acoust_id_final(None));

    let another = setup().await;
    help_on_deezer(&another.server, &fixture("clip/help-2009-clip.json")).await;
    let read = read_once(&another, "gate/prints/mrsrobinson-studio-240.json").await;
    assert_eq!(
        (read.reading, read.final_check),
        (ClipReading::AnotherSongOrTake, true)
    );

    // The catalog's track of the song carries no clip, by its code and by the title search.
    let none = setup().await;
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(track(116, "Help! (Remastered 2009)", "The Beatles", 139, ""))
        .mount(&none.server)
        .await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"data":[{"id":116,"title":"Help! (Remastered 2009)","duration":139,"artist":{"id":1,"name":"The Beatles"},"album":{"id":9,"title":"Help!"}}]}"#,
            "application/json",
        ))
        .mount(&none.server)
        .await;
    Mock::given(path("/track/116"))
        .respond_with(track(116, "Help! (Remastered 2009)", "The Beatles", 139, ""))
        .mount(&none.server)
        .await;
    let read = read_once(&none, "gate/prints/help-2009-240.json").await;
    assert_eq!((read.reading, read.final_check), (ClipReading::NoClip, true));

    // The catalog holds no track of the song at all: its code and its title search both lead to
    // another song.
    let elsewhere = setup().await;
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(track(117, "Yesterday", "Someone Else", 125, ""))
        .mount(&elsewhere.server)
        .await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"data":[{"id":117,"title":"Help! (Remastered 2009)","duration":139,"artist":{"id":1,"name":"The Beatles"},"album":{"id":9,"title":"Help!"}}]}"#,
            "application/json",
        ))
        .mount(&elsewhere.server)
        .await;
    Mock::given(path("/track/117"))
        .respond_with(track(117, "Yesterday", "Someone Else", 125, ""))
        .mount(&elsewhere.server)
        .await;
    let read = read_once(&elsewhere, "gate/prints/help-2009-240.json").await;
    assert_eq!(
        (read.reading, read.final_check),
        (ClipReading::NoClip, true),
        "no track of the song"
    );

    let big = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let oversized = dir.path().join("big.raw");
    std::fs::write(&oversized, vec![1u8; (MAX_CLIP_BYTES + 1) as usize]).unwrap();
    help_on_deezer(&big.server, &oversized).await;
    let read = read_once(&big, "gate/prints/help-2009-240.json").await;
    assert_eq!(
        (read.reading, read.final_check),
        (ClipReading::NoClip, false),
        "the CDN's answer may not be its next"
    );

    let library = setup().await;
    help_on_deezer(&library.server, &fixture("clip/help-2009-clip.json")).await;
    let heard = HeardRecord {
        source: HeardSource::Library {
            path: "/music/help.flac".into(),
        },
        ..heard_video(&library.rig, &fixture("gate/prints/mrsrobinson-studio-240.json"))
    };
    let read = library
        .clip
        .read_with(
            &help(),
            &HeardRecording::default(),
            &heard,
            &mut ClipPrints {
                whole_heard: Some(items_in(&fixture("gate/prints/mrsrobinson-studio-240.json"))),
                ..Default::default()
            },
            lengths(&help()),
            ClipAsk::default(),
            Some(&AcoustIdOutcome::Off),
        )
        .await;
    assert_eq!(read.reading, ClipReading::AnotherSongOrTake);
    assert!(!read.final_check, "no video to note");
}

/// A question held until MusicBrainz gives up on it learns nothing: the next check is unclear but
/// not final, nothing is kept of it, and the check after asks again.
#[tokio::test]
async fn a_lookup_musicbrainz_gave_up_on_is_not_final_and_is_asked_again() {
    use crate::services::fingerprint::music_brainz_client::ReAsked;

    let s = setup_with(Some(DAY)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&s.server)
        .await;
    // MusicBrainz answers its probe, so each failure of the held lookup counts.
    Mock::given(path("/ws/2/artist/89ad4ac3-39f7-470e-963a-56509c546377"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json"))
        .mount(&s.server)
        .await;
    let busy = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    let question = busy.question.expect("held on its question");
    let (told, ended) = tokio::sync::oneshot::channel();
    s.music_brainz.as_ref().expect("MusicBrainz").re_ask(
        &question,
        Box::new(move |how| {
            let _ = told.send(how);
        }),
    );
    assert_eq!(ended.await.expect("ended"), ReAsked::GaveUp);

    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!((read.reading, read.final_check), (ClipReading::Unclear, false));
    let lookups = asked(&s.server, "/ws/2/url").await;
    let again = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!(
        again.reading,
        ClipReading::Busy(WaitingFor::MusicBrainz),
        "nothing was kept"
    );
    assert!(asked(&s.server, "/ws/2/url").await > lookups, "asked again");
}

/// The linked artist's search holds on its own question while MusicBrainz does not answer it, and
/// a refused search with no other artist to fit is unclear, not final.
#[tokio::test]
async fn the_artist_search_holds_on_its_question_and_a_refused_one_is_not_final() {
    let s = setup_with(Some(DAY)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    links_to(&s.server, &[("youtube", KSLV_ID)]).await;
    Mock::given(path("/ws/2/recording/"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&s.server)
        .await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!(read.reading, ClipReading::Busy(WaitingFor::MusicBrainz));
    let question = read.question.expect("its question");
    assert!(
        question.starts_with("recording/?query=") && question.contains(KSLV_ID),
        "{question}"
    );
    assert!(!read.final_check);

    let refused = setup_with(Some(DAY)).await;
    help_on_deezer(&refused.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&refused.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    links_to(&refused.server, &[("youtube", KSLV_ID)]).await;
    Mock::given(path("/ws/2/recording/"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&refused.server)
        .await;
    let read = linked_read(
        &refused,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!((read.reading, read.final_check), (ClipReading::Unclear, false));
    assert_eq!(read.question, None);
}

/// An artist search answered with something that cannot be read proves nothing: unclear, not
/// final, and not kept, so the next check asks again.
#[tokio::test]
async fn an_artist_search_that_cannot_be_read_is_not_final() {
    for odd in ["[]", "{}"] {
        let s = setup_with(Some(DAY)).await;
        help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
        linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
        links_to(&s.server, &[("youtube", KSLV_ID)]).await;
        Mock::given(path("/ws/2/recording/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(odd, "application/json"))
            .mount(&s.server)
            .await;
        for _ in 0..2 {
            let read = linked_read(
                &s,
                &HeardRecording::default(),
                ClipAsk::default(),
                Some(&AcoustIdOutcome::Off),
            )
            .await;
            assert_eq!(
                (read.reading, read.final_check),
                (ClipReading::Unclear, false),
                "{odd}"
            );
        }
        assert_eq!(music_brainz_asked(&s.server).await, (1, 2), "{odd}: asked again");
    }
}

/// MusicBrainz's search of one artist's recordings by length, as it answers: the rows within the
/// asked `dur:[a TO b]`, counted, `limit` from `offset`, nothing past the 500th, and 503 for the
/// offsets from `busy_from` on and for the slice `busy_range`. `with_count` false leaves the count
/// out.
#[derive(Clone)]
struct ArtistWindow {
    rows: Vec<(String, String, i64)>,
    with_count: bool,
    busy_from: Option<usize>,
    busy_range: Option<(i64, i64)>,
}

impl ArtistWindow {
    /// `n` recordings that are not the song, spread over `low` to `high` ms, and `song` (a title and
    /// length) among them when given.
    fn spread(n: usize, low: i64, high: i64, song: Option<(&str, i64)>) -> Self {
        let mut rows: Vec<(String, String, i64)> = (0..n)
            .map(|at| {
                let length = if n > 1 {
                    low + (high - low) * at as i64 / (n as i64 - 1)
                } else {
                    low
                };
                (
                    format!("10000000-0000-0000-0000-{at:012}"),
                    "Help! (Live)".to_string(),
                    length,
                )
            })
            .collect();
        // The song comes last, past the first page of a window that holds more than one, its id
        // its own: two songs are two recordings.
        if let Some((title, length)) = song {
            let id: u64 = title
                .bytes()
                .fold(1u64, |id, byte| id.wrapping_mul(31).wrapping_add(u64::from(byte)))
                % 1_000_000_000_000;
            rows.push((format!("20000000-0000-0000-0000-{id:012}"), title.into(), length));
        }
        ArtistWindow {
            rows,
            with_count: true,
            busy_from: None,
            busy_range: None,
        }
    }
}

impl wiremock::Respond for ArtistWindow {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let pair = |name: &str| {
            request
                .url
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        let query = pair("query").unwrap_or_default();
        let (offset, limit) = (
            pair("offset").and_then(|o| o.parse::<usize>().ok()).unwrap_or(0),
            pair("limit").and_then(|l| l.parse::<usize>().ok()).unwrap_or(25),
        );
        if offset + limit > 500 {
            return ResponseTemplate::new(400).set_body_raw(
                r#"{"error":"Must retrieve at most 500 search results"}"#,
                "application/json",
            );
        }
        if self.busy_from.is_some_and(|from| offset >= from && offset > 0) {
            return ResponseTemplate::new(503);
        }
        let range = query
            .split("dur:[")
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .and_then(|range| range.split_once(" TO "))
            .and_then(|(a, b)| Some((a.trim().parse::<i64>().ok()?, b.trim().parse::<i64>().ok()?)));
        let Some((low, high)) = range else {
            return ResponseTemplate::new(400);
        };
        if self.busy_range == Some((low, high)) {
            return ResponseTemplate::new(503);
        }
        let within: Vec<&(String, String, i64)> = self
            .rows
            .iter()
            .filter(|(_, _, length)| *length >= low && *length <= high)
            .collect();
        let page: Vec<serde_json::Value> = within
            .iter()
            .skip(offset)
            .take(limit)
            .map(|(id, title, length)| {
                serde_json::json!({
                    "id": id, "score": 100, "title": title, "length": length,
                    "artist-credit": [{ "artist": { "id": KSLV_ID } }],
                })
            })
            .collect();
        let mut body = serde_json::json!({ "recordings": page });
        if self.with_count {
            body["count"] = within.len().into();
        }
        ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json")
    }
}

async fn linked_setup() -> Setup {
    linked_setup_with(DAY).await
}

/// [`linked_setup`] keeping MusicBrainz's answers `link_ttl`.
async fn linked_setup_with(link_ttl: std::time::Duration) -> Setup {
    let s = setup_with(Some(link_ttl)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    links_to(&s.server, &[("youtube", KSLV_ID)]).await;
    s
}

async fn serve_window(s: &Setup, window: ArtistWindow) {
    Mock::given(path("/ws/2/recording/"))
        .respond_with(window)
        .mount(&s.server)
        .await;
}

/// MusicBrainz's index from now on: `window` answers before any window served earlier.
async fn serve_window_now(s: &Setup, window: ArtistWindow) {
    Mock::given(path("/ws/2/recording/"))
        .respond_with(window)
        .with_priority(1)
        .mount(&s.server)
        .await;
}

/// Every window question MusicBrainz was asked: its query, offset and limit.
async fn window_questions(s: &Setup) -> Vec<(String, usize, usize)> {
    s.server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path() == "/ws/2/recording/")
        .map(|request| {
            let pair = |name: &str| {
                request
                    .url
                    .query_pairs()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| value.into_owned())
            };
            (
                pair("query").unwrap_or_default(),
                pair("offset").and_then(|o| o.parse().ok()).unwrap_or(0),
                pair("limit").and_then(|l| l.parse().ok()).unwrap_or(0),
            )
        })
        .collect()
}

/// A window larger than one page is split by length until each slice comes back whole: all whole
/// without the song is a final no, kept as one entry; the song in a slice proves it. No question
/// carries a title, or reaches past the 500th result.
#[tokio::test]
async fn a_larger_window_is_split_until_each_slice_is_whole() {
    for (song, expected) in [
        (None, (ClipReading::Unclear, true)),
        (Some(("Help!", 140_500)), (ClipReading::ThisSong, false)),
    ] {
        let s = linked_setup().await;
        serve_window(&s, ArtistWindow::spread(150, 136_000, 142_000, song)).await;
        let read = linked_read(
            &s,
            &HeardRecording::default(),
            ClipAsk::default(),
            Some(&AcoustIdOutcome::Off),
        )
        .await;
        assert_eq!((read.reading, read.final_check), expected, "{song:?}");
        let asked = window_questions(&s).await;
        // The window, then its halves, the lower lengths first, each from its first page.
        let ranges: Vec<&str> = asked
            .iter()
            .map(|(query, _, _)| query.split(" AND ").nth(1).unwrap_or_default())
            .collect();
        assert_eq!(
            ranges,
            [
                "dur:[136000 TO 142000]",
                "dur:[136000 TO 139000]",
                "dur:[139001 TO 142000]"
            ],
            "{song:?}"
        );
        assert!(asked.iter().all(|(_, offset, _)| *offset == 0), "{asked:?}");
        for (query, offset, limit) in &asked {
            assert!(!query.contains("recording:"), "no title is asked: {query}");
            assert!(offset + limit <= 500, "{query} {offset} {limit}");
        }
        // Either answer is kept: a second check asks nothing more.
        linked_read(&s, &HeardRecording::default(), ClipAsk::default(), None).await;
        assert_eq!(window_questions(&s).await.len(), asked.len(), "{song:?}: kept");
    }
}

/// A full first page that says no count is not the whole window: the window is split, and slices
/// short of a full page are whole.
#[tokio::test]
async fn a_full_page_with_no_count_is_not_the_whole_window() {
    let s = linked_setup().await;
    serve_window(
        &s,
        ArtistWindow {
            with_count: false,
            ..ArtistWindow::spread(150, 136_000, 142_000, None)
        },
    )
    .await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!((read.reading, read.final_check), (ClipReading::Unclear, true));
    assert!(window_questions(&s).await.len() >= 3);
}

/// A window crowded at one length (more than a page at one millisecond) is split until the most
/// slices are asked, then its own pages are read, only to find the song, and no further than its
/// count: found there it is noted for that song alone, so another song of that length is asked for,
/// never taken as a no; missing it proves nothing.
#[tokio::test]
async fn a_window_no_slice_holds_whole_is_read_only_to_find_the_song() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};

    for (song, expected) in [
        (Some(("Help!", 139_000)), (ClipReading::ThisSong, false)),
        (None, (ClipReading::Unclear, false)),
    ] {
        let s = linked_setup().await;
        serve_window(&s, ArtistWindow::spread(150, 139_000, 139_000, song)).await;
        let read = linked_read(
            &s,
            &HeardRecording::default(),
            ClipAsk::default(),
            Some(&AcoustIdOutcome::Off),
        )
        .await;
        assert_eq!((read.reading, read.final_check), expected, "{song:?}");
        let asked = window_questions(&s).await;
        assert!(
            asked.iter().any(|(_, offset, _)| *offset == 100),
            "the window's second page: {asked:?}"
        );
        // The second page reaches the count: no page is asked past it.
        assert!(
            asked.iter().all(|(_, offset, _)| *offset < 150),
            "nothing past the count: {asked:?}"
        );
        for (query, offset, limit) in &asked {
            assert!(offset + limit <= 500, "{query} {offset} {limit}");
        }
        let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
        let again = music_brainz
            .artist_song(KSLV_ID, "Yesterday", 139, &[], Lane::Heart)
            .await;
        assert_eq!(
            again,
            Linked::Unanswered,
            "{song:?}: another song is not ruled out"
        );
        assert!(
            window_questions(&s).await.len() > asked.len(),
            "{song:?}: asked again"
        );
    }
}

/// A window answered whole and kept is read for another song of that length too: a no, asking
/// nothing.
#[tokio::test]
async fn a_whole_window_kept_answers_another_song_without_asking() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};

    let s = linked_setup().await;
    serve_window(
        &s,
        ArtistWindow::spread(40, 136_000, 142_000, Some(("Help!", 139_000))),
    )
    .await;
    let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(true)
    );
    let asked = window_questions(&s).await.len();
    assert_eq!(asked, 1, "one whole page");
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Yesterday", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(false)
    );
    assert_eq!(window_questions(&s).await.len(), asked, "kept");
}

/// Past the most slices, the window is read only to find the song, never further than
/// MusicBrainz serves: missing it proves nothing.
#[tokio::test]
async fn a_window_past_the_most_slices_proves_nothing() {
    use octo_core::fingerprint::music_brainz_client::{MOST_SEARCH_PAGES, MOST_WINDOW_SLICES};

    let s = linked_setup().await;
    serve_window(&s, ArtistWindow::spread(3_000, 136_000, 142_000, None)).await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!((read.reading, read.final_check), (ClipReading::Unclear, false));
    let asked = window_questions(&s).await;
    assert_eq!(
        asked.len(),
        MOST_WINDOW_SLICES + MOST_SEARCH_PAGES - 1,
        "{asked:?}"
    );
    for (query, offset, limit) in &asked {
        assert!(offset + limit <= 500, "{query} {offset} {limit}");
    }
}

/// A later page of a window no slice holds whole that MusicBrainz does not answer holds on that
/// page's own question.
#[tokio::test]
async fn a_busy_later_page_holds_on_its_own_question() {
    let s = linked_setup().await;
    serve_window(
        &s,
        ArtistWindow {
            busy_from: Some(100),
            ..ArtistWindow::spread(150, 139_000, 139_000, None)
        },
    )
    .await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!(read.reading, ClipReading::Busy(WaitingFor::MusicBrainz));
    let question = read.question.expect("its question");
    assert!(question.ends_with("&offset=100"), "{question}");
    assert!(!read.final_check);
}

/// A slice MusicBrainz does not answer holds on that slice's own question, its first page.
#[tokio::test]
async fn a_busy_slice_holds_on_its_own_question() {
    let s = linked_setup().await;
    serve_window(
        &s,
        ArtistWindow {
            busy_range: Some((139_001, 142_000)),
            ..ArtistWindow::spread(150, 136_000, 142_000, None)
        },
    )
    .await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!(read.reading, ClipReading::Busy(WaitingFor::MusicBrainz));
    assert!(!read.final_check);
    let question = read.question.expect("its question");
    assert_eq!(
        Some(question.as_str()),
        octo_core::fingerprint::music_brainz_client::artist_range_url(KSLV_ID, 139_001, 142_000, 0)
            .as_deref()
    );
}

/// A find is kept whole, so it may answer another song of that length, only when every slice asked
/// was whole and none is left to ask: a song first on a page that is not whole, or found in the
/// lower half with the upper half unasked, leaves another song to be asked for.
#[tokio::test]
async fn a_find_is_kept_whole_only_when_every_slice_was_whole_and_none_is_left() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};

    let song = (
        "20000000-0000-0000-0000-000000000001".to_string(),
        "Help!".to_string(),
        139_000,
    );
    // First on the window's own page, which holds 151.
    let mut first_on_a_full_page = ArtistWindow::spread(150, 136_000, 142_000, None);
    first_on_a_full_page.rows.insert(0, song.clone());
    // In the lower half, whole, with the upper half never asked.
    let in_the_lower_half = ArtistWindow::spread(150, 136_000, 142_000, Some(("Help!", 137_000)));
    for (case, window, asked_first) in [
        ("first on a full page", first_on_a_full_page, 1),
        ("in the lower half", in_the_lower_half, 2),
    ] {
        let s = linked_setup().await;
        serve_window(&s, window).await;
        let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
        assert_eq!(
            music_brainz
                .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
                .await,
            Linked::Answered(true),
            "{case}"
        );
        assert_eq!(window_questions(&s).await.len(), asked_first, "{case}");
        // Another song of that length is asked for, then ruled out by slices that are all whole.
        assert_eq!(
            music_brainz
                .artist_song(KSLV_ID, "Yesterday", 139, &[], Lane::Heart)
                .await,
            Linked::Answered(false),
            "{case}"
        );
        assert!(
            window_questions(&s).await.len() > asked_first,
            "{case}: asked for the other song"
        );
        // The first find is still kept beside what the second read.
        let asked = window_questions(&s).await.len();
        assert_eq!(
            music_brainz
                .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
                .await,
            Linked::Answered(true),
            "{case}"
        );
        assert_eq!(window_questions(&s).await.len(), asked, "{case}: kept");
    }
}

/// A song looked for in a window no slices hold whole and not found proves nothing, and the same
/// look is not asked again while the note of it lasts; another song, or the same one with other
/// codes, is still asked for.
#[tokio::test]
async fn a_song_missed_in_a_crowded_window_is_not_asked_for_again() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};

    let s = linked_setup().await;
    serve_window(&s, ArtistWindow::spread(150, 139_000, 139_000, None)).await;
    let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Unanswered
    );
    let asked = window_questions(&s).await.len();
    assert!(asked > 0);
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Unanswered
    );
    assert_eq!(window_questions(&s).await.len(), asked, "not asked again");
    // A title written otherwise is another look, though its letters are the same.
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help", 139, &[], Lane::Heart)
            .await,
        Linked::Unanswered
    );
    let asked = {
        let now = window_questions(&s).await.len();
        assert!(now > asked, "another title is another look");
        now
    };
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[ISRC.to_string()], Lane::Heart)
            .await,
        Linked::Unanswered
    );
    assert!(
        window_questions(&s).await.len() > asked,
        "other codes are another look"
    );
}

/// What a held window question came to is taken by the read it was held for, so the hold ends,
/// while it is younger than a kept answer lasts: under a minute old it is of the read's moment;
/// older, it may find the song but never prove it is not there; past a kept answer's life it is
/// dropped and the page asked now. A question MusicBrainz gave up on ends unanswered, and the next
/// read asks.
#[tokio::test]
async fn a_held_window_page_is_taken_and_only_a_fresh_one_proves_the_song_is_not_there() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};
    use std::time::Duration;

    let held_song = serde_json::json!({
        "count": 1,
        "recordings": [{
            "id": "20000000-0000-0000-0000-000000000001", "score": 100,
            "title": "Help!", "length": 139_000,
            "artist-credit": [{ "artist": { "id": KSLV_ID } }],
        }],
    });
    let held_none = serde_json::json!({ "count": 0, "recordings": [] });
    // Kept answers last 90 s here; a minute and a bit is old, two minutes past their life.
    let link_ttl = Duration::from_secs(90);
    let (old, stale) = (Duration::from_secs(70), Duration::from_secs(120));
    // What the question came to while it was held, how long ago, and what the read answers and
    // asks: the live index no longer holds the song.
    for (case, left, age, expected, asked) in [
        (
            "fresh",
            Some(held_song.clone()),
            Duration::ZERO,
            Linked::Answered(true),
            0,
        ),
        (
            "old, found",
            Some(held_song.clone()),
            old,
            Linked::Answered(true),
            0,
        ),
        (
            "old, not there",
            Some(held_none.clone()),
            old,
            Linked::Unanswered,
            0,
        ),
        (
            "past its life",
            Some(held_song.clone()),
            stale,
            Linked::Answered(false),
            1,
        ),
        ("gave up", None, old, Linked::Unanswered, 0),
        ("gave up past its life", None, stale, Linked::Answered(false), 1),
    ] {
        let s = linked_setup_with(link_ttl).await;
        serve_window(&s, ArtistWindow::spread(40, 136_000, 142_000, None)).await;
        let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
        let question =
            octo_core::fingerprint::music_brainz_client::artist_range_url(KSLV_ID, 136_000, 142_000, 0)
                .expect("the window's question");
        music_brainz.leave_settled(&question, left, age);
        assert_eq!(
            music_brainz
                .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
                .await,
            expected,
            "{case}"
        );
        assert_eq!(window_questions(&s).await.len(), asked, "{case}");
        if expected == Linked::Unanswered {
            // The hold is over and nothing was kept: the next read asks MusicBrainz now.
            assert_eq!(
                music_brainz
                    .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
                    .await,
                Linked::Answered(false),
                "{case}"
            );
            assert_eq!(window_questions(&s).await.len(), 1, "{case}: asked again");
        }
        if expected == Linked::Answered(true) {
            // Only a page of the read's own moment is kept as the whole window: another song of
            // that length is ruled out by it, else asked for now.
            let asked_for_another = usize::from(age > Duration::from_secs(60));
            assert_eq!(
                music_brainz
                    .artist_song(KSLV_ID, "Yesterday", 139, &[], Lane::Heart)
                    .await,
                Linked::Answered(false),
                "{case}"
            );
            assert_eq!(
                window_questions(&s).await.len(),
                asked_for_another,
                "{case}: another song"
            );
        }
    }
}

/// An old page that is not whole never joins the proof: the slices under it, asked now and whole,
/// still prove the song is not there, and the window kept whole holds only their rows, so a song
/// only the old page listed is ruled out by it too.
#[tokio::test]
async fn an_old_page_that_is_not_whole_leaves_the_proof_to_its_slices() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};
    use std::time::Duration;

    let s = linked_setup_with(Duration::from_secs(90)).await;
    serve_window(&s, ArtistWindow::spread(150, 136_000, 142_000, None)).await;
    let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
    let question =
        octo_core::fingerprint::music_brainz_client::artist_range_url(KSLV_ID, 136_000, 142_000, 0)
            .expect("the window's question");
    // What the held window question came to 70 s ago: a full page of 151, one of them a
    // Yesterday the index no longer lists.
    let rows: Vec<serde_json::Value> = (0..100)
        .map(|at| {
            serde_json::json!({
                "id": format!("30000000-0000-0000-0000-{at:012}"), "score": 100,
                "title": if at == 50 { "Yesterday" } else { "Help! (Live)" },
                "length": 136_000 + at * 60,
                "artist-credit": [{ "artist": { "id": KSLV_ID } }],
            })
        })
        .collect();
    music_brainz.leave_settled(
        &question,
        Some(serde_json::json!({ "count": 151, "recordings": rows })),
        Duration::from_secs(70),
    );
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(false)
    );
    assert_eq!(window_questions(&s).await.len(), 2, "the two halves, asked now");
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Yesterday", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(false),
        "the kept window holds the halves' rows only"
    );
    assert_eq!(window_questions(&s).await.len(), 2, "asked nothing more");
}

/// A crowded window read only to find the song, with any page a hold left more than a minute
/// before (the window's first page or its second), notes no miss: the next read asks again.
#[tokio::test]
async fn a_miss_read_from_an_old_page_is_not_noted() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};
    use std::time::Duration;

    // Which of the window's pages the hold left, 70 s ago: the first 100 of 150, or the last 50.
    for (offset, ids) in [(0usize, 0..100usize), (100, 100..150)] {
        let s = linked_setup_with(Duration::from_secs(90)).await;
        serve_window(&s, ArtistWindow::spread(150, 139_000, 139_000, None)).await;
        let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
        let page =
            octo_core::fingerprint::music_brainz_client::artist_range_url(KSLV_ID, 136_000, 142_000, offset)
                .expect("the page's question");
        let rows: Vec<serde_json::Value> = ids
            .map(|at| {
                serde_json::json!({
                    "id": format!("10000000-0000-0000-0000-{at:012}"), "score": 100,
                    "title": "Help! (Live)", "length": 139_000,
                    "artist-credit": [{ "artist": { "id": KSLV_ID } }],
                })
            })
            .collect();
        music_brainz.leave_settled(
            &page,
            Some(serde_json::json!({ "count": 150, "recordings": rows })),
            Duration::from_secs(70),
        );
        assert_eq!(
            music_brainz
                .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
                .await,
            Linked::Unanswered,
            "{offset}"
        );
        let asked = window_questions(&s).await;
        assert!(
            !asked
                .iter()
                .any(|(query, at, _)| *at == offset && query.ends_with("dur:[136000 TO 142000]")),
            "{offset}: that page came from the hold: {asked:?}"
        );
        assert_eq!(
            music_brainz
                .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
                .await,
            Linked::Unanswered,
            "{offset}"
        );
        assert!(
            window_questions(&s).await.len() > asked.len(),
            "{offset}: no miss was noted, so asked again"
        );
    }
}

/// A read whose pages came more than a minute apart is not of one moment: all its slices whole
/// without the song prove nothing and keep nothing, and the next read asks them now.
#[tokio::test]
async fn a_read_spread_over_more_than_a_minute_proves_nothing() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};
    use std::time::Duration;

    let s = linked_setup().await;
    serve_window(&s, ArtistWindow::spread(150, 136_000, 142_000, None)).await;
    let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
    // The window's page came 61 s before the halves under it, as behind other hearts' asks.
    music_brainz.lag_window_pages(&[Duration::from_secs(61)]);
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(false),
        "the window's own page is not whole, so not in the proof"
    );
    // A whole window answered in one page, lagged past a minute, proves nothing alone.
    let s = linked_setup().await;
    serve_window(&s, ArtistWindow::spread(40, 136_000, 142_000, None)).await;
    let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
    music_brainz.lag_window_pages(&[Duration::from_secs(61)]);
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Unanswered
    );
    assert_eq!(window_questions(&s).await.len(), 1);
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(false),
        "asked now, of one moment"
    );
    assert_eq!(window_questions(&s).await.len(), 2);
    // Two whole halves that came 61 s apart prove nothing either.
    let s = linked_setup().await;
    serve_window(&s, ArtistWindow::spread(150, 136_000, 142_000, None)).await;
    let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
    music_brainz.lag_window_pages(&[Duration::ZERO, Duration::from_secs(61)]);
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Unanswered
    );
}

/// A song's found note is its own codes': a find with no codes for R says nothing of an R whose
/// codes the recording found rules out.
#[tokio::test]
async fn a_find_is_noted_for_the_songs_own_codes() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};
    use std::time::Duration;

    let s = linked_setup().await;
    serve_window(&s, ArtistWindow::spread(150, 139_000, 139_000, None)).await;
    let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
    // The window's second page, just answered: a Help! carrying another song's code.
    let second =
        octo_core::fingerprint::music_brainz_client::artist_range_url(KSLV_ID, 136_000, 142_000, 100)
            .expect("the second page's question");
    let mut rows: Vec<serde_json::Value> = (100..149)
        .map(|at| {
            serde_json::json!({
                "id": format!("10000000-0000-0000-0000-{at:012}"), "score": 100,
                "title": "Help! (Live)", "length": 139_000,
                "artist-credit": [{ "artist": { "id": KSLV_ID } }],
            })
        })
        .collect();
    rows.push(serde_json::json!({
        "id": "20000000-0000-0000-0000-000000000009", "score": 100,
        "title": "Help!", "length": 139_000, "isrcs": ["USRC17607839"],
        "artist-credit": [{ "artist": { "id": KSLV_ID } }],
    }));
    let page = serde_json::json!({ "count": 150, "recordings": rows });
    music_brainz.leave_settled(&second, Some(page.clone()), Duration::ZERO);
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(true)
    );
    let asked = window_questions(&s).await.len();
    // The same page again for the read with R's code: it reaches that Help!, and only its code
    // keeps it out.
    music_brainz.leave_settled(&second, Some(page), Duration::ZERO);
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[ISRC.to_string()], Lane::Heart)
            .await,
        Linked::Unanswered,
        "its code rules that recording out"
    );
    assert!(
        window_questions(&s).await.len() > asked,
        "asked for the song with its code"
    );
}

/// A held page taken while the read waits its turn on the heart lane keeps the moment it came: a
/// whole page left 70 s before proves nothing, and the next read asks now.
#[tokio::test]
async fn a_held_page_taken_while_the_read_waits_its_turn_keeps_its_own_moment() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};
    use std::time::Duration;

    let s = linked_setup_with(Duration::from_secs(90)).await;
    serve_window(&s, ArtistWindow::spread(40, 136_000, 142_000, None)).await;
    let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
    let question =
        octo_core::fingerprint::music_brainz_client::artist_range_url(KSLV_ID, 136_000, 142_000, 0)
            .expect("the window's question");
    // Another heart asks ahead: the read waits its turn on the line.
    let line = music_brainz.hold_heart_line().await;
    let reading = {
        let music_brainz = music_brainz.clone();
        tokio::spawn(async move {
            music_brainz
                .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while music_brainz.hearts_waiting_now() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the read waits its turn");
    // Meanwhile the hold's answer of that page arrives, as one that came 70 s before.
    music_brainz.leave_settled(
        &question,
        Some(serde_json::json!({ "count": 0, "recordings": [] })),
        Duration::from_secs(70),
    );
    drop(line);
    assert_eq!(reading.await.expect("the read"), Linked::Unanswered);
    assert_eq!(window_questions(&s).await.len(), 0, "the held page answered it");
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(false),
        "asked now, of one moment"
    );
    assert_eq!(window_questions(&s).await.len(), 1);
}

/// A held page taken while the read waits its turn is held to a kept answer's life, as one taken
/// before: past it (120 s here, where kept answers last 90 s), the page is asked again, and what
/// MusicBrainz answers now decides.
#[tokio::test]
async fn a_held_page_taken_while_the_read_waits_its_turn_past_its_life_is_asked_again() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};
    use std::time::Duration;

    let s = linked_setup_with(Duration::from_secs(90)).await;
    serve_window(&s, ArtistWindow::spread(40, 136_000, 142_000, None)).await;
    let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
    let question =
        octo_core::fingerprint::music_brainz_client::artist_range_url(KSLV_ID, 136_000, 142_000, 0)
            .expect("the window's question");
    let line = music_brainz.hold_heart_line().await;
    let reading = {
        let music_brainz = music_brainz.clone();
        tokio::spawn(async move {
            music_brainz
                .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while music_brainz.hearts_waiting_now() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the read waits its turn");
    // The hold's answer, the song, from 120 s before: past a kept answer's life.
    music_brainz.leave_settled(
        &question,
        Some(serde_json::json!({
            "count": 1,
            "recordings": [{
                "id": "20000000-0000-0000-0000-000000000001", "score": 100,
                "title": "Help!", "length": 139_000,
                "artist-credit": [{ "artist": { "id": KSLV_ID } }],
            }],
        })),
        Duration::from_secs(120),
    );
    drop(line);
    assert_eq!(
        reading.await.expect("the read"),
        Linked::Answered(false),
        "asked again: the live index holds no Help!"
    );
    assert_eq!(window_questions(&s).await.len(), 1);
}

/// The window kept whole is read before a song's found note: a song found earlier in a crowded
/// window, then gone from a later whole read of it, is not there.
#[tokio::test]
async fn the_window_kept_whole_outranks_an_older_find() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};

    let s = linked_setup().await;
    serve_window(
        &s,
        ArtistWindow::spread(150, 139_000, 139_000, Some(("Help!", 139_000))),
    )
    .await;
    let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(true)
    );
    // MusicBrainz's index changes: the window now holds 40 recordings, Help! not among them.
    serve_window_now(&s, ArtistWindow::spread(40, 136_000, 142_000, None)).await;
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Yesterday", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(false)
    );
    let asked = window_questions(&s).await.len();
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(false),
        "the newer whole window rules it out"
    );
    assert_eq!(window_questions(&s).await.len(), asked);
}

/// A find in a window no slices hold whole is noted for that song alone: a song found there earlier
/// stays found after another song's read, though MusicBrainz no longer lists it, and neither find
/// is ever taken for the whole window.
#[tokio::test]
async fn a_second_find_in_a_crowded_window_keeps_the_first() {
    use crate::services::fingerprint::music_brainz_client::{Lane, Linked};

    let s = linked_setup().await;
    serve_window(
        &s,
        ArtistWindow::spread(150, 139_000, 139_000, Some(("Help!", 139_000))),
    )
    .await;
    let music_brainz = s.music_brainz.clone().expect("MusicBrainz");
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(true)
    );
    // The index's order moves: Help! is no longer listed, Yesterday is.
    serve_window_now(
        &s,
        ArtistWindow::spread(150, 139_000, 139_000, Some(("Yesterday", 139_000))),
    )
    .await;
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Yesterday", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(true)
    );
    let asked = window_questions(&s).await.len();
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Help!", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(true),
        "the first find stays kept"
    );
    assert_eq!(
        music_brainz
            .artist_song(KSLV_ID, "Yesterday", 139, &[], Lane::Heart)
            .await,
        Linked::Answered(true),
        "and so does the second"
    );
    assert_eq!(window_questions(&s).await.len(), asked, "asked nothing");
}

/// A window crowded at its edge is split down to that one millisecond, then read only to find the
/// song: the split ends there rather than asking the slices left.
#[tokio::test]
async fn a_window_crowded_at_one_millisecond_ends_the_split_there() {
    use octo_core::fingerprint::music_brainz_client::MOST_WINDOW_SLICES;

    let s = linked_setup().await;
    serve_window(&s, ArtistWindow::spread(150, 136_000, 136_000, None)).await;
    let read = linked_read(
        &s,
        &HeardRecording::default(),
        ClipAsk::default(),
        Some(&AcoustIdOutcome::Off),
    )
    .await;
    assert_eq!((read.reading, read.final_check), (ClipReading::Unclear, false));
    let asked = window_questions(&s).await;
    let slices: Vec<&String> = asked
        .iter()
        .filter(|(_, offset, _)| *offset == 0)
        .map(|(query, _, _)| query)
        .collect();
    assert!(
        slices
            .last()
            .is_some_and(|query| query.ends_with("dur:[136000 TO 136000]")),
        "{slices:?}"
    );
    assert!(slices.len() < MOST_WINDOW_SLICES, "{slices:?}");
    assert!(
        asked.iter().any(|(_, offset, _)| *offset == 100),
        "then the window's pages: {asked:?}"
    );
}

/// With no expected length to fit, a linked artist cannot have the song: unclear, for good, with no
/// search asked.
#[tokio::test]
async fn no_expected_length_is_unclear_for_good_with_no_search() {
    let s = setup_with(Some(DAY)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    // With no length to fit, the catalog's track is the song by its names: KSLV Noh's own.
    let preview = format!("{}/clip/help.mp3?hdnea=exp=1~hmac=x", s.server.uri());
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(track(116, "Help! (Remastered 2009)", "KSLV Noh", 139, &preview))
        .with_priority(1)
        .mount(&s.server)
        .await;
    linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    links_to(&s.server, &[("youtube", KSLV_ID)]).await;
    artist_recordings(&s.server, KSLV_ID, &[("Help!", 139_000)]).await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    let read = s
        .clip
        .read_with(
            &kslv_help(),
            &HeardRecording::default(),
            &heard,
            &mut ClipPrints::default(),
            ClipLengths {
                heard: Some(139),
                expected: None,
            },
            ClipAsk::default(),
            Some(&AcoustIdOutcome::Off),
        )
        .await;
    assert_eq!((read.reading, read.final_check), (ClipReading::Unclear, true));
    assert_eq!(music_brainz_asked(&s.server).await, (1, 0));
}

/// The artist's window is asked with no title, so a catalog title carrying a version tail, or
/// written any other way, still meets MusicBrainz's own spelling of the song, which fits.
#[tokio::test]
async fn a_title_with_a_version_tail_still_meets_the_artists_recording() {
    let s = setup_with(Some(DAY)).await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    linked_channel(&s.server, "KSLV", Some(CHANNEL_ID), None, NEW_SHIM).await;
    links_to(&s.server, &[("youtube", KSLV_ID)]).await;
    // Only the window by artist and length finds the recording.
    Mock::given(path("/ws/2/recording/"))
        .and(wiremock::matchers::query_param(
            "query",
            format!("arid:{KSLV_ID} AND dur:[136000 TO 142000]"),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                serde_json::json!({ "count": 1, "recordings": [{
                    "id": "00000000-0000-0000-0000-000000000001", "score": 100, "title": "Help!",
                    "length": 139_000, "artist-credit": [{ "name": "KSLV", "artist": { "id": KSLV_ID } }],
                }]})
                .to_string(),
                "application/json",
            ),
        )
        .with_priority(1)
        .mount(&s.server)
        .await;
    Mock::given(path("/ws/2/recording/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(r#"{"count":0,"recordings":[]}"#, "application/json"),
        )
        .mount(&s.server)
        .await;
    let routing = SoulseekRouting {
        title: Some("Help! (Remastered 2009)".into()),
        ..kslv_help()
    };
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    let read = s
        .clip
        .read_with(
            &routing,
            &HeardRecording::default(),
            &heard,
            &mut ClipPrints::default(),
            lengths(&routing),
            ClipAsk::default(),
            None,
        )
        .await;
    assert_eq!(read.reading, ClipReading::ThisSong);
}

/// A whole print kept for another sample is never slid over: the stored sample of the record read
/// says "this song"; the same whole print kept for this record's own sample is the one read. Fails
/// without `whole_of` in `heard_print` (the other sample's print reads another song).
#[tokio::test]
async fn a_whole_print_of_another_sample_is_never_slid_over() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    channel(&s.server, "The Beatles - Topic").await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    let other_song = items_in(&fixture("gate/prints/mrsrobinson-studio-240.json"));

    let mut elsewhere = ClipPrints {
        whole_heard: Some(other_song.clone()),
        whole_of: Some("another sample".into()),
        ..Default::default()
    };
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut elsewhere,
                lengths(&help())
            )
            .await,
        ClipReading::ThisSong,
        "another sample's whole print is passed over for the record's own"
    );

    let mut own = ClipPrints {
        whole_heard: Some(other_song),
        whole_of: Some(record_sample(&heard)),
        ..Default::default()
    };
    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut own,
                lengths(&help())
            )
            .await,
        ClipReading::AnotherSongOrTake,
        "the record's own whole print is the one read"
    );
}

/// The ISRC clip a proof keeps is never read by `read`: the song's own clip is fetched and read,
/// and the ISRC clip is left as it was. Fails if `read` slides the ISRC clip.
#[tokio::test]
async fn the_isrc_clip_is_never_read_by_read() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    channel(&s.server, "The Beatles - Topic").await;
    let heard = heard_video(&s.rig, &fixture("gate/prints/help-2009-240.json"));
    let isrc_clip = items_in(&fixture("clip/mrsrobinson-studio-clip.json"));
    let mut prints = ClipPrints {
        isrc_clip: Some((ISRC.to_string(), isrc_clip.clone())),
        ..Default::default()
    };

    assert_eq!(
        s.clip
            .read(
                &help(),
                &HeardRecording::default(),
                &heard,
                &mut prints,
                lengths(&help())
            )
            .await,
        ClipReading::ThisSong
    );
    assert_eq!(asked(&s.server, "/clip/help").await, 1, "the song's own clip");
    assert_eq!(prints.clip, Some(items_in(&fixture("clip/help-2009-clip.json"))));
    assert_eq!(
        prints.isrc_clip,
        Some((ISRC.to_string(), isrc_clip)),
        "left as it was"
    );
}

/// The ISRC clip: Deezer's track for the routing's code, carrying that very code at a length that
/// fits, printed once into the prints for that code and never into the song's own clip print.
/// Fails without `isrc_clip` or its kept print (a second fetch).
#[tokio::test]
async fn the_isrc_clip_is_the_codes_own_track_printed_once() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    let clip = items_in(&fixture("clip/help-2009-clip.json"));
    let mut prints = ClipPrints::default();

    for _ in 0..2 {
        assert_eq!(
            s.clip
                .isrc_clip(
                    &help(),
                    &HeardRecording::default(),
                    ISRC,
                    lengths(&help()),
                    &mut prints
                )
                .await,
            Ok(Some(clip.clone()))
        );
    }
    assert_eq!(prints.isrc_clip, Some((ISRC.to_string(), clip)));
    assert_eq!(prints.clip, None, "the song's own clip print is left alone");
    assert_eq!(asked(&s.server, "/clip/help").await, 1, "printed once");
}

/// Deezer's track for the code that carries another code is passed over for the routing's own
/// album track at its own disc and position, which carries the code; the album the person
/// listened from is never asked. Fails if the album place is a context's, or if the code's track
/// is taken without its code.
#[tokio::test]
async fn the_isrc_clip_falls_back_to_the_routings_own_album_track_never_a_context() {
    let s = setup().await;
    let preview = format!("{}/clip/help.mp3", s.server.uri());
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"{{"id":7,"title":"Help!","duration":139,"isrc":"GBAYE0601999","preview":"{preview}","artist":{{"id":1,"name":"The Beatles"}},"album":{{"id":9,"title":"Help!"}}}}"#
            ),
            "application/json",
        ))
        .mount(&s.server)
        .await;
    Mock::given(path("/album/77"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"id":77,"upc":"0094638246817","record_type":"album","nb_tracks":1}"#,
            "application/json",
        ))
        .mount(&s.server)
        .await;
    Mock::given(path("/album/77/tracks"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"{{"data":[{{"id":5,"title":"Help!","disk_number":1,"track_position":1,"isrc":"{ISRC}","duration":139}}]}}"#
            ),
            "application/json",
        ))
        .mount(&s.server)
        .await;
    Mock::given(path("/track/5"))
        .respond_with(track(5, "Help!", "The Beatles", 139, &preview))
        .mount(&s.server)
        .await;
    Mock::given(path("/clip/help.mp3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            std::fs::read(fixture("clip/help-2009-clip.json")).unwrap(),
            "audio/mpeg",
        ))
        .mount(&s.server)
        .await;
    let routing = SoulseekRouting {
        external_album_id: Some("77".into()),
        disc_number: Some(1),
        track: Some(1),
        contexts: vec![octo_core::fingerprint::heart_gate::AlbumContext {
            user: "anna".into(),
            catalog_album_id: "88".into(),
            disc: Some(1),
            track: Some(1),
            listed_at: Utc::now(),
            played_at: Some(Utc::now()),
            ..Default::default()
        }],
        ..help()
    };

    assert_eq!(
        s.clip
            .isrc_clip(
                &routing,
                &HeardRecording::default(),
                ISRC,
                lengths(&routing),
                &mut ClipPrints::default()
            )
            .await,
        Ok(Some(items_in(&fixture("clip/help-2009-clip.json"))))
    );
    assert_eq!(
        asked(&s.server, "/album/88").await,
        0,
        "never the album someone listened from"
    );
    assert_eq!(asked(&s.server, "/track/5").await, 1);
}

/// A track found by the song's title, a track for the code that carries another code, and a
/// code's track whose length does not fit the expectation never give the ISRC clip; with no
/// expectation known nothing is taken, and R's catalog length stands in for it. Fails if the ISRC
/// clip takes a title search, a track without the code, or a length it cannot check.
#[tokio::test]
async fn the_isrc_clip_never_takes_a_title_search_a_track_without_the_code_or_an_unfitting_length() {
    // The code's track carries another code; the title search would find the song.
    let s = setup().await;
    let preview = format!("{}/clip/help.mp3", s.server.uri());
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"{{"id":7,"title":"Help!","duration":139,"isrc":"GBAYE0601999","preview":"{preview}","artist":{{"id":1,"name":"The Beatles"}},"album":{{"id":9,"title":"Help!"}}}}"#
            ),
            "application/json",
        ))
        .mount(&s.server)
        .await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"data":[{"id":5,"title":"Help!","duration":139,"artist":{"id":1,"name":"The Beatles"},"album":{"id":9,"title":"Help!"}}]}"#,
            "application/json",
        ))
        .mount(&s.server)
        .await;
    Mock::given(path("/track/5"))
        .respond_with(track(5, "Help!", "The Beatles", 139, &preview))
        .mount(&s.server)
        .await;
    Mock::given(path("/clip/help.mp3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            std::fs::read(fixture("clip/help-2009-clip.json")).unwrap(),
            "audio/mpeg",
        ))
        .mount(&s.server)
        .await;
    assert_eq!(
        s.clip
            .isrc_clip(
                &help(),
                &HeardRecording::default(),
                ISRC,
                lengths(&help()),
                &mut ClipPrints::default()
            )
            .await,
        Ok(None)
    );
    assert_eq!(asked(&s.server, "/search").await, 0, "never a title search");
    assert_eq!(asked(&s.server, "/clip").await, 0, "no clip fetched");

    // The code's own track runs 125 s where the gate expects 139 s.
    let s = setup().await;
    help_on_deezer_at(&s.server, &fixture("clip/help-2009-clip.json"), 125).await;
    assert_eq!(
        s.clip
            .isrc_clip(
                &help(),
                &HeardRecording::default(),
                ISRC,
                lengths(&help()),
                &mut ClipPrints::default()
            )
            .await,
        Ok(None),
        "a length that does not fit"
    );
    let unknown = ClipLengths::default();
    assert_eq!(
        s.clip
            .isrc_clip(
                &help(),
                &HeardRecording::default(),
                ISRC,
                unknown,
                &mut ClipPrints::default()
            )
            .await,
        Ok(None),
        "no expectation known: nothing to check the length by"
    );
    let r = HeardRecording {
        catalog_seconds: Some(125),
        ..Default::default()
    };
    assert_eq!(
        s.clip
            .isrc_clip(&help(), &r, ISRC, unknown, &mut ClipPrints::default())
            .await,
        Ok(Some(items_in(&fixture("clip/help-2009-clip.json")))),
        "R's catalog length stands in for the gate's expectation"
    );
}

/// The ISRC clip's holds: Deezer not answering is a busy read that the next ask answers; a clip
/// `fpcalc` cannot print reads unprinted and leaves nothing kept. Fails if a busy Deezer reads as
/// no clip, or an unprinted clip is kept.
#[tokio::test]
async fn the_isrc_clip_holds_for_a_busy_deezer_and_never_keeps_an_unprinted_clip() {
    let s = setup().await;
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&s.server)
        .await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    let mut prints = ClipPrints::default();
    assert_eq!(
        s.clip
            .isrc_clip(
                &help(),
                &HeardRecording::default(),
                ISRC,
                lengths(&help()),
                &mut prints
            )
            .await,
        Err(ClipReading::Busy(WaitingFor::Deezer))
    );
    assert_eq!(prints.isrc_clip, None);
    assert_eq!(
        s.clip
            .isrc_clip(
                &help(),
                &HeardRecording::default(),
                ISRC,
                lengths(&help()),
                &mut prints
            )
            .await,
        Ok(Some(items_in(&fixture("clip/help-2009-clip.json"))))
    );

    let s = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let unprintable = dir.path().join("clip.raw");
    std::fs::write(&unprintable, b"ab").unwrap();
    help_on_deezer(&s.server, &unprintable).await;
    let mut prints = ClipPrints::default();
    assert_eq!(
        s.clip
            .isrc_clip(
                &help(),
                &HeardRecording::default(),
                ISRC,
                lengths(&help()),
                &mut prints
            )
            .await,
        Err(ClipReading::Unprinted)
    );
    assert_eq!(prints.isrc_clip, None, "nothing is kept of a clip never printed");
}

/// A whole print is saved onto a holder only while it was printed from the sample of the record
/// the holder carries: the print of the holder's record B is saved; a print of another sample A
/// then clears it, and the hold reads back no whole print. Fails without the sample check in
/// `save_to` (A's print is saved and read back as B's).
#[test]
fn a_whole_print_is_never_saved_onto_a_holder_carrying_another_record() {
    let heard = |sample: &str| HeardRecord {
        heard_at: Utc::now(),
        source: HeardSource::Video {
            id: sample.into(),
            size: None,
            content_type: "audio/mp4".into(),
            itag: None,
        },
        sample_id: Some(sample.into()),
        seconds: None,
        server_made: true,
    };
    let whole = |sample: &str| ClipPrints {
        whole_heard: Some(vec![1, 2, 3]),
        whole_of: Some(sample.into()),
        ..Default::default()
    };
    let holds = SoulseekHoldStore::new(None::<PathBuf>);
    let record = holds.hold(crate::services::common::soulseek_hold_store::HeldAcquisition {
        provider: "soulseek".into(),
        external_id: "help".into(),
        requested_by: Some("anna".into()),
        held_since_utc: Utc::now(),
        waiting_for: Some(WaitingFor::AcoustIdOff),
        ..Default::default()
    });
    holds.update(&record.key(), |kept| kept.holders[0].heard = Some(heard("B")));

    // The print of the holder's own record is saved and read back as its own.
    whole("B").save_to(&holds, &record.key(), "anna");
    let saved = holds.get(&record.key()).unwrap();
    assert_eq!(saved.holders[0].whole_heard_print, Some(vec![1, 2, 3]));
    assert_eq!(
        saved.holders[0].whole_heard_of.as_deref(),
        Some("B"),
        "stored with its sample"
    );
    assert_eq!(
        ClipPrints::of_hold(&saved, "anna").whole_for("B"),
        Some(&[1, 2, 3][..])
    );

    // A print of another sample is never saved, and clears the one there.
    whole("A").save_to(&holds, &record.key(), "anna");
    let saved = holds.get(&record.key()).unwrap();
    assert_eq!(
        saved.holders[0].whole_heard_print, None,
        "another sample's whole print is never saved onto B's holder"
    );
    assert_eq!(saved.holders[0].whole_heard_of, None);
    let prints = ClipPrints::of_hold(&saved, "anna");
    assert_eq!(prints.whole_heard, None);
    assert_eq!(prints.whole_for("B"), None, "no whole print is read back as B's");
}

/// A first 120 s that reads as another song on a longer file takes one whole print, and the refusal stands
/// when the whole file reads as another song too; a print that already covers the file, a first reading of
/// this song and an unclear one print nothing more; a file `fpcalc` cannot print is unprinted.
#[tokio::test]
async fn file_reading_prints_the_whole_file_only_after_a_120_second_other_song_and_reads_what_it_is_given() {
    let s = setup().await;
    let printer = Arc::new(CountingPrinter::default());
    s.rig.samples.use_printer(printer.clone());
    let dir = tempfile::tempdir().unwrap();
    let clip = clip_facts(items_in(&fixture("clip/help-2009-clip.json")));
    let other = fixture("gate/prints/mrsrobinson-studio-240.json");
    let other_120 = keyless::keyless_print(&items_in(&other)).to_vec();

    // Another song on a file longer than the print: the whole file is printed once and the refusal stands.
    assert_eq!(
        s.clip.file_reading(&clip, &other, &other_120, false).await,
        FileClip::OtherSongOrTake
    );
    assert_eq!(printer.whole_prints(), 1);

    // The print already covers the file: nothing more is printed.
    assert_eq!(
        s.clip.file_reading(&clip, &other, &other_120, true).await,
        FileClip::OtherSongOrTake
    );
    assert_eq!(
        printer.whole_prints(),
        1,
        "a print that covers the file is never printed again"
    );

    // The song's own clip within the first 120 s: this song, and nothing more is printed.
    let own = fixture("gate/prints/help-2009-240.json");
    let own_120 = keyless::keyless_print(&items_in(&own)).to_vec();
    assert_eq!(
        s.clip.file_reading(&clip, &own, &own_120, false).await,
        FileClip::ThisSong
    );
    assert_eq!(printer.whole_prints(), 1);

    // A reading between the lines (11 of every 32 bits differ) is unclear and prints nothing more.
    let (_, random) = song_file(dir.path(), "random.raw", 30.0, 3);
    let noisy: Vec<u32> = random.iter().map(|item| item ^ 0x7FF).collect();
    assert_eq!(
        s.clip
            .file_reading(&clip_facts(random), &other, &noisy, false)
            .await,
        FileClip::Unclear
    );
    assert_eq!(
        printer.whole_prints(),
        1,
        "an unclear reading takes no whole print"
    );

    // A file `fpcalc` cannot print.
    let unprintable = dir.path().join("unprintable.raw");
    std::fs::write(&unprintable, b"ab").unwrap();
    assert_eq!(
        s.clip.file_reading(&clip, &unprintable, &other_120, false).await,
        FileClip::Unprinted
    );

    // A caller's cell serves the next call about the same file: it is printed once for both.
    let mut whole = None;
    for _ in 0..2 {
        let read = s
            .clip
            .file_reading_with(&clip, &other, &other_120, false, FpcalcClass::Other, &mut whole)
            .await;
        assert_eq!(read, FileClip::OtherSongOrTake);
    }
    assert_eq!(
        printer.whole_prints(),
        3,
        "the unprintable file's try and the cell's one print"
    );
}

/// A clip 49 s in is inside the 120 s print and reads this song with no whole print; a clip only 150 s in is
/// found by the whole print alone, which can only make the reading unclear, even though the whole print as a
/// 600 s setting would have handed it over reads this song.
#[tokio::test]
async fn a_match_past_the_first_120_seconds_is_never_an_accept_whatever_print_the_setting_made() {
    let s = setup().await;
    let printer = Arc::new(CountingPrinter::default());
    s.rig.samples.use_printer(printer.clone());
    let dir = tempfile::tempdir().unwrap();
    let (file, items) = song_file(dir.path(), "song.raw", 200.0, 11);
    let print_120 = keyless::keyless_print(&items).to_vec();
    assert_eq!(print_120.len(), keyless::keyless_print_items());

    let early = clip_facts(clip_of(&items, 49.0));
    assert_eq!(
        s.clip.file_reading(&early, &file, &print_120, false).await,
        FileClip::ThisSong
    );
    assert_eq!(
        printer.whole_prints(),
        0,
        "a match inside the first 120 s takes no whole print"
    );

    let late = clip_facts(clip_of(&items, 150.0));
    assert_eq!(
        keyless::first_reading(&late, &items, true).reading,
        clip_check::ClipReading::ThisSong,
        "the whole 600 s print would read as the song"
    );
    assert_eq!(
        s.clip.file_reading(&late, &file, &print_120, false).await,
        FileClip::Unclear
    );
    assert_eq!(
        printer.whole_prints(),
        1,
        "the 120 s print read another song, so the file is printed once"
    );
}

/// A busy answer and a refused clip are never kept; a second gate of the song asks Deezer and the CDN
/// nothing and its R's flag is its own; another song of the same catalog track asks Deezer but reuses the
/// printed clip.
#[tokio::test]
async fn the_clip_memo_never_keeps_a_busy_or_refused_answer_and_never_shares_a_gates_r() {
    let s = setup().await;
    versions_on_deezer(&s.server, &[]).await;
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&s.server)
        .await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    let plain = HeardRecording::default();
    let live = HeardRecording {
        title: "Help! (Live)".into(),
        ..Default::default()
    };

    assert_eq!(
        gate_of(&s, &plain).await,
        Err(ClipReading::Busy(WaitingFor::Deezer)),
        "a busy Deezer is not a clip"
    );
    let first = gate_of(&s, &plain).await.expect("answers");
    let before = (
        asked(&s.server, "/track/").await,
        asked(&s.server, "/search").await,
        asked(&s.server, "/clip/help").await,
    );
    assert_eq!(before, (2, 1, 1), "the busy answer was asked again, once kept");
    let second = gate_of(&s, &live).await.expect("answers");
    let after = (
        asked(&s.server, "/track/").await,
        asked(&s.server, "/search").await,
        asked(&s.server, "/clip/help").await,
    );
    assert_eq!(
        after, before,
        "a second gate of the song asks Deezer and the CDN nothing"
    );
    let (KeylessClip::Found(a), KeylessClip::Found(b)) = (first, second) else {
        panic!("both gates found the clip");
    };
    assert_eq!(a.print, b.print);
    assert!(
        a.version_words_match,
        "a plain R and the remaster's clip share their words"
    );
    assert!(
        !b.version_words_match,
        "a live R and the studio clip do not: the flag is per gate"
    );

    // Another song (another expected length) of the same catalog track: Deezer is asked, the print is kept.
    let other = s.clip.gate_clip(&help(), &plain, Some(140), false).await;
    assert!(matches!(other, Ok(KeylessClip::Found(_))));
    assert_eq!(asked(&s.server, "/track/").await, 3);
    assert_eq!(
        asked(&s.server, "/clip/help").await,
        1,
        "a clip's print is kept per catalog track"
    );

    // A clip the CDN refuses is not kept either: the gate stays unasked, and the next ask reads it.
    let s = setup().await;
    versions_on_deezer(&s.server, &[]).await;
    Mock::given(path("/clip/help.mp3"))
        .respond_with(ResponseTemplate::new(403))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&s.server)
        .await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    assert_eq!(gate_of(&s, &plain).await, Ok(KeylessClip::NotAsked));
    assert!(matches!(gate_of(&s, &plain).await, Ok(KeylessClip::Found(_))));
    assert_eq!(
        asked(&s.server, "/clip/help").await,
        2,
        "the refused clip was fetched again"
    );
}

/// `track` says how it found the song: by the album place, by its ISRC or by the title search.
#[tokio::test]
async fn track_reports_how_it_was_found() {
    let r = HeardRecording::default();

    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    let found = s.clip.track(&help(), &r, Some(139), false).await;
    assert!(
        matches!(&found, Ok(Some((track, ClipFound::Isrc))) if track.id == "116"),
        "{found:?}"
    );

    // The routing's own album and place name the track before its ISRC does.
    let s = setup().await;
    let preview = format!("{}/clip/help.mp3", s.server.uri());
    Mock::given(path("/album/77"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"id":77,"upc":"0094638246817","record_type":"album","nb_tracks":1}"#,
            "application/json",
        ))
        .mount(&s.server)
        .await;
    Mock::given(path("/album/77/tracks"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"{{"data":[{{"id":5,"title":"Help!","disk_number":1,"track_position":1,"isrc":"{ISRC}","duration":139}}]}}"#
            ),
            "application/json",
        ))
        .mount(&s.server)
        .await;
    Mock::given(path("/track/5"))
        .respond_with(track(5, "Help!", "The Beatles", 139, &preview))
        .mount(&s.server)
        .await;
    let routing = SoulseekRouting {
        external_album_id: Some("77".into()),
        disc_number: Some(1),
        track: Some(1),
        ..help()
    };
    let found = s.clip.track(&routing, &r, Some(139), false).await;
    assert!(
        matches!(&found, Ok(Some((track, ClipFound::AlbumPlace))) if track.id == "5"),
        "{found:?}"
    );

    // No ISRC and no album: the title search finds it.
    let s = setup().await;
    let preview = format!("{}/clip/help.mp3", s.server.uri());
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"data":[{"id":5,"title":"Help!","duration":139,"artist":{"id":1,"name":"The Beatles"},"album":{"id":9,"title":"Help!"}}]}"#,
            "application/json",
        ))
        .mount(&s.server)
        .await;
    Mock::given(path("/track/5"))
        .respond_with(track(5, "Help!", "The Beatles", 139, &preview))
        .mount(&s.server)
        .await;
    let routing = SoulseekRouting { isrc: None, ..help() };
    let found = s.clip.track(&routing, &r, Some(139), false).await;
    assert!(
        matches!(&found, Ok(Some((track, ClipFound::TitleSearch))) if track.id == "5"),
        "{found:?}"
    );
}

/// An import's question takes a background permit and no interactive one. The ISRC route asks one question,
/// so with nine of the ten background permits spent that question takes the last, and the interactive lane
/// stays whole.
#[tokio::test]
async fn an_imports_questions_take_the_background_lane() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    for _ in 0..9 {
        assert!(s.limiter.acquire(true).await.is_acquired());
    }

    let found = s
        .clip
        .track(&help(), &HeardRecording::default(), Some(139), true)
        .await;

    assert!(matches!(found, Ok(Some((_, ClipFound::Isrc)))));
    assert!(
        s.limiter.acquire(true).now_or_never().is_none(),
        "the question took the last background permit"
    );
    for _ in 0..30 {
        let permit = s
            .limiter
            .acquire(false)
            .now_or_never()
            .expect("a free interactive permit");
        assert!(permit.is_acquired());
    }
}

/// A clip download the CDN fails is an unanswered call for Deezer's hold hook, and the next answer wakes
/// what waits on it.
#[tokio::test]
async fn a_cdn_failure_fetching_a_clip_reaches_the_answer_hook_and_the_next_answer_wakes_it() {
    let s = setup().await;
    let woke = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&woke);
    s.clip.deezer.on_answered_again(Arc::new(move || {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    versions_on_deezer(&s.server, &[]).await;
    Mock::given(path("/clip/help.mp3"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&s.server)
        .await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    let plain = HeardRecording::default();

    assert_eq!(
        gate_of(&s, &plain).await,
        Err(ClipReading::Busy(WaitingFor::Deezer))
    );
    assert_eq!(
        s.clip.deezer.answering(),
        None,
        "the CDN's failure is an unanswered call"
    );
    assert_eq!(woke.load(std::sync::atomic::Ordering::SeqCst), 0);

    assert!(matches!(gate_of(&s, &plain).await, Ok(KeylessClip::Found(_))));
    assert_eq!(
        woke.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the first answer after the failure wakes the holds"
    );
    assert_eq!(s.clip.deezer.answering(), Some(1));
}

/// The song's other versions come from one plain search (`The Beatles Help!`, limit 50) and no `track/`
/// lookup: the song's own track, a credit to someone else, another title, a same-recording word only ("Radio
/// Version", "2004 Remaster", "Single Mix"), a listing with no clip and a preview too flat to slide are not
/// versions; "(Instrumental)", "- Live", "(Remix)" and "A COLORS SHOW" are, in the catalog's order. A word of
/// the song's own name is not a sound word.
#[tokio::test]
async fn version_candidates_come_from_one_plain_search_and_only_the_songs_other_versions_count() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    versions_on_deezer(
        &s.server,
        &[
            (116, "Help! (Remastered 2009)", "The Beatles", 139, true),
            (201, "Help! (Instrumental)", "The Beatles", 139, true),
            (202, "Help! - Live", "The Beatles", 139, true),
            (203, "Help! (Radio Version)", "The Beatles", 139, true),
            (204, "Help! (2004 Remaster)", "The Beatles", 139, true),
            (205, "Help! (Single Mix)", "The Beatles", 139, true),
            (206, "Help! (Instrumental)", "Karaoke Stars", 139, true),
            (207, "Helpless (Instrumental)", "The Beatles", 139, true),
            (208, "Help! (Remix)", "The Beatles", 139, true),
            (209, "Help! (A COLORS SHOW)", "The Beatles", 139, true),
            (210, "Help! (Demo)", "The Beatles", 139, false),
            (211, "Help! (Acoustic)", "The Beatles", 139, true),
        ],
    )
    .await;
    // The acoustic listing's preview is one flat tone.
    Mock::given(path("/clip/v211.mp3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![7u8; 4000], "audio/mpeg"))
        .with_priority(1)
        .mount(&s.server)
        .await;

    let clip = gate_of(&s, &HeardRecording::default()).await.expect("answers");

    assert_eq!(
        version_titles(&clip),
        [
            "Help! (Instrumental)",
            "Help! - Live",
            "Help! (Remix)",
            "Help! (A COLORS SHOW)"
        ]
    );
    let requests = s.server.received_requests().await.unwrap();
    let search: Vec<_> = requests
        .iter()
        .filter(|request| request.url.path() == "/search")
        .collect();
    assert_eq!(search.len(), 1, "one plain search");
    let pairs: std::collections::HashMap<_, _> = search[0].url.query_pairs().into_owned().collect();
    assert_eq!(pairs.get("limit").map(String::as_str), Some("50"));
    let query = pairs.get("q").expect("a query");
    assert!(query.contains("The Beatles") && query.contains("Help"), "{query}");
    assert_eq!(
        asked(&s.server, "/track/").await,
        1,
        "the song's own ISRC lookup, none for a version"
    );

    // A word of the song's own name is not a sound word: "Live and Let Die (Remastered)" is the song itself,
    // while "Live and Let Die - Live" says live in its version part and is a version.
    let s = setup().await;
    let preview = format!("{}/clip/help.mp3", s.server.uri());
    Mock::given(path(format!("/track/isrc:{ISRC}")))
        .respond_with(track(116, "Live and Let Die", "Wings", 139, &preview))
        .mount(&s.server)
        .await;
    Mock::given(path("/clip/help.mp3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            std::fs::read(fixture("clip/help-2009-clip.json")).unwrap(),
            "audio/mpeg",
        ))
        .mount(&s.server)
        .await;
    versions_on_deezer(
        &s.server,
        &[
            (401, "Live and Let Die (Instrumental)", "Wings", 139, true),
            (402, "Live and Let Die - Live", "Wings", 139, true),
            (403, "Live and Let Die (Remastered)", "Wings", 139, true),
        ],
    )
    .await;
    let routing = SoulseekRouting {
        artist: Some("Wings".into()),
        title: Some("Live and Let Die".into()),
        ..help()
    };
    let clip = s
        .clip
        .gate_clip(&routing, &HeardRecording::default(), Some(139), false)
        .await
        .expect("answers");
    assert_eq!(
        version_titles(&clip),
        ["Live and Let Die (Instrumental)", "Live and Let Die - Live"]
    );
}

/// Nine candidates keep the six nearest the song's length with every one of its own length (within 3 s)
/// kept first; a song with eight candidates of its own length keeps all eight.
#[tokio::test]
async fn version_candidates_keep_the_nearest_six_and_never_drop_one_of_the_songs_own_length() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    versions_on_deezer(
        &s.server,
        &[
            (301, "Help! (Instrumental)", "The Beatles", 139, true),
            (302, "Help! (Live)", "The Beatles", 300, true),
            (303, "Help! (Remix)", "The Beatles", 138, true),
            (304, "Help! (Acoustic)", "The Beatles", 250, true),
            (305, "Help! (Demo)", "The Beatles", 141, true),
            (306, "Help! (Karaoke)", "The Beatles", 200, true),
            (307, "Help! (Slowed)", "The Beatles", 150, true),
            (308, "Help! (Sped Up)", "The Beatles", 400, true),
            (309, "Help! (Session)", "The Beatles", 160, true),
        ],
    )
    .await;
    let clip = gate_of(&s, &HeardRecording::default()).await.expect("answers");
    assert_eq!(
        version_titles(&clip),
        [
            "Help! (Instrumental)",
            "Help! (Remix)",
            "Help! (Demo)",
            "Help! (Slowed)",
            "Help! (Session)",
            "Help! (Karaoke)"
        ],
        "the three of the song's length, then the three nearest others"
    );

    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    let words = [
        "Instrumental",
        "Live",
        "Remix",
        "Acoustic",
        "Demo",
        "Karaoke",
        "Slowed",
        "Session",
    ];
    let titles: Vec<String> = words.iter().map(|word| format!("Help! ({word})")).collect();
    let rows: Vec<(u64, &str, &str, i32, bool)> = titles
        .iter()
        .enumerate()
        .map(|(at, title)| (500 + at as u64, title.as_str(), "The Beatles", 139, true))
        .collect();
    versions_on_deezer(&s.server, &rows).await;
    let clip = gate_of(&s, &HeardRecording::default()).await.expect("answers");
    assert_eq!(
        version_titles(&clip),
        titles,
        "all eight of the song's own length are kept"
    );
}

/// A busy version search is a busy clip: no versions are guessed and nothing of the song is kept, though the
/// song's own printed clip is.
#[tokio::test]
async fn a_busy_version_search_makes_the_whole_clip_busy_and_keeps_nothing_of_the_song() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&s.server)
        .await;
    versions_on_deezer(
        &s.server,
        &[(201, "Help! (Instrumental)", "The Beatles", 139, true)],
    )
    .await;
    let plain = HeardRecording::default();

    assert_eq!(
        gate_of(&s, &plain).await,
        Err(ClipReading::Busy(WaitingFor::Deezer))
    );
    assert_eq!(asked(&s.server, "/clip/help").await, 1);

    let clip = gate_of(&s, &plain).await.expect("answers");
    assert_eq!(version_titles(&clip), ["Help! (Instrumental)"]);
    assert_eq!(
        asked(&s.server, "/search").await,
        2,
        "the song was not kept after a busy search"
    );
    assert_eq!(asked(&s.server, "/clip/help").await, 1, "its printed clip was");
}

/// The plain song is a version for a versioned R and not for a plain R, and the two gates of one song keep
/// their own facts: R "Help! (Instrumental)" takes the plain listing and not the instrumental; a plain R
/// takes the instrumental and not the plain listing. A version's print not kept yet is made from one fresh
/// search; once kept, a gate of the same R asks nothing.
#[tokio::test]
async fn the_plain_song_is_a_version_for_a_versioned_r_and_not_for_a_plain_one() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    versions_on_deezer(
        &s.server,
        &[
            (116, "Help! (Remastered 2009)", "The Beatles", 139, true),
            (201, "Help!", "The Beatles", 139, true),
            (202, "Help! (Instrumental)", "The Beatles", 139, true),
        ],
    )
    .await;
    let plain = HeardRecording::default();
    let instrumental = HeardRecording {
        title: "Help! (Instrumental)".into(),
        ..Default::default()
    };

    let for_plain = gate_of(&s, &plain).await.expect("answers");
    assert_eq!(version_titles(&for_plain), ["Help! (Instrumental)"]);
    assert_eq!(asked(&s.server, "/search").await, 1);

    let for_versioned = gate_of(&s, &instrumental).await.expect("answers");
    assert_eq!(version_titles(&for_versioned), ["Help!"]);
    assert_eq!(
        asked(&s.server, "/search").await,
        2,
        "the plain listing's print was not kept: one fresh search gave its link"
    );
    assert!(for_plain.facts().is_some_and(|facts| facts.version_words_match));
    assert!(
        for_versioned
            .facts()
            .is_some_and(|facts| !facts.version_words_match),
        "the studio clip is not an instrumental's"
    );

    let again = gate_of(&s, &plain).await.expect("answers");
    assert_eq!(version_titles(&again), ["Help! (Instrumental)"]);
    assert_eq!(asked(&s.server, "/search").await, 2, "every print is kept now");
    assert_eq!(asked(&s.server, "/clip/v202").await, 1);
}

/// A version preview the CDN refuses answers the whole clip Busy and reaches the answer hook, and nothing of
/// the song is kept but its own printed clip; the plain search is asked afresh every time.
#[tokio::test]
async fn a_version_preview_the_cdn_refuses_makes_the_clip_busy_and_the_search_is_never_cached() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    versions_on_deezer(&s.server, &[(301, "Help! (Live)", "The Beatles", 139, true)]).await;
    Mock::given(path("/clip/v301.mp3"))
        .respond_with(ResponseTemplate::new(403))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&s.server)
        .await;
    let plain = HeardRecording::default();

    assert_eq!(
        gate_of(&s, &plain).await,
        Err(ClipReading::Busy(WaitingFor::Deezer))
    );
    assert_eq!(
        s.clip.deezer.answering(),
        None,
        "the refused preview reached the answer hook"
    );
    assert_eq!(asked(&s.server, "/clip/help").await, 1);

    let again = gate_of(&s, &plain).await.expect("answers");
    assert_eq!(version_titles(&again), ["Help! (Live)"]);
    assert_eq!(
        asked(&s.server, "/search").await,
        2,
        "nothing of the failed song was kept"
    );
    assert_eq!(
        asked(&s.server, "/clip/help").await,
        1,
        "the song's own print was"
    );
    assert_eq!(asked(&s.server, "/clip/v301").await, 2);

    for _ in 0..2 {
        let rows = s
            .clip
            .deezer
            .clip_track_versions("The Beatles", "Help!", false)
            .await;
        assert!(matches!(rows, DeezerAsked::Answer(rows) if rows.len() == 1));
    }
    assert_eq!(
        asked(&s.server, "/search").await,
        4,
        "the search is never read from the cache"
    );
}

/// A preview the CDN refuses every time answers the clip Busy twice and then is left out: the third ask
/// answers Found with the song's other versions and never fetches the refused one again.
#[tokio::test]
async fn a_version_preview_refused_twice_is_left_out_and_the_clip_answers_found() {
    let s = setup().await;
    help_on_deezer(&s.server, &fixture("clip/help-2009-clip.json")).await;
    versions_on_deezer(
        &s.server,
        &[
            (301, "Help! (Live)", "The Beatles", 139, true),
            (302, "Help! (Remix)", "The Beatles", 139, true),
        ],
    )
    .await;
    Mock::given(path("/clip/v301.mp3"))
        .respond_with(ResponseTemplate::new(403))
        .with_priority(1)
        .mount(&s.server)
        .await;
    let plain = HeardRecording::default();

    for _ in 0..2 {
        assert_eq!(
            gate_of(&s, &plain).await,
            Err(ClipReading::Busy(WaitingFor::Deezer))
        );
    }
    let third = gate_of(&s, &plain).await.expect("answers");

    assert_eq!(version_titles(&third), ["Help! (Remix)"]);
    assert_eq!(
        asked(&s.server, "/clip/v301").await,
        2,
        "the third ask never fetched the refused one"
    );
}

/// A song the catalog has no clip of is remembered for 24 hours by the runner's clock and asked again at
/// 24: the clock moves by hand, nothing sleeps.
#[tokio::test]
async fn a_song_with_no_clip_is_asked_again_after_24_hours_and_not_before() {
    let now = Arc::new(parking_lot::Mutex::new(Utc::now()));
    let clock = {
        let now = Arc::clone(&now);
        Clock::new(move || *now.lock())
    };
    let mut s = setup().await;
    s.clip = s.clip.with_clock(clock);
    versions_on_deezer(&s.server, &[]).await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"data":[{"id":5,"title":"Help!","duration":139,"artist":{"id":1,"name":"The Beatles"},"album":{"id":9,"title":"Help!"}}]}"#,
            "application/json",
        ))
        .with_priority(1)
        .mount(&s.server)
        .await;
    // The catalog's track of the song names no clip.
    Mock::given(path("/track/5"))
        .respond_with(track(5, "Help!", "The Beatles", 139, ""))
        .mount(&s.server)
        .await;
    let routing = SoulseekRouting { isrc: None, ..help() };
    let none = HeardRecording::default();
    let ask = || s.clip.gate_clip(&routing, &none, Some(139), false);

    assert_eq!(ask().await, Ok(KeylessClip::NoClip));
    assert_eq!(asked(&s.server, "/track/5").await, 1);
    assert_eq!(ask().await, Ok(KeylessClip::NoClip));
    assert_eq!(asked(&s.server, "/track/5").await, 1, "kept");
    *now.lock() += TimeDelta::hours(23);
    assert_eq!(ask().await, Ok(KeylessClip::NoClip));
    assert_eq!(asked(&s.server, "/track/5").await, 1, "still kept at 23 hours");
    *now.lock() += TimeDelta::hours(1);
    assert_eq!(ask().await, Ok(KeylessClip::NoClip));
    assert_eq!(asked(&s.server, "/track/5").await, 2, "asked again at 24 hours");
}
