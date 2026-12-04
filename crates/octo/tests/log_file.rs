//! The log file through the real subscriber: a blocked folder reported once and resumed after a
//! minute of the injected clock, one event per line, a masked value, and the roll. One test,
//! cases in order, each printed after its assertions pass.
#![allow(clippy::string_slice)]

use std::fs;
use std::io::{self, Write};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{TimeZone, Utc};
use octo::logging::{Console, ROLL_BYTES, Sink, init_in};
use octo_core::common::Clock;
use tracing_subscriber::fmt::MakeWriter;

fn case(name: &str) {
    println!();
    println!("case: {name}");
}

#[derive(Clone, Default)]
struct Cap(Arc<Mutex<Vec<u8>>>);

impl Cap {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("cap lock")).into_owned()
    }
}

struct CapWriter(Arc<Mutex<Vec<u8>>>);

impl Write for CapWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("cap lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Cap {
    type Writer = CapWriter;

    fn make_writer(&'a self) -> Self::Writer {
        CapWriter(Arc::clone(&self.0))
    }
}

#[test]
fn the_log_file_survives_a_blocked_folder_and_resumes() {
    let root = tempfile::tempdir().expect("a temp dir");
    let blocker = root.path().join("blocker");
    fs::write(&blocker, "a regular file where the folder should be").expect("blocker");
    let folder = blocker.join("logs");
    let console = Cap::default();
    let stderr = Cap::default();
    let sink: Sink = Arc::new(parking_lot::Mutex::new(CapWriter(Arc::clone(&stderr.0))));
    let ms = Arc::new(AtomicI64::new(1_800_000_000_000));
    let clock = {
        let ms = Arc::clone(&ms);
        Clock::new(move || {
            Utc.timestamp_millis_opt(ms.load(Ordering::SeqCst))
                .single()
                .expect("a time")
        })
    };
    let env = vec![("RUST_LOG".to_string(), "info".to_string())];
    let log = init_in(&folder, &env, Console::new(console.clone(), false), sink, clock);
    assert!(log.is_off(), "the folder could not be made");

    tracing::info!("first event");
    assert_eq!(stderr.text().lines().count(), 1, "{}", stderr.text());
    assert!(console.text().contains("first event"));
    case("a first event reports the blocked file once and still reaches the console");

    tracing::info!("second event");
    assert_eq!(stderr.text().lines().count(), 1, "one line per failure streak");
    case("a second event adds no report");

    fs::remove_file(&blocker).expect("the blocker goes");
    ms.fetch_add(59_000, Ordering::SeqCst);
    tracing::info!("third event");
    assert!(!folder.exists(), "no retry before a minute");
    case("fifty-nine seconds later nothing is written yet");

    ms.fetch_add(1_000, Ordering::SeqCst);
    tracing::info!("fourth event");
    let path = folder.join("server.log");
    let file = fs::read_to_string(&path).expect("the log file exists");
    assert!(file.contains("fourth event"));
    assert!(!file.contains("second event"));
    assert_eq!(stderr.text().lines().count(), 2, "{}", stderr.text());
    assert!(stderr.text().contains("writing its log file again"));
    case("a minute later the file exists with the event and a resume line");

    assert!(
        file.lines()
            .next()
            .expect("a first line")
            .contains("Log file opened by Octo")
    );
    case("the file starts with the opening line");

    tracing::info!("line one\nline two");
    let file = fs::read_to_string(&path).expect("the log file");
    let line = file
        .lines()
        .find(|line| line.contains("line one"))
        .expect("the event");
    assert!(line.contains("line two") && line.contains("\\n"), "{line}");
    case("one event is one line");

    tracing::info!("call https://example.test/rest/ping?t=SecretIntegration77&v=1");
    let file = fs::read_to_string(&path).expect("the log file");
    assert!(file.contains("t=***") && !file.contains("SecretIntegration77"));
    assert!(console.text().contains("t=***") && !console.text().contains("SecretIntegration77"));
    case("a masked value never reaches the file or the console");

    let filler = "x".repeat(1_000);
    for _ in 0..2_200 {
        tracing::info!("{filler}");
    }
    assert!(folder.join("server.log.1").is_file(), "the file rolled");
    assert!(log.offset() < ROLL_BYTES);
    case("the file rolls at two mebibytes");
}
