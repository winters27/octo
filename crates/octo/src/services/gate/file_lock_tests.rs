//! The file lock and the stream registry: header readers wait for an in-place write and read a
//! whole header, a stream read in process lets the lock go before its audio while an ffmpeg
//! stream holds it until the stream ends, every stream counts until its body drops, and a wait
//! for a file's streams ends on the last end, on cancel, or at its limit.

use std::cell::Cell;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, header};
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use super::file_lock::{
    FileKey, FileLocks, HeldStop, StreamRegistry, StreamWait, audio_start, file_locks, header_span,
    on_release_notify, on_shared_held, streams,
};
use crate::services::library_server::media::{open_guarded_stream, serve_library_file};
use crate::services::library_server::transcode::{TranscodeFormat, stream_transcoded};
use crate::services::test_support::ffmpeg_available;
use octo_media::tags::Format;

/// A FLAC whose one metadata block holds `tag` (64 bytes), then `audio` bytes of `Z`.
fn flac(dir: &Path, tag: u8, audio: usize) -> PathBuf {
    let mut bytes = b"fLaC".to_vec();
    bytes.extend_from_slice(&[0x84, 0, 0, 64]);
    bytes.extend(std::iter::repeat_n(tag, 64));
    bytes.extend(std::iter::repeat_n(b'Z', audio));
    let path = dir.join("song.flac");
    std::fs::write(&path, bytes).expect("the song");
    path
}

/// An MP3: a 20 byte ID3v2 tag, `audio` bytes of `Z`, an ID3v1 tail of `tail`.
fn mp3(dir: &Path, tail: u8, audio: usize) -> PathBuf {
    let mut bytes = b"ID3\x04\x00\x00\x00\x00\x00\x14".to_vec();
    bytes.extend(std::iter::repeat_n(b'T', 20));
    bytes.extend(std::iter::repeat_n(b'Z', audio));
    bytes.extend_from_slice(b"TAG");
    bytes.extend(std::iter::repeat_n(tail, 125));
    let path = dir.join("song.mp3");
    std::fs::write(&path, bytes).expect("the song");
    path
}

fn key_of(path: &Path) -> FileKey {
    FileKey::of_path(path, &std::fs::metadata(path).expect("the file"))
}

fn write_at(path: &Path, at: u64, bytes: &[u8]) {
    let mut file = std::fs::OpenOptions::new().write(true).open(path).expect("open");
    file.seek(SeekFrom::Start(at)).expect("seek");
    file.write_all(bytes).expect("write");
}

async fn body_of(response: axum::response::Response) -> Vec<u8> {
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body")
        .to_vec()
}

/// Waits until a reader of `key` is waiting for the lock; fails if `task` ended first.
async fn until_waiting<T>(key: FileKey, task: &tokio::task::JoinHandle<T>) {
    while file_locks().readers_waiting(key) == 0 {
        assert!(
            !task.is_finished(),
            "the reader finished while the writer held the lock"
        );
        tokio::task::yield_now().await;
    }
}

#[test]
fn the_audio_starts_after_each_formats_tags() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = flac(dir.path(), b'A', 100);
    let mut file = std::fs::File::open(&path).expect("open");
    assert_eq!(audio_start(&mut file, Format::Flac, 172).expect("reads"), 72);
    let span = header_span(&mut file, 172, "flac").expect("reads");
    assert_eq!(span.head_end, 72);
    assert_eq!(span.tail_from, None);

    let path = mp3(dir.path(), b'O', 1000);
    let mut file = std::fs::File::open(&path).expect("open");
    let total = 30 + 1000 + 128;
    let span = header_span(&mut file, total, "mp3").expect("reads");
    assert_eq!(span.head_end, 30);
    assert_eq!(span.tail_from, Some(total - 128));

    let mut cut = std::io::Cursor::new(b"fLaC\x04\x00".to_vec());
    assert_eq!(
        audio_start(&mut cut, Format::Flac, 6).expect("reads"),
        0,
        "cut short: no in-place write"
    );
    let mut other = std::io::Cursor::new(vec![0u8; 64]);
    assert_eq!(header_span(&mut other, 64, "ape").expect("reads").head_end, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_stream_waits_for_an_in_place_write_and_reads_one_whole_header() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = flac(dir.path(), b'A', 4096);
    let key = key_of(&path);
    let writer = file_locks()
        .try_exclusive(key)
        .expect("nobody holds the file yet");
    write_at(&path, 8, &[b'B'; 32]);
    let reading = path.clone();
    let reader = tokio::spawn(async move {
        let response = serve_library_file(&reading, &HeaderMap::new(), false, None)
            .await
            .expect("served");
        body_of(response).await
    });
    until_waiting(key, &reader).await;
    write_at(&path, 40, &[b'B'; 32]);
    drop(writer);
    let body = reader.await.expect("the reader");
    assert!(body[8..72].iter().all(|b| *b == b'B'), "one whole new header");
    assert!(body[72..].iter().all(|b| *b == b'Z'), "the audio as it was");
    assert_eq!(streams().active(key), 0, "the body is gone");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_radio_stream_lets_go_of_the_lock_before_its_audio() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = flac(dir.path(), b'A', 1 << 20);
    let key = key_of(&path);
    let (mut stream, length) = open_guarded_stream(&path).await.expect("opens");
    assert_eq!(length, 72 + (1 << 20));
    let first = stream.next().await.expect("a chunk").expect("readable");
    assert_eq!(
        &first[..],
        &std::fs::read(&path).expect("bytes")[..72],
        "the header came first, whole"
    );
    assert_eq!(streams().active(key), 1, "the open stream counts");
    assert!(
        file_locks().try_exclusive(key).is_some(),
        "the lock was let go before the audio"
    );
    drop(stream);
    assert_eq!(streams().active(key), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mp3_range_reads_its_id3v1_tail_under_the_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = mp3(dir.path(), b'O', 1000);
    let key = key_of(&path);
    let total = std::fs::metadata(&path).expect("meta").len();
    let mut headers = HeaderMap::new();
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=1000-"));
    let response = serve_library_file(&path, &headers, false, None)
        .await
        .expect("served");
    let writer = file_locks()
        .try_exclusive(key)
        .expect("nobody holds the file yet");
    write_at(&path, total - 125, &[b'N'; 125]);
    drop(writer);
    let body = body_of(response).await;
    assert_eq!(body.len() as u64, total - 1000);
    assert!(
        body[body.len() - 125..].iter().all(|b| *b == b'O'),
        "the tail was read whole, under the lock, before the write"
    );
}

#[tokio::test]
async fn a_head_request_counts_no_stream() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = flac(dir.path(), b'A', 100);
    let key = key_of(&path);
    let response = serve_library_file(&path, &HeaderMap::new(), true, None)
        .await
        .expect("served");
    assert_eq!(streams().active(key), 0);
    drop(response);
    let response = serve_library_file(&path, &HeaderMap::new(), false, None)
        .await
        .expect("served");
    assert_eq!(streams().active(key), 1, "a body counts until it is dropped");
    drop(response);
    assert_eq!(streams().active(key), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transcode_holds_the_lock_from_before_ffmpeg_until_its_stream_ends() {
    if !ffmpeg_available() {
        eprintln!("skipped: ffmpeg is not on the PATH");
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("tone.flac");
    let made = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:d=3",
            "-c:a",
            "flac",
        ])
        .arg(&path)
        .status()
        .expect("ffmpeg runs");
    assert!(made.success());
    let key = key_of(&path);
    let writer = file_locks()
        .try_exclusive(key)
        .expect("nobody holds the file yet");
    let source = path.clone();
    let opening = tokio::spawn(async move {
        stream_transcoded(&source, TranscodeFormat::Mp3, 128, 0, false)
            .await
            .expect("transcodes")
    });
    until_waiting(key, &opening).await;
    drop(writer);
    let response = opening.await.expect("opened");
    assert_eq!(streams().active(key), 1, "the transcode counts as a stream");
    assert!(
        file_locks().try_exclusive(key).is_none(),
        "held until ffmpeg answers"
    );
    let mut body = response.into_body().into_data_stream();
    body.next().await.expect("output").expect("readable");
    assert!(
        file_locks().try_exclusive(key).is_none(),
        "held while ffmpeg runs, after its first output too"
    );
    drop(body);
    assert_eq!(streams().active(key), 0);
    assert!(
        file_locks().try_exclusive(key).is_some(),
        "let go when the stream ends"
    );
}

#[tokio::test(start_paused = true)]
async fn a_wait_for_streams_ends_when_the_last_stream_ends() {
    let registry = std::sync::Arc::new(StreamRegistry::default());
    let key = FileKey { dev: 7, ino: 70 };
    let first = registry.begin(key);
    let second = registry.begin(key);
    let waiting = std::sync::Arc::clone(&registry);
    let cancel = CancellationToken::new();
    let wait_cancel = cancel.clone();
    let wait = tokio::spawn(async move {
        waiting
            .wait_idle_async(key, Duration::from_secs(600), &wait_cancel)
            .await
    });
    while registry.waiters() == 0 {
        tokio::task::yield_now().await;
    }
    drop(first);
    tokio::task::yield_now().await;
    assert!(!wait.is_finished(), "one stream is still open");
    drop(second);
    assert_eq!(wait.await.expect("the wait"), Ok(()));
}

#[tokio::test(start_paused = true)]
async fn a_wait_for_streams_ends_on_cancel_and_at_its_limit() {
    let registry = StreamRegistry::default();
    let key = FileKey { dev: 7, ino: 71 };
    let _open = registry.begin(key);
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        registry
            .wait_idle_async(key, Duration::from_secs(600), &cancel)
            .await,
        Err(StreamWait::Cancelled)
    );
    assert_eq!(
        registry
            .wait_idle_async(key, Duration::ZERO, &CancellationToken::new())
            .await,
        Err(StreamWait::TimedOut)
    );
}

#[test]
fn the_blocking_wait_and_the_idle_lock_answer_at_once_when_they_can() {
    let registry = StreamRegistry::default();
    let locks = FileLocks::default();
    let cancel = CancellationToken::new();
    assert_eq!(
        registry.wait_idle(7, 72, Duration::ZERO, &cancel),
        Ok(()),
        "no stream: no wait"
    );
    let open = registry.begin(FileKey { dev: 7, ino: 72 });
    assert_eq!(
        registry.wait_idle(7, 72, Duration::ZERO, &cancel),
        Err(StreamWait::TimedOut)
    );
    assert!(
        matches!(
            locks.exclusive_when_idle(&registry, 7, 72, Duration::ZERO, &cancel),
            Err(StreamWait::TimedOut)
        ),
        "a stream is open"
    );
    assert!(
        locks.try_exclusive(FileKey { dev: 7, ino: 72 }).is_some(),
        "nothing kept the lock"
    );
    drop(open);
    let held = locks
        .exclusive_when_idle(&registry, 7, 72, Duration::ZERO, &cancel)
        .expect("idle");
    assert!(locks.try_exclusive(FileKey { dev: 7, ino: 72 }).is_none(), "held");
    drop(held);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_stream_reads_its_length_after_an_in_place_resize() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = flac(dir.path(), b'A', 4096);
    let key = key_of(&path);
    let grown = 72 + 4096 + 1000;

    let writer = file_locks()
        .try_exclusive(key)
        .expect("nobody holds the file yet");
    let reading = path.clone();
    let reader = tokio::spawn(async move {
        let response = serve_library_file(&reading, &HeaderMap::new(), false, None)
            .await
            .expect("served");
        body_of(response).await
    });
    until_waiting(key, &reader).await;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open");
    file.write_all(&[b'Z'; 1000]).expect("the file grows in place");
    drop(file);
    drop(writer);
    assert_eq!(
        reader.await.expect("the reader").len(),
        grown,
        "the length after the write"
    );

    let writer = file_locks()
        .try_exclusive(key)
        .expect("nobody holds the file now");
    let opening = path.clone();
    let radio = tokio::spawn(async move { open_guarded_stream(&opening).await.expect("opens").1 });
    until_waiting(key, &radio).await;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open");
    file.write_all(&[b'Z'; 1000]).expect("the file grows in place");
    drop(file);
    drop(writer);
    assert_eq!(
        radio.await.expect("the opener"),
        (grown + 1000) as u64,
        "the length after the write"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_direct_stream_reads_its_header_under_the_lock_after_its_length() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = flac(dir.path(), b'A', 4096);
    let key = key_of(&path);
    let stop = HeldStop::new();
    on_shared_held(key, Some(Arc::clone(&stop)));
    let reading = path.clone();
    let reader = tokio::spawn(async move {
        let response = serve_library_file(&reading, &HeaderMap::new(), false, None)
            .await
            .expect("served");
        body_of(response).await
    });
    // The length read holds the shared side and waits in the stop.
    while !stop.entered() {
        assert!(!reader.is_finished(), "the length was read without the lock");
        tokio::task::yield_now().await;
    }
    on_shared_held(key, None);
    let writer = tokio::task::spawn_blocking(move || {
        file_locks().exclusive(
            key.dev,
            key.ino,
            Duration::from_secs(60),
            &CancellationToken::new(),
        )
    });
    while file_locks().writers_waiting(key) == 0 {
        assert!(
            !writer.is_finished(),
            "the write went ahead while the length read held the file"
        );
        tokio::task::yield_now().await;
    }
    stop.release();
    let held = writer
        .await
        .expect("the writer")
        .expect("the write gets its turn");
    write_at(&path, 8, &[b'B'; 32]);
    tokio::task::yield_now().await;
    write_at(&path, 40, &[b'B'; 32]);
    drop(held);
    let body = reader.await.expect("the reader");
    let header = &body[8..72];
    assert!(
        header.iter().all(|b| *b == b'A') || header.iter().all(|b| *b == b'B'),
        "the header was read whole, before the write or after it"
    );
    assert!(body[72..].iter().all(|b| *b == b'Z'), "the audio as it was");
}

#[test]
fn a_write_gives_up_at_its_limit_and_on_cancel_and_keeps_nothing() {
    let locks = FileLocks::default();
    let key = FileKey { dev: 7, ino: 73 };
    let held = locks.try_exclusive(key).expect("free");
    assert_eq!(
        locks
            .exclusive(7, 73, Duration::ZERO, &CancellationToken::new())
            .err(),
        Some(StreamWait::TimedOut)
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        locks.exclusive(7, 73, Duration::from_secs(60), &cancel).err(),
        Some(StreamWait::Cancelled)
    );
    assert_eq!(locks.writers_waiting(key), 0, "no writer is left in the queue");
    drop(held);
    let again = locks
        .exclusive(7, 73, Duration::ZERO, &CancellationToken::new())
        .expect("a free lock is taken at once, even with no time to wait");
    assert!(locks.try_exclusive(key).is_none(), "held");
    drop(again);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_writer_lets_new_readers_in_and_gets_in_when_the_last_one_lets_go() {
    let locks = Arc::new(FileLocks::default());
    let key = FileKey { dev: 7, ino: 74 };
    let streaming = locks.shared(key).await;
    let writing = Arc::clone(&locks);
    let writer = tokio::task::spawn_blocking(move || {
        writing
            .exclusive(
                key.dev,
                key.ino,
                Duration::from_secs(60),
                &CancellationToken::new(),
            )
            .map(drop)
    });
    while locks.writers_waiting(key) == 0 {
        assert!(
            !writer.is_finished(),
            "the write went ahead while a reader held the file"
        );
        tokio::task::yield_now().await;
    }
    let reading = Arc::clone(&locks);
    tokio::time::timeout(Duration::from_secs(1), async move {
        drop(reading.shared(key).await);
    })
    .await
    .expect("a new reader is served while the writer waits");
    assert_eq!(locks.writers_waiting(key), 1, "the writer still waits");
    assert!(
        !writer.is_finished(),
        "the write waits for the reader that holds the file"
    );
    drop(streaming);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), writer)
            .await
            .expect("the writer gets in within a second once the last reader lets go")
            .expect("the writer"),
        Ok(())
    );
    assert_eq!(locks.writers_waiting(key), 0);
}

fn observe_release(release: impl FnOnce()) -> (usize, bool) {
    let notified_count = Rc::new(Cell::new(0usize));
    let lock_was_free_at_notify = Rc::new(Cell::new(false));
    {
        let count = Rc::clone(&notified_count);
        let was_free = Rc::clone(&lock_was_free_at_notify);
        let _observer = on_release_notify(move |slot| {
            count.set(count.get() + 1);
            was_free.set(slot.is_free());
        });
        release();
    }
    (notified_count.get(), lock_was_free_at_notify.get())
}

#[tokio::test(start_paused = true)]
async fn a_waiting_writer_is_woken_only_once_the_holder_has_let_go() {
    let locks = FileLocks::default();
    let limit = Duration::from_secs(5);

    let key = FileKey { dev: 7, ino: 77 };
    let reader = locks.shared(key).await;
    let writer = tokio::spawn(locks.exclusive_wait(key, limit, CancellationToken::new()));
    while locks.writers_waiting(key) == 0 {
        assert!(
            !writer.is_finished(),
            "the writer went ahead while the reader held the file"
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(locks.writers_waiting(key), 1, "the writer waits for the reader");
    let (notified_count, lock_was_free_at_notify) = observe_release(|| drop(reader));
    assert_eq!(notified_count, 1);
    assert!(
        lock_was_free_at_notify,
        "a writer woken by the last reader finds the file free"
    );
    assert!(
        writer.await.expect("the writer").is_ok(),
        "a writer woken by the last reader takes the file"
    );

    let key = FileKey { dev: 7, ino: 78 };
    let holder = locks.try_exclusive(key).expect("nobody holds the file");
    let writer = tokio::spawn(locks.exclusive_wait(key, limit, CancellationToken::new()));
    while locks.writers_waiting(key) == 0 {
        assert!(
            !writer.is_finished(),
            "the writer went ahead while the previous writer held the file"
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(
        locks.writers_waiting(key),
        1,
        "the writer waits for the writer before it"
    );
    let (notified_count, lock_was_free_at_notify) = observe_release(|| drop(holder));
    assert_eq!(notified_count, 1);
    assert!(
        lock_was_free_at_notify,
        "a writer woken by the writer before it finds the file free"
    );
    assert!(
        writer.await.expect("the writer").is_ok(),
        "a writer woken by the writer before it takes the file"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_that_gives_up_leaves_no_writer_waiting() {
    let locks = Arc::new(FileLocks::default());
    let key = FileKey { dev: 7, ino: 75 };
    let streaming = locks.shared(key).await;
    let cancel = CancellationToken::new();
    let (writing, write_cancel) = (Arc::clone(&locks), cancel.clone());
    let writer = tokio::task::spawn_blocking(move || {
        writing
            .exclusive(key.dev, key.ino, Duration::from_secs(60), &write_cancel)
            .map(drop)
    });
    while locks.writers_waiting(key) == 0 {
        assert!(
            !writer.is_finished(),
            "the write went ahead while a reader held the file"
        );
        tokio::task::yield_now().await;
    }
    cancel.cancel();
    assert_eq!(writer.await.expect("the writer"), Err(StreamWait::Cancelled));
    assert_eq!(locks.writers_waiting(key), 0, "no writer is left waiting");
    drop(streaming);
    assert!(locks.try_exclusive(key).is_some(), "the lock is free");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_waiting_behind_a_writer_gets_in_when_it_lets_go() {
    let locks = Arc::new(FileLocks::default());
    let key = FileKey { dev: 7, ino: 76 };
    let first = locks.try_exclusive(key).expect("free");
    let writing = Arc::clone(&locks);
    let second = tokio::task::spawn_blocking(move || {
        writing
            .exclusive(
                key.dev,
                key.ino,
                Duration::from_secs(60),
                &CancellationToken::new(),
            )
            .map(drop)
    });
    while locks.writers_waiting(key) == 0 {
        assert!(
            !second.is_finished(),
            "the second write went ahead while the first held the file"
        );
        tokio::task::yield_now().await;
    }
    drop(first);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), second)
            .await
            .expect("the second writer gets in within a second once the first lets go")
            .expect("the writer"),
        Ok(())
    );
}

#[test]
fn a_cut_short_or_malformed_layout_has_no_audio_start() {
    // ID3 before bytes that are not FLAC's magic.
    let mut no_magic = b"ID3\x04\x00\x00\x00\x00\x00\x00junk\x80\x00\x00\x04AAAA".to_vec();
    no_magic.extend(std::iter::repeat_n(b'Z', 100));
    let total = no_magic.len() as u64;
    assert_eq!(
        audio_start(&mut std::io::Cursor::new(no_magic), Format::Flac, total).expect("reads"),
        0
    );

    // A metadata block that runs past the end of the file.
    let mut cut = b"fLaC\x04\x00\x00\x64".to_vec();
    cut.extend(std::iter::repeat_n(b'A', 20));
    assert_eq!(
        audio_start(&mut std::io::Cursor::new(cut), Format::Flac, 28).expect("reads"),
        0
    );

    // An MP4 box whose 64-bit size (12) is smaller than its own header.
    let mut small = vec![0, 0, 0, 1];
    small.extend_from_slice(b"free");
    small.extend_from_slice(&12u64.to_be_bytes());
    small.extend_from_slice(b"mdat");
    small.extend(std::iter::repeat_n(b'Z', 16));
    let total = small.len() as u64;
    assert_eq!(
        audio_start(&mut std::io::Cursor::new(small), Format::Mp4, total).expect("reads"),
        0
    );

    // An MP4 box whose 64-bit size runs past every offset.
    let mut huge = vec![0, 0, 0, 1];
    huge.extend_from_slice(b"free");
    huge.extend_from_slice(&u64::MAX.to_be_bytes());
    huge.extend(std::iter::repeat_n(b'Z', 16));
    let total = huge.len() as u64;
    assert_eq!(
        audio_start(&mut std::io::Cursor::new(huge), Format::Mp4, total).expect("reads"),
        0
    );

    // An ID3 tag on an MP3 that claims more bytes than the file holds.
    let mut long_tag = b"ID3\x04\x00\x00\x00\x00\x7F\x7F".to_vec();
    long_tag.extend(std::iter::repeat_n(b'Z', 64));
    let total = long_tag.len() as u64;
    assert_eq!(
        audio_start(&mut std::io::Cursor::new(long_tag), Format::Mpeg, total).expect("reads"),
        0
    );
}

#[test]
fn a_last_metadata_block_that_runs_past_the_end_has_no_audio_start() {
    let mut cut = b"fLaC\x84\x00\x00\x64".to_vec();
    cut.extend(std::iter::repeat_n(b'A', 20));
    let total = cut.len() as u64;
    assert_eq!(
        audio_start(&mut std::io::Cursor::new(cut.clone()), Format::Flac, total).expect("reads"),
        0,
        "a cut-short FLAC whose last block claims more than the file holds has no audio start"
    );
    assert_eq!(
        header_span(&mut std::io::Cursor::new(cut), total, "flac")
            .expect("reads")
            .head_end,
        0,
        "and its header reader holds nothing past the file"
    );

    let mut whole = b"fLaC\x84\x00\x00\x14".to_vec();
    whole.extend(std::iter::repeat_n(b'A', 20));
    let total = whole.len() as u64;
    assert_eq!(
        audio_start(&mut std::io::Cursor::new(whole), Format::Flac, total).expect("reads"),
        total,
        "a last block that ends exactly at the end of the file starts the audio there"
    );
}

#[test]
fn an_mp4_box_whose_size_wraps_the_offset_has_no_audio_start() {
    let large = u64::MAX - 15;
    assert_eq!(
        32u64.wrapping_add(large),
        16,
        "the size wraps the second box's offset onto the inner mdat"
    );
    let mut wrap = vec![0, 0, 0, 32];
    wrap.extend_from_slice(b"free");
    wrap.extend(std::iter::repeat_n(b'Z', 8));
    wrap.extend_from_slice(&[0, 0, 0, 8]);
    wrap.extend_from_slice(b"mdat");
    wrap.extend(std::iter::repeat_n(b'Z', 8));
    wrap.extend_from_slice(&[0, 0, 0, 1]);
    wrap.extend_from_slice(b"free");
    wrap.extend_from_slice(&large.to_be_bytes());
    wrap.extend(std::iter::repeat_n(b'Z', 16));
    let total = wrap.len() as u64;
    assert_eq!(total, 64);
    assert_eq!(
        audio_start(&mut std::io::Cursor::new(wrap.clone()), Format::Mp4, total).expect("reads"),
        0,
        "a box size that wraps the offset has no audio start"
    );
    assert_eq!(
        header_span(&mut std::io::Cursor::new(wrap), total, "m4a")
            .expect("reads")
            .head_end,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tag_read_by_path_waits_for_an_in_place_write() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = flac(dir.path(), b'A', 100);
    let key = key_of(&path);
    let writer = file_locks()
        .try_exclusive(key)
        .expect("nobody holds the file yet");
    let reading = path.clone();
    let task = tokio::task::spawn_blocking(move || {
        super::file_lock::with_header_lock(&reading, || std::fs::read(&reading).expect("bytes"))
    });
    until_waiting(key, &task).await;
    write_at(&path, 8, &[b'B'; 64]);
    drop(writer);
    let bytes = task.await.expect("the read");
    assert!(bytes[8..72].iter().all(|b| *b == b'B'), "one whole new header");
}
