//! Tests for the AcoustID account link: its answers read, the address and device name shaped to
//! AcoustID's rules, each answer applied only to the key it was about, the private file, the
//! keyless record, the code's time by Octo's own clock, and the dashboard's view of every state.

use serde_json::json;

use super::*;

fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("a test time")
        .with_timezone(&Utc)
}

fn fixed(text: &'static str) -> Clock {
    Arc::new(move || utc(text))
}

fn new_link_for(key: &str) -> NewLink {
    NewLink {
        key: key.into(),
        code: "ABC123".into(),
        url: "https://acoustid.org/link?code=ABC123".into(),
        expires_utc: utc("2026-12-01T00:15:00Z"),
    }
}

fn pending(link: &AcoustIdLink, key: &str) -> Asked {
    link.begin(new_link_for(key), "app-fp", Some("Octo at nas".into()));
    Asked {
        key: key.into(),
        kind: LinkKind::Pending,
    }
}

#[test]
fn the_answers_are_read() {
    let answer = json!({"status": "ok", "user": {"apikey": "K1", "link": {
        "code": "ABC123", "url": "https://acoustid.org/link?code=ABC123",
        "expires": "2026-12-01T00:15:00+01:00"}}});
    let read = new_link(&answer).expect("a new link");
    assert_eq!(read.key, "K1");
    assert_eq!(read.code, "ABC123");
    assert_eq!(read.expires_utc, utc("2026-11-30T23:15:00Z"));
    for broken in [
        json!({"user": {"apikey": "", "link": {"code": "C", "expires": "2026-12-01T00:15:00Z"}}}),
        json!({"user": {"apikey": "K", "link": {"code": " ", "expires": "2026-12-01T00:15:00Z"}}}),
        json!({"user": {"apikey": "K", "link": {"code": "C", "expires": "soon"}}}),
        json!({"status": "error", "error": {"code": 4}}),
    ] {
        assert!(new_link(&broken).is_none(), "{broken}");
    }

    let word = |state: &str| status_word(&json!({"key": {"state": state}}));
    assert_eq!(word("pending"), Some(StatusWord::Pending));
    assert_eq!(word("approved"), Some(StatusWord::Approved));
    assert_eq!(word("declined"), Some(StatusWord::Ended(EndedHow::Declined)));
    assert_eq!(word("expired"), Some(StatusWord::Ended(EndedHow::Expired)));
    assert_eq!(word("revoked"), Some(StatusWord::Ended(EndedHow::Revoked)));
    assert_eq!(word("unknown"), Some(StatusWord::Ended(EndedHow::Unknown)));
    assert_eq!(word("sleeping"), None);
    assert_eq!(status_word(&json!({"status": "error"})), None);
}

/// The return address is kept only when AcoustID takes it, and the device names the host unless it
/// is the machine itself.
#[test]
fn the_return_address_and_device_are_shaped_to_acoustids_rules() {
    assert_eq!(
        shape_return_url("http://nas:8095/admin/#soulseek").as_deref(),
        Some("http://nas:8095/admin/#soulseek")
    );
    assert_eq!(
        shape_return_url("https://music.example.org/admin/#soulseek").as_deref(),
        Some("https://music.example.org/admin/#soulseek")
    );
    let long = format!("https://a.example/{}", "x".repeat(RETURN_URL_MOST));
    for bad in [
        "ftp://nas/admin/",
        "javascript:alert(1)",
        "http://user@nas/admin/",
        "http://nas\\evil/admin/",
        "http://nas/ad\u{7}min/",
        "http://nas/ädmin/",
        "",
        long.as_str(),
    ] {
        assert_eq!(shape_return_url(bad), None, "{bad:?}");
    }
    assert_eq!(
        shape_return_url("http://nas/a@b/").as_deref(),
        Some("http://nas/a@b/"),
        "an @ after the host is fine"
    );

    assert_eq!(device_name(Some("http://nas:8095/admin/")), "Octo at nas:8095");
    assert_eq!(
        device_name(Some("https://music.example.org/admin/")),
        "Octo at music.example.org"
    );
    for loopback in [
        "http://localhost:8095/",
        "http://127.0.0.1:8095/",
        "http://[::1]:8095/",
    ] {
        assert_eq!(device_name(Some(loopback)), "Octo", "{loopback}");
    }
    assert_eq!(device_name(None), "Octo");
    let host = "h".repeat(120);
    let named = device_name(Some(&format!("http://{host}.example/")));
    assert_eq!(named.chars().count(), DEVICE_MOST);
    assert!(named.starts_with("Octo at hhh"));
}

/// Waiting links are asked every 5 s until the code's time, then from a minute doubling to ten;
/// a refused connected key waits ten minutes doubling to six hours.
#[test]
fn the_waits_double_up_to_their_caps() {
    let mut late = None;
    let mut waits = Vec::new();
    for _ in 0..6 {
        let next = late_poll_after(late);
        waits.push(next.as_secs());
        late = Some(next);
    }
    assert_eq!(waits, [60, 120, 240, 480, 600, 600]);
    let mut retry = None;
    let mut waits = Vec::new();
    for _ in 0..8 {
        let next = linked_retry_after(retry);
        waits.push(next.as_secs() / 60);
        retry = Some(next);
    }
    assert_eq!(waits, [10, 20, 40, 80, 160, 320, 360, 360]);
}

/// The code's time left is read from Octo's own clock: an hour-old code has none, a minute-old one
/// fourteen minutes, and a code from the future never more than the code life.
#[test]
fn the_codes_time_is_read_from_octos_own_clock() {
    let now = utc("2026-12-01T12:00:00Z");
    assert_eq!(code_time_left(utc("2026-12-01T11:00:00Z"), now), Duration::ZERO);
    assert_eq!(
        code_time_left(utc("2026-12-01T11:59:00Z"), now),
        Duration::from_secs(14 * 60)
    );
    assert_eq!(code_time_left(utc("2026-12-01T13:00:00Z"), now), CODE_LIFE);
}

/// Approved moves a waiting link to connected; declined, expired, revoked and unknown each end it,
/// with no key left in the file; a word about another key, or asked in another state, changes
/// nothing; and so do the words that do not end a link.
#[tokio::test]
async fn each_word_applies_only_to_the_key_it_was_about() {
    for how in [
        EndedHow::Declined,
        EndedHow::Expired,
        EndedHow::Revoked,
        EndedHow::Unknown,
    ] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let link = AcoustIdLink::new(fixed("2026-12-01T00:00:00Z"));
        link.load(link_file(dir.path()));
        let asked = pending(&link, "K1");
        assert!(link.apply(&asked, StatusWord::Ended(how)));
        assert_eq!(link.state().kind(), LinkKind::Ended);
        let file = std::fs::read_to_string(link_file(dir.path())).expect("saved");
        assert!(!file.contains("K1"), "{how:?}: {file}");
        assert!(
            matches!(link.state(), LinkState::Ended { how: ended, was_approved: false, .. } if ended == how)
        );
    }

    let link = AcoustIdLink::new(fixed("2026-12-01T00:00:00Z"));
    let asked = pending(&link, "K1");
    assert!(!link.apply(&asked, StatusWord::Pending));
    let old = Asked {
        key: "K0".into(),
        kind: LinkKind::Pending,
    };
    assert!(
        !link.apply(&old, StatusWord::Approved),
        "a late answer for an old key"
    );
    assert_eq!(link.state().kind(), LinkKind::Pending);
    assert!(link.apply(&asked, StatusWord::Approved));
    assert_eq!(link.state().kind(), LinkKind::Approved);
    assert!(
        !link.apply(&asked, StatusWord::Ended(EndedHow::Revoked)),
        "asked while waiting"
    );
    let connected = Asked {
        key: "K1".into(),
        kind: LinkKind::Approved,
    };
    assert!(
        !link.apply(&connected, StatusWord::Pending),
        "an approved key never goes back"
    );
    assert!(!link.apply(&connected, StatusWord::Approved));
    assert!(link.apply(&connected, StatusWord::Ended(EndedHow::Revoked)));
    assert!(matches!(
        link.state(),
        LinkState::Ended {
            was_approved: true,
            ..
        }
    ));
}

/// Cancel, Disconnect and Clear act only in their own state.
#[test]
fn cancel_disconnect_and_clear_act_only_in_their_own_state() {
    let link = AcoustIdLink::new(fixed("2026-12-01T00:00:00Z"));
    let asked = pending(&link, "K1");
    assert!(!link.disconnect());
    assert!(!link.clear());
    assert!(link.apply(&asked, StatusWord::Approved));
    assert!(!link.cancel(), "a stale tab never drops a connected link");
    assert_eq!(link.state().kind(), LinkKind::Approved);
    assert!(link.disconnect());
    assert_eq!(link.state(), LinkState::Idle);

    let asked = pending(&link, "K2");
    assert!(link.cancel());
    assert_eq!(link.state(), LinkState::Idle);
    assert!(
        !link.apply(&asked, StatusWord::Approved),
        "a late approval after Cancel"
    );

    let asked = pending(&link, "K3");
    link.apply(&asked, StatusWord::Ended(EndedHow::Declined));
    assert!(!link.cancel());
    assert!(link.clear());
    assert_eq!(link.state(), LinkState::Idle);
}

/// The file holds the key (it is the only place it is kept), only its owner can read it, a debug
/// print never shows it, and it loads back with its keyless record.
#[tokio::test]
async fn the_file_keeps_the_key_privately_and_loads_back() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = link_file(dir.path());
    let link = AcoustIdLink::new(fixed("2026-12-01T00:00:00Z"));
    link.load(path.clone());
    let asked = pending(&link, "SECRET-KEY");
    link.apply(&asked, StatusWord::Approved);
    assert!(link.set_keyless("app-fp", KeylessState::Needed));
    assert!(
        !link.set_keyless("app-fp", KeylessState::Needed),
        "the same record is not saved again"
    );
    assert!(link.saved());
    let file = std::fs::read_to_string(&path).expect("saved");
    assert!(file.contains("SECRET-KEY"), "{file}");
    assert!(!format!("{:?}", link.state()).contains("SECRET-KEY"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).expect("exists").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let again = AcoustIdLink::new(fixed("2026-12-01T00:00:00Z"));
    again.load(path.clone());
    assert_eq!(again.state(), link.state());
    assert_eq!(again.keyless_for("app-fp"), Some(KeylessState::Needed));
    assert_eq!(
        again.keyless_for("other-fp"),
        None,
        "another application key starts unknown"
    );

    std::fs::write(&path, r#"{"link":{"state":"idle"}}"#).expect("an older file");
    let older = AcoustIdLink::new(fixed("2026-12-01T00:00:00Z"));
    older.load(path);
    assert_eq!(older.keyless_for("app-fp"), None, "no record in an older file");
}

/// A file that does not parse, or is not UTF-8, is an idle link; one that cannot be read is never
/// written over, and the link says it was not saved.
#[test]
fn a_bad_file_starts_idle_and_an_unreadable_one_is_never_written() {
    for bytes in [b"{not json".to_vec(), vec![0xff, 0xfe, 0x00]] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = link_file(dir.path());
        std::fs::write(&path, bytes).expect("a bad file");
        let link = AcoustIdLink::new(fixed("2026-12-01T00:00:00Z"));
        link.load(path.clone());
        assert_eq!(link.state(), LinkState::Idle);
        pending(&link, "K1");
        assert!(link.saved());
        assert!(std::fs::read_to_string(&path).expect("written").contains("K1"));
    }

    let dir = tempfile::tempdir().expect("a temp dir");
    let path = link_file(dir.path());
    std::fs::create_dir(&path).expect("a folder where the file goes");
    let link = AcoustIdLink::new(fixed("2026-12-01T00:00:00Z"));
    link.load(path.clone());
    pending(&link, "K1");
    assert!(!link.saved());
    assert_eq!(link.state().kind(), LinkKind::Pending, "kept in memory");
    assert!(path.is_dir(), "never written over");
}

/// A waiting link saved an hour ago has no code time left when it loads; one saved a minute ago
/// has fourteen minutes.
#[tokio::test(start_paused = true)]
async fn a_waiting_link_loads_with_the_codes_time_left() {
    for (now, ran_out, left) in [
        ("2026-12-01T01:00:00Z", true, Duration::ZERO),
        ("2026-12-01T00:01:00Z", false, Duration::from_secs(14 * 60)),
    ] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = link_file(dir.path());
        let link = AcoustIdLink::new(fixed("2026-12-01T00:00:00Z"));
        link.load(path.clone());
        pending(&link, "K1");
        let clock: Clock = Arc::new(move || utc(now));
        let loaded = AcoustIdLink::new(clock);
        loaded.load(path);
        assert_eq!(loaded.code_ran_out(), ran_out, "{now}");
        let deadline = loaded.deadline().expect("a waiting link");
        assert_eq!(deadline - Instant::now(), left, "{now}");
    }
}

/// Every change moves the generation; a change that is not made does not.
#[test]
fn every_change_moves_the_generation() {
    let link = AcoustIdLink::new(fixed("2026-12-01T00:00:00Z"));
    let seen = link.subscribe();
    let start = *seen.borrow();
    let asked = pending(&link, "K1");
    assert_eq!(*seen.borrow(), start + 1);
    link.apply(&asked, StatusWord::Pending);
    link.disconnect();
    assert_eq!(*seen.borrow(), start + 1);
    link.cancel();
    assert_eq!(*seen.borrow(), start + 2);
}

fn inputs<'a>(state: &'a LinkState) -> ViewInputs<'a> {
    ViewInputs {
        off: false,
        has_app_key: true,
        app_keys_refused: false,
        pasted_set: false,
        pasted_refused: false,
        state,
        code_ran_out: false,
        heart_app_fp: Some("app-fp"),
        linked_refused: false,
        needs_user_key: false,
        own_app_key_set: false,
        can_connect: true,
        now_utc: utc("2026-12-01T00:00:00Z"),
        required_from: utc("2027-01-01T00:00:00Z"),
        saved: true,
    }
}

/// The view's state is the first that holds, in its order, and it carries only what the dashboard
/// shows: never the key.
#[test]
fn the_view_names_the_first_state_that_holds() {
    let pending_link = LinkState::Pending {
        key: "SECRET".into(),
        app: "app-fp".into(),
        code: "ABC123".into(),
        url: "https://evil.example/".into(),
        expires_utc: utc("2026-12-01T00:15:00Z"),
        device: Some("Octo at nas".into()),
        requested_utc: utc("2026-12-01T00:00:00Z"),
    };
    let approved = LinkState::Approved {
        key: "SECRET".into(),
        app: "app-fp".into(),
        device: Some("Octo at nas".into()),
        approved_utc: utc("2026-12-01T00:01:00Z"),
    };
    let other_app = LinkState::Approved {
        key: "SECRET".into(),
        app: "older-fp".into(),
        device: None,
        approved_utc: utc("2026-12-01T00:01:00Z"),
    };
    let ended = |how, was_approved| LinkState::Ended {
        how,
        was_approved,
        at_utc: utc("2026-12-01T00:02:00Z"),
    };
    let idle = LinkState::Idle;
    let declined = ended(EndedHow::Declined, false);
    let expired = ended(EndedHow::Expired, true);
    let revoked = ended(EndedHow::Revoked, true);
    let unknown = ended(EndedHow::Unknown, false);

    let cases: Vec<(ViewInputs<'_>, &str)> = vec![
        (
            ViewInputs {
                off: true,
                ..inputs(&approved)
            },
            "off",
        ),
        (
            ViewInputs {
                has_app_key: false,
                ..inputs(&approved)
            },
            "noAppKey",
        ),
        (
            ViewInputs {
                app_keys_refused: true,
                ..inputs(&approved)
            },
            "appKeyRefused",
        ),
        (
            ViewInputs {
                pasted_set: true,
                ..inputs(&approved)
            },
            "pasted",
        ),
        (inputs(&approved), "connected"),
        (
            ViewInputs {
                linked_refused: true,
                ..inputs(&approved)
            },
            "notTaking",
        ),
        (inputs(&other_app), "otherApp"),
        (
            ViewInputs {
                heart_app_fp: Some("new-fp"),
                ..inputs(&pending_link)
            },
            "otherApp",
        ),
        (inputs(&pending_link), "pending"),
        (
            ViewInputs {
                code_ran_out: true,
                ..inputs(&pending_link)
            },
            "checking",
        ),
        (
            ViewInputs {
                pasted_set: true,
                pasted_refused: true,
                ..inputs(&idle)
            },
            "pastedRefused",
        ),
        (
            ViewInputs {
                pasted_set: true,
                pasted_refused: true,
                ..inputs(&declined)
            },
            "pastedRefused",
        ),
        (inputs(&declined), "declined"),
        (inputs(&expired), "expired"),
        (inputs(&revoked), "revoked"),
        (inputs(&unknown), "unknown"),
        (inputs(&idle), "idle"),
    ];
    for (inputs, state) in cases {
        let view = view(&inputs);
        assert_eq!(view.state, state, "{:?}", inputs.state);
        let printed = serde_json::to_string(&view).expect("serializes");
        assert!(!printed.contains("SECRET"), "{printed}");
    }

    let shown = view(&inputs(&pending_link));
    assert_eq!(shown.code.as_deref(), Some("ABC123"));
    assert_eq!(
        shown.url.as_deref(),
        Some("https://acoustid.org/link?code=ABC123"),
        "only acoustid.org's own pages, else its link page with the code"
    );
    assert_eq!(shown.device.as_deref(), Some("Octo at nas"));
    assert!(view(&inputs(&expired)).was_approved);

    let needing = |state| {
        view(&ViewInputs {
            needs_user_key: true,
            ..inputs(state)
        })
        .needs_key
    };
    assert!(needing(&idle));
    assert!(needing(&pending_link));
    assert!(!needing(&approved), "a connected key is usable");
    assert!(needing(&other_app));
    assert!(
        !view(&ViewInputs {
            needs_user_key: true,
            pasted_set: true,
            ..inputs(&idle)
        })
        .needs_key
    );

    assert!(!view(&inputs(&idle)).deadline_passed);
    let after = ViewInputs {
        now_utc: utc("2027-01-01T00:00:00Z"),
        ..inputs(&idle)
    };
    assert!(view(&after).deadline_passed);
    let printed = serde_json::to_value(view(&inputs(&idle))).expect("serializes");
    for field in [
        "state",
        "code",
        "url",
        "expiresUtc",
        "device",
        "wasApproved",
        "canConnect",
        "needsKey",
        "pastedSet",
        "pastedRefused",
        "ownAppKeySet",
        "deadlinePassed",
        "saved",
    ] {
        assert!(printed.get(field).is_some(), "{field}");
    }
}
