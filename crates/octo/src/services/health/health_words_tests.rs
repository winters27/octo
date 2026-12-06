//! The words of Library health that say who can fix a check, what to do by hand and what a join
//! left apart: every row of docs/library-health-words.json rendered by the code that says it,
//! the table's pin, and how the words compose. The apps render the same file.

use std::collections::HashSet;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::health_fixes::{FixAnswer, FixOutcome, FixStep, JoinResult, RunSorted};
use super::health_words::{
    self as words, ActionOff, ApartKind, Blockers, Refusal, RuleClass, after_line, check_words,
};
use super::library_health::{
    AlbumDifference, AlbumDifferenceValues, HealthCheck, SplitAlbum, SplitBasis, SplitReason,
};
use crate::services::library::album_rule::{Merge, MergeReason};

const WORDS_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/library-health-words.json"
);

fn file_text() -> String {
    std::fs::read_to_string(WORDS_FILE).expect("the shared words table")
}

fn table() -> Vec<Value> {
    let document: Value = serde_json::from_str(&file_text()).expect("the table is JSON");
    document["rows"].as_array().expect("rows").clone()
}

fn check_of(name: &str) -> HealthCheck {
    HealthCheck::ALL
        .into_iter()
        .find(|check| format!("{check:?}") == name)
        .unwrap_or_else(|| panic!("no check named {name}"))
}

fn blockers_of(value: &Value) -> Blockers {
    Blockers {
        off: value["off"].as_bool().expect("off"),
        action: match value["action"].as_str() {
            Some("delete") => Some(ActionOff::Delete),
            Some("betterQuality") => Some(ActionOff::BetterQuality),
            _ => None,
        },
        not_listed: value["notListed"].as_bool().expect("notListed"),
        rehearsal: value["rehearsal"].as_bool().expect("rehearsal"),
    }
}

fn refusal_of(check: HealthCheck, input: &Value) -> Option<Refusal> {
    let sources = input["sources"].as_str().unwrap_or("");
    Some(match input["refusal"].as_str()? {
        "OwnerOnly" => Refusal::OwnerOnly,
        "Unknown" => Refusal::Unknown,
        "NoUsername" => Refusal::NoUsername,
        "OffListener" => Refusal::OffListener,
        "AdminBlockers" => Refusal::AdminBlockers(blockers_of(&input["blockers"])),
        "CannotCovers" => Refusal::CannotCovers,
        "CannotTags" => Refusal::CannotTags,
        "CannotRemove" => Refusal::CannotRemove,
        "NoSource" => Refusal::no_source(sources),
        "NoSourceListener" => Refusal::no_source_listener(sources),
        "NotListedListener" => Refusal::NotListedListener,
        "RehearsalListener" => Refusal::RehearsalListener,
        "ActionOffListener" => Refusal::ActionOffListener(if check == HealthCheck::Duplicates {
            ActionOff::Delete
        } else {
            ActionOff::BetterQuality
        }),
        other => panic!("no refusal named {other}"),
    })
}

fn apart_kind_of(name: &str) -> ApartKind {
    match name {
        "folder" => ApartKind::Folder,
        "folderOnly" => ApartKind::FolderOnly,
        "releaseIds" => ApartKind::ReleaseIds,
        "libraries" => ApartKind::Libraries,
        "unknown" => ApartKind::Unknown,
        other => panic!("no kind named {other}"),
    }
}

/// The text a row's function makes of its inputs.
fn rendered(row: &Value) -> String {
    let input = &row["in"];
    let rule = RuleClass::from_wire(input["rule"].as_str());
    match row["fn"].as_str().expect("fn") {
        "who" => {
            let check = check_of(input["check"].as_str().expect("check"));
            let refusal = refusal_of(check, input);
            let mixed = input["mixed"].as_bool().unwrap_or(false);
            let banner = input["banner"].as_bool().unwrap_or(false);
            let n = input["n"].as_u64().unwrap_or(2) as usize;
            let cross = input["crossLibrary"].as_bool() == Some(true);
            // An empty text is no line.
            check_words(check, refusal.as_ref(), rule, false, mixed, banner, n, cross)
                .0
                .unwrap_or_default()
        }
        "fix" => words::fix_meaning_for(
            check_of(input["check"].as_str().expect("check")),
            input["n"].as_u64().unwrap_or(2) as usize,
        )
        .to_string(),
        "meaning" => words::meaning_for(
            check_of(input["check"].as_str().expect("check")),
            input["n"].as_u64().unwrap_or(2) as usize,
            input["crossLibrary"].as_bool() == Some(true),
        )
        .to_string(),
        "hand" if input["crossLibrary"].as_bool() == Some(true) => {
            words::cross_library_hand_line(input["n"].as_u64().unwrap_or(2) as usize)
        }
        "hand" => words::hand_line_for(
            check_of(input["check"].as_str().expect("check")),
            rule,
            input["n"].as_u64().unwrap_or(2) as usize,
        ),
        "after" => after_line(
            apart_kind_of(input["kind"].as_str().expect("kind")),
            input["n"].as_u64().expect("n") as usize,
        ),
        "join" => words::join_detail(
            Merge::from_name(input["merges"].as_str().expect("merges")),
            input["reason"].as_str().and_then(MergeReason::from_name),
            input["album"].as_str().expect("album"),
            input["unchanged"].as_bool().expect("unchanged"),
        ),
        "old" => words::OLD_APP_LINE.to_string(),
        "split" => words::SPLIT_FOLDER_LINE.to_string(),
        "sheet" => RuleClass::from_wire(input["rule"].as_str())
            .and_then(words::sheet_line)
            .unwrap_or("")
            .to_string(),
        "head" if input["unchanged"].as_bool() == Some(true) => words::ALBUM_TAGS_MATCHED.to_string(),
        "head" => words::join_head(
            input["n"].as_u64().expect("n") as usize,
            input["allMerged"].as_bool().expect("allMerged"),
        ),
        "run" => run_summary(row),
        other => panic!("no function named {other}"),
    }
}

/// The run cases, by name, that every surface renders.
const RUN_CASES: [&str; 13] = [
    "run.all-unchanged-apart-folder",
    "run.all-unchanged-no-reason",
    "run.cross-library-skip-only",
    "run.cross-library-and-failure",
    "run.skipped-other-reason",
    "run.failed-already-beside-unchanged",
    "run.two-reasons-one-album",
    "run.folder-and-applied-unknown",
    "run.unknown-only-from-written",
    "run.stopped-with-after-lines",
    "run.old-server-no-merges",
    "run.future-reason",
    "run.future-reason-unchanged",
];

/// Run cases whose reason word only a later server sends; this server cannot read it.
const RUN_SKIPPED: [&str; 2] = ["run.future-reason", "run.future-reason-unchanged"];

/// A run row's answers as steps and the server's answers to them.
fn run_answers(row: &Value) -> Vec<(FixStep, FixAnswer)> {
    row["in"]["answers"]
        .as_array()
        .expect("answers")
        .iter()
        .map(|said| {
            let text = |key: &str| said[key].as_str().unwrap_or_else(|| panic!("{key}"));
            let mut step = FixStep::new(text("action"), text("id"), text("title"));
            if !text("like").is_empty() {
                step.with = Some(indexmap::IndexMap::from([(
                    "like".to_string(),
                    text("like").to_string(),
                )]));
            }
            let mut answer = FixAnswer::new(text("state"), said["detail"].as_str());
            if let Some(merges) = said["merges"].as_str() {
                answer = answer.merging(merges, said["mergeReason"].as_str());
            }
            if said["unchanged"].as_bool().expect("unchanged") {
                answer = answer.without_changes();
            }
            (step, answer)
        })
        .collect()
}

/// Whether a run row names a reason word this server cannot read.
fn run_has_unread_reason(row: &Value) -> bool {
    row["in"]["answers"]
        .as_array()
        .expect("answers")
        .iter()
        .filter_map(|said| said["mergeReason"].as_str())
        .any(|reason| MergeReason::from_name(reason).is_none())
}

/// A run row's summary, its answers sorted as the run loop sorts them.
fn run_summary(row: &Value) -> String {
    let mut sorted = RunSorted::default();
    for (step, answer) in run_answers(row) {
        sorted.sort(step, &answer);
    }
    let stopped = row["in"]["stopped"].as_bool().expect("stopped");
    sorted.outcome(stopped, Vec::new()).summary()
}

/// Whether the server renders a row: every row but the run cases of a later server.
fn rendered_here(row: &Value) -> bool {
    let id = row["id"].as_str().expect("id");
    if row["fn"].as_str() != Some("run") {
        return true;
    }
    let unread = run_has_unread_reason(row);
    if RUN_SKIPPED.contains(&id) {
        assert!(
            unread,
            "{id} is skipped, but this server reads every reason in it"
        );
        return false;
    }
    assert!(!unread, "{id} has a reason this server cannot read");
    true
}

#[test]
fn every_row_of_the_words_table_is_what_the_server_says() {
    let rows = table();
    assert!(rows.len() >= 170, "{} rows", rows.len());
    let wrong: Vec<String> = rows
        .iter()
        .filter(|row| rendered_here(row))
        .filter_map(|row| {
            let said = rendered(row);
            (said != row["text"].as_str().expect("text")).then(|| {
                format!(
                    "{}: said {said:?}, the table has {:?}",
                    row["id"].as_str().unwrap_or("?"),
                    row["text"]
                )
            })
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_server_renders_every_named_run_case_but_a_later_servers() {
    let rows = table();
    let rendered: HashSet<&str> = rows
        .iter()
        .filter(|row| row["fn"].as_str() == Some("run"))
        .filter(|row| rendered_here(row))
        .filter_map(|row| row["id"].as_str())
        .collect();
    let named: HashSet<&str> = RUN_CASES
        .into_iter()
        .filter(|id| !RUN_SKIPPED.contains(id))
        .collect();
    assert_eq!(rendered, named);
    let all: HashSet<&str> = rows
        .iter()
        .filter(|row| row["fn"].as_str() == Some("run"))
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(all, RUN_CASES.into_iter().collect::<HashSet<_>>());
}

#[test]
fn the_words_table_is_the_one_its_pin_names() {
    let text = file_text();
    let text = text
        .strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n");
    let pin = std::fs::read_to_string(format!("{WORDS_FILE}.sha256")).expect("the pin");
    assert_eq!(
        hex::encode(Sha256::digest(text.as_bytes())),
        pin.trim(),
        "docs/library-health-words.json changed: pin its new hash in library-health-words.json.sha256, and copy both files to the apps"
    );
}

#[test]
fn the_table_has_a_row_for_every_check_and_every_refusal_and_every_join() {
    let rows = table();
    let ids: HashSet<&str> = rows.iter().filter_map(|row| row["id"].as_str()).collect();
    assert_eq!(ids.len(), rows.len(), "row ids are unique");
    let has = |id: &str| assert!(ids.contains(id), "no row {id}");
    for check in HealthCheck::ALL {
        let name = format!("{check:?}");
        let name = format!("{}{}", name[..1].to_lowercase(), &name[1..]);
        for kind in ["ownerOnly", "unknown", "none"] {
            has(&format!("who.{name}.{kind}"));
        }
    }
    // Every combination of what an admin may have to turn on, for each check.
    let combos = |check: &str| {
        rows.iter()
            .filter(|row| {
                row["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(&format!("who.{check}.blockers.")))
            })
            .filter(|row| row["id"].as_str().is_some_and(|id| !id.ends_with(".mixed")))
            .count()
    };
    assert_eq!(combos("duplicates"), 15);
    assert_eq!(combos("noLength"), 15);
    for check in [
        "splitAlbums",
        "noTrackNumber",
        "noAlbumArtist",
        "noCover",
        "noYear",
        "noGenre",
    ] {
        assert_eq!(combos(check), 7, "{check}");
    }
    // The fresh server's four things at once.
    has("who.duplicates.blockers.ODLR");
    for sources in ["soulseek", "lidarr", "both", "empty"] {
        has(&format!("who.noLength.noSource.{sources}"));
        has(&format!("who.noLength.noSourceListener.{sources}"));
    }
    for id in [
        "who.noLength.notListedListener",
        "who.noLength.rehearsalListener",
        "who.noLength.actionOffListener",
        "who.noCover.cannotCovers",
        "who.duplicates.cannotRemove",
        "who.duplicates.ownerOnly.mixed",
        "who.noLength.unknown.mixed",
        "join.yes",
        "join.no.folder",
        "join.no.folderOnly",
        "join.no.releaseIds",
        "join.no.libraries",
        "join.unknown",
        "join.unchanged.yes",
        "join.unchanged.no.folder",
        "join.unchanged.no.folderOnly",
        "join.unchanged.no.releaseIds",
        "join.unchanged.unknown",
        "old",
        "split",
        "head.moved",
        "head.gave",
        "head.matched",
        "sheet.folder",
        "sheet.folderOnly",
        "sheet.tags",
        "sheet.unknown",
        "after.unknown",
        "after.folder.1234",
    ] {
        has(id);
    }
    for kind in ["folder", "folderOnly", "releaseIds", "libraries"] {
        has(&format!("after.{kind}.1"));
        has(&format!("after.{kind}.3"));
    }
    for rule in ["tags", "folder", "folderOnly", "unknown"] {
        has(&format!("hand.splitAlbums.{rule}"));
    }
    // Split albums all kept apart by libraries: no who line, whatever the refusal, for one or many.
    for refusal in ["ownerOnly", "unknown", "noUsername", "offListener", "cannotTags"] {
        has(&format!("who.splitAlbums.crossLibrary.{refusal}"));
        has(&format!("who.splitAlbums.crossLibrary.{refusal}.one"));
    }
    let cross_blockers = rows
        .iter()
        .filter_map(|row| row["id"].as_str())
        .filter(|id| id.starts_with("who.splitAlbums.crossLibrary.blockers."))
        .count();
    assert_eq!(cross_blockers, 14, "the 7 combinations, for one and many");
    for row in rows.iter().filter(|row| {
        row["fn"] == "who" && row["in"]["check"] == "SplitAlbums" && row["in"]["crossLibrary"] == true
    }) {
        assert_eq!(row["text"], "", "{}", row["id"]);
    }
    // How a fill-in fix works, for one song and many.
    for check in ["noAlbumArtist", "noYear", "noGenre"] {
        has(&format!("fix.{check}"));
        has(&format!("fix.{check}.one"));
    }
}

#[test]
fn no_sentence_has_an_em_dash_or_a_stray_space() {
    for row in table() {
        let text = row["text"].as_str().expect("text");
        assert!(!text.contains('\u{2014}'), "{}", row["id"]);
        assert_eq!(text, text.trim(), "{}", row["id"]);
        assert!(!text.contains("  "), "{}", row["id"]);
    }
}

// ---- how the words compose -----------------------------------------------------------------

#[test]
fn a_check_page_says_who_can_fix_it_and_the_hand_edit_under_it() {
    let refused = Refusal::OwnerOnly;
    let (primary, hand) = check_words(
        HealthCheck::Duplicates,
        Some(&refused),
        None,
        false,
        false,
        false,
        2,
        false,
    );
    assert_eq!(
        primary.as_deref(),
        Some(
            "Only your server's owner can fix these copies, from Library health in the Octo app or on Octo's dashboard."
        )
    );
    assert!(
        hand.as_deref()
            .is_some_and(|line| line.starts_with("By hand: The first copy of each"))
    );

    // Someone who can fix it is told nothing is in the way, and still has the hand edit.
    let (primary, hand) = check_words(HealthCheck::Duplicates, None, None, true, false, false, 2, false);
    assert_eq!(primary, None);
    assert!(hand.is_some());

    // A page with nothing to say about who (a local one) keeps today's advice, with no "By hand".
    let (primary, hand) = check_words(HealthCheck::NoCover, None, None, false, false, false, 2, false);
    assert_eq!(primary.as_deref(), Some(words::advice(HealthCheck::NoCover)));
    assert_eq!(hand, None);
}

#[test]
fn songs_on_the_octo_server_are_named_when_the_page_mixes_servers() {
    let (primary, _) = check_words(
        HealthCheck::NoCover,
        Some(&Refusal::CannotCovers),
        None,
        false,
        true,
        false,
        2,
        false,
    );
    assert_eq!(
        primary.as_deref(),
        Some("Songs on your Octo server: this server cannot look covers up.")
    );
    let (plain, _) = check_words(
        HealthCheck::NoCover,
        Some(&Refusal::CannotCovers),
        None,
        false,
        false,
        false,
        2,
        false,
    );
    assert_eq!(plain.as_deref(), Some("This server cannot look covers up."));
}

#[test]
fn a_split_albums_hand_edit_follows_how_the_server_groups_albums() {
    let advice = |rule| words::hand_advice(HealthCheck::SplitAlbums, rule);
    assert_eq!(advice(None), words::advice(HealthCheck::SplitAlbums));
    assert!(advice(Some(RuleClass::Tags)).contains("MusicBrainz release id with a tag editor"));
    assert!(advice(Some(RuleClass::Tags)).starts_with("Give every song"));
    assert!(advice(Some(RuleClass::Folder)).starts_with("Put the album's songs in one folder, or give them"));
    assert_eq!(advice(Some(RuleClass::Unknown)), advice(Some(RuleClass::Folder)));
    assert_eq!(
        advice(Some(RuleClass::FolderOnly)),
        "Put the album's songs in one folder, then let the server rescan."
    );
    // Only a split album's advice depends on the rule.
    assert_eq!(
        words::hand_advice(HealthCheck::NoYear, Some(RuleClass::FolderOnly)),
        words::advice(HealthCheck::NoYear)
    );
    assert_eq!(RuleClass::from_wire(None), None);
    assert_eq!(
        RuleClass::from_wire(Some("folderOnly")),
        Some(RuleClass::FolderOnly)
    );
    assert_eq!(RuleClass::from_wire(Some("someday")), Some(RuleClass::Unknown));
}

#[test]
fn the_dashboard_leaves_out_what_its_banner_already_says() {
    let banner_only = Blockers {
        off: true,
        action: None,
        not_listed: true,
        rehearsal: false,
    };
    let with_action = Blockers {
        action: Some(ActionOff::Delete),
        ..banner_only
    };
    let check = HealthCheck::Duplicates;
    let (said, hand) = words::dashboard_words(
        check,
        Some(&Refusal::AdminBlockers(banner_only)),
        None,
        true,
        2,
        false,
    );
    assert_eq!(said, None, "the banner says it");
    assert!(hand.starts_with("By hand: "));
    let (said, _) = words::dashboard_words(
        check,
        Some(&Refusal::AdminBlockers(with_action)),
        None,
        true,
        2,
        false,
    );
    assert_eq!(
        said.as_deref(),
        Some("To fix these copies here, also turn on the Delete action under Library actions.")
    );
    let only_action = Blockers {
        action: Some(ActionOff::Delete),
        ..Blockers::default()
    };
    let (said, _) = words::dashboard_words(
        check,
        Some(&Refusal::AdminBlockers(only_action)),
        None,
        false,
        2,
        false,
    );
    assert_eq!(
        said.as_deref(),
        Some(
            "To fix these copies here, open Library actions on Octo's dashboard and turn on the Delete action."
        ),
        "with no banner the sentence stands whole"
    );
    let (said, _) = words::dashboard_words(
        HealthCheck::NoCover,
        Some(&Refusal::CannotCovers),
        None,
        true,
        2,
        false,
    );
    assert_eq!(said.as_deref(), Some("This server cannot look covers up."));
    let (said, hand) = words::dashboard_words(HealthCheck::NoYear, None, None, false, 2, false);
    assert_eq!((said, hand.starts_with("By hand: ")), (None, true));
    assert_eq!(
        words::banner_text(&Blockers {
            off: true,
            action: None,
            not_listed: true,
            rehearsal: true
        }),
        "To fix things here, open Library actions on Octo's dashboard and turn library actions on, add yourself to the allowed list and turn rehearsal off."
    );
    assert_eq!(
        words::banner_text(&Blockers {
            rehearsal: true,
            ..Blockers::default()
        }),
        "To fix things here, open Library actions on Octo's dashboard and turn rehearsal off."
    );
}

#[test]
fn a_check_with_one_finding_says_this_not_these_and_cross_library_albums_have_their_own_hand_line() {
    let said = |check, n| {
        words::dashboard_words(check, Some(&Refusal::OwnerOnly), None, false, n, false)
            .0
            .expect("a sentence")
    };
    assert!(said(HealthCheck::NoLength, 1).contains("find a better copy of this song,"));
    assert!(said(HealthCheck::NoLength, 3).contains("find better copies of these songs,"));
    assert!(said(HealthCheck::SplitAlbums, 1).contains("join this album,"));
    let hand = |n| words::dashboard_words(HealthCheck::NoLength, None, None, false, n, false).1;
    assert_eq!(
        hand(1),
        "By hand: Play it to check. If it will not play, replace the file."
    );
    assert_eq!(
        hand(3),
        "By hand: Play one to check. If it will not play, replace the file."
    );
    let (_, hand) = words::dashboard_words(
        HealthCheck::SplitAlbums,
        None,
        Some(RuleClass::Folder),
        false,
        1,
        true,
    );
    assert_eq!(hand, words::cross_library_hand_line(1));
    assert!(words::cross_library_hand_line(1).contains("Move the album's songs"));
    assert!(words::cross_library_hand_line(2).contains("Move each album's songs"));
    let (_, hand) = words::dashboard_words(
        HealthCheck::SplitAlbums,
        None,
        Some(RuleClass::Folder),
        false,
        1,
        false,
    );
    assert!(hand.contains("one folder"), "{hand}");
    let (_, hand) = words::dashboard_words(HealthCheck::NoYear, None, None, false, 1, true);
    assert!(
        hand.starts_with("By hand: ") && !hand.contains("library on your server"),
        "{hand}"
    );
}

#[test]
fn what_a_finding_means_says_this_for_one_and_these_for_many() {
    for check in HealthCheck::ALL {
        assert_eq!(
            words::meaning_for(check, 2, false),
            words::meaning(check),
            "{check:?}"
        );
        let one = words::meaning_for(check, 1, false);
        if one != words::meaning(check) {
            assert!(!one.contains("these"), "{check:?}: {one}");
            assert!(!one.contains(" are "), "{check:?}: {one}");
        }
    }
    assert!(words::meaning_for(HealthCheck::NoCover, 1, false).starts_with("This song has no picture"));
    // Albums apart only by libraries say so, and no other check changes with it.
    assert!(words::meaning_for(HealthCheck::SplitAlbums, 2, true).contains("different libraries"));
    assert!(words::meaning_for(HealthCheck::SplitAlbums, 2, false).contains("tags do not agree"));
    assert_eq!(
        words::meaning_for(HealthCheck::NoYear, 2, true),
        words::meaning(HealthCheck::NoYear)
    );
    assert!(words::meaning(HealthCheck::NoCover).starts_with("These songs have no picture"));
}

#[test]
fn nobody_is_told_they_can_join_albums_that_are_all_kept_apart_by_libraries() {
    let blockers = Refusal::AdminBlockers(Blockers {
        off: true,
        action: None,
        not_listed: true,
        rehearsal: true,
    });
    let refusals = [
        Refusal::OwnerOnly,
        Refusal::Unknown,
        Refusal::NoUsername,
        Refusal::OffListener,
        Refusal::CannotTags,
        blockers,
    ];
    for refusal in &refusals {
        for n in [1, 3] {
            let split = |cross| {
                check_words(
                    HealthCheck::SplitAlbums,
                    Some(refusal),
                    Some(RuleClass::Folder),
                    false,
                    false,
                    false,
                    n,
                    cross,
                )
            };
            assert_eq!(
                split(true),
                (None, Some(words::cross_library_hand_line(n))),
                "{refusal:?} {n}"
            );
            // A check with an album a join can make one keeps its who line.
            assert!(split(false).0.is_some(), "{refusal:?} {n}");
            let dashboard = |cross| {
                words::dashboard_words(HealthCheck::SplitAlbums, Some(refusal), None, false, n, cross)
            };
            assert_eq!(
                dashboard(true),
                (None, words::cross_library_hand_line(n)),
                "{refusal:?} {n}"
            );
        }
    }
    let (said, _) = words::dashboard_words(
        HealthCheck::SplitAlbums,
        Some(&Refusal::CannotTags),
        None,
        false,
        2,
        false,
    );
    assert_eq!(said.as_deref(), Some("This server cannot change these tags."));
    // Only split albums: another check's who line stands, whatever the flag says.
    let (said, _) = words::dashboard_words(
        HealthCheck::NoYear,
        Some(&Refusal::CannotTags),
        None,
        false,
        2,
        true,
    );
    assert_eq!(said.as_deref(), Some("This server cannot change these tags."));
    // With no refusal and nothing to fix from here, the advice is to move the songs.
    assert_eq!(
        check_words(HealthCheck::SplitAlbums, None, None, false, false, false, 1, true),
        (Some(words::cross_library_advice(1)), None)
    );
    assert!(!words::cross_library_hand_line(2).contains("on your server"));
}

#[test]
fn a_fill_in_fix_for_one_song_has_no_others_to_look_up() {
    for check in [
        HealthCheck::NoAlbumArtist,
        HealthCheck::NoYear,
        HealthCheck::NoGenre,
    ] {
        let one = words::fix_meaning_for(check, 1);
        assert!(!one.contains("The others"), "{check:?}: {one}");
        assert!(
            one.contains(" If it does not, the song can be looked up the way a download is tagged,"),
            "{check:?}: {one}"
        );
        assert_eq!(
            words::fix_meaning_for(check, 3),
            words::fix_meaning(check),
            "{check:?}"
        );
        assert!(words::fix_meaning(check).contains("The others can be looked up"));
    }
    for check in [
        HealthCheck::Duplicates,
        HealthCheck::SplitAlbums,
        HealthCheck::NoCover,
        HealthCheck::NoLength,
        HealthCheck::NoTrackNumber,
    ] {
        assert_eq!(
            words::fix_meaning_for(check, 1),
            words::fix_meaning(check),
            "{check:?}"
        );
    }
}

#[test]
fn one_song_to_fill_in_comes_from_its_album() {
    assert_eq!(
        words::fix_all_label(HealthCheck::NoYear, 1),
        "Fill in 1 song from its album"
    );
    assert_eq!(
        words::fix_all_label(HealthCheck::NoYear, 3),
        "Fill in 3 songs from their albums"
    );
}

fn album(differences: &[AlbumDifference], with_reason: bool) -> SplitAlbum<()> {
    SplitAlbum {
        title: "Abbey Road".into(),
        artist: "The Beatles".into(),
        parts: Vec::new(),
        differences: differences
            .iter()
            .map(|kind| AlbumDifferenceValues {
                kind: *kind,
                values: vec!["a".into(), "b".into()],
            })
            .collect(),
        reasons: if with_reason {
            vec![SplitReason::new(SplitBasis::SameRelease)]
        } else {
            Vec::new()
        },
    }
}

#[test]
fn a_cross_library_album_leaves_out_the_something_else_differs_catch_all_but_keeps_real_differences() {
    let only_other = album(&[AlbumDifference::Other], false);
    assert!(words::album_summary(&only_other).starts_with("Something else in the tags differs"));
    assert_eq!(words::album_summary_cross_library(&only_other), "");
    let real = album(&[AlbumDifference::Year], true);
    assert_eq!(
        words::album_summary_cross_library(&real),
        words::album_summary(&real),
        "a real difference stays"
    );
}

#[test]
fn a_split_album_whose_tags_agree_is_worded_by_the_folder_under_a_folder_rule() {
    let tags_agree = album(&[AlbumDifference::Other], false);
    for rule in [Some(RuleClass::Folder), Some(RuleClass::FolderOnly)] {
        assert_eq!(
            words::album_summary_for(&tags_agree, rule),
            words::SPLIT_FOLDER_LINE,
            "{rule:?}"
        );
    }
    // Under any other rule, or none, it is what it was.
    for rule in [None, Some(RuleClass::Tags), Some(RuleClass::Unknown)] {
        assert_eq!(
            words::album_summary_for(&tags_agree, rule),
            words::album_summary(&tags_agree),
            "{rule:?}"
        );
    }
    // A real difference is still named, and so are the reasons the parts are one album.
    let differs = album(&[AlbumDifference::Year, AlbumDifference::Other], false);
    assert_eq!(
        words::album_summary_for(&differs, Some(RuleClass::Folder)),
        words::album_summary(&differs)
    );
    let reasoned = album(&[AlbumDifference::Other], true);
    let said = words::album_summary_for(&reasoned, Some(RuleClass::Folder));
    assert!(
        said.starts_with("The parts are tagged as the same MusicBrainz release."),
        "{said}"
    );
    assert!(said.ends_with(words::SPLIT_FOLDER_LINE), "{said}");
}

// ---- what a run of joins says ----------------------------------------------------------------

fn joined(lead: &str, merges: Option<Merge>, reason: Option<MergeReason>, applied: bool) -> JoinResult {
    JoinResult {
        lead: lead.into(),
        merges,
        reason,
        unchanged: false,
        applied,
        failed: false,
    }
}

fn step(id: &str) -> FixStep {
    FixStep::join(id, id, "lead")
}

#[test]
fn a_run_of_joins_says_moved_only_when_every_step_merged_or_the_server_did_not_say() {
    let outcome = |joins: Vec<JoinResult>| FixOutcome {
        done: vec![step("a"), step("b")],
        joins,
        ..FixOutcome::default()
    };
    let merged = outcome(vec![
        joined("l", Some(Merge::Yes), None, true),
        joined("l", None, None, true),
    ]);
    assert_eq!(merged.summary(), "Moved 2 songs onto their album.");
    let apart = outcome(vec![
        joined("l", Some(Merge::Yes), None, true),
        joined("l", Some(Merge::No), Some(MergeReason::Folder), true),
    ]);
    assert!(apart.summary().starts_with("Gave 2 songs their album's tags. 1 album still shows apart: your library server groups albums by folder."));
}

#[test]
fn albums_still_apart_are_counted_once_each_by_their_lead_and_in_the_tables_order() {
    let folder = Some(MergeReason::Folder);
    let outcome = FixOutcome {
        done: vec![step("a"), step("b"), step("c"), step("d"), step("e")],
        joins: vec![
            joined("l1", Some(Merge::No), folder, true),
            joined("l1", Some(Merge::No), folder, true),
            joined("l2", Some(Merge::No), folder, true),
            joined("l3", Some(Merge::No), Some(MergeReason::ReleaseIds), true),
            joined("l4", Some(Merge::Unknown), None, true),
        ],
        ..FixOutcome::default()
    };
    let said = outcome.summary();
    let folder_at = said.find("2 albums still show apart: your library server groups albums by folder.");
    let ids_at =
        said.find("1 album still shows apart: their songs do not all have the same MusicBrainz release id.");
    let unknown_at = said.find("If an album still shows apart after the server's next scan");
    assert!(
        folder_at.is_some() && ids_at.is_some() && unknown_at.is_some(),
        "{said}"
    );
    assert!(folder_at < ids_at && ids_at < unknown_at, "{said}");
}

#[test]
fn a_join_that_wrote_nothing_still_counts_for_its_albums_but_never_for_unknown() {
    let outcome = FixOutcome {
        unchanged: vec![step("a"), step("b")],
        joins: vec![
            JoinResult {
                unchanged: true,
                ..joined("l1", Some(Merge::No), Some(MergeReason::FolderOnly), false)
            },
            JoinResult {
                unchanged: true,
                ..joined("l2", Some(Merge::Unknown), None, false)
            },
        ],
        ..FixOutcome::default()
    };
    let said = outcome.summary();
    assert!(said.starts_with("The album tags already matched. 1 album still shows apart: your library server groups albums only by folder."), "{said}");
    assert!(!said.contains("If an album"), "{said}");
}

#[test]
fn a_join_skipped_for_another_library_is_not_a_failure_and_says_why() {
    let outcome = FixOutcome {
        apart: vec![step("a")],
        joins: vec![joined("l1", Some(Merge::No), Some(MergeReason::Libraries), false)],
        ..FixOutcome::default()
    };
    assert_eq!(
        outcome.summary(),
        "Nothing was done. 1 album still shows apart: their songs are in different libraries on your server, so they cannot become one album there."
    );
}

#[test]
fn an_answer_remembers_how_a_join_ended() {
    let answer =
        FixAnswer::new("applied", Some("Gave it the album tags of X.")).merging("no", Some("folder"));
    assert!(answer.still_apart());
    assert_eq!(answer.merges.as_deref(), Some("no"));
    assert_eq!(answer.merge_reason.as_deref(), Some("folder"));
    assert!(!FixAnswer::new("applied", None).merging("yes", None).still_apart());
    assert!(!FixAnswer::new("applied", None).still_apart());
    assert!(
        FixAnswer::new("applied", None)
            .merging("unknown", None)
            .still_apart()
    );
    let unchanged = FixAnswer::new("skipped", None).without_changes();
    assert!(unchanged.unchanged);
    let result = JoinResult::of(&step("a"), &answer);
    assert_eq!(
        (
            result.lead.as_str(),
            result.merges,
            result.reason,
            result.applied,
            result.unchanged
        ),
        ("lead", Some(Merge::No), Some(MergeReason::Folder), true, false)
    );
}
