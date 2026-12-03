#![allow(clippy::string_slice)]

use super::signature::{fold_panic_message, normalize_panic_file, server_panic_signature};

#[test]
fn crash_reports_panic_message_folding() {
    assert_eq!(
        fold_panic_message("index 7 out of range for length 12"),
        "index # out of range for length #"
    );
    assert_eq!(
        fold_panic_message("lost track 3f2a9c1e-7b64-4d0a-9e51-0c8d2b7a6f14 at 0x7ffd12ab"),
        "lost track # at #"
    );
    assert_eq!(fold_panic_message("hash deadbeef01 and abc"), "hash # and abc");
    assert_eq!(fold_panic_message("no digits, 2 words"), "no digits, # words");
    assert_eq!(fold_panic_message("utf8 and v2"), "utf# and v#");
    assert_eq!(fold_panic_message("first\nsecond 9"), "first");
    assert_eq!(fold_panic_message("  padded 5  "), "padded #");
}

#[test]
fn crash_reports_panic_message_backticks_and_quotes() {
    assert_eq!(
        fold_panic_message("called `Result::unwrap()` on an `Err` value: 5"),
        "called <text> value: #"
    );
    assert_eq!(fold_panic_message("`Don't panic 3` happened"), "<text> happened");
    assert_eq!(fold_panic_message("one ` tick 4"), "one ` tick #");
    assert_eq!(
        fold_panic_message("cannot open \"/srv/x/a b.flac\" now"),
        "cannot open <text> now"
    );
    assert_eq!(fold_panic_message("got 'abc def' twice"), "got <text> twice");
    assert_eq!(fold_panic_message("Don't open 4 files"), "Don't open # files");
    assert_eq!(fold_panic_message("a `x` b `y` c 9"), "a <text> c #");
}

#[test]
fn crash_reports_panic_file_normalized() {
    assert_eq!(
        normalize_panic_file(
            "/rustc/90b35a6239c3d8bdabc530a6a0816f7ff89a0aaf/library/core/src/option.rs:1005:5"
        ),
        "library/core/src/option.rs"
    );
    assert_eq!(
        normalize_panic_file(
            "/root/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.43.0/src/runtime/task.rs:12:9"
        ),
        "tokio/src/runtime/task.rs"
    );
    assert_eq!(
        normalize_panic_file(
            "C:\\Users\\a\\.cargo\\registry\\src\\index.crates.io-6f17d22bba15001f\\base64-0.22.1\\src\\lib.rs:3"
        ),
        "base64/src/lib.rs"
    );
    assert_eq!(
        normalize_panic_file("crates/octo/src/services/x.rs:44:13"),
        "crates/octo/src/services/x.rs"
    );
    assert_eq!(
        normalize_panic_file("crates\\octo\\src\\y.rs"),
        "crates/octo/src/y.rs"
    );
    assert_eq!(normalize_panic_file("src/main.rs"), "src/main.rs");
}

#[test]
fn crash_reports_server_panic_signature() {
    let a = server_panic_signature("crates/octo/src/x.rs:44:13", "index 7 out of range for length 12");
    let b = server_panic_signature("crates/octo/src/x.rs:90:1", "index 9 out of range for length 3");
    let c = server_panic_signature("crates/octo/src/y.rs:44:13", "index 7 out of range for length 12");
    assert_eq!(a.len(), 16);
    assert!(
        a.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    assert_eq!(a, b, "line numbers and counts do not split a group");
    assert_ne!(a, c, "another file is another group");
    assert_eq!(
        a,
        server_panic_signature(
            "crates/octo/src/x.rs",
            "index 7 out of range for length 12\nstack backtrace:"
        )
    );
}
