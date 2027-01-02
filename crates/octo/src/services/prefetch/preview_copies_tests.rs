//! Preview copies: when a copy is made and kept, and that every answer from one carries the same
//! bytes and headers as the preview itself.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Duration, TimeZone, Utc};
use futures::StreamExt;
use octo_core::common::Clock;
use parking_lot::Mutex;

use super::preview_copies::{
    CopyLength, Copying, FillEnd, ImitationCopy, PreviewCopies, PreviewSource, WholePreview, asks_for_pieces,
    copy_after, is_video_id,
};
use crate::services::i_download_service::DirectStreamInfo;
use crate::services::you_tube::you_tube_resolver::Failure;
use std::collections::VecDeque;
use std::time::Instant as StdInstant;

const VIDEO: &str = "osN-dGs2d2A";

fn data(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// A preview served in chunks, each after `delay`, breaking after `break_after` bytes when set.
struct FakeSource {
    data: Vec<u8>,
    chunk: usize,
    delay: StdDuration,
    break_after: Option<usize>,
    total_said: Option<u64>,
    opens: AtomicUsize,
}

impl FakeSource {
    fn new(data: Vec<u8>) -> Self {
        FakeSource {
            data,
            chunk: 1000,
            delay: StdDuration::ZERO,
            break_after: None,
            total_said: None,
            opens: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl PreviewSource for FakeSource {
    async fn open_whole(&self, _video_id: &str) -> Result<WholePreview, Failure> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        let end = self.break_after.unwrap_or(self.data.len());
        let pieces: Vec<std::io::Result<Bytes>> = self.data[..end]
            .chunks(self.chunk)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .chain(
                self.break_after
                    .map(|_| Err(std::io::Error::other("connection reset"))),
            )
            .collect();
        let delay = self.delay;
        let body = futures::stream::iter(pieces).then(move |piece| async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            piece
        });
        Ok(WholePreview {
            content_type: "audio/mp4".to_string(),
            total: self.total_said.unwrap_or(self.data.len() as u64),
            length: Default::default(),
            body: Box::pin(body),
        })
    }
}

fn at(minutes: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 21, 12, 0, 0).unwrap() + Duration::minutes(minutes)
}

/// A clock the test moves.
fn clock() -> (Clock, Arc<Mutex<DateTime<Utc>>>) {
    let now = Arc::new(Mutex::new(at(0)));
    let read = now.clone();
    (Clock::new(move || *read.lock()), now)
}

fn copies(dir: &tempfile::TempDir, source: Arc<FakeSource>, clock: Clock, cap: u64) -> Arc<PreviewCopies> {
    PreviewCopies::with_cap(dir.path().join("previews"), source, clock, || 0, cap)
}

async fn body(answer: DirectStreamInfo) -> Vec<u8> {
    let mut out = Vec::new();
    let mut stream = answer.audio_stream;
    while let Some(piece) = stream.next().await {
        out.extend_from_slice(&piece.expect("a whole body"));
    }
    out
}

async fn wait_ready(copies: &PreviewCopies, id: &str) {
    for _ in 0..500 {
        if copies.is_ready(id) {
            return;
        }
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }
    panic!("the copy of {id} was never ready");
}

#[test]
fn a_full_disk_is_told_once_when_copies_stop_and_once_when_they_start_again() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let copies = copies(&dir, Arc::new(FakeSource::new(data(10))), clock, 1 << 20);
    assert!(
        !copies.note_disk(false),
        "a disk with room at the start tells nothing"
    );
    assert!(copies.note_disk(true), "the first refusal is told");
    assert!(!copies.note_disk(true), "later refusals are not told again");
    assert!(copies.note_disk(false), "room again is told");
    assert!(!copies.note_disk(false));
    assert!(copies.note_disk(true), "a second full disk is told again");
}

#[test]
fn gigabytes_read_to_one_decimal() {
    assert_eq!(
        super::preview_copies::gigabytes(3 * 1024 * 1024 * 1024 + 214_748_365),
        "3.2 GB"
    );
    assert_eq!(
        super::preview_copies::gigabytes(10 * 1024 * 1024 * 1024),
        "10.0 GB"
    );
}

/// Under the floor no copy starts, and above it one does: the warning's own branch.
#[cfg(unix)]
#[tokio::test]
async fn a_disk_under_the_floor_refuses_a_copy_and_room_again_takes_one() {
    use std::sync::atomic::AtomicU64;
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let floor = Arc::new(AtomicU64::new(u64::MAX));
    let read = floor.clone();
    let copies = PreviewCopies::with_cap(
        dir.path().join("previews"),
        Arc::new(FakeSource::new(data(5_000))),
        clock,
        move || read.load(Ordering::SeqCst),
        1 << 20,
    );
    assert!(!copies.start(VIDEO, None), "no copy starts under the floor");
    assert!(
        !copies.note_disk(true),
        "the refusal already told of the full disk"
    );
    floor.store(0, Ordering::SeqCst);
    assert!(copies.start(VIDEO, None), "a copy starts once there is room");
    assert!(
        !copies.note_disk(false),
        "the start already told that there is room"
    );
}

#[test]
fn a_request_reads_in_pieces_when_it_probes_or_starts_past_the_first_byte() {
    assert!(asks_for_pieces("bytes=0-1"));
    assert!(asks_for_pieces("bytes=131072-"));
    assert!(asks_for_pieces("bytes=131072-20112002"));
    assert!(asks_for_pieces("bytes=-500"));
    assert!(!asks_for_pieces("bytes=0-"));
    assert!(!asks_for_pieces("bytes=0-20112002"));
    assert!(!asks_for_pieces("items=5-"));
}

#[test]
fn a_preview_is_copied_after_an_answer_to_a_request_in_pieces() {
    // AVPlayer's probe, and its steps past the start.
    assert!(copy_after(206, Some("bytes=0-1")));
    assert!(copy_after(206, Some("bytes=131072-20112002")));
    // A player reading the song from its start in one go, or no Range at all.
    assert!(!copy_after(206, Some("bytes=0-")));
    assert!(!copy_after(200, None));
    // No audio came back.
    assert!(!copy_after(416, Some("bytes=99999999-")));
    assert!(!copy_after(502, Some("bytes=0-1")));
}

#[test]
fn only_a_video_id_names_a_copy() {
    assert!(is_video_id(VIDEO));
    assert!(is_video_id("W_z_3ipWt3E"));
    assert!(!is_video_id("../../etc/x"));
    assert!(!is_video_id("short"));
    assert!(!is_video_id("osN-dGs2d2A/"));
}

#[tokio::test]
async fn a_whole_copy_answers_every_range_with_the_previews_own_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let preview = data(10_000);
    let source = Arc::new(FakeSource::new(preview.clone()));
    let (clock, _) = clock();
    let copies = copies(&dir, source.clone(), clock, u64::MAX);

    assert!(copies.start(VIDEO, Some(10_000)));
    wait_ready(&copies, VIDEO).await;

    let whole = copies
        .serve(VIDEO, None, Some(10_000))
        .await
        .expect("from the copy");
    assert_eq!(whole.status_code, 200);
    assert_eq!(whole.content_length, Some(10_000));
    assert_eq!(whole.content_range, None);
    assert_eq!(whole.content_type, "audio/mp4");
    assert_eq!(body(whole).await, preview);

    let part = copies
        .serve(VIDEO, Some("bytes=1310-"), None)
        .await
        .expect("from the copy");
    assert_eq!(part.status_code, 206);
    assert_eq!(part.content_range.as_deref(), Some("bytes 1310-9999/10000"));
    assert_eq!(part.content_length, Some(8690));
    assert_eq!(body(part).await, preview[1310..]);

    let probe = copies
        .serve(VIDEO, Some("bytes=0-1"), None)
        .await
        .expect("from the copy");
    assert_eq!(body(probe).await, preview[..2]);

    // A range past the end is left to the live answer, which says the size.
    assert!(copies.serve(VIDEO, Some("bytes=20000-"), None).await.is_none());
    assert_eq!(
        source.opens.load(Ordering::SeqCst),
        1,
        "one fill, however many answers"
    );
}

#[tokio::test(start_paused = true)]
async fn a_filling_copy_answers_a_range_it_has_reached_and_follows_it_as_it_grows() {
    let dir = tempfile::tempdir().unwrap();
    let preview = data(10_000);
    let mut source = FakeSource::new(preview.clone());
    source.delay = StdDuration::from_millis(100);
    let (clock, _) = clock();
    let copies = copies(&dir, Arc::new(source), clock, u64::MAX);

    assert!(copies.start(VIDEO, None));
    tokio::time::sleep(StdDuration::from_millis(250)).await;

    // Two chunks are in: the start can be answered, the end not yet.
    assert!(copies.serve(VIDEO, Some("bytes=9000-"), None).await.is_none());
    let answer = copies
        .serve(VIDEO, Some("bytes=0-"), None)
        .await
        .expect("from the filling copy");
    assert_eq!(answer.status_code, 206);
    assert_eq!(answer.content_range.as_deref(), Some("bytes 0-9999/10000"));
    assert_eq!(
        body(answer).await,
        preview,
        "every byte, in order, as the copy grew"
    );
}

#[tokio::test]
async fn a_stream_of_another_size_than_the_play_had_makes_no_copy() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let copies = copies(&dir, Arc::new(FakeSource::new(data(5_000))), clock, u64::MAX);

    assert!(copies.start(VIDEO, Some(4_999)));
    tokio::time::sleep(StdDuration::from_millis(200)).await;

    assert!(!copies.is_ready(VIDEO));
    assert_eq!(std::fs::read_dir(dir.path().join("previews")).unwrap().count(), 0);
}

#[tokio::test]
async fn a_copy_of_another_size_than_the_song_is_known_to_be_is_not_served() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let copies = copies(&dir, Arc::new(FakeSource::new(data(5_000))), clock, u64::MAX);
    copies.start(VIDEO, None);
    wait_ready(&copies, VIDEO).await;

    assert!(
        copies
            .serve(VIDEO, Some("bytes=10-"), Some(6_000))
            .await
            .is_none()
    );
    assert!(
        copies
            .serve(VIDEO, Some("bytes=10-"), Some(5_000))
            .await
            .is_some()
    );
}

#[tokio::test]
async fn a_fill_that_breaks_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let mut source = FakeSource::new(data(5_000));
    source.break_after = Some(2_000);
    let (clock, _) = clock();
    let copies = copies(&dir, Arc::new(source), clock, u64::MAX);

    copies.start(VIDEO, None);
    tokio::time::sleep(StdDuration::from_millis(200)).await;

    assert!(!copies.is_ready(VIDEO));
    assert!(copies.serve(VIDEO, Some("bytes=0-"), None).await.is_none());
    assert_eq!(std::fs::read_dir(dir.path().join("previews")).unwrap().count(), 0);
}

#[tokio::test]
async fn an_id_that_is_not_a_video_makes_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let source = Arc::new(FakeSource::new(data(100)));
    let (clock, _) = clock();
    let copies = copies(&dir, source.clone(), clock, u64::MAX);

    assert!(!copies.start("../../etc/passwd", None));
    assert_eq!(source.opens.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_second_start_while_filling_makes_no_second_fill() {
    let dir = tempfile::tempdir().unwrap();
    let mut source = FakeSource::new(data(5_000));
    source.delay = StdDuration::from_millis(20);
    let source = Arc::new(source);
    let (clock, _) = clock();
    let copies = copies(&dir, source.clone(), clock, u64::MAX);

    assert!(copies.start(VIDEO, None));
    assert!(copies.start(VIDEO, None));
    wait_ready(&copies, VIDEO).await;
    assert!(copies.start(VIDEO, None));
    assert_eq!(source.opens.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn copies_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let preview = data(3_000);
    let (clock, _) = clock();
    {
        let copies = copies(
            &dir,
            Arc::new(FakeSource::new(preview.clone())),
            clock.clone(),
            u64::MAX,
        );
        copies.start(VIDEO, None);
        wait_ready(&copies, VIDEO).await;
    }
    let source = Arc::new(FakeSource::new(Vec::new()));
    let again = copies(&dir, source.clone(), clock, u64::MAX);
    let answer = again
        .serve(VIDEO, None, None)
        .await
        .expect("kept across the restart");
    assert_eq!(body(answer).await, preview);
    assert_eq!(source.opens.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_sweep_drops_unused_copies_then_the_oldest_over_the_cap_but_never_a_kept_one() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, now) = clock();
    let copies = copies(&dir, Arc::new(FakeSource::new(data(1_000))), clock, 2_500);
    let ids = ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc", "ddddddddddd"];
    for (minute, id) in ids.iter().enumerate() {
        *now.lock() = at(minute as i64);
        copies.start(id, None);
        wait_ready(&copies, id).await;
    }
    // The oldest is held by a playlist kept ready.
    copies.keep("aaaaaaaaaaa", at(60 * 48));
    *now.lock() = at(10);

    copies.sweep();
    // 3,000 bytes not kept over a 2,500 cap: the oldest of those goes.
    assert!(copies.is_ready("aaaaaaaaaaa"), "kept");
    assert!(!copies.is_ready("bbbbbbbbbbb"), "oldest unkept");
    assert!(copies.is_ready("ccccccccccc"));
    assert!(copies.is_ready("ddddddddddd"));

    // A day later the unkept copies are unused; the kept one stays until its hold ends.
    *now.lock() = at(60 * 25);
    copies.sweep();
    assert_eq!(copies.sizes(), (1, 1_000));
    *now.lock() = at(60 * 47);
    copies.sweep();
    assert!(copies.is_ready("aaaaaaaaaaa"), "still held");
    // Once the hold ends, a copy unused for a day goes like any other.
    *now.lock() = at(60 * 48 + 1);
    copies.sweep();
    assert_eq!(copies.sizes(), (0, 0));
}

#[tokio::test]
async fn dropping_a_copy_removes_it_and_its_file_but_never_one_a_playlist_holds() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, now) = clock();
    let copies = copies(&dir, Arc::new(FakeSource::new(data(1_000))), clock, 10_000);
    *now.lock() = at(0);
    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb"] {
        copies.start(id, None);
        wait_ready(&copies, id).await;
    }
    copies.keep("bbbbbbbbbbb", at(60));

    copies.drop_copy("aaaaaaaaaaa");
    assert!(!copies.is_ready("aaaaaaaaaaa"));
    assert!(!dir.path().join("previews").join("aaaaaaaaaaa.preview").exists());
    assert!(dir.path().join("previews").join("bbbbbbbbbbb.preview").exists());
    assert_eq!(copies.sizes(), (1, 1_000));

    copies.drop_copy("bbbbbbbbbbb");
    assert!(copies.is_ready("bbbbbbbbbbb"), "held by a playlist");
    copies.drop_copy("ccccccccccc");
    assert_eq!(copies.sizes(), (1, 1_000));

    // Once the hold has ended the copy can go.
    *now.lock() = at(61);
    copies.drop_copy("bbbbbbbbbbb");
    assert_eq!(copies.sizes(), (0, 0));
}

/// One second of a 440 Hz tone as a mono 16-bit WAV, a preview ffmpeg can read.
fn wav() -> Vec<u8> {
    let rate = 8_000u32;
    let samples: Vec<i16> = (0..rate)
        .map(|i| {
            ((f64::from(i) * 2.0 * std::f64::consts::PI * 440.0 / f64::from(rate)).sin() * 8_000.0) as i16
        })
        .collect();
    let data = samples.len() as u32 * 2;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

/// The FLAC stand-in is built once from the whole copy (made for it when there is none), counts
/// toward the copies' bytes, and goes with its copy. ffmpeg is needed: without it the test fails.
#[tokio::test]
async fn a_flac_stand_in_is_built_once_counts_toward_the_cap_and_goes_with_its_copy() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let preview = wav();
    let source = Arc::new(FakeSource::new(preview.clone()));
    let copies = copies(&dir, source.clone(), clock, u64::MAX);
    let flac = copies
        .flac_stand_in(VIDEO, Some(preview.len() as u64))
        .await
        .expect("ffmpeg made the stand-in");
    assert_eq!(
        flac,
        dir.path()
            .join("previews")
            .join("flac")
            .join(format!("{VIDEO}.flac"))
    );
    assert!(std::fs::read(&flac).unwrap().starts_with(b"fLaC"));
    let flac_bytes = std::fs::metadata(&flac).unwrap().len();
    assert_eq!(copies.sizes(), (1, preview.len() as u64 + flac_bytes));
    assert_eq!(copies.built_flac(VIDEO), Some(flac.clone()));
    let built = std::fs::metadata(&flac).unwrap().modified().unwrap();
    assert_eq!(copies.flac_stand_in(VIDEO, None).await, Some(flac.clone()));
    assert_eq!(
        std::fs::metadata(&flac).unwrap().modified().unwrap(),
        built,
        "built once"
    );
    assert_eq!(source.opens.load(Ordering::SeqCst), 1);

    copies.drop_copy(VIDEO);
    assert!(!flac.exists(), "it goes with its copy");
    assert_eq!(copies.built_flac(VIDEO), None);
}

/// A pinned SoundCloud or Bandcamp ref is copied, served, stood in as FLAC and removed like a
/// video id, with a short safe file name even when the ref carries a long page URL.
#[tokio::test]
async fn an_extra_media_ref_keeps_serves_and_removes_its_copy_and_flac_stand_in() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let preview = wav();
    let media_ref = format!("bc:t:{}", "A".repeat(200));
    let copies = copies(&dir, Arc::new(FakeSource::new(preview.clone())), clock, u64::MAX);

    assert!(copies.start(&media_ref, Some(preview.len() as u64)));
    wait_ready(&copies, &media_ref).await;
    let answer = copies
        .serve(&media_ref, Some("bytes=0-9"), None)
        .await
        .expect("an extra ref is served from its copy");
    assert_eq!(body(answer).await.len(), 10);

    let flac = copies
        .flac_stand_in(&media_ref, Some(preview.len() as u64))
        .await
        .expect("ffmpeg made the stand-in");
    assert!(std::fs::read(&flac).unwrap().starts_with(b"fLaC"));
    let copy_name = std::fs::read_dir(dir.path().join("previews"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| name.ends_with(".preview"))
        .expect("the copy file");
    assert!(copy_name.len() < 40, "{copy_name}");
    assert!(!copy_name.contains(':'), "{copy_name}");

    copies.drop_copy(&media_ref);
    assert!(!flac.exists(), "the stand-in goes with its copy");
    assert!(!copies.is_ready(&media_ref));
}

#[tokio::test]
async fn kept_copies_stop_starting_once_they_fill_their_room() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let copies = copies(&dir, Arc::new(FakeSource::new(data(1_000))), clock, u64::MAX);

    assert!(copies.kept_room(1_500));
    assert_eq!(copies.start_kept("aaaaaaaaaaa", at(60)), Copying::Started);
    wait_ready(&copies, "aaaaaaaaaaa").await;
    assert_eq!(copies.kept_bytes(), 1_000);
    assert!(copies.kept_room(1_500));
    assert_eq!(copies.start_kept("bbbbbbbbbbb", at(60)), Copying::Started);
    wait_ready(&copies, "bbbbbbbbbbb").await;
    assert!(!copies.kept_room(1_500));
}

fn soon() -> StdInstant {
    StdInstant::now() + StdDuration::from_secs(5)
}

#[tokio::test]
async fn a_complete_copy_is_fed_whole_and_held_while_its_feed_lives() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let copies = copies(&dir, Arc::new(FakeSource::new(data(5_000))), clock, u64::MAX);
    assert!(copies.start(VIDEO, None));
    wait_ready(&copies, VIDEO).await;
    let feed = copies.feed_copy(VIDEO, None, soon()).await.expect("the copy");
    assert_eq!(feed.total, 5_000);
    assert_eq!(feed.content_type, "audio/mp4");
    assert!(feed.complete_path.as_ref().is_some_and(|path| path.is_file()));
    assert!(copies.is_held(VIDEO));
    let body: Vec<u8> = feed.body.map(|piece| piece.unwrap().to_vec()).concat().await;
    assert_eq!(body, data(5_000));
    drop(feed.hold);
    assert!(!copies.is_held(VIDEO), "the hold goes with the feed");
}

#[tokio::test]
async fn the_head_of_a_copy_is_its_first_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let copies = copies(&dir, Arc::new(FakeSource::new(data(5_000))), clock, u64::MAX);
    assert!(
        copies.head(VIDEO, 64).await.is_none(),
        "no copy and no fill: nothing to read"
    );
    assert!(copies.start(VIDEO, None));
    wait_ready(&copies, VIDEO).await;
    assert_eq!(copies.head(VIDEO, 64).await.unwrap(), data(5_000)[..64]);
    assert_eq!(
        copies.head(VIDEO, 10_000).await.unwrap(),
        data(5_000),
        "never more than the copy"
    );
}

#[tokio::test]
async fn a_told_head_waits_for_the_fill_to_write_its_first_boxes() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    // An `ftyp` then a `moov`: an MP4 that streams from its start, sent 50 ms a piece, so the
    // feed answers before any byte is in the part file.
    let mut mp4 = vec![
        0, 0, 0, 16, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm', 0, 0, 0, 0, 0, 0, 0, 8, b'm', b'o',
        b'o', b'v',
    ];
    mp4.resize(5_000, 0);
    let mut source = FakeSource::new(mp4);
    source.delay = StdDuration::from_millis(50);
    let copies = copies(&dir, Arc::new(source), clock, u64::MAX);
    let feed = copies
        .feed_copy(VIDEO, None, soon())
        .await
        .expect("the fill's feed");
    let until = tokio::time::Instant::now() + StdDuration::from_secs(5);
    let head = copies.told_head(VIDEO, 64 * 1024, until).await.expect("a head");
    assert_eq!(
        crate::services::prefetch::convert_rules::mp4_streams_from_start(&head),
        Some(true),
        "the head waited for the boxes instead of reading an empty part"
    );
    drop(feed);
}

#[tokio::test]
async fn a_filling_copy_is_fed_as_it_grows_and_ends_only_at_its_total() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let mut source = FakeSource::new(data(10_000));
    source.delay = StdDuration::from_millis(5);
    let copies = copies(&dir, Arc::new(source), clock, u64::MAX);
    let feed = copies
        .feed_copy(VIDEO, None, soon())
        .await
        .expect("the fill's feed");
    assert!(feed.complete_path.is_none());
    assert_eq!(feed.total, 10_000);
    let body: Vec<u8> = feed
        .body
        .map(|piece| piece.expect("no error before the total").to_vec())
        .concat()
        .await;
    assert_eq!(body, data(10_000));
    let path = copies
        .wait_complete(VIDEO)
        .await
        .expect("the copy once its fill ended");
    assert_eq!(std::fs::read(path).unwrap(), data(10_000));
}

#[tokio::test]
async fn a_fill_that_breaks_ends_its_feed_with_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let mut source = FakeSource::new(data(10_000));
    source.delay = StdDuration::from_millis(5);
    source.break_after = Some(4_000);
    let copies = copies(&dir, Arc::new(source), clock, u64::MAX);
    let feed = copies
        .feed_copy(VIDEO, None, soon())
        .await
        .expect("the fill's feed");
    let pieces: Vec<std::io::Result<Bytes>> = feed.body.collect().await;
    assert!(
        pieces.last().is_some_and(|piece| piece.is_err()),
        "never a clean end"
    );
    assert!(!copies.is_ready(VIDEO), "no copy is kept of a broken fill");
    assert!(copies.wait_complete(VIDEO).await.is_err());
}

#[tokio::test]
async fn a_feed_waits_for_a_free_fill_until_its_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let mut source = FakeSource::new(data(10_000));
    source.delay = StdDuration::from_millis(30);
    let copies = copies(&dir, Arc::new(source), clock, u64::MAX);
    for id in ["aaaaaaaaaa1", "aaaaaaaaaa2", "aaaaaaaaaa3", "aaaaaaaaaa4"] {
        assert!(copies.start(id, None));
    }
    let short = StdInstant::now() + StdDuration::from_millis(20);
    assert!(
        copies.feed_copy(VIDEO, None, short).await.is_none(),
        "every fill is taken"
    );
    let feed = copies.feed_copy(VIDEO, None, soon()).await;
    assert!(feed.is_some(), "a fill came free before the deadline");
}

#[tokio::test]
async fn a_fill_with_no_new_bytes_gives_up_after_its_set_wait() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let mut source = FakeSource::new(data(3_000));
    source.delay = StdDuration::from_millis(200);
    let copies = PreviewCopies::with_stalls(
        dir.path().join("previews"),
        Arc::new(source),
        clock,
        || 0,
        u64::MAX,
        StdDuration::from_millis(40),
        // The readers' own wait is long, so only the fill's settable 40 ms ends it in time.
        StdDuration::from_secs(5),
    );
    let began = std::time::Instant::now();
    // The feed follows the fill it starts; the fill gives up after 40 ms with no bytes, so the
    // feed either answers None or a body that ends in an error, long before its 5 s deadline
    // (with the old 30 s wait it would wait the deadline out). It never ends cleanly.
    let ended_in_error = match copies.feed_copy(VIDEO, None, soon()).await {
        None => true,
        Some(feed) => feed
            .body
            .collect::<Vec<_>>()
            .await
            .last()
            .is_some_and(|piece| piece.is_err()),
    };
    assert!(ended_in_error, "a stalled fill never ends cleanly");
    assert!(
        began.elapsed() < StdDuration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    assert!(!copies.is_ready(VIDEO));
}

// ---- The imitation's copy -------------------------------------------------------------------

/// What one open of a scripted stream does.
#[derive(Debug, Clone, Copy)]
enum Open {
    /// The whole stream, each piece after the source's delay.
    Whole,
    /// The shim's busy answer (HTTP 503).
    Busy,
    /// Nothing at all.
    Hang,
    /// Any other refusal.
    Refused,
}

/// A stream whose opens go as its script says, in turn (`Whole` once it runs out), and whose
/// fresh resolve answers `fresh`.
struct Scripted {
    data: Vec<u8>,
    delay: StdDuration,
    script: Mutex<VecDeque<Open>>,
    fresh: Option<Failure>,
    opened: AtomicUsize,
}

impl Scripted {
    fn new(data: Vec<u8>, delay: StdDuration, script: &[Open], fresh: Option<Failure>) -> Self {
        Scripted {
            data,
            delay,
            script: Mutex::new(script.iter().copied().collect()),
            fresh,
            opened: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl PreviewSource for Scripted {
    async fn open_whole(&self, _video_id: &str) -> Result<WholePreview, Failure> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        let next = self.script.lock().pop_front().unwrap_or(Open::Whole);
        match next {
            Open::Busy => return Err(Failure::Busy),
            Open::Refused => return Err(Failure::Other),
            Open::Hang => std::future::pending::<()>().await,
            Open::Whole => {}
        }
        let delay = self.delay;
        let pieces: Vec<std::io::Result<Bytes>> = self
            .data
            .chunks(1000)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        let body = futures::stream::iter(pieces).then(move |piece| async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            piece
        });
        Ok(WholePreview {
            content_type: "audio/mp4".to_string(),
            total: self.data.len() as u64,
            length: scripted_length(),
            body: Box::pin(body),
        })
    }

    async fn fresh_failure(&self, _video_id: &str) -> Option<Failure> {
        self.fresh
    }
}

/// The video length every scripted stream's answer names: its own 465 s, of format 140.
fn scripted_length() -> CopyLength {
    CopyLength {
        seconds: Some(465),
        from: Some(octo_core::soulseek::SecondsFrom::Stream),
        itag: Some("140".into()),
    }
}

fn scripted_copies(dir: &tempfile::TempDir, folder: &str, source: Arc<Scripted>) -> Arc<PreviewCopies> {
    let (clock, _) = clock();
    PreviewCopies::with_cap(dir.path().join(folder), source, clock, || 0, u64::MAX)
}

#[tokio::test]
async fn two_imitations_share_one_fill() {
    let dir = tempfile::tempdir().unwrap();
    let source = Arc::new(Scripted::new(data(5_000), StdDuration::from_millis(5), &[], None));
    let copies = scripted_copies(&dir, "previews", source.clone());
    let (first, second) = tokio::join!(
        copies.imitation_copy(VIDEO, Some(140), "run-a"),
        copies.imitation_copy(VIDEO, Some(140), "run-b"),
    );
    for answer in [&first, &second] {
        let ImitationCopy::Ready {
            path,
            size,
            content_type,
            itag,
            length,
        } = answer
        else {
            panic!("a whole copy: {answer:?}");
        };
        assert_eq!(std::fs::read(path).unwrap(), data(5_000));
        assert_eq!(
            (*size, content_type.as_str(), *itag),
            (5_000, "audio/mp4", Some(140))
        );
        // The copy keeps the video length its stream's answer named.
        assert_eq!(length, &scripted_length(), "{answer:?}");
    }
    assert_eq!(source.opened.load(Ordering::SeqCst), 1, "one fetch for both");
    copies.release(VIDEO, "run-a");
    assert!(copies.is_held(VIDEO), "the other run still holds it");
    copies.release(VIDEO, "run-b");
    assert!(!copies.is_held(VIDEO));
}

#[tokio::test]
async fn a_joined_fill_reports_no_itag() {
    let dir = tempfile::tempdir().unwrap();
    let source = Arc::new(Scripted::new(data(3_000), StdDuration::from_millis(5), &[], None));
    let copies = scripted_copies(&dir, "previews", source.clone());
    // A play's fill names no format: the imitation that joins it reports none.
    assert!(copies.start(VIDEO, None));
    let joined = copies.imitation_copy(VIDEO, Some(140), "run-a").await;
    assert!(
        matches!(joined, ImitationCopy::Ready { itag: None, .. }),
        "{joined:?}"
    );
    // Nor does a copy that is already complete.
    let complete = copies.imitation_copy(VIDEO, Some(140), "run-b").await;
    assert!(
        matches!(complete, ImitationCopy::Ready { itag: None, .. }),
        "{complete:?}"
    );
    // A fill the imitation starts is named by it, and so is one joining that fill.
    const OTHER: &str = "bbbbbbbbbbb";
    let (own, joining) = tokio::join!(
        copies.imitation_copy(OTHER, Some(251), "run-c"),
        copies.imitation_copy(OTHER, None, "run-d"),
    );
    assert!(
        matches!(own, ImitationCopy::Ready { itag: Some(251), .. }),
        "{own:?}"
    );
    assert!(
        matches!(joining, ImitationCopy::Ready { itag: Some(251), .. }),
        "the fill it joined was named: {joining:?}"
    );
    assert_eq!(source.opened.load(Ordering::SeqCst), 2, "one fetch per video");
}

#[tokio::test]
async fn the_imitation_waits_for_octos_own_fills() {
    let dir = tempfile::tempdir().unwrap();
    let source = Arc::new(Scripted::new(
        data(3_000),
        StdDuration::from_millis(20),
        &[],
        None,
    ));
    let copies = scripted_copies(&dir, "previews", source.clone());
    let plays = ["aaaaaaaaaa1", "aaaaaaaaaa2", "aaaaaaaaaa3", "aaaaaaaaaa4"];
    for id in plays {
        assert!(copies.start(id, None));
    }
    for _ in 0..500 {
        if source.opened.load(Ordering::SeqCst) == 4 {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(1)).await;
    }
    assert_eq!(
        source.opened.load(Ordering::SeqCst),
        4,
        "every fill Octo runs at once is taken"
    );
    // The shim's lane is full when the imitation's own fill opens: a 503, then the stream.
    source.script.lock().push_back(Open::Busy);
    let answer = copies.imitation_copy(VIDEO, None, "run").await;
    assert!(
        matches!(answer, ImitationCopy::Ready { size: 3_000, .. }),
        "{answer:?}"
    );
    assert_eq!(
        source.opened.load(Ordering::SeqCst),
        6,
        "it waited for a free fill, then asked again once"
    );
    for id in plays {
        assert!(copies.is_ready(id));
    }
}

#[tokio::test]
async fn the_imitation_releases_its_copy() {
    let dir = tempfile::tempdir().unwrap();
    // Busy, gone and no room hold nothing.
    let busy = Arc::new(Scripted::new(
        data(1_000),
        StdDuration::ZERO,
        &[Open::Busy; 4],
        None,
    ));
    let copies = scripted_copies(&dir, "busy", busy);
    assert_eq!(
        copies.imitation_copy(VIDEO, None, "run").await,
        ImitationCopy::Busy
    );
    assert!(!copies.is_held(VIDEO));
    let gone = Arc::new(Scripted::new(
        data(1_000),
        StdDuration::ZERO,
        &[Open::Refused],
        Some(Failure::Gone),
    ));
    let copies = scripted_copies(&dir, "gone", gone);
    assert_eq!(
        copies.imitation_copy(VIDEO, None, "run").await,
        ImitationCopy::Gone
    );
    assert!(!copies.is_held(VIDEO));
    let roomy = Arc::new(Scripted::new(data(1_000), StdDuration::ZERO, &[], None));
    let copies = scripted_copies(&dir, "room", roomy.clone());
    copies.set_disk_for_tests(1, 2);
    assert_eq!(
        copies.imitation_copy(VIDEO, None, "run").await,
        ImitationCopy::NoRoom
    );
    assert!(!copies.is_held(VIDEO));
    assert_eq!(roomy.opened.load(Ordering::SeqCst), 0, "no fill under the floor");

    // A copy is held under the run's id: nothing drops it until the run lets it go.
    copies.set_disk_for_tests(2, 1);
    let answer = copies.imitation_copy(VIDEO, None, "run").await;
    assert!(matches!(answer, ImitationCopy::Ready { .. }), "{answer:?}");
    assert!(copies.is_held(VIDEO));
    copies.drop_copy(VIDEO);
    assert!(copies.is_ready(VIDEO), "a held copy stays");
    copies.release(VIDEO, "run");
    assert!(!copies.is_held(VIDEO), "the run's hold is back to zero");
    copies.drop_copy(VIDEO);
    assert!(!copies.is_ready(VIDEO));
}

#[tokio::test]
async fn fill_ends_are_classified() {
    let dir = tempfile::tempdir().unwrap();
    // The shim's busy answer is Octo's own crowding: asked again at once three times, then busy.
    let source = Arc::new(Scripted::new(
        data(1_000),
        StdDuration::ZERO,
        &[Open::Busy; 4],
        None,
    ));
    let copies = scripted_copies(&dir, "busy", source.clone());
    assert_eq!(
        copies.imitation_copy(VIDEO, None, "run").await,
        ImitationCopy::Busy
    );
    assert_eq!(source.opened.load(Ordering::SeqCst), 4);
    // Three busy answers, then the stream: a copy.
    let source = Arc::new(Scripted::new(
        data(1_000),
        StdDuration::ZERO,
        &[Open::Busy; 3],
        None,
    ));
    let copies = scripted_copies(&dir, "busy-then-whole", source.clone());
    let answer = copies.imitation_copy(VIDEO, None, "run").await;
    assert!(matches!(answer, ImitationCopy::Ready { .. }), "{answer:?}");
    assert_eq!(source.opened.load(Ordering::SeqCst), 4);
    // An open that sends nothing within the open wait is crowding too.
    let source = Arc::new(Scripted::new(
        data(1_000),
        StdDuration::ZERO,
        &[Open::Hang; 4],
        None,
    ));
    let copies = scripted_copies(&dir, "silent", source.clone());
    copies.set_open_wait(StdDuration::from_millis(20));
    let began = StdInstant::now();
    assert_eq!(
        copies.imitation_copy(VIDEO, None, "run").await,
        ImitationCopy::Busy
    );
    assert_eq!(source.opened.load(Ordering::SeqCst), 4);
    assert!(
        began.elapsed() < StdDuration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    // Any other end (the shim's 410, 403, 404 or 502) is told by one fresh resolve, never retried.
    for (n, (fresh, told)) in [
        (Some(Failure::Gone), ImitationCopy::Gone),
        (Some(Failure::Refused), ImitationCopy::Gone),
        (Some(Failure::Busy), ImitationCopy::Busy),
        (None, ImitationCopy::Busy),
    ]
    .into_iter()
    .enumerate()
    {
        let source = Arc::new(Scripted::new(
            data(1_000),
            StdDuration::ZERO,
            &[Open::Refused],
            fresh,
        ));
        let copies = scripted_copies(&dir, &format!("told-{n}"), source.clone());
        assert_eq!(copies.imitation_copy(VIDEO, None, "run").await, told, "{fresh:?}");
        assert_eq!(source.opened.load(Ordering::SeqCst), 1, "{fresh:?}");
    }
    // `wait_complete` answers how the fill ended, once it ended.
    let source = Arc::new(Scripted::new(
        data(1_000),
        StdDuration::from_millis(5),
        &[Open::Refused, Open::Busy],
        None,
    ));
    let copies = scripted_copies(&dir, "ends", source);
    assert!(copies.start(VIDEO, None));
    assert_eq!(copies.wait_complete(VIDEO).await, Err(Some(FillEnd::Gone)));
    assert!(copies.start(VIDEO, None));
    assert_eq!(copies.wait_complete(VIDEO).await, Err(Some(FillEnd::ShimBusy)));
    assert!(copies.start(VIDEO, Some(999)));
    assert_eq!(
        copies.wait_complete(VIDEO).await,
        Err(Some(FillEnd::SizeMismatch))
    );
    assert!(copies.start(VIDEO, None));
    let path = copies
        .wait_complete(VIDEO)
        .await
        .expect("the copy once its fill ended");
    assert_eq!(std::fs::read(path).unwrap(), data(1_000));
    assert_eq!(
        copies.wait_complete("bbbbbbbbbbb").await,
        Err(None),
        "no fill and no copy"
    );
}

#[test]
fn flac_build_locks_nobody_holds_are_let_go_past_256() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (clock, _) = clock();
    let copies = copies(&dir, Arc::new(FakeSource::new(data(10))), clock, 1 << 30);
    let held = copies.flac_build_lock("held0000000");
    for i in 0..300 {
        drop(copies.flac_build_lock(&format!("vid{i:08}")));
    }

    assert!(copies.flac_builds_len() <= 257, "{}", copies.flac_builds_len());
    let again = copies.flac_build_lock("held0000000");
    assert!(Arc::ptr_eq(&held, &again), "a held lock is never let go");
}

struct SeededFakeSource(FakeSource);

#[async_trait]
impl PreviewSource for SeededFakeSource {
    fn accepts_seeded_stream(&self) -> bool {
        true
    }

    async fn open_whole(&self, video_id: &str) -> Result<WholePreview, Failure> {
        self.0.open_whole(video_id).await
    }
}

#[tokio::test]
async fn feed_copy_with_seeded_stream_builds_copy_without_reopening_source() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, _) = clock();
    let preview = data(4_000);
    let source = Arc::new(SeededFakeSource(FakeSource::new(preview.clone())));
    let copies = PreviewCopies::with_cap(dir.path().join("previews"), source.clone(), clock, || 0, u64::MAX);
    let pieces: Vec<std::io::Result<Bytes>> = preview
        .chunks(1_000)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect();
    let seeded = WholePreview {
        content_type: "audio/mp4".to_string(),
        total: preview.len() as u64,
        length: CopyLength::default(),
        body: Box::pin(futures::stream::iter(pieces)),
    };

    let feed = copies
        .feed_copy_with(VIDEO, Some(preview.len() as u64), soon(), Some(seeded))
        .await
        .expect("seeded feed");
    assert_eq!(feed.total, preview.len() as u64);
    assert_eq!(feed.content_type, "audio/mp4");
    let got: Vec<u8> = feed.body.map(|piece| piece.unwrap().to_vec()).concat().await;
    assert_eq!(got, preview);
    drop(feed.hold);

    wait_ready(&copies, VIDEO).await;
    assert_eq!(
        source.0.opens.load(Ordering::SeqCst),
        0,
        "seeded stream must populate the copy without opening a duplicate upstream stream"
    );
}
