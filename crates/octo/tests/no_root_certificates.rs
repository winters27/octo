//! Octo on a system with no root certificates (a native install without `ca-certificates`)
//! stops at start with one plain line that names the fix, and no panic.
//!
//! The root certificates come from `SSL_CERT_FILE` and `SSL_CERT_DIR` when they are set, so an
//! empty file and an empty folder stand for a system without any. Linux only: elsewhere the
//! system's own certificate store answers, whatever those two say.
#![cfg(target_os = "linux")]

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn without_root_certificates_octo_stops_with_one_line_naming_ca_certificates() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let no_certificates = dir.path().join("none.pem");
    std::fs::write(&no_certificates, "").unwrap();
    let no_folder = dir.path().join("certs");
    std::fs::create_dir(&no_folder).unwrap();

    let mut octo = Command::new(env!("CARGO_BIN_EXE_octo"))
        .env("SSL_CERT_FILE", &no_certificates)
        .env("SSL_CERT_DIR", &no_folder)
        .env("OCTO_SETTINGS_PATH", dir.path().join("settings.json"))
        .env("ASPNETCORE_URLS", "http://127.0.0.1:0")
        .env("RUST_BACKTRACE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("octo starts");

    // It stops by itself at once; a start that went on to serve is killed and fails the test.
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = octo.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            octo.kill().ok();
            octo.wait().ok();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stdout = String::new();
    let mut stderr = String::new();
    octo.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
    octo.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    let status = status.unwrap_or_else(|| panic!("octo kept running; stdout:\n{stdout}\nstderr:\n{stderr}"));

    assert_eq!(
        status.code(),
        Some(octo::host::SYSTEM_SETUP_EXIT),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let lines: Vec<&str> = stdout.lines().chain(stderr.lines()).collect();
    assert_eq!(lines.len(), 1, "one line, nothing else: {lines:#?}");
    let line = lines[0];
    assert!(line.contains("Octo can't start"), "{line}");
    assert!(
        line.contains("No CA certificates were loaded from the system"),
        "{line}"
    );
    assert!(line.contains("apt install ca-certificates"), "{line}");
    assert!(!line.contains("panicked"), "{line}");
}
