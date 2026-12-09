//! Each class of library file reader holds the file's shared lock while it reads, and a tier 4
//! write waits for it: tag reads by path and by handle, the tag helpers, whole-file copies, child
//! processes, the heard-master decodes and served files.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use axum::body::Bytes;
use octo_core::settings::AppSettings;
use octo_core::tagging::FileFactsReader;
use tokio_util::sync::CancellationToken;

use super::file_lock::{FileKey, StreamWait, file_locks, streams};
use super::library_read::{
    LockedFacts, hold_paths, open_tags, open_tags_handle, read_album_tags, read_file_facts,
    read_identity_tags, read_kept_identity, read_kept_identity_handle, read_lyrics_tags, while_child_reads,
    with_file_lock,
};
use super::reader_lock_tests::{Stop, a_tier_four_write_waits};
use crate::app::AppState;
use crate::controllers::subsonic::caller_checks::SubsonicCall;
use crate::controllers::subsonic::media::serve_file;
use crate::services::fingerprint::heard_master_check::{DecodeRun, Decoder, run_measured};
use crate::services::library_server::lyrics;

fn key_of(path: &Path) -> FileKey {
    FileKey::of_path(path, &std::fs::metadata(path).expect("the file"))
}

/// A real MP3 (twenty silent MPEG-1 Layer III frames) the tag reader opens.
fn song(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let mut bytes = vec![0u8; 417 * 20];
    for frame in bytes.chunks_mut(417) {
        frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(&path, bytes).expect("written");
    path
}

/// A tier 4 write of `key` on a blocking thread, as 7.17 runs it, with `limit` to wait.
fn tier_four(key: FileKey, limit: Duration) -> tokio::task::JoinHandle<Result<(), StreamWait>> {
    tokio::task::spawn_blocking(move || {
        file_locks()
            .exclusive_when_idle(&streams(), key.dev, key.ino, limit, &CancellationToken::new())
            .map(drop)
    })
}

/// Stops `read` on a blocking thread while it holds the shared side of `path`, checks a tier 4
/// write waits for it, then lets both go.
async fn a_write_waits_for(path: &Path, read: impl FnOnce() + Send + 'static) {
    let stop = Stop::on(key_of(path));
    let reader = tokio::task::spawn_blocking(read);
    stop.reader_holds(&reader).await;
    let writer = a_tier_four_write_waits(&stop).await;
    stop.release();
    reader.await.expect("the read ends");
    writer.await.expect("the write ends");
}

type Reader = Box<dyn FnOnce(PathBuf) + Send>;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_locked_reader_holds_the_file_and_a_tier_four_write_waits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let readers: Vec<(&str, Reader)> = vec![
        (
            "open_tags",
            Box::new(|path| {
                let _ = open_tags(&path);
            }),
        ),
        (
            "open_tags_handle",
            Box::new(|path| {
                let mut handle = std::fs::File::open(&path).expect("opened");
                let _ = open_tags_handle(&path, &mut handle);
            }),
        ),
        (
            "read_kept_identity",
            Box::new(|path| {
                let _ = read_kept_identity(&path, None);
            }),
        ),
        (
            "read_kept_identity_handle",
            Box::new(|path| {
                let mut handle = std::fs::File::open(&path).expect("opened");
                let _ = read_kept_identity_handle(&path, &mut handle, None);
            }),
        ),
        (
            "read_file_facts",
            Box::new(|path| {
                let _ = read_file_facts(&path.to_string_lossy(), true);
            }),
        ),
        (
            "read_album_tags",
            Box::new(|path| {
                let _ = read_album_tags(&path);
            }),
        ),
        (
            "read_identity_tags",
            Box::new(|path| {
                let _ = read_identity_tags(&path);
            }),
        ),
        (
            "read_lyrics_tags",
            Box::new(|path| {
                let _ = read_lyrics_tags(&path);
            }),
        ),
        (
            "LockedFacts::read_facts",
            Box::new(|path| {
                let _ = LockedFacts.read_facts(&path.to_string_lossy(), true);
            }),
        ),
        (
            "LockedFacts::would_take_off",
            Box::new(|path| {
                let _ = LockedFacts.would_take_off(&path.to_string_lossy(), "Album");
            }),
        ),
        (
            "with_file_lock (a whole-file copy)",
            Box::new(|path| {
                let copy = path.with_extension("copy");
                let _ = with_file_lock(&path, || std::fs::copy(&path, &copy));
            }),
        ),
    ];
    for (index, (name, read)) in readers.into_iter().enumerate() {
        eprintln!("reader: {name}");
        let path = song(dir.path(), &format!("{index}.mp3"));
        let reading = path.clone();
        a_write_waits_for(&path, move || read(reading)).await;
    }
}

/// A tag read called on an async worker (not the blocking pool) still holds the file; the wait
/// runs in `block_in_place`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tag_read_on_an_async_worker_holds_the_file_and_a_tier_four_write_waits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = song(dir.path(), "worker.mp3");
    let stop = Stop::on(key_of(&path));
    let reading = path.clone();
    let reader = tokio::spawn(async move { open_tags(&reading).is_ok() });
    stop.reader_holds(&reader).await;
    let writer = a_tier_four_write_waits(&stop).await;
    stop.release();
    let _ = reader.await.expect("the read ends");
    writer.await.expect("the write ends");
}

/// `tag_lyrics` takes the file's lock once. A second take would queue behind the waiting write,
/// which waits on the first take: the reader would be counted waiting and never finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tag_lyrics_takes_the_lock_once_so_a_waiting_write_never_traps_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = song(dir.path(), "words.mp3");
    let key = key_of(&path);
    let stop = Stop::on(key);
    let reading = path.clone();
    let reader = tokio::task::spawn_blocking(move || lyrics::tag_lyrics(&reading));
    stop.reader_holds(&reader).await;
    let writer = a_tier_four_write_waits(&stop).await;
    stop.release();
    while !reader.is_finished() {
        assert_eq!(
            file_locks().readers_waiting(key),
            0,
            "tag_lyrics took the file's lock a second time behind a waiting write"
        );
        tokio::task::yield_now().await;
    }
    let _ = reader.await.expect("the read ends");
    writer.await.expect("the write ends");
}

/// One path given twice is held once, on every system.
#[test]
fn hold_paths_holds_a_path_given_twice_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = song(dir.path(), "first.mp3");
    let second = song(dir.path(), "second.mp3");
    let held = hold_paths(&[first.as_path(), second.as_path(), first.as_path()]);
    assert_eq!(held.len(), 2, "one guard per file, not per mention");
    assert!(file_locks().try_exclusive(key_of(&first)).is_none());
    assert!(file_locks().try_exclusive(key_of(&second)).is_none());
    drop(held);
    assert!(file_locks().try_exclusive(key_of(&first)).is_some());
}

/// One file under two names is held once. Unix only: elsewhere the key is a hash of the canonical
/// path, and a hard link has a path of its own.
#[cfg(unix)]
#[test]
fn hold_paths_holds_each_file_once_even_under_two_names() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = song(dir.path(), "first.mp3");
    let other_name = dir.path().join("first again.mp3");
    std::fs::hard_link(&first, &other_name).expect("linked");
    let second = song(dir.path(), "second.mp3");
    let held = hold_paths(&[first.as_path(), other_name.as_path(), second.as_path()]);
    assert_eq!(held.len(), 2, "one guard per file, not per name");
    assert!(file_locks().try_exclusive(key_of(&first)).is_none());
    assert!(file_locks().try_exclusive(key_of(&second)).is_none());
    drop(held);
    assert!(file_locks().try_exclusive(key_of(&first)).is_some());
}

/// A decoder that records, at each open, whether a write could take the file, and decodes nothing.
struct Watching(Mutex<Vec<bool>>);

impl Decoder for Watching {
    fn open(&self, path: &Path) -> std::io::Result<DecodeRun> {
        let writable = file_locks().try_exclusive(key_of(path)).is_some();
        self.0.lock().expect("the record").push(writable);
        Ok(DecodeRun {
            output: Box::new(std::io::empty()),
            stop: Box::new(|| {}),
            wait: Box::new(|| true),
        })
    }
}

#[test]
fn the_heard_master_check_holds_its_files_while_the_decoder_reads_them() {
    let dir = tempfile::tempdir().expect("tempdir");
    let heard = song(dir.path(), "heard.mp3");
    let file = song(dir.path(), "file.mp3");
    let decoder = Watching(Mutex::new(Vec::new()));
    let _ = run_measured(&decoder, &heard, &file, Duration::from_secs(5));
    let opens = decoder.0.lock().expect("the record").clone();
    assert!(!opens.is_empty(), "the check opened a file");
    assert!(
        opens.iter().all(|writable| !writable),
        "a write could take a file the decoder was reading"
    );
}

/// A tier 4 write waits for as long as a child that reads the file is alive. The file is a named
/// pipe, so `cat` stays alive, reading, until the test closes the pipe's writing end.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tier_four_write_waits_while_a_child_reads_the_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pipe = dir.path().join("song.flac");
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .expect("mkfifo runs");
    assert!(made.success());
    let key = key_of(&pipe);
    let reading = pipe.clone();
    let child = tokio::spawn(async move {
        let opened_by_cat = reading.clone();
        while_child_reads(&reading, async move {
            tokio::task::spawn_blocking(move || {
                std::process::Command::new("cat")
                    .arg(&opened_by_cat)
                    .stdout(std::process::Stdio::null())
                    .status()
            })
            .await
        })
        .await
    });
    // Opening the pipe for writing returns only once cat has opened it: the child is alive.
    let feeding = pipe.clone();
    let fed = tokio::task::spawn_blocking(move || std::fs::OpenOptions::new().write(true).open(&feeding))
        .await
        .expect("the open ends")
        .expect("cat opened the pipe");
    assert!(
        file_locks().try_exclusive(key).is_none(),
        "the file was not locked while the child read it"
    );
    let writer = tier_four(key, Duration::from_secs(60));
    while file_locks().writers_waiting(key) == 0 {
        assert!(
            !writer.is_finished(),
            "the write went ahead while the child was reading"
        );
        tokio::task::yield_now().await;
    }
    assert!(!child.is_finished(), "the child is still reading");
    drop(fed);
    let status = child
        .await
        .expect("the child's task ends")
        .expect("cat was waited on")
        .expect("cat ran");
    assert!(status.success());
    assert_eq!(writer.await.expect("the write ends"), Ok(()));
}

/// A file served through `serve_file` counts as a stream until its body is dropped: a tier 4 write
/// that may not wait is refused while it is open and goes ahead after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_served_file_counts_as_a_stream_until_its_body_is_dropped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = song(dir.path(), "outside.mp3");
    let key = key_of(&path);
    let state = AppState::for_tests(AppSettings::default());
    let (parts, ()) = axum::http::Request::builder()
        .uri("/rest/stream?id=x")
        .body(())
        .expect("a request")
        .into_parts();
    let call = SubsonicCall::from_parts(&state, &parts, Bytes::new());
    let Ok(response) = serve_file(&call, &path.to_string_lossy()).await else {
        panic!("the file was not served");
    };
    assert_eq!(
        streams().active(key),
        1,
        "the served file is not counted as a stream"
    );
    assert_eq!(
        tier_four(key, Duration::ZERO).await.expect("the try ends"),
        Err(StreamWait::TimedOut),
        "a tier 4 write went ahead while the file was being served"
    );
    drop(response);
    assert_eq!(streams().active(key), 0);
    assert_eq!(
        tier_four(key, Duration::from_secs(60))
            .await
            .expect("the write ends"),
        Ok(())
    );
}
