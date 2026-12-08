//! Each header reader of this section holds the file's shared lock while it reads, and a tier 4
//! write (`exclusive_when_idle`) waits for it: a test hook stops the reader while it holds the
//! lock, and the writer is counted waiting until the hook lets the reader go.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::file_lock::{FileKey, HeldHook, HeldStop, file_locks, on_shared_held, streams};
use crate::services::library_server::{cover, lyrics};
use crate::services::prefetch::converted_copies::probe_rate;
use crate::services::test_support::ffmpeg_available;

fn key_of(path: &Path) -> FileKey {
    FileKey::of_path(path, &std::fs::metadata(path).expect("the file"))
}

/// A short FLAC tone made by ffmpeg; `None` when ffmpeg is not on the PATH.
fn tone(dir: &Path, name: &str) -> Option<PathBuf> {
    if !ffmpeg_available() {
        eprintln!("skipped: ffmpeg is not on the PATH");
        return None;
    }
    let path = dir.join(name);
    let made = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:d=1",
            "-c:a",
            "flac",
        ])
        .arg(&path)
        .status()
        .expect("ffmpeg runs");
    assert!(made.success());
    Some(path)
}

/// Stops the next reader of `key` while it holds the shared side, until `release` is called. An
/// async reader yields its worker while it is stopped; a blocking reader waits on its own
/// blocking thread.
pub(crate) struct Stop {
    pub(crate) key: FileKey,
    held: HeldHook,
}

impl Stop {
    pub(crate) fn on(key: FileKey) -> Stop {
        let held = HeldStop::new();
        on_shared_held(key, Some(Arc::clone(&held)));
        Stop { key, held }
    }

    /// Waits until the reader holds the lock and sits in the stop; fails at once if the reader
    /// finished without taking the lock.
    pub(crate) async fn reader_holds<T>(&self, reader: &tokio::task::JoinHandle<T>) {
        while !self.held.entered() {
            assert!(!reader.is_finished(), "the reader read the file without its lock");
            tokio::task::yield_now().await;
        }
        on_shared_held(self.key, None);
    }

    pub(crate) fn release(&self) {
        self.held.release();
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.held.release();
        on_shared_held(self.key, None);
    }
}

/// Starts a tier 4 write of `key` and checks it waits while the stopped reader holds the lock.
pub(crate) async fn a_tier_four_write_waits(stop: &Stop) -> tokio::task::JoinHandle<()> {
    let key = stop.key;
    let writer = tokio::task::spawn_blocking(move || {
        let cancel = CancellationToken::new();
        let guard = file_locks()
            .exclusive_when_idle(&streams(), key.dev, key.ino, Duration::from_secs(60), &cancel)
            .expect("the write gets its turn");
        drop(guard);
    });
    while file_locks().writers_waiting(key) == 0 {
        assert!(
            !writer.is_finished(),
            "the write went ahead while the reader held the file"
        );
        tokio::task::yield_now().await;
    }
    assert!(!writer.is_finished(), "the write waits for the reader");
    writer
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn embedded_art_is_read_under_the_lock_and_a_tier_four_write_waits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let Some(path) = tone(dir.path(), "art.flac") else {
        return;
    };
    let key = key_of(&path);
    let stop = Stop::on(key);
    let reading = path.clone();
    let reader = tokio::task::spawn_blocking(move || cover::embedded_picture_for_tests(&reading));
    stop.reader_holds(&reader).await;
    let writer = a_tier_four_write_waits(&stop).await;
    stop.release();
    let _ = reader.await.expect("the read ends");
    writer.await.expect("the write ends");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tag_lyrics_are_read_under_the_lock_and_a_tier_four_write_waits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let Some(path) = tone(dir.path(), "words.flac") else {
        return;
    };
    let key = key_of(&path);
    let stop = Stop::on(key);
    let reading = path.clone();
    let reader = tokio::task::spawn_blocking(move || lyrics::tag_lyrics(&reading));
    stop.reader_holds(&reader).await;
    let writer = a_tier_four_write_waits(&stop).await;
    stop.release();
    assert!(reader.await.expect("the read ends").is_ok());
    writer.await.expect("the write ends");
}

/// A tier 4 write waits for as long as an `ffprobe` child is alive. The file is a named pipe, so
/// ffprobe stays alive, reading, until the test closes the pipe's writing end.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tier_four_write_waits_while_an_ffprobe_child_is_alive() {
    if !ffmpeg_available() {
        eprintln!("skipped: ffmpeg is not on the PATH");
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let pipe = dir.path().join("song.mp3");
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .expect("mkfifo runs");
    assert!(made.success());
    let key = key_of(&pipe);
    let stop = Stop::on(key);
    let probing = pipe.clone();
    let probe = tokio::spawn(async move { probe_rate(&probing).await });
    stop.reader_holds(&probe).await;
    stop.release();
    let writer = a_tier_four_write_waits(&stop).await;
    // Opening the pipe for writing returns only once ffprobe has opened it: the child is alive.
    let feeding = pipe.clone();
    let fed = tokio::task::spawn_blocking(move || std::fs::OpenOptions::new().write(true).open(&feeding))
        .await
        .expect("the open ends")
        .expect("ffprobe opened the pipe");
    assert!(
        !writer.is_finished(),
        "the write went ahead while ffprobe was running"
    );
    assert_eq!(file_locks().writers_waiting(key), 1);
    drop(fed);
    let _ = probe.await.expect("ffprobe ended");
    writer.await.expect("the write ends after ffprobe");
}
