//! The log file: one event per line, the roll, the failure report and its resume, the
//! lock-free reads and the writer that never waits on itself.
#![allow(clippy::string_slice)]

use std::sync::atomic::AtomicI64;
use std::sync::mpsc;
use std::time::Duration;

use chrono::{TimeZone, Utc};

use super::*;

/// Everything written to it, for searching.
#[derive(Clone, Default)]
struct Lines(Arc<std::sync::Mutex<Vec<u8>>>);

impl Lines {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("lines lock")).into_owned()
    }

    fn count(&self) -> usize {
        self.text().lines().count()
    }
}

impl Write for Lines {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("lines lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

const START_MS: i64 = 1_800_000_000_000;

fn clock_at(ms: &Arc<AtomicI64>) -> Clock {
    let ms = Arc::clone(ms);
    Clock::new(move || {
        Utc.timestamp_millis_opt(ms.load(Ordering::SeqCst))
            .single()
            .expect("a time")
    })
}

struct Fixture {
    dir: tempfile::TempDir,
    log: LogFile,
    _sink: Lines,
    _ms: Arc<AtomicI64>,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("a temp dir");
    let sink = Lines::default();
    let ms = Arc::new(AtomicI64::new(START_MS));
    let log = LogFile::at_with(
        dir.path().join("logs").join(LOG_FILE_NAME),
        Arc::new(Mutex::new(sink.clone())),
        clock_at(&ms),
    );
    Fixture {
        dir,
        log,
        _sink: sink,
        _ms: ms,
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).expect("a file")
}

#[test]
fn a_blocked_folder_reports_once_and_resumes_after_a_minute() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "a regular file where the folder should be").expect("blocker");
    let folder = blocker.join("logs");
    let sink = Lines::default();
    let ms = Arc::new(AtomicI64::new(START_MS));
    let log = LogFile::at_with(
        folder.join(LOG_FILE_NAME),
        Arc::new(Mutex::new(sink.clone())),
        clock_at(&ms),
    );
    log.open_at_start();
    assert!(log.is_off());
    assert_eq!(sink.count(), 0, "nothing is said before an event needs the file");

    log.write_event("first event\n");
    assert_eq!(sink.count(), 1);
    assert!(sink.text().contains("could not write its log file"));
    log.write_event("second event\n");
    assert_eq!(sink.count(), 1, "one line per failure streak");

    std::fs::remove_file(&blocker).expect("blocker goes");
    ms.fetch_add(59_000, Ordering::SeqCst);
    log.write_event("third event\n");
    assert!(!folder.exists(), "no retry before a minute has passed");
    assert_eq!(sink.count(), 1);

    ms.fetch_add(1_000, Ordering::SeqCst);
    log.write_event("fourth event\n");
    let file = read(&folder.join(LOG_FILE_NAME));
    assert!(file.contains("Log file opened by Octo"));
    assert!(file.contains("fourth event"));
    assert!(!file.contains("second event") && !file.contains("third event"));
    assert_eq!(sink.count(), 2);
    assert!(sink.text().contains("writing its log file again"));
    assert!(!log.is_off());
}

#[test]
fn one_event_is_one_line() {
    let f = fixture();
    f.log.write_event("line one\nline two\r\nline three\n");
    let file = read(f.log.path());
    let event: Vec<&str> = file.lines().filter(|line| line.contains("line one")).collect();
    assert_eq!(event.len(), 1);
    assert!(event[0].contains("line two") && event[0].contains("line three"));
    assert!(event[0].contains("\\n") && event[0].contains("\\r"));
    assert!(!file.lines().any(|line| line.starts_with("line two")));
}

#[test]
fn the_file_rolls_at_two_mebibytes_and_the_offset_follows_writes() {
    let f = fixture();
    f.log.write_event("small\n");
    let after_first = f.log.offset();
    assert_eq!(after_first, std::fs::metadata(f.log.path()).expect("meta").len());
    f.log.write_event("small again\n");
    assert!(f.log.offset() > after_first);

    let filler = "x".repeat(1_000);
    for _ in 0..2_200 {
        f.log.write_event(&filler);
    }
    let rolled = f.dir.path().join("logs").join("server.log.1");
    assert!(rolled.exists(), "the rolled file exists");
    assert!(f.log.offset() < ROLL_BYTES);
    assert!(std::fs::metadata(&rolled).expect("meta").len() >= ROLL_BYTES);
    assert_eq!(
        f.log.offset(),
        std::fs::metadata(f.log.path()).expect("meta").len()
    );
}

#[test]
fn the_tail_reads_the_rolled_file_when_the_current_one_is_short() {
    let f = fixture();
    let folder = f.dir.path().join("logs");
    std::fs::create_dir_all(&folder).expect("folder");
    std::fs::write(folder.join("server.log.1"), "rolled one\nrolled two\n").expect("rolled");
    std::fs::write(folder.join("server.log"), "current one\n").expect("current");
    let text = f.log.tail_text(TAIL_BYTES);
    assert_eq!(text, "rolled one\nrolled two\ncurrent one\n");
    let only_current = f.log.tail_text("current one\n".len());
    assert_eq!(only_current, "current one\n");
}

#[test]
fn the_tail_drops_a_cut_first_line() {
    let f = fixture();
    let folder = f.dir.path().join("logs");
    std::fs::create_dir_all(&folder).expect("folder");
    std::fs::write(folder.join("server.log"), "alpha line\nbeta line\ngamma line\n").expect("file");
    let text = f.log.tail_text("a line\nbeta line\ngamma line\n".len());
    assert_eq!(
        text, "beta line\ngamma line\n",
        "the cut 'alpha line' is gone, not half-shown"
    );
    let bytes = f.log.tail_bytes(8);
    assert_eq!(bytes, b"ma line\n");
}

#[test]
fn recent_lines_are_the_last_n_and_redacted() {
    let f = fixture();
    for n in 0..10 {
        f.log.write_event(&format!("line {n}\n"));
    }
    f.log
        .write_event("call https://example.test/rest/ping?t=SecretLine999&v=1\n");
    let last = f.log.recent_lines(3);
    assert_eq!(last.len(), 3);
    assert_eq!(last[0], "line 8");
    assert_eq!(last[1], "line 9");
    assert!(
        last[2].contains("t=***") && !last[2].contains("SecretLine999"),
        "{last:?}"
    );
    assert!(LogFile::off().recent_lines(5).is_empty());
}

#[test]
fn a_masked_value_never_reaches_the_file() {
    let f = fixture();
    let subscriber = tracing_subscriber::registry().with(EnvFilter::new("trace")).with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(RedactingMakeWriter::new(FileMakeWriter::new(f.log.clone()))),
    );
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!("call https://example.test/rest/ping?t=SecretFileValue123&v=1");
    });
    let file = read(f.log.path());
    assert!(file.contains("t=***"), "{file}");
    assert!(!file.contains("SecretFileValue123"));
}

#[test]
fn an_event_raised_inside_the_writer_is_dropped_not_deadlocked() {
    /// A sink that raises an event of its own each time it is written to.
    struct Chatty(Arc<std::sync::atomic::AtomicUsize>);
    impl Write for Chatty {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.fetch_add(1, Ordering::SeqCst);
            tracing::info!("from the sink");
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let (done, finished) = mpsc::channel();
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&writes);
    std::thread::spawn(move || {
        let dir = tempfile::tempdir().expect("a temp dir");
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").expect("blocker");
        let ms = Arc::new(AtomicI64::new(START_MS));
        let log = LogFile::at_with(
            blocker.join("logs").join(LOG_FILE_NAME),
            Arc::new(Mutex::new(Chatty(counted))),
            clock_at(&ms),
        );
        let subscriber = tracing_subscriber::registry().with(EnvFilter::new("trace")).with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(FileMakeWriter::new(log)),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("trigger");
        });
        let _ = done.send(());
    });
    finished
        .recv_timeout(Duration::from_secs(5))
        .expect("the writer did not wait on itself");
    assert_eq!(
        writes.load(Ordering::SeqCst),
        1,
        "the sink was written once, not again for its own event"
    );
}

#[test]
fn the_lock_free_reads_take_no_lock() {
    let source = include_str!("logging.rs");
    let start = source.find("// ---- lock-free reads ----").expect("start marker");
    let end = source
        .find("// ---- end of lock-free reads ----")
        .expect("end marker");
    let region = &source[start..end];
    for banned in [".lock(", "Mutex", "RwLock", ".unwrap()", ".expect("] {
        assert!(!region.contains(banned), "the lock-free reads mention {banned}");
    }
}

#[test]
fn an_off_log_writes_nothing_and_reads_empty() {
    let log = LogFile::off();
    log.write_event("never\n");
    assert!(log.is_off() && !log.is_enabled());
    assert!(log.tail_text(1_000).is_empty());
    assert_eq!(log.offset(), 0);
}
