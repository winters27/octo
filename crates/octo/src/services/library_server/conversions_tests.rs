//! Library songs made into MP3, Opus and AAC by the real ffmpeg: what plays is the whole song, the
//! length an app is told is the length that plays, a finished conversion is a file with ranges,
//! and the store stays bounded.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use futures::future::join_all;
use http_body_util::BodyExt;
use octo_core::common::Clock;
use tempfile::TempDir;

use super::conversions::{ConversionAsk, Conversions};
use super::song_length::frames_length;
use super::transcode::{TranscodeFormat, stream_transcoded};
use crate::services::prefetch::converted_copies::{
    ConvertedCopies, FfmpegRunner, Runner, RunningJob, Timings,
};
use crate::services::test_audio::make_audio;

const SONG: &str = "aevalsrc=0.4*sin(2*PI*(200+40*t)*t)|0.4*sin(2*PI*(300+25*t)*t):s=44100:d=20.35";
const SONG_MS: u64 = 20_350;
const LONG_WAIT: Duration = Duration::from_secs(60);
const FORMATS: [(TranscodeFormat, i32, &str); 3] = [
    (TranscodeFormat::Mp3, 128, "audio/mpeg"),
    (TranscodeFormat::Opus, 96, "audio/ogg"),
    (TranscodeFormat::Aac, 128, "audio/aac"),
];

/// The real ffmpeg, counted, with `extra` put before its output.
#[derive(Default)]
struct Counted {
    runs: AtomicUsize,
    extra: Vec<String>,
}

#[async_trait]
impl Runner for Counted {
    async fn spawn(&self, mut args: Vec<String>) -> std::io::Result<RunningJob> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let output = args.pop().expect("an output");
        args.extend(self.extra.iter().cloned());
        args.push(output);
        FfmpegRunner.spawn(args).await
    }
}

struct Shelf {
    dir: TempDir,
    conversions: Conversions,
    copies: Arc<ConvertedCopies>,
    runner: Arc<Counted>,
}

impl Shelf {
    fn new(cap: u64, min_free: u64, extra: &[&str]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = Arc::new(Counted {
            runs: AtomicUsize::new(0),
            extra: extra.iter().map(|word| word.to_string()).collect(),
        });
        let copies = ConvertedCopies::with(
            dir.path().join("kept"),
            Clock::system(),
            move || min_free,
            runner.clone(),
            4,
            cap,
            Timings {
                first_output: LONG_WAIT,
                others: LONG_WAIT,
                ..Timings::for_library()
            },
        );
        let conversions = Conversions::waiting(LONG_WAIT);
        conversions.keep_in(Arc::clone(&copies));
        Shelf {
            dir,
            conversions,
            copies,
            runner,
        }
    }

    fn song(&self, name: &str, encoding: &[&str]) -> Option<PathBuf> {
        let path = self.dir.path().join(name);
        make_audio(SONG, encoding, &path).then_some(path)
    }

    async fn ask(&self, path: &Path, format: TranscodeFormat, kbps: i32, headers: &HeaderMap) -> Response {
        self.ask_from(path, format, kbps, 0, headers).await
    }

    async fn ask_from(
        &self,
        path: &Path,
        format: TranscodeFormat,
        bit_rate: i32,
        time_offset: u64,
        headers: &HeaderMap,
    ) -> Response {
        self.conversions
            .serve(ConversionAsk {
                path,
                format,
                bit_rate,
                time_offset,
                headers,
                is_head: false,
            })
            .await
            .expect("served")
    }

    async fn settled(&self) {
        tokio::time::timeout(LONG_WAIT, async {
            while self.copies.busy_or_building() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the builds end");
    }
}

fn with(name: header::HeaderName, value: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(name, HeaderValue::from_str(value).expect("a header"));
    headers
}

fn said<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers().get(name).and_then(|value| value.to_str().ok())
}

async fn bytes_of(response: Response) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .expect("the body ends well")
        .to_bytes()
        .to_vec()
}

/// How long `audio` plays once decoded to its last sample, in milliseconds.
fn played_ms(dir: &Path, audio: &[u8]) -> u64 {
    let path = dir.join("played");
    std::fs::write(&path, audio).expect("write");
    let decoded = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(&path)
        .args(["-f", "s16le", "-ac", "1", "-ar", "48000", "-"])
        .output()
        .expect("ffmpeg");
    decoded.stdout.len() as u64 / 96
}

fn assert_near(what: &str, got: u64, want: u64, under: u64, over: u64) {
    assert!(
        got + under >= want && got <= want + over,
        "{what}: got {got} ms, want {want} ms"
    );
}

/// Writes `seconds` as the length a FLAC's header claims.
fn claim_flac_length(path: &Path, seconds: u64) {
    let mut bytes = std::fs::read(path).expect("read");
    let field = &mut bytes[18..26];
    let held = u64::from_be_bytes(field.try_into().expect("eight bytes"));
    let claimed = (held >> 36 << 36) | (seconds * 44_100);
    field.copy_from_slice(&claimed.to_be_bytes());
    std::fs::write(path, bytes).expect("write");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_source_plays_whole_at_the_length_the_app_is_told() {
    let shelf = Shelf::new(u64::MAX, 0, &[]);
    let sources: [(&str, &[&str]); 7] = [
        ("song.flac", &["-c:a", "flac"]),
        ("claims.flac", &["-c:a", "flac"]),
        ("steady.mp3", &["-c:a", "libmp3lame", "-b:a", "192k"]),
        ("vbr.mp3", &["-c:a", "libmp3lame", "-q:a", "4"]),
        (
            "vbr-uncounted.mp3",
            &["-c:a", "libmp3lame", "-q:a", "4", "-write_xing", "0"],
        ),
        ("aac.m4a", &["-c:a", "aac", "-b:a", "192k"]),
        ("alac.m4a", &["-c:a", "alac"]),
    ];
    for (name, encoding) in sources {
        let Some(song) = shelf.song(name, encoding) else {
            return;
        };
        if name == "claims.flac" {
            claim_flac_length(&song, 300);
        }
        for (format, kbps, content_type) in FORMATS {
            let what = format!("{name} as {}", format.name());
            let first = shelf.ask(&song, format, kbps, &HeaderMap::new()).await;
            assert_eq!(first.status(), StatusCode::OK, "{what}");
            assert_eq!(said(&first, "content-type"), Some(content_type), "{what}");
            assert_eq!(said(&first, "accept-ranges"), Some("none"), "{what}");
            assert_eq!(said(&first, "content-length"), None, "{what}");
            let told: u64 = said(&first, "x-octo-duration-ms")
                .expect("a length")
                .parse()
                .expect("a number");
            assert_near(&what, told, SONG_MS, 1, 60);
            let whole = bytes_of(first).await;
            let played = played_ms(shelf.dir.path(), &whole);
            assert_near(&what, played, told, 1, 60);

            shelf.settled().await;
            let again = shelf.ask(&song, format, kbps, &HeaderMap::new()).await;
            let length = whole.len().to_string();
            assert_eq!(said(&again, "content-length"), Some(length.as_str()), "{what}");
            assert_eq!(said(&again, "accept-ranges"), Some("bytes"), "{what}");
            assert_eq!(said(&again, "content-type"), Some(content_type), "{what}");
            assert_eq!(said(&again, "x-octo-stream-mode"), Some("transcode"), "{what}");
            assert_eq!(
                said(&again, "x-octo-duration-ms"),
                Some(told.to_string().as_str())
            );
            assert!(bytes_of(again).await == whole, "{what}: the same bytes again");

            let live = stream_transcoded(&song, format, kbps, 0, false)
                .await
                .expect("live");
            assert!(
                bytes_of(live).await == whole,
                "{what}: live sends the kept copy's bytes"
            );

            let part = shelf
                .ask(&song, format, kbps, &with(header::RANGE, "bytes=1000-1999"))
                .await;
            assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT, "{what}");
            assert_eq!(
                said(&part, "content-range"),
                Some(format!("bytes 1000-1999/{length}").as_str()),
                "{what}"
            );
            assert!(bytes_of(part).await == whole[1000..2000], "{what}");

            let from = shelf.ask_from(&song, format, kbps, 7, &HeaderMap::new()).await;
            assert_eq!(
                said(&from, "x-octo-duration-ms"),
                Some(told.to_string().as_str()),
                "{what}: a seek names the whole song's length"
            );
            let rest = played_ms(shelf.dir.path(), &bytes_of(from).await);
            assert_near(&format!("{what} from 7 s"), rest, told - 7_000, 60, 60);
        }
    }
    assert_eq!(
        shelf.runner.runs.load(Ordering::SeqCst),
        sources.len() * FORMATS.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn people_asking_at_once_share_one_conversion() {
    let shelf = Shelf::new(u64::MAX, 0, &[]);
    let Some(song) = shelf.song("song.flac", &["-c:a", "flac"]) else {
        return;
    };
    let headers = HeaderMap::new();
    let bodies = join_all((0..8).map(|_| async {
        let answer = shelf.ask(&song, TranscodeFormat::Opus, 96, &headers).await;
        bytes_of(answer).await
    }))
    .await;
    assert!(bodies.iter().all(|body| !body.is_empty() && *body == bodies[0]));
    assert_eq!(shelf.runner.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_song_is_never_carried_on_with_the_old_ones_bytes() {
    let shelf = Shelf::new(u64::MAX, 0, &[]);
    let Some(song) = shelf.song("song.flac", &["-c:a", "flac"]) else {
        return;
    };
    let old = bytes_of(
        shelf
            .ask(&song, TranscodeFormat::Mp3, 128, &HeaderMap::new())
            .await,
    )
    .await;
    shelf.settled().await;
    let kept = shelf
        .ask(&song, TranscodeFormat::Mp3, 128, &HeaderMap::new())
        .await;
    let old_tag = said(&kept, "etag").expect("an etag").to_string();
    drop(kept);

    let better = shelf.dir.path().join("better.flac");
    assert!(make_audio(
        "sine=f=500:r=44100:d=12.5",
        &["-c:a", "flac"],
        &better
    ));
    std::fs::rename(&better, &song).expect("replace");

    let mut resumed = with(header::RANGE, "bytes=5000-");
    resumed.insert(
        header::IF_RANGE,
        HeaderValue::from_str(&old_tag).expect("a header"),
    );
    let answer = shelf.ask(&song, TranscodeFormat::Mp3, 128, &resumed).await;
    assert_eq!(
        answer.status(),
        StatusCode::OK,
        "the whole new song, not a piece of it"
    );
    assert_near(
        "the new song",
        said(&answer, "x-octo-duration-ms")
            .expect("a length")
            .parse()
            .expect("ms"),
        12_500,
        1,
        1,
    );
    let new = bytes_of(answer).await;
    assert!(new != old);
    assert_near("the new song", played_ms(shelf.dir.path(), &new), 12_500, 1, 60);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_range_waits_for_the_song_to_be_whole() {
    let shelf = Shelf::new(u64::MAX, 0, &[]);
    let Some(song) = shelf.song("song.flac", &["-c:a", "flac"]) else {
        return;
    };
    let tail = shelf
        .ask(
            &song,
            TranscodeFormat::Aac,
            128,
            &with(header::RANGE, "bytes=9000-"),
        )
        .await;
    assert_eq!(tail.status(), StatusCode::PARTIAL_CONTENT);
    let tail = bytes_of(tail).await;
    let whole = bytes_of(
        shelf
            .ask(&song, TranscodeFormat::Aac, 128, &HeaderMap::new())
            .await,
    )
    .await;
    assert!(tail == whole[9000..]);
    let past = shelf
        .ask(
            &song,
            TranscodeFormat::Aac,
            128,
            &with(header::RANGE, "bytes=99999999-"),
        )
        .await;
    assert_eq!(past.status(), StatusCode::RANGE_NOT_SATISFIABLE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_store_never_grows_past_its_cap() {
    let one_song = 20 * 96_000 / 8;
    let cap = one_song * 5 / 2;
    let shelf = Shelf::new(cap, 0, &[]);
    for n in 0..6 {
        let Some(song) = shelf.song(&format!("{n}.flac"), &["-c:a", "flac"]) else {
            return;
        };
        let _ = bytes_of(
            shelf
                .ask(&song, TranscodeFormat::Mp3, 96, &HeaderMap::new())
                .await,
        )
        .await;
        shelf.settled().await;
        let copies = Arc::clone(&shelf.copies);
        tokio::time::timeout(LONG_WAIT, async {
            while copies.bytes() > cap {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the oldest go as soon as a build ends");
        assert!(shelf.copies.bytes() > 0, "the newest stays");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_offline_copy_and_a_full_disk_are_made_live_and_keep_nothing() {
    let full = Shelf::new(u64::MAX, u64::MAX, &[]);
    let Some(song) = full.song("song.flac", &["-c:a", "flac"]) else {
        return;
    };
    let whole = bytes_of(
        full.ask(&song, TranscodeFormat::Opus, 96, &HeaderMap::new())
            .await,
    )
    .await;
    assert_near(
        "with a full disk",
        played_ms(full.dir.path(), &whole),
        SONG_MS,
        1,
        60,
    );
    assert_eq!(full.copies.bytes(), 0);
    assert_eq!(full.runner.runs.load(Ordering::SeqCst), 0);

    let roomy = Shelf::new(u64::MAX, 0, &[]);
    let offline = with(header::HeaderName::from_static("x-octo-purpose"), "offline");
    let saved = roomy.ask(&song, TranscodeFormat::Opus, 96, &offline).await;
    assert!(said(&saved, "x-octo-duration-ms").is_some());
    assert!(bytes_of(saved).await == whole);
    assert_eq!(roomy.runner.runs.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_song_plays_past_the_damage() {
    let shelf = Shelf::new(u64::MAX, 0, &[]);
    for (name, encoding) in [
        ("hurt.mp3", &["-c:a", "libmp3lame", "-b:a", "192k"][..]),
        ("hurt.flac", &["-c:a", "flac"][..]),
    ] {
        let Some(song) = shelf.song(name, encoding) else {
            return;
        };
        let mut bytes = std::fs::read(&song).expect("read");
        let middle = bytes.len() / 2;
        for byte in &mut bytes[middle..middle + 3_000] {
            *byte = byte.wrapping_mul(31).wrapping_add(7);
        }
        std::fs::write(&song, bytes).expect("write");
        for _ in 0..2 {
            let answer = shelf
                .ask(&song, TranscodeFormat::Opus, 96, &HeaderMap::new())
                .await;
            let played = played_ms(shelf.dir.path(), &bytes_of(answer).await);
            assert_near(name, played, SONG_MS, 1_500, 60);
            shelf.settled().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conversion_cut_short_is_not_served_again() {
    let shelf = Shelf::new(u64::MAX, 0, &["-t", "5"]);
    let Some(song) = shelf.song("song.flac", &["-c:a", "flac"]) else {
        return;
    };
    let cut = bytes_of(
        shelf
            .ask(&song, TranscodeFormat::Mp3, 128, &HeaderMap::new())
            .await,
    )
    .await;
    assert_near("the cut one", played_ms(shelf.dir.path(), &cut), 5_000, 1, 60);
    shelf.settled().await;
    assert_eq!(shelf.copies.bytes(), 0);
    let next = bytes_of(
        shelf
            .ask(&song, TranscodeFormat::Mp3, 128, &HeaderMap::new())
            .await,
    )
    .await;
    assert_near("the next", played_ms(shelf.dir.path(), &next), SONG_MS, 1, 60);
    assert_eq!(shelf.runner.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_head_names_the_length_once_the_song_is_made_and_starts_nothing() {
    let shelf = Shelf::new(u64::MAX, 0, &[]);
    let Some(song) = shelf.song("song.flac", &["-c:a", "flac"]) else {
        return;
    };
    let headers = HeaderMap::new();
    let head = || ConversionAsk {
        path: &song,
        format: TranscodeFormat::Mp3,
        bit_rate: 128,
        time_offset: 0,
        headers: &headers,
        is_head: true,
    };
    let before = shelf.conversions.serve(head()).await.expect("head");
    assert_eq!(said(&before, "content-length"), None);
    assert_eq!(said(&before, "x-octo-duration-ms"), Some("20350"));
    assert_eq!(shelf.runner.runs.load(Ordering::SeqCst), 0);
    let whole = bytes_of(shelf.ask(&song, TranscodeFormat::Mp3, 128, &headers).await).await;
    shelf.settled().await;
    let after = shelf.conversions.serve(head()).await.expect("head");
    assert_eq!(
        said(&after, "content-length"),
        Some(whole.len().to_string().as_str())
    );
    assert!(bytes_of(after).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_holds_no_audio_has_no_length() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("notes.mp3");
    std::fs::write(&path, b"not a song").expect("write");
    assert_eq!(frames_length(&path).await, None);
}
