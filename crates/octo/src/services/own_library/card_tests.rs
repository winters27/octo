use super::*;
use crate::services::own_library::kinds::PassPhase;
use crate::services::own_library::seam_types::CallKind;
use crate::services::own_library::state::{Counts, PassEnd, PassNow};

const NOW: i64 = 1_800_000_000_000;

fn library(mounted: Mounted) -> LibraryState {
    LibraryState {
        enabled: true,
        mounted,
        counts: Counts {
            present: 1_234,
            missing: 2,
            ..Counts::default()
        },
        last_pass: Some(PassEnd {
            lib: 1,
            pass: 3,
            kind: PassKind::Whole,
            ended_ms: NOW - 5 * 60_000,
            proven: mounted == Mounted::Proven,
        }),
        ..LibraryState::default()
    }
}

fn running() -> CardFacts {
    CardFacts {
        phase: Phase::Running,
        root: Some("/music".to_owned()),
        last_whole_ms: Some(NOW - 5 * 60_000),
        ..CardFacts::default()
    }
}

fn view_of(store: Option<&StoreLife>, library: &LibraryState, facts: &CardFacts) -> CardView {
    view_with(Mode::Octo, store, library, facts, None, &[])
}

fn view_with(
    mode: Mode,
    store: Option<&StoreLife>,
    library: &LibraryState,
    facts: &CardFacts,
    seam: Option<&SeamStatus>,
    report_lines: &[String],
) -> CardView {
    view(&CardInput {
        enabled: true,
        mode,
        store,
        db_file: "library.db",
        library,
        facts,
        seam,
        report_lines,
        waiting: None,
        retry_seconds: 30,
        now_ms: NOW,
    })
}

fn every_text(view: &CardView) -> Vec<String> {
    let mut texts = vec![view.headline.clone()];
    texts.extend(view.detail.clone());
    texts.extend(view.progress.iter().map(|progress| progress.words.clone()));
    if let Some(waiting) = &view.waiting {
        texts.push(waiting.summary.clone());
        for target in &waiting.targets {
            texts.push(target.label.clone());
            texts.extend(target.closed_for.clone());
            texts.extend(target.line.clone());
        }
        for origin in &waiting.origins {
            texts.push(origin.label.clone());
        }
    }
    texts.extend(view.lines.iter().map(|line| line.text.clone()));
    texts.extend(view.foot.clone());
    for action in &view.actions {
        texts.push(action.label.clone());
        if let Some(confirm) = &action.confirm {
            texts.extend([confirm.title.clone(), confirm.body.clone(), confirm.ok.clone()]);
        }
    }
    texts
}

#[test]
fn off_is_one_quiet_line_with_no_buttons() {
    let off = view(&CardInput {
        enabled: false,
        mode: Mode::Navidrome,
        store: None,
        db_file: "library.db",
        library: &LibraryState::default(),
        facts: &CardFacts::default(),
        seam: None,
        report_lines: &[],
        waiting: None,
        retry_seconds: 30,
        now_ms: NOW,
    });
    assert_eq!(off.tone, Tone::Off);
    assert_eq!(off.headline, "Off");
    assert!(off.actions.is_empty());
    assert!(!off.busy);
}

#[test]
fn each_store_state_has_its_own_words() {
    let facts = running();
    let state = library(Mounted::Proven);
    let cases = [
        (StoreLife::Opening, Tone::Pending, "Opening the library database"),
        (
            StoreLife::Held {
                holder: "octo@nas".to_owned(),
            },
            Tone::Warn,
            "Another Octo is using this library",
        ),
        (
            StoreLife::TakenOver {
                by: "octo@nas".to_owned(),
            },
            Tone::Bad,
            "Another Octo took over this library",
        ),
        (
            StoreLife::Corrupt {
                detail: "page 3".to_owned(),
            },
            Tone::Bad,
            "The library database is damaged",
        ),
        (
            StoreLife::TooNew {
                file_version: 3,
                min_reader_version: 2,
            },
            Tone::Bad,
            "The library database is from a newer Octo",
        ),
        (
            StoreLife::Failed {
                error: "disk full".to_owned(),
            },
            Tone::Bad,
            "The library database could not be opened",
        ),
        (StoreLife::Closed, Tone::Pending, "Closing the library database"),
        (StoreLife::Open, Tone::Ok, "Up to date"),
    ];
    for (store, tone, headline) in cases {
        let card = view_of(Some(&store), &state, &facts);
        assert_eq!((card.tone, card.headline.as_str()), (tone, headline), "{store:?}");
    }
    let held = view_of(
        Some(&StoreLife::Held {
            holder: "octo@nas".to_owned(),
        }),
        &state,
        &facts,
    );
    assert!(
        held.detail
            .expect("a detail")
            .starts_with("octo@nas holds library.db")
    );
}

#[test]
fn the_held_and_taken_over_lines_name_the_live_library_file() {
    let facts = running();
    let state = library(Mounted::Proven);
    for store in [
        StoreLife::Held {
            holder: "octo@nas".to_owned(),
        },
        StoreLife::TakenOver {
            by: "octo@nas".to_owned(),
        },
    ] {
        let card = view(&CardInput {
            enabled: true,
            mode: Mode::Octo,
            store: Some(&store),
            db_file: "library.3.db",
            library: &state,
            facts: &facts,
            seam: None,
            report_lines: &[],
            waiting: None,
            retry_seconds: 30,
            now_ms: NOW,
        });
        let detail = card.detail.expect("a detail");
        assert!(detail.contains("library.3.db"), "{detail}");
        assert!(!detail.contains("library.db"), "{detail}");
    }
}

#[test]
fn a_damaged_database_offers_a_rebuild_behind_a_confirm() {
    let card = view_of(
        Some(&StoreLife::Corrupt {
            detail: "page 3".to_owned(),
        }),
        &library(Mounted::Unknown),
        &running(),
    );
    assert_eq!(card.actions.len(), 1);
    let rebuild = &card.actions[0];
    assert_eq!(
        (rebuild.id.as_str(), rebuild.kind),
        ("rebuild", ActionKind::Danger)
    );
    let confirm = rebuild.confirm.as_ref().expect("a confirm");
    assert_eq!(confirm.ok, "Rebuild");
    assert!(confirm.body.contains("keeping it"));
    assert!(confirm.body.ends_with("Your music files are not touched."));
    assert!(!confirm.body.contains("Navidrome"), "{}", confirm.body);

    let navidrome = view_with(
        Mode::Navidrome,
        Some(&StoreLife::Corrupt {
            detail: "page 3".to_owned(),
        }),
        &library(Mounted::Unknown),
        &running(),
        None,
        &[],
    );
    let body = &navidrome.actions[0].confirm.as_ref().expect("a confirm").body;
    assert!(body.ends_with("Navidrome's songs and your files are not touched."));
}

#[test]
fn a_failed_write_adds_a_line_and_keeps_the_card() {
    let card = view_of(
        Some(&StoreLife::WriteFailed {
            code: "SQLITE_FULL".to_owned(),
        }),
        &library(Mounted::Proven),
        &running(),
    );
    assert_eq!(card.headline, "Up to date");
    assert!(
        card.lines
            .iter()
            .any(|line| line.tone == Tone::Warn && line.text.contains("SQLITE_FULL"))
    );
}

#[test]
fn before_the_root_runs_the_card_says_what_it_waits_for() {
    let state = library(Mounted::Unknown);
    let waiting = CardFacts {
        phase: Phase::WaitingForFolder,
        ..CardFacts::default()
    };
    assert_eq!(
        view_of(Some(&StoreLife::Open), &state, &waiting).headline,
        "Waiting for the music folder"
    );
    let checking = CardFacts {
        phase: Phase::CheckingRoot,
        ..CardFacts::default()
    };
    let card = view_of(Some(&StoreLife::Open), &state, &checking);
    assert_eq!(card.headline, "Checking the music folder");
    assert_eq!(card.detail.as_deref(), Some("Octo is opening your music folder."));
    assert!(card.busy);
    let navidrome = view_with(
        Mode::Navidrome,
        Some(&StoreLife::Open),
        &state,
        &checking,
        None,
        &[],
    );
    assert_eq!(
        navidrome.detail.as_deref(),
        Some("Octo is finding where your music folder sits in Navidrome's library.")
    );
    let retrying = CardFacts {
        phase: Phase::CheckingRoot,
        root_line: Some("The new music folder is not answering; Octo tries again shortly.".to_owned()),
        ..CardFacts::default()
    };
    let card = view_of(Some(&StoreLife::Open), &state, &retrying);
    assert_eq!(card.detail, retrying.root_line);
    assert!(
        !card.busy,
        "a retry waits on its own timer: the card does not poll for it"
    );
}

#[test]
fn the_first_index_counts_what_it_found_then_what_it_read() {
    let mut state = library(Mounted::Unknown);
    state.last_pass = None;
    state.pass = Some(PassNow {
        lib: 1,
        pass: 1,
        kind: PassKind::Whole,
        phase: PassPhase::Listing,
        started_ms: NOW,
        listed: 1_204,
        to_read: 0,
        read: 0,
    });
    let card = view_of(Some(&StoreLife::Open), &state, &running());
    assert_eq!(card.headline, "Indexing your music for the first time");
    assert_eq!(
        card.detail.as_deref(),
        Some("Every song is read once. Songs show up in your apps as they are read.")
    );
    assert!(card.busy);
    let navidrome = view_with(
        Mode::Navidrome,
        Some(&StoreLife::Open),
        &state,
        &running(),
        None,
        &[],
    );
    assert_eq!(
        navidrome.detail.as_deref(),
        Some("Every song is read once. Navidrome keeps serving your music meanwhile.")
    );
    let progress = card.progress.expect("progress");
    assert_eq!(
        (progress.total, progress.words.as_str()),
        (None, "1,204 files found so far")
    );

    if let Some(pass) = state.pass.as_mut() {
        pass.phase = PassPhase::Reading;
        pass.to_read = 1_204;
        pass.read = 1;
    }
    let progress = view_of(Some(&StoreLife::Open), &state, &running())
        .progress
        .expect("progress");
    assert_eq!((progress.done, progress.total), (1, Some(1_204)));
    assert_eq!(progress.words, "1 of 1,204 files read");

    state.last_pass = library(Mounted::Proven).last_pass;
    assert_eq!(
        view_of(Some(&StoreLife::Open), &state, &running()).headline,
        "Checking for changes"
    );
}

#[test]
fn an_unproven_root_offers_a_check_and_an_apply_that_carries_its_counts() {
    let counts = RootCounts {
        files_here: 1_000,
        known_found: 3,
        known: 1_234,
    };
    let facts = CardFacts {
        last_root: Some(counts),
        ..running()
    };
    let card = view_of(Some(&StoreLife::Open), &library(Mounted::Unproven), &facts);
    assert_eq!(
        (card.tone, card.headline.as_str()),
        (Tone::Warn, "The music folder looks different")
    );
    assert_eq!(
        card.detail.as_deref(),
        Some("1,000 files here, 3 of 1,234 known songs found. Octo changes nothing until you choose.")
    );
    let ids: Vec<&str> = card.actions.iter().map(|action| action.id.as_str()).collect();
    assert_eq!(ids, ["accept-preview", "accept-apply"]);
    let apply = &card.actions[1];
    assert_eq!(apply.kind, ActionKind::Danger);
    assert_eq!(
        apply.expect,
        Some(Expect {
            files_here: 1_000,
            known_found: 3,
            known: 1_234
        })
    );
    assert_eq!(RootCounts::from(apply.expect.expect("counts")), counts);
    assert!(apply.confirm.is_some());

    let unknown = view_of(Some(&StoreLife::Open), &library(Mounted::Unproven), &running());
    assert_eq!(unknown.actions.len(), 1, "no apply without counts to carry");
}

#[test]
fn up_to_date_says_when_and_offers_a_quiet_check() {
    let card = view_of(Some(&StoreLife::Open), &library(Mounted::Proven), &running());
    assert_eq!(card.detail.as_deref(), Some("Last checked 5 min ago."));
    assert_eq!(card.actions.len(), 1);
    assert_eq!(
        (card.actions[0].id.as_str(), card.actions[0].kind),
        ("scan", ActionKind::Quiet)
    );
    let labels: Vec<&str> = card.facts.iter().map(|fact| fact.label.as_str()).collect();
    assert_eq!(labels, ["Songs", "Missing", "Unreadable"]);
    assert_eq!(card.facts[0].value, "1,234");
}

#[test]
fn an_open_breaker_names_the_calls_and_the_retry_once() {
    let mut state = library(Mounted::Proven);
    state.breaker = Breaker::Open { kind: CallKind::Read };
    let seam = SeamStatus {
        breaker: Some(CallKind::Read),
        ..SeamStatus::default()
    };
    let card = view_with(
        Mode::Octo,
        Some(&StoreLife::Open),
        &state,
        &running(),
        Some(&seam),
        &[],
    );
    assert_eq!(card.headline, "The music folder stopped answering");
    assert_eq!(
        card.detail.as_deref(),
        Some(
            "Its read calls ran past their time. Octo changes nothing in the library meanwhile and tries the folder again every 30 s."
        )
    );
    assert!(
        !card
            .lines
            .iter()
            .any(|line| line.text.contains("stopped answering")),
        "said once"
    );
}

#[test]
fn lines_point_at_their_reports_and_other_modules_lines_read_as_sentences() {
    let facts = CardFacts {
        unreadable: 2,
        raw_cut: 1,
        held: 4,
        follow_line: Some("navidrome refused Octo's config read (403): no".to_owned()),
        placement_line: Some("Octo has not yet confirmed where this folder sits.".to_owned()),
        ..running()
    };
    let seam = SeamStatus {
        watches_full: true,
        ..SeamStatus::default()
    };
    let reports = ["Navidrome is newer than Octo's library rules".to_owned()];
    let card = view_with(
        Mode::Navidrome,
        Some(&StoreLife::Open),
        &library(Mounted::Proven),
        &facts,
        Some(&seam),
        &reports,
    );
    let pointed: Vec<(Option<ReportKind>, &str)> = card
        .lines
        .iter()
        .map(|line| (line.report, line.text.as_str()))
        .collect();
    assert!(pointed.contains(&(
        Some(ReportKind::Held),
        "4 songs look gone. Octo waits for the next folder check before it marks them missing. Click Check now to run one right away."
    )));
    assert!(pointed.contains(&(Some(ReportKind::Unreadable), "2 files could not be read.")));
    assert!(
        pointed
            .iter()
            .any(|(report, _)| *report == Some(ReportKind::RawCut))
    );
    assert!(pointed.contains(&(None, "Navidrome refused Octo's config read (403): no.")));
    assert!(pointed.contains(&(None, "Navidrome is newer than Octo's library rules.")));
    assert!(
        pointed
            .iter()
            .any(|(_, text)| text.starts_with("The system's file watch limit is reached"))
    );

    let octo = view_with(
        Mode::Octo,
        Some(&StoreLife::Open),
        &library(Mounted::Proven),
        &facts,
        None,
        &[],
    );
    assert!(
        !octo.lines.iter().any(|line| line.text.contains("Navidrome")),
        "Octo mode shows no Navidrome line"
    );
}

#[test]
fn accept_results_read_as_what_happened() {
    let found = RootCounts {
        files_here: 2,
        known_found: 0,
        known: 2,
    };
    let changed = CardFacts {
        accept: Some(AcceptSeen {
            asked: AcceptMode::Apply,
            accepted: false,
            found,
            changed: true,
        }),
        ..running()
    };
    let card = view_of(Some(&StoreLife::Open), &library(Mounted::Unproven), &changed);
    assert_eq!(
        card.lines[0].text,
        "The folder changed before Octo used it, so nothing changed. Now: 2 files here, 0 of 2 known songs found."
    );
    let applied = CardFacts {
        accept: Some(AcceptSeen {
            asked: AcceptMode::Apply,
            accepted: true,
            found,
            changed: false,
        }),
        ..running()
    };
    let card = view_of(Some(&StoreLife::Open), &library(Mounted::Proven), &applied);
    assert_eq!(card.lines[0].text, "This folder is now the library.");
}

#[test]
fn numbers_times_and_sentences_read_plainly() {
    assert_eq!(grouped(0), "0");
    assert_eq!(grouped(999), "999");
    assert_eq!(grouped(1_000), "1,000");
    assert_eq!(grouped(1_234_567), "1,234,567");
    assert_eq!(ago(NOW, NOW - 30_000), "just now");
    assert_eq!(ago(NOW, NOW - 60_000), "1 min ago");
    assert_eq!(ago(NOW, NOW - 3 * 3_600_000), "3 h ago");
    assert_eq!(ago(NOW, NOW - 3 * 86_400_000), "3 days ago");
    assert_eq!(
        ago(NOW, NOW + 60_000),
        "just now",
        "a clock step back never shows a negative time"
    );
    assert_eq!(sentence("the folder moved"), "The folder moved.");
    assert_eq!(sentence("Done."), "Done.");
    assert_eq!(sentence("  "), "");
}

#[test]
fn no_card_text_carries_a_dash_or_a_trailing_space() {
    let mut views = vec![
        view_of(
            Some(&StoreLife::Corrupt {
                detail: "x".to_owned(),
            }),
            &library(Mounted::Unknown),
            &running(),
        ),
        view_of(Some(&StoreLife::Open), &library(Mounted::Proven), &running()),
        view_of(
            Some(&StoreLife::Open),
            &library(Mounted::Unproven),
            &CardFacts {
                last_root: Some(RootCounts {
                    files_here: 1,
                    known_found: 1,
                    known: 1,
                }),
                unreadable: 1,
                raw_cut: 1,
                held: 1,
                ..running()
            },
        ),
    ];
    let mut open = library(Mounted::Proven);
    open.breaker = Breaker::Open { kind: CallKind::Stat };
    views.push(view_of(Some(&StoreLife::Open), &open, &running()));
    let waiting = WaitingWork {
        queue: ParkedSummary {
            total: 3,
            by_target: [2, 1],
            by_origin: vec![
                (Some(AcquisitionOrigin::Heart), 2),
                (Some(AcquisitionOrigin::Import), 1),
            ],
            settle_count: 1,
        },
        probe_tickets: [3, 1],
        last_answers: [
            LastAnswer::Wait {
                line: "music folder offline".to_owned(),
            },
            LastAnswer::Wait {
                line: "members folder offline".to_owned(),
            },
        ],
        closed_ms: [720_000, 90_000],
        parked_store: GateParkedStatus {
            memory_only: true,
            io_error: Some("read failed".to_owned()),
            last_write_error: Some("disk full".to_owned()),
            bad_copies: vec!["gate-parked.json.bad-1".to_owned()],
            ..GateParkedStatus::default()
        },
        album_walks: AlbumWalksStatus::BadFile {
            copies: vec!["album-walks.json.bad-1".to_owned()],
        },
    };
    views.push(view(&CardInput {
        enabled: true,
        mode: Mode::Octo,
        store: Some(&StoreLife::Open),
        db_file: "library.db",
        library: &library(Mounted::Proven),
        facts: &running(),
        seam: None,
        report_lines: &[],
        waiting: Some(&waiting),
        retry_seconds: 30,
        now_ms: NOW,
    }));
    for text in views.iter().flat_map(every_text) {
        assert!(!text.contains('\u{2014}') && !text.contains('\u{2013}'), "{text}");
        assert_eq!(text.trim_end(), text, "{text:?}");
    }
}

#[test]
fn held_for_formats_measured_closed_durations() {
    assert_eq!(held_for(0), "just now");
    assert_eq!(held_for(999), "just now");
    assert_eq!(held_for(45_000), "45 s");
    assert_eq!(held_for(60_000), "1 min");
    assert_eq!(held_for(720_000), "12 min");
    assert_eq!(held_for(3_900_000), "1 h 5 min");
    assert_eq!(held_for(7_200_000), "2 h");
    assert_eq!(held_for(90_000_000), "25 h");
    assert_eq!(held_for(172_800_000), "2 days");
    assert_eq!(held_for(180_000_000), "2 days 2 h");
}

#[test]
fn waiting_work_counts_targets_origins_and_closed_clocks() {
    // 2 hearts + 1 import parked on MusicRoot (with 1 record follower counted under MusicRoot,
    // so queue.by_target[0] == 3 while probe_tickets[0] == 4 because 1 album walk also waits),
    // plus 1 member link waiting on Pool.
    let waiting = WaitingWork {
        queue: ParkedSummary {
            total: 4,
            by_target: [3, 1],
            by_origin: vec![
                (Some(AcquisitionOrigin::Heart), 2),
                (Some(AcquisitionOrigin::Import), 1),
            ],
            settle_count: 1,
        },
        probe_tickets: [4, 1],
        last_answers: [
            LastAnswer::Wait {
                line: "music folder stopped answering".to_owned(),
            },
            LastAnswer::Wait {
                line: "members folder missing marker".to_owned(),
            },
        ],
        closed_ms: [720_000, 125_000],
        ..WaitingWork::default()
    };
    let card = view(&CardInput {
        enabled: true,
        mode: Mode::Octo,
        store: Some(&StoreLife::Open),
        db_file: "library.db",
        library: &library(Mounted::Proven),
        facts: &running(),
        seam: None,
        report_lines: &[],
        waiting: Some(&waiting),
        retry_seconds: 30,
        now_ms: NOW,
    });
    assert!(card.busy, "card polls while work is waiting");
    let shown = card.waiting.expect("waiting panel");
    assert_eq!(shown.total, 5);
    assert_eq!(shown.summary, "5 items waiting");
    assert_eq!(shown.targets.len(), 2);
    assert_eq!(shown.targets[0].id, "music");
    assert_eq!(shown.targets[0].count, 4);
    assert_eq!(
        shown.targets[0].closed_for.as_deref(),
        Some("Unavailable for 12 min")
    );
    assert_eq!(
        shown.targets[0].line.as_deref(),
        Some("Music folder stopped answering.")
    );
    assert_eq!(shown.targets[1].id, "pool");
    assert_eq!(shown.targets[1].count, 1);
    assert_eq!(
        shown.targets[1].closed_for.as_deref(),
        Some("Unavailable for 2 min")
    );

    let origin_pairs: Vec<(&str, &str, u64)> = shown
        .origins
        .iter()
        .map(|o| (o.id, o.label.as_str(), o.count))
        .collect();
    assert_eq!(
        origin_pairs,
        vec![
            ("heart", "hearts", 2),
            ("import", "import", 1),
            ("member-link", "member link", 1),
            ("other-task", "other waiting task", 1),
        ]
    );
}

#[test]
fn store_health_warnings_appear_for_parked_and_walk_files() {
    let waiting = WaitingWork {
        parked_store: GateParkedStatus {
            memory_only: true,
            io_error: Some("input/output error".to_owned()),
            last_write_error: Some("no space left".to_owned()),
            bad_copies: vec![
                "gate-parked.json.bad-100".to_owned(),
                "gate-parked.json.bad-200".to_owned(),
            ],
            ..GateParkedStatus::default()
        },
        album_walks: AlbumWalksStatus::WriteError {
            message: "read-only file system".to_owned(),
        },
        ..WaitingWork::default()
    };
    let card = view(&CardInput {
        enabled: true,
        mode: Mode::Octo,
        store: Some(&StoreLife::Open),
        db_file: "library.db",
        library: &library(Mounted::Proven),
        facts: &running(),
        seam: None,
        report_lines: &[],
        waiting: Some(&waiting),
        retry_seconds: 30,
        now_ms: NOW,
    });
    assert!(card.waiting.is_none(), "no parked items or closed targets");
    let texts: Vec<&str> = card.lines.iter().map(|line| line.text.as_str()).collect();
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Could not save waiting work") && t.contains("no space left")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("gate-parked.json) could not be read") && t.contains("input/output error")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("2 unreadable waiting-work files") && t.contains("gate-parked.json.bad-200")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("album-walks.json") && t.contains("read-only file system")),
        "{texts:?}"
    );
}

#[test]
fn off_library_surfaces_pool_waiting_work_and_stays_quiet_when_idle() {
    let idle = view(&CardInput {
        enabled: false,
        mode: Mode::Navidrome,
        store: None,
        db_file: "library.db",
        library: &LibraryState::default(),
        facts: &CardFacts::default(),
        seam: None,
        report_lines: &[],
        waiting: Some(&WaitingWork::default()),
        retry_seconds: 30,
        now_ms: NOW,
    });
    assert_eq!(idle.tone, Tone::Off);
    assert!(!idle.show_when_off);
    assert!(!idle.busy);
    assert!(idle.waiting.is_none());

    let pool_waiting = WaitingWork {
        queue: ParkedSummary {
            total: 2,
            by_target: [0, 2],
            by_origin: vec![(Some(AcquisitionOrigin::Request), 1)],
            settle_count: 1,
        },
        probe_tickets: [0, 2],
        last_answers: [
            LastAnswer::NoGuard,
            LastAnswer::Wait {
                line: "members folder unavailable".to_owned(),
            },
        ],
        closed_ms: [0, 300_000],
        ..WaitingWork::default()
    };
    let card = view(&CardInput {
        enabled: false,
        mode: Mode::Navidrome,
        store: None,
        db_file: "library.db",
        library: &LibraryState::default(),
        facts: &CardFacts::default(),
        seam: None,
        report_lines: &[],
        waiting: Some(&pool_waiting),
        retry_seconds: 30,
        now_ms: NOW,
    });
    assert_eq!(card.tone, Tone::Warn);
    assert_eq!(card.headline, "Waiting for the members folder");
    assert!(card.show_when_off);
    assert!(card.busy);
    let shown = card.waiting.expect("pool waiting panel");
    assert_eq!(shown.total, 2);
    assert_eq!(shown.targets.len(), 1);
    assert_eq!(shown.targets[0].id, "pool");
    assert_eq!(
        shown.targets[0].closed_for.as_deref(),
        Some("Unavailable for 5 min")
    );
    assert_eq!(card.foot.as_deref(), Some("Members folder"));
}

#[test]
fn auto_retry_transient_states_mark_card_busy() {
    let facts = running();
    let proven = library(Mounted::Proven);
    for store in [
        StoreLife::Held {
            holder: "octo@nas".to_owned(),
        },
        StoreLife::TakenOver {
            by: "octo@nas".to_owned(),
        },
        StoreLife::Failed {
            error: "disk full".to_owned(),
        },
    ] {
        let card = view_of(Some(&store), &proven, &facts);
        assert!(card.busy, "{store:?} should poll while auto-retrying");
    }

    let open_err = view_of(
        None,
        &proven,
        &CardFacts {
            open_error: Some("permission denied".to_owned()),
            ..CardFacts::default()
        },
    );
    assert!(open_err.busy);
    assert_eq!(
        open_err.actions.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
        ["retry"]
    );

    let mut broken = library(Mounted::Proven);
    broken.breaker = Breaker::Open { kind: CallKind::Stat };
    let breaker_card = view_of(Some(&StoreLife::Open), &broken, &facts);
    assert!(breaker_card.busy, "open breaker retries on its timer");
}

#[test]
fn card_footer_matches_affected_target_when_off_and_music_root_when_on() {
    let on = view_of(Some(&StoreLife::Open), &library(Mounted::Proven), &running());
    assert_eq!(on.foot.as_deref(), Some("Your music folder, /music"));

    let music_only = WaitingWork {
        queue: ParkedSummary {
            total: 1,
            by_target: [1, 0],
            by_origin: vec![(Some(AcquisitionOrigin::Heart), 1)],
            settle_count: 0,
        },
        probe_tickets: [1, 0],
        last_answers: [
            LastAnswer::Wait {
                line: "music folder offline".to_owned(),
            },
            LastAnswer::NoGuard,
        ],
        closed_ms: [60_000, 0],
        ..WaitingWork::default()
    };
    let card_music = view(&CardInput {
        enabled: false,
        mode: Mode::Navidrome,
        store: None,
        db_file: "library.db",
        library: &LibraryState::default(),
        facts: &CardFacts::default(),
        seam: None,
        report_lines: &[],
        waiting: Some(&music_only),
        retry_seconds: 30,
        now_ms: NOW,
    });
    assert_eq!(card_music.headline, "Waiting for the music folder");
    assert_eq!(card_music.foot.as_deref(), Some("Music folder"));

    let both = WaitingWork {
        queue: ParkedSummary {
            total: 2,
            by_target: [1, 1],
            by_origin: vec![(Some(AcquisitionOrigin::Heart), 2)],
            settle_count: 0,
        },
        probe_tickets: [1, 1],
        ..WaitingWork::default()
    };
    let card_both = view(&CardInput {
        enabled: false,
        mode: Mode::Navidrome,
        store: None,
        db_file: "library.db",
        library: &LibraryState::default(),
        facts: &CardFacts::default(),
        seam: None,
        report_lines: &[],
        waiting: Some(&both),
        retry_seconds: 30,
        now_ms: NOW,
    });
    assert_eq!(card_both.foot.as_deref(), Some("Music and members folders"));

    let store_only = WaitingWork {
        parked_store: GateParkedStatus {
            bad_copies: vec!["gate-parked.json.bad-1".to_owned()],
            ..GateParkedStatus::default()
        },
        ..WaitingWork::default()
    };
    let card_config = view(&CardInput {
        enabled: false,
        mode: Mode::Navidrome,
        store: None,
        db_file: "library.db",
        library: &LibraryState::default(),
        facts: &CardFacts::default(),
        seam: None,
        report_lines: &[],
        waiting: Some(&store_only),
        retry_seconds: 30,
        now_ms: NOW,
    });
    assert_eq!(card_config.foot.as_deref(), Some("Config folder"));
}

#[test]
fn multi_library_disclosure_shows_only_in_navidrome_mode() {
    let facts = CardFacts {
        indexed_library_name: Some("Main Music".to_owned()),
        other_library_count: 2,
        ..running()
    };
    let nav = view_with(
        Mode::Navidrome,
        Some(&StoreLife::Open),
        &library(Mounted::Proven),
        &facts,
        None,
        &[],
    );
    assert!(
        nav.lines.iter().any(|line| {
            line.text == "Indexing Navidrome library 'Main Music'; 2 other libraries stay on Navidrome only."
        }),
        "{:?}",
        nav.lines
    );
    let octo = view_with(
        Mode::Octo,
        Some(&StoreLife::Open),
        &library(Mounted::Proven),
        &facts,
        None,
        &[],
    );
    assert!(
        !octo.lines.iter().any(|line| line.text.contains("Navidrome")),
        "Octo mode must not show Navidrome disclosure"
    );
}
