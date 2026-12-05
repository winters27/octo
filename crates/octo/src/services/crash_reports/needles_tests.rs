#![allow(clippy::string_slice)]

use super::needles::{
    FolderInputs, NeedleSources, host_only, scrub_server_tail, scrub_server_text, scrub_upload_text,
    server_needles, upload_folders,
};

#[test]
fn crash_reports_upload_folders() {
    let inputs = FolderInputs {
        effective_download: "/downloads//".into(),
        raw_download: "/downloads".into(),
        library: "/srv/media (flac)".into(),
        members: Some("/".into()),
    };
    assert_eq!(
        upload_folders(&inputs),
        vec!["/srv/media (flac)".to_string(), "/downloads".to_string()]
    );
    let none = FolderInputs {
        effective_download: String::new(),
        raw_download: "relative/path".into(),
        library: "/".into(),
        members: None,
    };
    assert!(upload_folders(&none).is_empty());
    let members = FolderInputs {
        members: Some("/family/members/".into()),
        ..FolderInputs::default()
    };
    assert_eq!(upload_folders(&members), vec!["/family/members".to_string()]);
}

#[test]
fn crash_reports_folder_with_spaces_and_parentheses_is_scrubbed() {
    let folders = upload_folders(&FolderInputs {
        library: "/srv/media (flac)".into(),
        ..FolderInputs::default()
    });
    let out = scrub_upload_text("at /srv/media (flac)/Rock/a.flac end", &folders, None);
    assert!(!out.contains("Rock"), "{out}");
    assert!(out.contains("<path>"), "{out}");
    let own = scrub_server_text("read /srv/media (flac)/Rock/a.flac: denied", &folders, &[], None);
    assert!(!own.contains("Rock"), "{own}");
    assert!(own.contains("denied"), "{own}");
}

#[test]
fn crash_reports_host_only() {
    assert_eq!(
        host_only("https://u:p@Music.Example.com:4533/path?x#y"),
        "Music.Example.com"
    );
    assert_eq!(host_only("[::1]:4533"), "::1");
    assert_eq!(host_only("host:80"), "host");
    assert_eq!(host_only("http://[fe80::1]/x"), "fe80::1");
    assert_eq!(host_only("  plain  "), "plain");
}

#[test]
fn crash_reports_server_needles() {
    let sources = NeedleSources {
        users: vec!["brandon_w".into(), "bw".into(), "Octo".into(), "BRANDON_W".into()],
        soulseek_user: Some("slsk_brandon".into()),
        last_fm_user: Some("fm_brandon".into()),
        devices: vec!["Den Phone".into(), "iPhone".into()],
        hosts: vec!["https://music.example.com:4533".into()],
        computers: vec!["BRANDON-PC".into(), "fedora".into()],
        os_release_id: Some("fedora".into()),
    };
    assert_eq!(
        server_needles(&sources),
        vec![
            "server:music.example.com".to_string(),
            "server:example.com".to_string(),
            "user:brandon_w".to_string(),
            "user:slsk_brandon".to_string(),
            "user:fm_brandon".to_string(),
            "user:Den Phone".to_string(),
            "user:BRANDON-PC".to_string(),
        ]
    );
    assert!(server_needles(&NeedleSources::default()).is_empty());
    let solo = NeedleSources {
        soulseek_user: Some("ab".into()),
        ..NeedleSources::default()
    };
    assert!(
        server_needles(&solo).is_empty(),
        "a name under three units is never a needle"
    );
}

#[test]
fn crash_reports_server_text_scrub() {
    let needles = vec!["user:brandon_w".to_string()];
    let out = scrub_server_text("user brandon_w read /music/a.flac: boom", &[], &needles, None);
    assert!(!out.contains("brandon_w"), "{out}");
    assert!(out.contains("boom"), "{out}");
    let tail = scrub_server_tail(
        "2026-12-03T10:00:00Z INFO fine\n2026-12-03T10:00:01Z WARN brandon_w slow\n",
        &[],
        &needles,
        None,
    );
    assert!(tail.contains("WARN"), "{tail}");
    assert!(!tail.contains("INFO"), "{tail}");
    assert!(!tail.contains("brandon_w"), "{tail}");
}
