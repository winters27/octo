//! The YouTube download format: which of a video's streams each format asks for, that Opus and
//! M4A keep YouTube's audio packets byte for byte while MP3 encodes them, a heard copy turned into
//! the format, and the tags, cover and lyrics written into each container. The streams are real
//! WebM Opus and MP4 AAC made by ffmpeg, so these fail, rather than skip, without it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use octo_core::models::domain::Song;
use octo_core::settings::YouTubeDownloadFormat;
use octo_media::tags::{GenreWrite, TagFile, embed_cover, front_cover, write_song};

use super::*;
use crate::services::common::acquisition_tracker::{
    AcquisitionSnapshot, AcquisitionState, AcquisitionTracker,
};
use crate::services::prefetch::preview_copies::write_whole_counted;
use crate::services::prefetch::preview_copies::{PreviewSource, WholePreview};
use crate::services::you_tube::you_tube_resolver::Failure;
use octo_core::common::Clock;

/// The stall limit of a fetch that never stalls: only a hang reaches it.
const STALL: Duration = Duration::from_secs(60);

/// A shim's fresh `/stream` by format: each served format's bytes and content type, or the
/// failure it answers with. A format not listed is gone.
#[derive(Default)]
struct FakeShim {
    streams: HashMap<u32, (Vec<u8>, &'static str)>,
    failures: HashMap<u32, Failure>,
}

#[async_trait]
impl PreviewSource for FakeShim {
    async fn open_whole(&self, _video_id: &str) -> Result<WholePreview, Failure> {
        Err(Failure::Other)
    }

    async fn open_heard(&self, _video_id: &str, itag: Option<u32>) -> Result<WholePreview, Failure> {
        let itag = itag.expect("a download always names its format");
        if let Some(failure) = self.failures.get(&itag) {
            return Err(*failure);
        }
        let (data, content_type) = self.streams.get(&itag).cloned().ok_or(Failure::Gone)?;
        let pieces: Vec<std::io::Result<Bytes>> =
            data.chunks(4096).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
        Ok(WholePreview {
            content_type: content_type.to_string(),
            total: data.len() as u64,
            length: Default::default(),
            body: Box::pin(futures::stream::iter(pieces)),
        })
    }
}

fn ffmpeg(args: &[&str], out: &Path) {
    let made = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y"])
        .args(args)
        .arg(out)
        .status()
        .expect("ffmpeg runs: YouTube downloads need it");
    assert!(made.success(), "ffmpeg made {}", out.display());
}

/// Three seconds of tone as YouTube serves it: Opus in WebM (251) and AAC in MP4 (140).
fn streams(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    let tone = |codec: &[&'static str]| -> Vec<&'static str> {
        let mut args = vec!["-f", "lavfi", "-i", "sine=frequency=440:duration=3"];
        args.extend_from_slice(codec);
        args
    };
    let webm = dir.join("251.webm");
    ffmpeg(&tone(&["-c:a", "libopus", "-b:a", "128k", "-f", "webm"]), &webm);
    let mp4 = dir.join("140.mp4");
    ffmpeg(&tone(&["-c:a", "aac", "-b:a", "128k", "-f", "mp4"]), &mp4);
    (
        std::fs::read(webm).expect("the webm"),
        std::fs::read(mp4).expect("the mp4"),
    )
}

fn shim(dir: &Path) -> FakeShim {
    let (webm, mp4) = streams(dir);
    FakeShim {
        streams: HashMap::from([(OPUS_ITAG, (webm, "audio/webm")), (AAC_ITAG, (mp4, "audio/mp4"))]),
        failures: HashMap::new(),
    }
}

/// Every audio packet of a file, as ffmpeg reads them without decoding.
fn packets(file: &Path) -> Vec<u8> {
    let out = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(file)
        .args(["-map", "0:a:0", "-c", "copy", "-f", "data", "-"])
        .output()
        .expect("ffmpeg runs");
    assert!(out.status.success(), "{}", file.display());
    out.stdout
}

/// The first audio stream's codec and the container, as ffprobe names them.
fn probe(file: &Path) -> (String, String) {
    let read = |entry: &str| {
        let out = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "a:0", "-show_entries", entry])
            .args(["-of", "default=noprint_wrappers=1:nokey=1"])
            .arg(file)
            .output()
            .expect("ffprobe runs");
        assert!(out.status.success(), "{}", file.display());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    (read("stream=codec_name"), read("format=format_name"))
}

/// The bytes the shim serves for a format, written to a file of their own in `dir`.
fn stream_bytes(dir: &Path, shim: &FakeShim, itag: u32) -> PathBuf {
    let path = dir.join(format!("{itag}-{}.served", uuid::Uuid::new_v4().simple()));
    std::fs::write(&path, &shim.streams[&itag].0).expect("written");
    path
}

#[test]
fn each_format_asks_for_its_own_stream_first_and_only_mp3_encodes() {
    use YouTubeDownloadFormat::*;
    assert_eq!(streams_for(Opus), [OPUS_ITAG, AAC_ITAG]);
    assert_eq!(streams_for(M4a), [AAC_ITAG, OPUS_ITAG]);
    assert_eq!(streams_for(Mp3), [OPUS_ITAG, AAC_ITAG]);
    assert_eq!(landing(Opus), Landing::Keep);
    assert_eq!(landing(M4a), Landing::Keep);
    assert_eq!(landing(Mp3), Landing::EncodeMp3);
    assert_eq!(YouTubeDownloadFormat::default(), Opus);
    assert!(is_itags_type(OPUS_ITAG, "audio/webm"));
    assert!(!is_itags_type(OPUS_ITAG, "audio/mp4"));
    assert!(is_itags_type(AAC_ITAG, "audio/mp4"));
    assert!(!is_itags_type(AAC_ITAG, "audio/webm"));
    assert!(fits(Opus, "/m/a.opus") && !fits(Opus, "/m/a.m4a"));
    assert!(fits(M4a, "/m/a.M4A") && fits(Mp3, "/m/a.mp3"));
    assert_eq!(label_of("/m/a.opus"), "Opus");
    assert_eq!(label_of("/m/a.m4a"), "M4A");
}

#[tokio::test]
async fn opus_and_m4a_keep_youtubes_audio_packets_and_mp3_encodes_them() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let shim = shim(dir.path());
    let folder = dir.path().join("incoming").to_string_lossy().into_owned();
    let webm = packets(&stream_bytes(dir.path(), &shim, OPUS_ITAG));
    let mp4 = packets(&stream_bytes(dir.path(), &shim, AAC_ITAG));

    let YouTubeAudio::Saved(opus) = fetch(&shim, "vid", YouTubeDownloadFormat::Opus, &folder, STALL).await
    else {
        panic!("an Opus file");
    };
    assert!(opus.ends_with(".opus"), "{opus}");
    assert_eq!(probe(Path::new(&opus)), ("opus".into(), "ogg".into()));
    assert_eq!(packets(Path::new(&opus)), webm, "Opus is never re-encoded");

    let YouTubeAudio::Saved(m4a) = fetch(&shim, "vid", YouTubeDownloadFormat::M4a, &folder, STALL).await
    else {
        panic!("an M4A file");
    };
    assert!(m4a.ends_with(".m4a"), "{m4a}");
    assert_eq!(probe(Path::new(&m4a)).0, "aac");
    assert_eq!(packets(Path::new(&m4a)), mp4, "AAC is never re-encoded");

    let YouTubeAudio::Saved(mp3) = fetch(&shim, "vid", YouTubeDownloadFormat::Mp3, &folder, STALL).await
    else {
        panic!("an MP3 file");
    };
    assert!(mp3.ends_with(".mp3"), "{mp3}");
    assert_eq!(probe(Path::new(&mp3)), ("mp3".into(), "mp3".into()));

    let left: Vec<String> = std::fs::read_dir(&folder)
        .expect("the folder")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".stream"))
        .collect();
    assert!(left.is_empty(), "no fetched stream is left behind: {left:?}");
}

/// A shim that answers only after another download beside this one was placed and tidied up the
/// empty folders it left.
struct ShimBesideAPlacement {
    shim: FakeShim,
    music: String,
    incoming: String,
    passes: Option<PassSet>,
}

#[async_trait]
impl PreviewSource for ShimBesideAPlacement {
    async fn open_whole(&self, video_id: &str) -> Result<WholePreview, Failure> {
        self.shim.open_whole(video_id).await
    }

    async fn open_heard(&self, video_id: &str, itag: Option<u32>) -> Result<WholePreview, Failure> {
        match &self.passes {
            Some(passes) => BaseDownloadService::try_remove_empty_parents_with_access(
                passes,
                Some(&self.incoming),
                &self.music,
            ),
            None => BaseDownloadService::try_remove_empty_parents(Some(&self.incoming), &self.music),
        }
        self.shim.open_heard(video_id, itag).await
    }
}

/// Downloads run side by side: one placed while another waits for YouTube's answer tidies up its
/// own folders, and the waiting one still lands in the incoming folder they share.
#[tokio::test]
async fn a_download_placed_while_youtube_answers_leaves_the_other_its_folder() {
    use crate::services::gate::check::{GateCancel, PointOneOutcome, TargetSet};
    use crate::services::gate::test_kit::TestGate;

    let streams_dir = tempfile::tempdir().expect("a temp dir");
    let pool = tempfile::tempdir().expect("a pool");
    for gated in [true, false] {
        let music = tempfile::tempdir().expect("a music folder");
        let test_gate = gated.then(|| TestGate::new(music.path(), pool.path()));
        let passes = match &test_gate {
            Some(test_gate) => {
                let mut unlocked = test_gate.mint_unlocked();
                match test_gate
                    .gate
                    .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
                    .await
                {
                    PointOneOutcome::Pass(pass) => Some(pass.into_passes()),
                    other => panic!("expected pass, got {other:?}"),
                }
            }
            None => None,
        };
        let root = music.path().to_string_lossy().into_owned();
        let incoming = combine(&root, INCOMING_FOLDER_NAME);
        let source = ShimBesideAPlacement {
            shim: shim(streams_dir.path()),
            music: root,
            incoming: incoming.clone(),
            passes: passes.as_ref().map(PassSet::for_child),
        };

        let saved = fetch_with_pass(
            &source,
            "vid",
            YouTubeDownloadFormat::Opus,
            &incoming,
            STALL,
            passes.as_ref(),
            &mut |_, _| {},
        )
        .await;

        let Ok(YouTubeAudio::Saved(path)) = saved else {
            panic!("gated {gated}: the download landed: {saved:?}");
        };
        assert!(Path::new(&path).is_file(), "gated {gated}: {path}");
    }
}

#[tokio::test]
async fn a_format_youtube_lacks_falls_to_the_other_stream_kept_as_it_comes() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let folder = dir.path().join("incoming").to_string_lossy().into_owned();
    let mut no_opus = shim(dir.path());
    no_opus.streams.remove(&OPUS_ITAG);
    let saved = fetch(&no_opus, "vid", YouTubeDownloadFormat::Opus, &folder, STALL).await;
    let YouTubeAudio::Saved(path) = saved else {
        panic!("YouTube's AAC instead: {saved:?}");
    };
    assert!(path.ends_with(".m4a"), "{path}");

    // A stream of another type than its format is not that format.
    let mut mislabeled = shim(dir.path());
    let mp4 = mislabeled.streams[&AAC_ITAG].clone();
    mislabeled.streams.insert(OPUS_ITAG, mp4);
    let YouTubeAudio::Saved(path) =
        fetch(&mislabeled, "vid", YouTubeDownloadFormat::Opus, &folder, STALL).await
    else {
        panic!("the AAC stream");
    };
    assert!(path.ends_with(".m4a"), "{path}");

    let gone = FakeShim::default();
    assert_eq!(
        fetch(&gone, "vid", YouTubeDownloadFormat::Opus, &folder, STALL).await,
        YouTubeAudio::Gone
    );
    let refused = FakeShim {
        failures: HashMap::from([(OPUS_ITAG, Failure::Refused)]),
        ..shim(dir.path())
    };
    assert_eq!(
        fetch(&refused, "vid", YouTubeDownloadFormat::Opus, &folder, STALL).await,
        YouTubeAudio::Gone
    );
    for failure in [Failure::Busy, Failure::Other, Failure::Unreachable] {
        let not_now = FakeShim {
            failures: HashMap::from([(OPUS_ITAG, failure)]),
            ..shim(dir.path())
        };
        assert_eq!(
            fetch(&not_now, "vid", YouTubeDownloadFormat::Opus, &folder, STALL).await,
            YouTubeAudio::NotNow,
            "{failure:?} leaves the shim's own download"
        );
    }
}

/// A heard AAC copy: kept as it is for M4A, swapped for the same video's Opus stream for Opus,
/// encoded for MP3, and kept as it is when the Opus stream cannot be had.
#[tokio::test]
async fn a_heard_copy_lands_in_the_format_and_stays_when_the_format_cannot_be_had() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let shim = shim(dir.path());
    let folder = dir.path().join("incoming").to_string_lossy().into_owned();
    let heard_copy = || {
        let copy = stream_bytes(dir.path(), &shim, AAC_ITAG);
        let out = dir
            .path()
            .join(format!("heard-{}.m4a", uuid::Uuid::new_v4().simple()));
        ffmpeg(
            &[
                "-i",
                &copy.to_string_lossy(),
                "-vn",
                "-map",
                "0:a:0",
                "-c:a",
                "copy",
            ],
            &out,
        );
        out.to_string_lossy().into_owned()
    };

    let heard = heard_copy();
    let kept = heard_in_format(&shim, &heard, "vid", YouTubeDownloadFormat::M4a, &folder, STALL).await;
    assert_eq!(kept, heard, "an M4A heard copy already is the format");

    let heard = heard_copy();
    let opus = heard_in_format(&shim, &heard, "vid", YouTubeDownloadFormat::Opus, &folder, STALL).await;
    assert!(opus.ends_with(".opus"), "{opus}");
    assert_eq!(
        packets(Path::new(&opus)),
        packets(&stream_bytes(dir.path(), &shim, OPUS_ITAG))
    );
    assert!(
        !Path::new(&heard).exists(),
        "the heard copy it stands for is removed"
    );

    let heard = heard_copy();
    let mp3 = heard_in_format(&shim, &heard, "vid", YouTubeDownloadFormat::Mp3, &folder, STALL).await;
    assert_eq!(probe(Path::new(&mp3)).0, "mp3");

    let heard = heard_copy();
    let busy = FakeShim {
        failures: HashMap::from([(OPUS_ITAG, Failure::Busy)]),
        ..shim_with_aac(dir.path())
    };
    let kept = heard_in_format(&busy, &heard, "vid", YouTubeDownloadFormat::Opus, &folder, STALL).await;
    assert_eq!(kept, heard, "the heard copy stays when no Opus can be had now");
    assert!(Path::new(&kept).is_file());
}

fn shim_with_aac(dir: &Path) -> FakeShim {
    let mut shim = shim(dir);
    shim.streams.remove(&OPUS_ITAG);
    shim
}

/// The download's tag body, cover and lyrics written into each container a YouTube download
/// lands as, and read back: a Vorbis comment with a METADATA_BLOCK_PICTURE in the `.opus`, an
/// iTunes item list in the `.m4a`, ID3v2 in the `.mp3`. Tagging never touches the audio packets.
#[tokio::test]
async fn tags_cover_and_lyrics_are_written_into_every_youtube_format() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let shim = shim(dir.path());
    let folder = dir.path().join("incoming").to_string_lossy().into_owned();
    let cover_path = dir.path().join("cover.jpg");
    ffmpeg(
        &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
        &cover_path,
    );
    let cover = std::fs::read(&cover_path).expect("the cover");
    let song = Song {
        title: "Hanuman Chalisa (Lo-fi)".into(),
        artist: "Shankar Mahadevan".into(),
        artists: vec!["Shankar Mahadevan".into()],
        album: "Chalisa".into(),
        album_artist: Some("Shankar Mahadevan".into()),
        track: Some(1),
        year: Some(2024),
        ..Default::default()
    };
    let lyrics = "[00:01.00]श्री गुरु चरन सरोज रज\n[00:02.50]second line";
    for format in [
        YouTubeDownloadFormat::Opus,
        YouTubeDownloadFormat::M4a,
        YouTubeDownloadFormat::Mp3,
    ] {
        let YouTubeAudio::Saved(path) = fetch(&shim, "vid", format, &folder, STALL).await else {
            panic!("{format:?} saved");
        };
        let before = packets(Path::new(&path));
        let mut file = TagFile::open(&path).unwrap_or_else(|e| panic!("{path} opens: {e}"));
        write_song(
            &mut file,
            &song,
            &GenreWrite::Write(vec!["Devotional".into()]),
            false,
        );
        embed_cover(&mut file, cover.clone(), "image/jpeg");
        file.set_lyrics(Some(lyrics));
        file.save_fixture()
            .unwrap_or_else(|e| panic!("{path} saves: {e}"));

        let read = TagFile::open(&path).expect("reopens");
        assert_eq!(
            read.title().as_deref(),
            Some("Hanuman Chalisa (Lo-fi)"),
            "{format:?}"
        );
        assert_eq!(
            read.performers(),
            vec!["Shankar Mahadevan".to_string()],
            "{format:?}"
        );
        assert_eq!(read.album().as_deref(), Some("Chalisa"), "{format:?}");
        assert_eq!(read.lyrics().as_deref(), Some(lyrics), "{format:?}");
        let picture = front_cover(&read).unwrap_or_else(|| panic!("{format:?} has its cover"));
        assert_eq!(picture.data, cover, "{format:?}");
        assert_eq!(picture.mime_type, "image/jpeg", "{format:?}");
        assert_eq!(
            packets(Path::new(&path)),
            before,
            "{format:?}: tags leave the audio as it is"
        );
        if format == YouTubeDownloadFormat::Opus {
            let bytes = std::fs::read(&path).expect("the file");
            assert!(
                bytes
                    .windows(b"METADATA_BLOCK_PICTURE=".len())
                    .any(|w| w.eq_ignore_ascii_case(b"METADATA_BLOCK_PICTURE=")),
                "the Opus cover is a METADATA_BLOCK_PICTURE"
            );
        }
    }
}

#[test]
fn a_byte_count_is_reported_first_then_once_per_interval_and_always_at_the_end() {
    let mut throttle = ByteThrottle::new(Duration::from_millis(250));
    let t0 = std::time::Instant::now();
    assert!(throttle.due(t0, 10, 1000), "the first count is reported");
    assert!(!throttle.due(t0 + Duration::from_millis(100), 100, 1000));
    assert!(!throttle.due(t0 + Duration::from_millis(249), 200, 1000));
    assert!(throttle.due(t0 + Duration::from_millis(250), 300, 1000));
    assert!(!throttle.due(t0 + Duration::from_millis(300), 400, 1000));
    assert!(
        throttle.due(t0 + Duration::from_millis(310), 1000, 1000),
        "the last count is never held back"
    );
}

#[test]
fn a_fast_download_reports_its_first_and_last_count_only() {
    let seen = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let sink = seen.clone();
    let mut count = throttled(Duration::from_secs(3600), move |done, total| {
        sink.lock().push((done, total))
    });
    for done in (100..=1000).step_by(100) {
        count(done, 1000);
    }
    assert_eq!(*seen.lock(), vec![(100, 1000), (1000, 1000)]);
}

#[tokio::test]
async fn write_whole_counted_tells_the_bytes_written_after_every_chunk() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let part = dir.path().join("x.stream");
    let _allow = crate::services::gate::UNROOTED.allow(&part);
    let pieces: Vec<std::io::Result<Bytes>> = vec![
        Ok(Bytes::from_static(&[1; 400])),
        Ok(Bytes::from_static(&[2; 400])),
        Ok(Bytes::from_static(&[3; 200])),
    ];
    let whole = WholePreview {
        content_type: "audio/webm".to_string(),
        total: 1000,
        length: Default::default(),
        body: Box::pin(futures::stream::iter(pieces)),
    };
    let mut seen: Vec<(u64, u64)> = Vec::new();
    let done = write_whole_counted(whole, &part, STALL, &mut |written, total| {
        seen.push((written, total))
    })
    .await;
    assert_eq!(done, Some((1000, "audio/webm".to_string())));
    assert_eq!(seen, vec![(400, 1000), (800, 1000), (1000, 1000)]);
}

#[tokio::test]
async fn a_counted_fetch_reports_up_to_the_whole_stream() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let shim = shim(dir.path());
    let folder = dir.path().join("incoming").to_string_lossy().into_owned();
    let total = shim.streams[&OPUS_ITAG].0.len() as u64;
    let mut last = (0u64, 0u64);
    let saved = fetch_counted(
        &shim,
        "vid",
        YouTubeDownloadFormat::Opus,
        &folder,
        STALL,
        &mut |done, of| last = (done, of),
    )
    .await;
    assert!(matches!(saved, YouTubeAudio::Saved(_)), "{saved:?}");
    assert_eq!(last, (total, total));
}

/// A real tracker with one row alice asked for.
fn tracker_with_row(id: &str) -> std::sync::Arc<AcquisitionTracker> {
    let tracker = std::sync::Arc::new(AcquisitionTracker::new(None, Clock::system()));
    tracker.begin("soulseek", id, Some(id), Some("alice"), None, None, None);
    tracker
}

fn alices_row(tracker: &AcquisitionTracker) -> AcquisitionSnapshot {
    let rows = tracker.for_user("alice");
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows.into_iter().next().expect("one row")
}

#[test]
fn a_kept_stream_reports_its_bytes_to_the_row() {
    let tracker = tracker_with_row("song");
    let report = FetchReport {
        provider: "soulseek",
        key: "song",
        landing: Landing::Keep,
    };
    report.bytes(&tracker, 250, 1000);
    let row = alices_row(&tracker);
    assert_eq!(row.state, AcquisitionState::Downloading);
    assert_eq!(
        (row.bytes_done, row.bytes_total, row.progress),
        (Some(250), Some(1000), Some(0.25))
    );
    report.bytes(&tracker, 1000, 1000);
    assert_eq!(alices_row(&tracker).progress, Some(1.0));
}

/// The MP3 encode prints nothing after the stream is in, so the ring stops short of full and
/// Checking takes over after it.
#[test]
fn a_stream_encoded_to_mp3_after_never_reads_full() {
    assert_eq!(
        byte_report(Landing::EncodeMp3, 500, 1000),
        (None, Some(1000), Some(47.5))
    );
    let tracker = tracker_with_row("song");
    let report = FetchReport {
        provider: "soulseek",
        key: "song",
        landing: Landing::EncodeMp3,
    };
    report.bytes(&tracker, 1000, 1000);
    let row = alices_row(&tracker);
    assert_eq!(row.progress, Some(MP3_FILL_CAP));
    assert_eq!((row.bytes_done, row.bytes_total), (None, Some(1000)));
    report.fraction(&tracker, 1.0);
    assert_eq!(alices_row(&tracker).progress, Some(MP3_FILL_CAP));
}

#[test]
fn the_shims_fraction_reaches_the_row_and_zero_reads_as_no_figure() {
    let tracker = tracker_with_row("song");
    let report = FetchReport {
        provider: "soulseek",
        key: "song",
        landing: Landing::Keep,
    };
    report.fraction(&tracker, 0.0);
    assert_eq!(alices_row(&tracker).progress, None);
    report.fraction(&tracker, 0.5);
    assert_eq!(alices_row(&tracker).progress, Some(0.5));
}

/// A heard path that kept nothing hands the row back to the search: its figure goes with it.
#[test]
fn back_to_searching_drops_the_last_fetchs_figure() {
    let tracker = tracker_with_row("song");
    let report = FetchReport {
        provider: "soulseek",
        key: "song",
        landing: Landing::Keep,
    };
    report.bytes(&tracker, 600, 1000);
    tracker.stage(
        "soulseek",
        "song",
        AcquisitionState::Searching,
        Some("YouTube"),
        None,
    );
    let row = alices_row(&tracker);
    assert_eq!(row.state, AcquisitionState::Searching);
    assert_eq!((row.bytes_done, row.progress), (None, None));
}
