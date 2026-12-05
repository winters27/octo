use super::*;
use crate::services::own_library::kinds::PassPhase;
use crate::services::own_library::meta::{self, WitnessSet};
use crate::services::own_library::test_kit::{Kit, KitOptions, song};

/// `count` songs, ten to a folder `F0`, `F1`, and so on.
fn fill(kit: &Kit, count: u32) -> Vec<String> {
    (0..count)
        .map(|n| {
            let path = format!("F{}/{n:03}.flac", n / 10);
            kit.fs.put(
                &path,
                &song(
                    &format!("Song {n}"),
                    &format!("Album {}", n / 10),
                    "Ar",
                    n % 10 + 1,
                ),
            );
            path
        })
        .collect()
}

async fn witnesses(kit: &Kit) -> Option<WitnessSet> {
    let lib = kit.lib;
    kit.store
        .read(move |conn| Ok(meta::witnesses(conn, lib).ok().flatten()))
        .await
        .expect("reads")
}

async fn count(kit: &Kit, sql: &str) -> i64 {
    kit.query(sql, |row| row.get(0)).await
}

#[tokio::test]
async fn a_new_store_carries_the_none_flag_and_its_first_pass_proves() {
    let kit = Kit::new().await;
    assert_eq!(witnesses(&kit).await, Some(WitnessSet::NoneFlag));
    fill(&kit, 3);
    let pass = kit.whole_pass().await;
    assert!(pass.end.proven);
    assert!(matches!(witnesses(&kit).await, Some(WitnessSet::List(list)) if list.len() == 3));
    kit.close().await;
}

#[tokio::test]
async fn a_bare_root_after_proven_rows_marks_nothing_and_proves_when_the_share_returns() {
    let kit = Kit::new().await;
    fill(&kit, 10);
    kit.whole_pass().await;
    kit.fs.take_tree();
    let bare = kit.whole_pass().await;
    assert!(!bare.end.proven);
    assert_eq!(bare.marked, 0);
    assert!(kit.missing_ids().await.is_empty());
    kit.fs.put_tree();
    assert!(kit.whole_pass().await.end.proven);
    kit.close().await;
}

#[tokio::test]
async fn a_bare_root_holding_only_octos_folders_marks_nothing() {
    let kit = Kit::new().await;
    fill(&kit, 10);
    kit.whole_pass().await;
    kit.fs.take_tree();
    kit.fs
        .put(".octo-incoming/job/a.flac", &song("Incoming", "In", "Ar", 1));
    kit.fs.put(".octo-family/b.flac", &song("Family", "Fa", "Ar", 1));
    let pass = kit.whole_pass().await;
    assert!(!pass.end.proven);
    assert_eq!(pass.marked, 0);
    assert_eq!(pass.listed, 0, "Octo's folders are skipped");
    kit.close().await;
}

#[tokio::test]
async fn unknown_files_on_a_bare_root_stay_out_of_the_proof_set_over_three_passes() {
    let kit = Kit::new().await;
    fill(&kit, 10);
    kit.whole_pass().await;
    kit.fs.take_tree();
    kit.fs.put("X/new1.flac", &song("New one", "Nx", "Ar", 1));
    kit.fs.put("X/new2.flac", &song("New two", "Nx", "Ar", 2));
    for _ in 0..3 {
        let pass = kit.whole_pass().await;
        assert!(!pass.end.proven);
        assert_eq!(pass.marked, 0);
    }
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM song WHERE taint = 'unproven'").await,
        2
    );
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM song WHERE rel_path IS NULL").await,
        0
    );
    kit.close().await;
}

#[tokio::test]
async fn a_file_at_a_known_path_with_another_size_does_not_prove_and_the_real_file_returns() {
    let kit = Kit::new().await;
    let paths = fill(&kit, 10);
    kit.whole_pass().await;
    kit.fs.take_tree();
    kit.fs
        .put(&paths[0], &song("A much longer impostor title", "Imp", "Ar", 1));
    for _ in 0..3 {
        let pass = kit.whole_pass().await;
        assert!(!pass.end.proven);
        assert_eq!(pass.marked, 0);
    }
    kit.fs.put_tree();
    assert!(kit.whole_pass().await.end.proven);
    let title: String = kit
        .query_with(
            "SELECT title FROM song WHERE rel_path = ?1",
            paths[0].as_bytes().to_vec(),
            |row| row.get(0),
        )
        .await;
    assert_eq!(title, "Song 0", "the row has its real file's facts again");
    kit.close().await;
}

#[tokio::test]
async fn a_renamed_top_level_is_proven_by_identity_and_keeps_its_ids() {
    let kit = Kit::new().await;
    for n in 0..5u32 {
        kit.fs.put(
            &format!("Top/A/{n}.flac"),
            &song(&format!("Song {n}"), "Al", "Ar", n + 1),
        );
    }
    kit.whole_pass().await;
    let before = kit.present().await;
    kit.fs.rename("Top", "Top2");
    let pass = kit.whole_pass().await;
    assert!(pass.end.proven);
    assert_eq!(pass.marked, 0);
    let after = kit.present().await;
    for (path, id) in before {
        assert_eq!(after.get(&path.replacen("Top/", "Top2/", 1)), Some(&id));
    }
    kit.close().await;
}

#[tokio::test]
async fn a_drop_between_the_walk_and_the_reconcile_marks_nothing() {
    let kit = Kit::new().await;
    let paths = fill(&kit, 10);
    kit.whole_pass().await;
    kit.fs.remove(&paths[0]);
    kit.fs.put("N/new.flac", &song("New", "Nw", "Ar", 1));
    let paused = kit.whole_pass_paused(PassPhase::Reconciling).await;
    kit.fs.take_tree();
    let pass = paused.resume().await;
    assert_eq!(pass.proof, "Withdrawn");
    assert_eq!(pass.marked, 0);
    assert!(kit.missing_ids().await.is_empty());
    let taint: String = kit
        .query(
            "SELECT taint FROM song WHERE rel_path = CAST('N/new.flac' AS BLOB)",
            |row| row.get(0),
        )
        .await;
    assert_eq!(taint, "seen", "the row the pass inserted stays tainted");
    kit.close().await;
}

#[tokio::test]
async fn sixty_percent_gone_is_held_then_marked_by_the_next_whole_pass() {
    let kit = Kit::new().await;
    fill(&kit, 100);
    kit.whole_pass().await;
    for folder in 0..6 {
        kit.fs.remove(&format!("F{folder}"));
    }
    let held = kit.whole_pass().await;
    assert_eq!(held.held, 60);
    assert_eq!(held.marked, 0);
    assert_eq!(kit.state.get().held, 60);
    let confirmed = kit.whole_pass().await;
    assert_eq!(confirmed.marked, 60);
    assert_eq!(kit.state.get().held, 0);
    kit.close().await;
}

#[tokio::test]
async fn accept_root_makes_a_bare_mount_the_library_and_preview_changes_nothing() {
    let kit = Kit::new().await;
    fill(&kit, 5);
    kit.whole_pass().await;
    kit.fs.take_tree();
    for n in 0..3u32 {
        kit.fs.put(
            &format!("X/{n}.flac"),
            &song(&format!("Other {n}"), "Ox", "Ar", n + 1),
        );
    }
    let preview = kit.accept_pass(AcceptMode::Preview).await;
    assert!(!preview.accepted);
    assert_eq!(preview.root.files_here, 3);
    assert_eq!(preview.root.known_found, 0);
    assert_eq!(preview.marked, 0);
    let applied = kit.accept_pass(AcceptMode::Apply).await;
    assert!(applied.accepted);
    assert_eq!(applied.marked, 5);
    assert_eq!(
        count(
            &kit,
            "SELECT COUNT(*) FROM song WHERE rel_path IS NOT NULL AND taint IS NULL"
        )
        .await,
        3
    );
    kit.close().await;
}

#[tokio::test]
async fn accept_root_on_a_stale_card_after_a_late_mount_accepts_nothing() {
    let kit = Kit::new().await;
    fill(&kit, 5);
    kit.whole_pass().await;
    kit.fs.take_tree();
    assert!(!kit.whole_pass().await.end.proven);
    kit.fs.put_tree();
    let pass = kit.accept_pass(AcceptMode::Apply).await;
    assert!(pass.end.proven);
    assert!(!pass.accepted, "the pass proved by itself");
    assert_eq!(pass.marked, 0);
    kit.close().await;
}

#[tokio::test]
async fn the_first_whole_pass_over_fifty_files_writes_eight_spread_witnesses() {
    let kit = Kit::new().await;
    fill(&kit, 50);
    kit.whole_pass().await;
    let Some(WitnessSet::List(list)) = witnesses(&kit).await else {
        panic!("witnesses are stored");
    };
    assert_eq!(list.len(), 8);
    let tops: std::collections::BTreeSet<Vec<u8>> = list
        .iter()
        .map(|w| w.path.components().next().expect("a folder").to_vec())
        .collect();
    assert_eq!(tops.len(), 5, "spread over the five folders");
    for witness in &list {
        let stat = kit.fs.stat_of(&witness.path.display());
        assert_eq!(i64::try_from(stat.size).ok(), Some(witness.size));
        assert_eq!(stat.mtime_ns, witness.mtime_ns);
    }
    kit.close().await;
}

#[tokio::test]
async fn witnesses_recreated_with_another_size_do_not_prove_a_watcher_pass() {
    let kit = Kit::new().await;
    fill(&kit, 10);
    kit.whole_pass().await;
    let Some(WitnessSet::List(list)) = witnesses(&kit).await else {
        panic!("witnesses are stored");
    };
    for witness in &list {
        kit.fs.put(
            &witness.path.display(),
            &song("Recreated with a longer title", "R", "Ar", 1),
        );
    }
    let pass = kit.watcher_pass(&["F0"], WindowMark::Closes).await;
    assert_eq!(pass.proof, "NotJudged");
    assert!(pass.ask_whole);
    assert_eq!(pass.marked, 0);
    kit.close().await;
}

#[tokio::test]
async fn every_file_retagged_outside_marks_nothing_and_the_next_pass_proves_again() {
    let kit = Kit::new().await;
    let paths = fill(&kit, 10);
    kit.whole_pass().await;
    for (n, path) in paths.iter().enumerate() {
        kit.fs.put(path, &song(&format!("Retagged {n}"), "Al", "Ar", 1));
    }
    let first = kit.whole_pass().await;
    assert!(!first.end.proven);
    assert_eq!(first.marked, 0);
    let second = kit.whole_pass().await;
    assert!(second.end.proven, "no person acting");
    assert_eq!(second.marked, 0);
    assert_eq!(kit.whole_pass().await.proof, "Proven");
    kit.close().await;
}

#[tokio::test]
async fn a_first_index_stopped_then_a_bare_share_is_unproven_and_marks_nothing() {
    let kit = Kit::new().await;
    fill(&kit, 10);
    kit.whole_pass_stopped_after_reads().await;
    assert_ne!(
        witnesses(&kit).await,
        Some(WitnessSet::NoneFlag),
        "the first batch cleared the none flag"
    );
    kit.fs.take_tree();
    let bare = kit.whole_pass().await;
    assert!(!bare.end.proven);
    assert_eq!(bare.marked, 0);
    assert!(kit.missing_ids().await.is_empty());
    kit.fs.put_tree();
    let back = kit.whole_pass().await;
    assert!(
        !back.end.proven,
        "rows only a failed proof saw never prove by themselves"
    );
    assert_eq!(back.marked, 0);
    assert!(kit.accept_pass(AcceptMode::Apply).await.end.proven);
    kit.close().await;
}

#[tokio::test]
async fn a_store_first_indexed_on_a_bare_mount_point_waits_for_accept_when_the_share_arrives() {
    let kit = Kit::new().await;
    kit.fs.put("Stray/x.flac", &song("Stray", "St", "Ar", 1));
    assert!(
        kit.whole_pass().await.end.proven,
        "an empty store proves by its none flag"
    );
    kit.fs.remove("Stray");
    fill(&kit, 5);
    let arrived = kit.whole_pass().await;
    assert!(!arrived.end.proven);
    assert_eq!(arrived.marked, 0);
    assert_eq!((arrived.root.files_here, arrived.root.known_found), (5, 0));
    let accepted = kit.accept_pass(AcceptMode::Apply).await;
    assert!(accepted.accepted);
    assert_eq!(accepted.marked, 1);
    assert_eq!(kit.present().await.len(), 5);
    kit.close().await;
}

#[tokio::test]
async fn a_tainted_file_renamed_outside_then_a_bare_pass_does_not_prove() {
    let kit = Kit::new().await;
    fill(&kit, 5);
    kit.whole_pass().await;
    kit.fs.take_tree();
    kit.fs.put("X/t.flac", &song("Tainted", "Tx", "Ar", 1));
    assert!(!kit.whole_pass().await.end.proven);
    kit.fs.rename("X", "Y");
    let pass = kit.whole_pass().await;
    assert!(!pass.end.proven, "an unproven row found by identity is not proof");
    assert_eq!(pass.marked, 0);
    kit.close().await;
}

#[tokio::test]
async fn the_first_albums_copied_in_under_the_watcher_are_proven_by_the_whole_pass() {
    let kit = Kit::new().await;
    assert!(kit.whole_pass().await.end.proven);
    for n in 0..3u32 {
        kit.fs.put(
            &format!("First/{n}.flac"),
            &song(&format!("First {n}"), "First", "Ar", n + 1),
        );
    }
    let watched = kit.watcher_pass(&["First"], WindowMark::Closes).await;
    assert_eq!(watched.inserted, 3);
    let whole = kit.whole_pass().await;
    assert!(whole.end.proven);
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM song WHERE taint IS NULL").await,
        3
    );
    kit.close().await;
}

#[tokio::test]
async fn an_apply_whose_counts_changed_since_the_card_runs_as_a_preview() {
    let kit = Kit::new().await;
    fill(&kit, 5);
    kit.whole_pass().await;
    kit.fs.take_tree();
    for n in 0..3u32 {
        kit.fs.put(
            &format!("X/{n}.flac"),
            &song(&format!("Other {n}"), "Ox", "Ar", n + 1),
        );
    }
    let card = kit.accept_pass(AcceptMode::Preview).await;
    assert_eq!(card.accept_mismatch, None);
    kit.fs.put("X/3.flac", &song("Other 3", "Ox", "Ar", 4));
    kit.scanner.request_accept(card.root);
    let changed = kit.accept_pass(AcceptMode::Apply).await;
    assert!(
        !changed.accepted,
        "other counts than the admin confirmed apply nothing"
    );
    assert_eq!(changed.marked, 0);
    assert_eq!(changed.root.files_here, 4);
    assert_eq!(changed.accept_mismatch, Some(changed.root));
    assert!(kit.missing_ids().await.is_empty());

    kit.scanner.request_accept(changed.root);
    let applied = kit.accept_pass(AcceptMode::Apply).await;
    assert!(applied.accepted);
    assert_eq!(applied.accept_mismatch, None);
    assert_eq!(applied.marked, 5);
    kit.close().await;
}

/// Records every hook call: the pass kind each `pass_done` saw and the mark it carried.
#[derive(Default)]
struct Recorded {
    starts: Mutex<i64>,
    done: Mutex<Vec<(Option<PassKind>, Option<i64>)>>,
}

#[async_trait::async_trait]
impl PassHooks for Recorded {
    async fn whole_starting(&self) -> Option<i64> {
        let mut starts = self.starts.lock();
        *starts += 1;
        Some(*starts * 100)
    }

    async fn pass_done(
        &self,
        _request: &PassRequest,
        result: &Result<PassOutcome, PassError>,
        whole_mark: Option<i64>,
    ) {
        let kind = result.as_ref().ok().map(|outcome| outcome.end.kind);
        self.done.lock().push((kind, whole_mark));
    }
}

#[tokio::test]
async fn pass_hooks_run_before_whole_passes_and_after_every_pass() {
    let kit = Kit::new().await;
    fill(&kit, 10);
    let hooks = Arc::new(Recorded::default());
    kit.scanner
        .set_pass_hooks(Some(Arc::clone(&hooks) as Arc<dyn PassHooks>));
    kit.whole_pass().await;
    kit.watcher_pass(&["F0"], WindowMark::Closes).await;
    kit.reread_pass().await;
    kit.whole_pass().await;
    assert_eq!(
        *hooks.done.lock(),
        vec![
            (Some(PassKind::Whole), Some(100)),
            (Some(PassKind::Watcher), None),
            (Some(PassKind::Reread), None),
            (Some(PassKind::Whole), Some(200)),
        ]
    );
    kit.scanner.set_pass_hooks(None);
    kit.whole_pass().await;
    assert_eq!(hooks.done.lock().len(), 4, "no hooks, no calls");
    kit.close().await;
}

#[tokio::test]
async fn a_bare_mount_with_one_leftover_at_a_known_path_never_proves_over_three_passes() {
    use octo_library::rules::{NavidromeSettings, PurgeMissing};

    let options = KitOptions {
        settings: NavidromeSettings {
            purge_missing: PurgeMissing::Always,
            ..NavidromeSettings::default()
        },
        ..KitOptions::default()
    };
    let kit = Kit::with(options).await;
    let paths = fill(&kit, 10);
    assert!(kit.whole_pass().await.end.proven);
    let before = kit.present().await;
    assert_eq!(before.len(), 10);

    // Leave only row X (`paths[0]`) in C; the rest are tainted `unproven` (e.g. from an earlier pass).
    let keep = paths[0].as_bytes().to_vec();
    kit.store
        .write(move |ctx| {
            ctx.execute(
                "UPDATE song SET taint = 'unproven', taint_pass = 1 WHERE rel_path <> ?1",
                [keep],
            )
            .map_err(octo_store::StoreError::Sql)?;
            Ok(())
        })
        .await
        .expect("tainted");

    // Mount drops: bare mount holds a leftover file at X's path with another size.
    kit.fs.take_tree();
    kit.fs.put(&paths[0], &song("Leftover at X", "Bare", "Ar", 1));

    for step in 0..3 {
        let pass = kit.whole_pass().await;
        assert!(!pass.end.proven, "pass {step} on bare mount must stay unproven");
        assert_eq!(pass.marked, 0, "pass {step} must mark nothing");
        assert_eq!(pass.purged, 0, "pass {step} must purge nothing");
    }
    assert_eq!(kit.present().await.len(), 10);

    // Real share returns and is accepted: all 10 original rows keep their ids and facts.
    kit.fs.put_tree();
    let accepted = kit.accept_pass(AcceptMode::Apply).await;
    assert!(accepted.end.proven);
    assert_eq!(kit.present().await, before);
    kit.close().await;
}
