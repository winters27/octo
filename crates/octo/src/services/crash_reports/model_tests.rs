#![allow(clippy::string_slice)]

use super::model::{
    NewReport, Refusal, UploadBody, clean_token, cut_at_word, cut_bytes, cut_units, download_file_name,
    normalize_id, parse_issue_link, parse_upload, prepare_upload, single_line, tail_units, units,
};
use super::needles::scrub_upload_text;

const ID: &str = "3f2a9c1e-7b64-4d0a-9e51-0c8d2b7a6f14";

fn body_json(overrides: &[(&str, serde_json::Value)]) -> Vec<u8> {
    let mut body = serde_json::json!({
        "schema": 1,
        "id": ID,
        "platform": "android",
        "os": null,
        "appVersion": "1.14.0",
        "build": "1140",
        "system": "Android 15, Pixel 8",
        "kind": "crash",
        "happenedAt": "2026-12-03T10:15:30+00:00",
        "signature": "a1b2c3d4e5f60718",
        "title": "Android 1.14.0: NullPointerException in Player.start",
        "problem": "NullPointerException",
        "place": "Player.start",
        "message": "boom",
        "top": ["at a.b.C.d(C.java:1)"],
        "details": "Crash:\nboom\n"
    });
    if let Some(map) = body.as_object_mut() {
        for (key, value) in overrides {
            map.insert((*key).to_string(), value.clone());
        }
    }
    serde_json::to_vec(&body).unwrap_or_default()
}

fn identity(text: &str) -> String {
    text.to_string()
}

fn prepare(overrides: &[(&str, serde_json::Value)]) -> Result<NewReport, Refusal> {
    let body: UploadBody = parse_upload(&body_json(overrides))?;
    prepare_upload(body, "alex", &identity)
}

fn refusal(overrides: &[(&str, serde_json::Value)]) -> String {
    match prepare(overrides) {
        Ok(_) => String::from("accepted"),
        Err(refusal) => refusal.0,
    }
}

#[test]
fn crash_reports_structural_faults_refused() {
    assert!(prepare(&[]).is_ok());
    assert_eq!(refusal(&[("schema", serde_json::json!(2))]), "schema must be 1.");
    assert_eq!(
        refusal(&[("schema", serde_json::json!("1"))]),
        "schema must be 1."
    );
    assert_eq!(
        refusal(&[("schema", serde_json::Value::Null)]),
        "schema must be 1."
    );
    assert_eq!(refusal(&[("id", serde_json::json!("nope"))]), "id is not a UUID.");
    assert_eq!(refusal(&[("id", serde_json::Value::Null)]), "id is missing.");
    assert_eq!(
        refusal(&[("platform", serde_json::json!("palm"))]),
        "platform must be android, desktop or iphone."
    );
    assert_eq!(
        refusal(&[("kind", serde_json::json!("panic"))]),
        "kind panic is not allowed for android."
    );
    assert_eq!(
        refusal(&[
            ("platform", serde_json::json!("iphone")),
            ("kind", serde_json::json!("native"))
        ]),
        "kind native is not allowed for iphone."
    );
    assert_eq!(
        refusal(&[("os", serde_json::json!("windows"))]),
        "os must be null unless the platform is desktop."
    );
    assert_eq!(
        refusal(&[
            ("platform", serde_json::json!("desktop")),
            ("kind", serde_json::json!("panic"))
        ]),
        "os must be windows, linux or mac for desktop."
    );
    assert_eq!(
        refusal(&[
            ("platform", serde_json::json!("desktop")),
            ("kind", serde_json::json!("panic")),
            ("os", serde_json::json!("beos"))
        ]),
        "os must be windows, linux or mac for desktop."
    );
    let desktop = prepare(&[
        ("platform", serde_json::json!("desktop")),
        ("kind", serde_json::json!("panic")),
        ("os", serde_json::json!("linux")),
    ]);
    assert_eq!(desktop.map(|report| report.os), Ok(Some("linux".to_string())));
    for bad in [
        "A1B2C3D4E5F60718",
        "a1b2c3d4e5f6071",
        "a1b2c3d4e5f607189",
        "g1b2c3d4e5f60718",
    ] {
        assert_eq!(
            refusal(&[("signature", serde_json::json!(bad))]),
            "signature must be 16 lowercase hex characters.",
            "{bad}"
        );
    }
    assert_eq!(
        refusal(&[("happenedAt", serde_json::json!("yesterday"))]),
        "happenedAt is not a date and time."
    );
    for field in [
        "system",
        "title",
        "problem",
        "place",
        "details",
        "appVersion",
        "build",
        "top",
    ] {
        assert_eq!(
            refusal(&[(field, serde_json::Value::Null)]),
            format!("{field} is missing."),
            "{field}"
        );
    }
    assert_eq!(
        parse_upload(b"not json").map(|_| ()),
        Err(Refusal("The report is not valid JSON.".to_string()))
    );
}

#[test]
fn crash_reports_long_fields_cut() {
    let long_title = format!("{} {}", "word".repeat(20), "tail ".repeat(40));
    let long_problem = "p".repeat(500);
    let long_message = format!("{} end", "m".repeat(1_200));
    let top: Vec<serde_json::Value> = (0..40)
        .map(|i| serde_json::json!(format!("{i} {}", "t".repeat(400))))
        .collect();
    let report = prepare(&[
        ("title", serde_json::json!(long_title)),
        ("problem", serde_json::json!(long_problem)),
        ("place", serde_json::json!("q".repeat(300))),
        ("message", serde_json::json!(long_message)),
        ("top", serde_json::Value::Array(top)),
        ("system", serde_json::json!(format!("S{}", "y".repeat(200)))),
        ("details", serde_json::json!("d\u{e9}".repeat(300_000))),
    ])
    .expect("an accepted report");
    assert!(units(&report.title) <= 120);
    assert!(!report.title.ends_with(' '));
    assert_eq!(units(&report.problem), 200);
    assert_eq!(units(&report.place), 200);
    assert_eq!(report.message.as_deref().map(units), Some(1_000));
    assert_eq!(report.top.len(), 24);
    assert!(report.top.iter().all(|line| units(line) <= 300));
    assert_eq!(units(&report.system), 120);
    assert!(report.details.len() <= 400_000);
    assert!(report.details.len() > 399_990);
    assert!(report.details.chars().all(|c| c == 'd' || c == '\u{e9}'));

    let marker = |text: &str| text.replace("alex", "<user>");
    let body: UploadBody = parse_upload(&body_json(&[(
        "message",
        serde_json::json!(format!("{} alex {}", "m".repeat(990), "z".repeat(20))),
    )]))
    .expect("a body");
    let scrubbed = prepare_upload(body, "alex", &marker).expect("a report");
    let message = scrubbed.message.expect("a message");
    assert!(
        message.contains("<user>"),
        "scrubbed before cut, so the marker is whole or absent"
    );
    assert!(!message.contains("alex"));
    assert_eq!(scrubbed.user, "alex");
}

#[test]
fn crash_reports_versions_cleaned() {
    let report = prepare(&[
        ("appVersion", serde_json::json!("1.14.0 beta/2\u{e9}+rc-1")),
        ("build", serde_json::json!("12 34+5")),
    ])
    .expect("a report");
    assert_eq!(report.app_version, "1.14.0_beta_2_+rc-1");
    assert_eq!(report.build, "12_34_5");
    assert_eq!(clean_token(&"1".repeat(60), true, 40).len(), 40);
    assert_eq!(clean_token(&"2".repeat(60), false, 20).len(), 20);
    assert_eq!(clean_token("a+b-c", false, 20), "a_b_c");
    assert_eq!(clean_token("a+b-c", true, 20), "a+b-c");
}

#[test]
fn crash_reports_message_nullable() {
    assert_eq!(
        prepare(&[("message", serde_json::Value::Null)]).map(|r| r.message),
        Ok(None)
    );
    assert_eq!(
        prepare(&[("message", serde_json::json!("   \n "))]).map(|r| r.message),
        Ok(None)
    );
    assert_eq!(
        prepare(&[("message", serde_json::json!("boom"))]).map(|r| r.message),
        Ok(Some("boom".to_string()))
    );
    let body: UploadBody =
        parse_upload(&body_json(&[("message", serde_json::json!("alex"))])).expect("a body");
    let emptied = prepare_upload(body, "alex", &|_: &str| String::new()).expect("a report");
    assert_eq!(emptied.message, None);
}

#[test]
fn crash_reports_upload_patterns_only() {
    let text = "Crash:\nat /storage/emulated/0/Music/song.flac\nfetch https://music.example.com/api/x?token=abc123\n";
    let scrubbed = scrub_upload_text(text, &[], None);
    assert!(!scrubbed.contains("example.com"), "{scrubbed}");
    assert!(!scrubbed.contains("abc123"), "{scrubbed}");
    assert!(scrubbed.starts_with("Crash:\n"));
    assert_eq!(
        scrub_upload_text("plain words only", &[], None),
        "plain words only"
    );
}

#[test]
fn crash_reports_upload_keeps_device_paths() {
    let kept = [
        "ANR in com.octo.player (com.octo.player/.MainActivity)",
        "Reason: Input dispatching timed out (/api/apps/library/sync)",
        "at com.octo.Db.open(/data/app/~~xyz==/com.octo.player-1/base.apk)",
        "see /database and /musicbrainz",
    ];
    for line in kept {
        let out = scrub_upload_text(line, &[], None);
        for word in [
            "/api/apps/",
            "/database",
            "/musicbrainz",
            "/data/app/",
            "com.octo.player",
        ] {
            if line.contains(word) {
                assert!(out.contains(word), "{word} lost from {line:?}: {out:?}");
            }
        }
    }
    let library = vec!["/data".to_string()];
    let out = scrub_upload_text("at /data/app/~~x/base.apk and /data/Rock/a.flac", &library, None);
    assert!(out.contains("/data/app/~~x/base.apk"), "{out}");
    assert!(!out.contains("Rock"), "{out}");
}

#[test]
fn crash_reports_issue_link_forms() {
    let app = "winters27/octo-player";
    let server = "winters27/octo";
    assert_eq!(parse_issue_link("31", app), Some((app.to_string(), 31)));
    assert_eq!(parse_issue_link(" #31 ", server), Some((server.to_string(), 31)));
    assert_eq!(
        parse_issue_link("https://github.com/winters27/octo/issues/9", app),
        Some((server.to_string(), 9))
    );
    assert_eq!(
        parse_issue_link(
            "HTTPS://GitHub.com/Winters27/Octo-Player/issues/12/?x=1#issuecomment-2",
            server
        ),
        Some((app.to_string(), 12))
    );
    assert_eq!(
        parse_issue_link("https://github.com/winters27/octo-player/issues/7///", server),
        Some((app.to_string(), 7))
    );
    for bad in [
        "",
        "#",
        "0",
        "#0",
        "12345678901",
        "abc",
        "https://github.com/winters27/octo/pull/3",
        "https://github.com/other/octo/issues/3",
        "https://github.com/winters27/other/issues/3",
        "https://github.com/winters27/octo/issues/",
        "https://github.com/winters27/octo/issues/x",
        "https://example.com/winters27/octo/issues/3",
        "http://github.com/winters27/octo/issues/3",
        "-5",
        "3.5",
    ] {
        assert_eq!(parse_issue_link(bad, app), None, "{bad:?}");
    }
    assert_eq!(
        parse_issue_link("1234567890", app),
        Some((app.to_string(), 1_234_567_890))
    );
}

#[test]
fn crash_reports_id_forms_normalized() {
    let canonical = ID.to_string();
    assert_eq!(normalize_id(ID), Some(canonical.clone()));
    assert_eq!(normalize_id(&ID.to_uppercase()), Some(canonical.clone()));
    assert_eq!(normalize_id(&format!("{{{ID}}}")), Some(canonical.clone()));
    assert_eq!(normalize_id(&ID.replace('-', "")), Some(canonical.clone()));
    assert_eq!(normalize_id(&format!("urn:uuid:{ID}")), Some(canonical.clone()));
    assert_eq!(normalize_id(&format!("  {ID}\n")), Some(canonical));
    assert_eq!(normalize_id(""), None);
    assert_eq!(normalize_id("../../etc/passwd"), None);
    assert_eq!(normalize_id("3f2a9c1e"), None);
    let upper = prepare(&[("id", serde_json::json!(ID.to_uppercase()))]).expect("a report");
    assert_eq!(upper.id, ID);
    let braced = prepare(&[("id", serde_json::json!(format!("{{{ID}}}")))]).expect("a report");
    assert_eq!(braced.id, ID);
}

#[test]
fn crash_reports_cut_helpers() {
    assert_eq!(units("a\u{e9}\u{1F3B5}"), 4);
    assert_eq!(cut_units("a\u{1F3B5}b", 2), "a");
    assert_eq!(cut_units("a\u{1F3B5}b", 3), "a\u{1F3B5}");
    assert_eq!(cut_units("abc", 0), "");
    assert_eq!(tail_units("a\u{1F3B5}b", 2), "b");
    assert_eq!(tail_units("a\u{1F3B5}b", 3), "\u{1F3B5}b");
    assert_eq!(cut_bytes("a\u{e9}b", 2), "a");
    assert_eq!(cut_bytes("a\u{e9}b", 3), "a\u{e9}");
    assert_eq!(cut_bytes("abc", 10), "abc");
    assert_eq!(cut_at_word("one two three", 13), "one two three");
    assert_eq!(cut_at_word("one two three", 9), "one two");
    assert_eq!(cut_at_word("one two three", 7), "one two");
    assert_eq!(cut_at_word("one two three", 8), "one two");
    assert_eq!(cut_at_word("one two  three", 8), "one two");
    assert_eq!(cut_at_word("onetwothree four", 6), "onetwo");
    assert_eq!(cut_at_word(" onetwothree", 6), " onetw");
    assert_eq!(single_line(" a\r\nb\tc\u{2028}d "), "a  b c d");
    assert_eq!(
        download_file_name("a1b2c3d4e5f60718", 1_796_299_200_000),
        "octo-crash-a1b2c3d4e5f60718-2026-12-03.txt"
    );
}
