use std::collections::BTreeMap;
use std::sync::Arc;

use super::errors::{ManageError, octo_code};
use super::rules_sql::ListKind;
use super::run_store::{self, NewRun, RunKind};
use super::runs::{QUEUE_LIMIT, words as run_words};
use super::selection::{ParamList, Selection, Viewer};
use super::service::{ManageClock, TestClock};
use super::stage::{MAX_TOTAL_BYTES, STAGE_TTL_MS, StagePart, StageStore};
use super::test_fixture::{Fixture, START_MS, SongSpec};
use serde_json::json;

const RUN: &str = "wAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const OTHER: &str = "wBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
const THIRD: &str = "wCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";

fn store() -> (Arc<TestClock>, StageStore) {
    let clock = TestClock::new(START_MS);
    let store = StageStore::new(Arc::clone(&clock) as Arc<dyn ManageClock>);
    (clock, store)
}

fn ids(from: usize, count: usize) -> Vec<String> {
    (from..from + count).map(|n| format!("song-{n:06}")).collect()
}

fn ids_part(run: &str, part: u32, parts: u32, list: Vec<String>) -> StagePart {
    let stamps: BTreeMap<String, String> = list.iter().map(|id| (id.clone(), format!("1-{id}-9"))).collect();
    StagePart {
        run_id: run.to_string(),
        part,
        parts,
        ids: list,
        stamps,
        ..StagePart::default()
    }
}

fn refused(result: Result<impl std::fmt::Debug, ManageError>) -> ManageError {
    result.expect_err("refused")
}

#[test]
fn stage_parts_add_up_and_a_resent_part_replaces_the_earlier_copy() {
    let (_, store) = store();
    let first = store
        .put("ann", ids_part(RUN, 1, 3, ids(0, 5_000)))
        .expect("part 1");
    assert_eq!((first.have, first.parts), (1, 3));
    store
        .put("ann", ids_part(RUN, 2, 3, ids(100_000, 5_000)))
        .expect("part 2, wrong copy");
    store
        .put("ann", ids_part(RUN, 3, 3, ids(10_000, 2_000)))
        .expect("part 3");
    let resent = store
        .put("ann", ids_part(RUN, 2, 3, ids(5_000, 5_000)))
        .expect("part 2 again");
    assert_eq!(
        (resent.have, resent.parts),
        (3, 3),
        "a resent part is not counted twice"
    );
    let staged = store.take("ANN", RUN).expect("the whole stage");
    assert_eq!(
        staged.ids,
        ids(0, 12_000),
        "parts join in order and the resent copy replaced the first"
    );
    assert_eq!(staged.stamps.len(), 12_000);
    assert_eq!(
        staged.stamps.get("song-011999").map(String::as_str),
        Some("1-song-011999-9")
    );
    assert!(staged.exclude.is_empty());
    assert_eq!(store.held_bytes(), 0, "a taken stage holds no memory");
    assert_eq!(store.open_count("ann"), 0);
}

#[test]
fn a_missing_part_is_named_and_the_stage_stays_until_it_arrives() {
    let (_, store) = store();
    store.put("ann", ids_part(RUN, 1, 3, ids(0, 10))).expect("part 1");
    store
        .put("ann", ids_part(RUN, 3, 3, ids(20, 10)))
        .expect("part 3");
    let error = refused(store.take("ann", RUN));
    assert_eq!(error.code, 10);
    assert_eq!(error.octo_code, octo_code::STAGE_PART_MISSING);
    assert_eq!(error.octo_part, Some(2));
    assert_eq!(error.message, "Part 2 of 3 didn't arrive. Send it again.");
    store
        .put("ann", ids_part(RUN, 2, 3, ids(10, 10)))
        .expect("part 2 sent again");
    assert_eq!(store.take("ann", RUN).expect("now whole").ids, ids(0, 30));
}

#[test]
fn a_stage_expires_ten_minutes_after_its_last_part_and_holds_no_memory() {
    let (clock, store) = store();
    // RUN's only part and OTHER's first part at 0; OTHER's second at 5 minutes; bob's THIRD at
    // 10 minutes. Each is read one millisecond before and exactly at its ten minutes.
    store
        .put("ann", ids_part(RUN, 1, 1, ids(0, 10)))
        .expect("one stage");
    store
        .put("ann", ids_part(OTHER, 1, 2, ids(0, 10)))
        .expect("another, part 1");
    clock.advance(300_000);
    store
        .put("ann", ids_part(OTHER, 2, 2, ids(10, 10)))
        .expect("its part 2, five minutes later");
    clock.advance(STAGE_TTL_MS - 300_000 - 1);
    store
        .take("ann", RUN)
        .expect("one millisecond before ten minutes it still starts");
    clock.advance(1);
    store
        .put("bob", ids_part(THIRD, 1, 1, ids(0, 10)))
        .expect("bob's stage, at ten minutes");
    clock.advance(STAGE_TTL_MS - 300_000 - 1);
    store
        .take("ann", OTHER)
        .expect("counted from the last part, not the first");
    clock.advance(300_001);
    let error = refused(store.take("bob", THIRD));
    assert_eq!(error.code, 10);
    assert_eq!(error.octo_code, octo_code::STAGE_EXPIRED);
    assert_eq!(
        error.message,
        "That selection took too long and was dropped. Select again."
    );
    assert_eq!(store.held_bytes(), 0, "an expired stage holds no memory");
}

#[test]
fn a_third_open_stage_and_a_part_past_the_total_cap_are_refused_with_the_limit_words() {
    let (clock, store) = store();
    assert_eq!(MAX_TOTAL_BYTES, 32 << 20);
    assert_eq!(store.limit(), MAX_TOTAL_BYTES);
    store
        .put("ann", ids_part(RUN, 1, 2, ids(0, 10)))
        .expect("first stage");
    store
        .put("ann", ids_part(OTHER, 1, 2, ids(0, 10)))
        .expect("second stage");
    let error = refused(store.put("ann", ids_part(THIRD, 1, 2, ids(0, 10))));
    assert_eq!((error.code, error.octo_code), (10, octo_code::STAGE_OPEN_LIMIT));
    assert_eq!(error.message, "Finish your other selection first.");
    store
        .put("ann", ids_part(RUN, 2, 2, ids(10, 10)))
        .expect("an open stage still takes parts");
    store
        .put("bob", ids_part(THIRD, 1, 2, ids(0, 10)))
        .expect("another person has their own two");

    let small = StageStore::with_limit(Arc::clone(&clock) as Arc<dyn ManageClock>, 4_000);
    small
        .put("ann", ids_part(RUN, 1, 2, ids(0, 20)))
        .expect("under the cap");
    let error = refused(small.put("bob", ids_part(OTHER, 1, 1, ids(0, 20))));
    assert_eq!((error.code, error.octo_code), (10, octo_code::STAGE_BUSY));
    assert_eq!(
        error.message,
        "Octo is busy with other selections. Try again shortly."
    );
    small
        .put("ann", ids_part(RUN, 1, 2, ids(0, 20)))
        .expect("a resent part only replaces its own bytes");
}

#[test]
fn only_the_person_who_staged_it_can_add_to_or_start_it() {
    let (_, store) = store();
    store
        .put("ann", ids_part(RUN, 1, 2, ids(0, 10)))
        .expect("ann's part 1");
    let error = refused(store.put("bob", ids_part(RUN, 2, 2, ids(10, 10))));
    assert_eq!((error.code, error.octo_code), (50, octo_code::STAGE_OWNER));
    assert_eq!(
        error.message,
        "Only the person who selected these can start this change."
    );
    store
        .put("ann", ids_part(RUN, 2, 2, ids(10, 10)))
        .expect("ann's part 2");
    let error = refused(store.take("bob", RUN));
    assert_eq!((error.code, error.octo_code), (50, octo_code::STAGE_OWNER));
    assert_eq!(
        store.take("ann", RUN).expect("ann can still start it").ids,
        ids(0, 20)
    );
}

#[test]
fn stage_part_shapes_are_checked() {
    let (_, store) = store();
    let mut short = ids_part(RUN, 1, 1, ids(0, 1));
    short.run_id = "short".to_string();
    assert_eq!(refused(store.put("ann", short)).octo_code, octo_code::BAD_PARAM);
    assert_eq!(
        refused(store.put("ann", ids_part(RUN, 0, 1, ids(0, 1)))).octo_code,
        octo_code::BAD_PARAM
    );
    assert_eq!(
        refused(store.put("ann", ids_part(RUN, 2, 1, ids(0, 1)))).octo_code,
        octo_code::BAD_PARAM
    );
    assert_eq!(
        refused(store.put("ann", ids_part(RUN, 1, 41, ids(0, 1)))).octo_code,
        octo_code::BAD_PARAM
    );
    let error = refused(store.put("ann", ids_part(RUN, 1, 1, ids(0, 5_001))));
    assert_eq!((error.code, error.octo_code), (10, octo_code::TOO_LARGE));
    assert_eq!(
        error.message,
        "Select fewer than 5,000 at once, or send the selection in parts."
    );
    let mut both = ids_part(RUN, 1, 1, ids(0, 2));
    both.exclude = ids(5, 1);
    let error = refused(store.put("ann", both));
    assert_eq!(
        (error.octo_code, error.message.as_str()),
        (octo_code::STAGE_TWICE, "Send the selection once.")
    );
    let mut late_rules = StagePart {
        run_id: RUN.to_string(),
        part: 2,
        parts: 2,
        exclude: ids(0, 2),
        ..StagePart::default()
    };
    late_rules.rules = Some(r#"{"matchMode":"all","rules":[]}"#.to_string());
    assert_eq!(
        refused(store.put("ann", late_rules)).octo_code,
        octo_code::STAGE_TWICE
    );
    let empty = StagePart {
        run_id: RUN.to_string(),
        part: 1,
        parts: 1,
        ..StagePart::default()
    };
    assert_eq!(
        refused(store.put("ann", empty)).octo_code,
        octo_code::MISSING_PARAM
    );
    store
        .put("ann", ids_part(RUN, 1, 2, ids(0, 2)))
        .expect("a good part");
    assert_eq!(
        refused(store.put("ann", ids_part(RUN, 2, 3, ids(2, 2)))).octo_code,
        octo_code::BAD_PARAM,
        "one parts value per stage"
    );
}

#[test]
fn a_select_all_stage_carries_its_rules_on_part_one() {
    let (_, store) = store();
    let rules = r#"{"matchMode":"all","rules":[{"field":"genre","op":"is","value":"Pop"}]}"#;
    let mut first = StagePart {
        run_id: RUN.to_string(),
        part: 1,
        parts: 2,
        exclude: ids(0, 5_000),
        ..StagePart::default()
    };
    first
        .stamps
        .insert("song-000000".to_string(), "dropped".to_string());
    store.put("ann", first.clone()).expect("part 1 without rules");
    store
        .put(
            "ann",
            StagePart {
                run_id: RUN.to_string(),
                part: 2,
                parts: 2,
                exclude: ids(5_000, 2_000),
                ..StagePart::default()
            },
        )
        .expect("part 2");
    assert_eq!(
        refused(store.take("ann", RUN)).octo_code,
        octo_code::MISSING_PARAM,
        "a select-all stage needs its rules"
    );
    first.rules = Some(rules.to_string());
    store.put("ann", first).expect("part 1 sent again with its rules");
    let staged = store.take("ann", RUN).expect("the whole stage");
    assert_eq!(staged.exclude, ids(0, 7_000));
    assert_eq!(staged.rules.as_deref(), Some(rules));
    assert!(staged.ids.is_empty());
    assert!(staged.stamps.is_empty(), "an excludeIds part carries no stamps");
}

#[test]
fn a_direct_selection_is_read_and_checked() {
    let many: Vec<(String, String)> = ids(0, 5_001)
        .into_iter()
        .map(|id| ("ids".to_string(), id))
        .collect();
    let error = Selection::read(&ParamList(many)).expect_err("over the cap");
    assert_eq!((error.code, error.octo_code), (10, octo_code::TOO_LARGE));
    let both = ParamList::of(&[("stage", RUN), ("ids", "s1")]);
    assert_eq!(
        Selection::read(&both).expect_err("both").octo_code,
        octo_code::STAGE_TWICE
    );
    let lonely = ParamList::of(&[("excludeIds", "s1")]);
    assert_eq!(
        Selection::read(&lonely).expect_err("no rules").octo_code,
        octo_code::MISSING_PARAM
    );
    let direct = ParamList::of(&[("ids", "s1"), ("ids[]", "s2"), ("stamps", r#"{"s1":"1-2-3"}"#)]);
    let selection = Selection::read(&direct).expect("a direct selection");
    assert_eq!(selection.ids, ["s1", "s2"]);
    assert_eq!(selection.stamps.get("s1").map(String::as_str), Some("1-2-3"));
    let staged = Selection::read(&ParamList::of(&[("runId", RUN)])).expect("a staged selection");
    assert_eq!(staged.stage.as_deref(), Some(RUN));
}

#[tokio::test]
async fn a_selection_id_that_already_names_a_run_answers_already_started() {
    let fixture = Fixture::start().await;
    fixture
        .store
        .write(|tx| {
            run_store::insert_run(
                tx,
                &NewRun {
                    run: RUN.to_string(),
                    kind: RunKind::Edit,
                    label: "Change 2 songs".to_string(),
                    started_by: "ann".to_string(),
                    target_run: None,
                    set_json: None,
                    total: 2,
                    big: false,
                    created_at: START_MS,
                },
            )?;
            Ok(())
        })
        .await
        .expect("the run row");
    let error = fixture
        .service
        .stage_part("ann", ids_part(RUN, 1, 1, ids(0, 2)))
        .await
        .expect_err("refused");
    assert_eq!((error.code, error.octo_code), (10, octo_code::STAGE_STARTED));
    assert_eq!(error.message, "That change was already started.");
    fixture
        .service
        .stage_part("ann", ids_part(OTHER, 1, 1, ids(0, 2)))
        .await
        .expect("a fresh id stages");
}

#[tokio::test]
async fn a_staged_change_refused_for_a_full_queue_keeps_its_selection() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    fixture.add_song(SongSpec::new(lib, "s1", "One")).await;
    fixture
        .store
        .write(|tx| {
            for n in 0..QUEUE_LIMIT {
                run_store::insert_run(
                    tx,
                    &NewRun {
                        run: format!("queued-{n:04}"),
                        kind: RunKind::Edit,
                        label: "Change 1 song".to_string(),
                        started_by: "ann".to_string(),
                        target_run: None,
                        set_json: None,
                        total: 1,
                        big: false,
                        created_at: START_MS,
                    },
                )?;
            }
            Ok(())
        })
        .await
        .expect("a full queue");
    fixture
        .service
        .stage_part("ann", ids_part(RUN, 1, 1, vec!["s1".to_string()]))
        .await
        .expect("staged");
    let viewer = Viewer::new("ann", true, None, false, false);
    let staged = || Selection {
        kind: ListKind::Song,
        ids: Vec::new(),
        exclude: Vec::new(),
        rules: None,
        stamps: BTreeMap::new(),
        stage: Some(RUN.to_string()),
    };
    let set = json!({ "album": "Beta" });
    let refused = fixture
        .service
        .start_edit(&viewer, "ann", staged(), &set)
        .await
        .expect_err("the queue is full");
    assert_eq!(
        (refused.octo_code, refused.message.as_str()),
        (octo_code::RUN_BUSY, run_words::QUEUE_FULL)
    );
    fixture
        .store
        .write(|tx| {
            tx.execute("DELETE FROM edit_run WHERE run LIKE 'queued-%'", [])?;
            Ok(())
        })
        .await
        .expect("the queue empties");
    let started = fixture
        .service
        .start_edit(&viewer, "ann", staged(), &set)
        .await
        .expect("the same selection starts");
    assert_eq!(started, RUN);
    assert_eq!(
        fixture
            .service
            .take_stage("ann", RUN)
            .expect_err("the stage went with the start")
            .octo_code,
        octo_code::STAGE_EXPIRED
    );
}
