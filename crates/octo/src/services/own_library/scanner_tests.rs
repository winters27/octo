use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use octo_library::LibPath;
use octo_library::read::Container;
use tokio::sync::Notify;

use super::*;
use crate::services::own_library::kinds::PassPhase;
use crate::services::own_library::mem_fs::{InodeMode, Op};
use crate::services::own_library::test_kit::{KIT_START_MS, Kit, KitOptions, readers_for, song};

fn ns(ms: i64) -> i64 {
    ms * 1_000_000
}

async fn title_at(kit: &Kit, path: &str) -> String {
    kit.query_with(
        "SELECT title FROM song WHERE rel_path = ?1",
        path.as_bytes().to_vec(),
        |row| row.get(0),
    )
    .await
}

async fn racy_at(kit: &Kit, path: &str) -> bool {
    kit.query_with(
        "SELECT racy FROM song WHERE rel_path = ?1",
        path.as_bytes().to_vec(),
        |row| row.get(0),
    )
    .await
}

fn hold_at(
    phase_wanted: PassPhase,
    count: Arc<AtomicUsize>,
    reached: Arc<Notify>,
    release: Arc<Notify>,
) -> PhaseHook {
    Arc::new(move |phase: PassPhase| {
        let count = Arc::clone(&count);
        let reached = Arc::clone(&reached);
        let release = Arc::clone(&release);
        Box::pin(async move {
            if phase == phase_wanted && count.fetch_add(1, Ordering::SeqCst) == 0 {
                reached.notify_one();
                release.notified().await;
            }
            HookAction::Continue
        }) as Pin<Box<dyn Future<Output = HookAction> + Send>>
    })
}

#[tokio::test]
async fn a_second_whole_pass_reads_no_file() {
    let kit = Kit::new().await;
    for n in 1..=3 {
        kit.fs
            .put(&format!("A/{n}.flac"), &song(&format!("Song {n}"), "Al", "Ar", n));
    }
    assert_eq!(kit.whole_pass().await.read, 3);
    kit.fs.reset_counters();
    let second = kit.whole_pass().await;
    assert_eq!(second.read, 0);
    assert_eq!(kit.fs.counters().opens, 0, "an unchanged file is never opened");
    kit.close().await;
}

#[tokio::test]
async fn a_thousand_file_rename_under_path_hash_inodes_reads_no_file() {
    let kit = Kit::with(KitOptions {
        inodes: InodeMode::PathHash,
        ..KitOptions::default()
    })
    .await;
    for n in 0..1000u32 {
        kit.fs.put(
            &format!("Old/{n:04}.flac"),
            &song(
                &format!("Song {n}"),
                &format!("Album {}", n / 10),
                "Ar",
                n % 10 + 1,
            ),
        );
    }
    kit.whole_pass().await;
    let before = kit.present().await;
    kit.fs.reset_counters();
    kit.fs.rename("Old", "New");
    let pass = kit.whole_pass().await;
    assert_eq!(
        kit.fs.counters().opens,
        0,
        "the size, time and name match takes every stored read"
    );
    assert!(
        pass.end.proven,
        "the size, time and name match finds the proof set at its new paths"
    );
    assert_eq!(pass.marked, 0);
    let after = kit.present().await;
    assert_eq!(after.len(), 1000);
    for (path, id) in &before {
        assert_eq!(
            after.get(&path.replacen("Old/", "New/", 1)),
            Some(id),
            "{path} keeps its id"
        );
    }
    kit.close().await;
}

#[test]
fn twenty_thousand_renamed_files_pair_with_each_key_computed_once() {
    const FILES: usize = 20_000;
    let rows: Vec<(i64, String)> = (0..FILES).map(|n| (n as i64, format!("{n:05}.flac"))).collect();
    // The new side lists the same files in reverse, so a match is never at the same index.
    let paths: Vec<(i64, String)> = rows.iter().rev().cloned().collect();
    let mut left_calls = 0usize;
    let mut right_calls = 0usize;
    let pairs = pair_once(
        &rows,
        &paths,
        |(size, name)| {
            left_calls += 1;
            Some((*size, name.clone()))
        },
        |(size, name)| {
            right_calls += 1;
            Some((*size, name.clone()))
        },
    );
    assert_eq!(pairs.len(), FILES, "every renamed file pairs with its row");
    for (row_at, path_at) in &pairs {
        assert_eq!(rows[*row_at], paths[*path_at]);
    }
    assert_eq!(left_calls, FILES, "each row's key is computed once");
    assert_eq!(right_calls, FILES, "each path's key is computed once");
}

#[test]
fn a_key_shared_on_either_side_pairs_nothing_and_a_keyless_item_never_pairs() {
    let rows = [("a", 1), ("b", 2), ("b", 3), ("c", 4), ("d", 5)];
    let paths = [("a", 10), ("b", 20), ("c", 30), ("c", 40), ("d", 50)];
    let pairs = pair_once(
        &rows,
        &paths,
        |(key, _)| Some(*key),
        |(key, value)| (*value != 50).then_some(*key),
    );
    assert_eq!(
        pairs,
        vec![(0, 0)],
        "b has two rows, c two paths, and d's path has no key"
    );
}

#[tokio::test]
async fn a_same_size_rewrite_with_its_time_set_back_is_seen_by_its_change_time() {
    let kit = Kit::new().await;
    kit.fs.write("A/1.flac", &song("Aaaa", "Al", "Ar", 1), ns(1_000));
    kit.whole_pass().await;
    kit.fs.write("A/1.flac", &song("Bbbb", "Al", "Ar", 1), ns(1_000));
    kit.whole_pass().await;
    assert_eq!(title_at(&kit, "A/1.flac").await, "Bbbb");
    kit.close().await;
}

#[tokio::test]
async fn a_write_between_the_listing_and_the_read_is_read_at_its_new_stat() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", &song("First", "Al", "Ar", 1));
    let paused = kit.whole_pass_paused(PassPhase::Reading).await;
    kit.fs.put("A/1.flac", &song("Second take", "Al", "Ar", 1));
    let outcome = paused.resume().await;
    assert_eq!(outcome.inserted, 1);
    assert_eq!(title_at(&kit, "A/1.flac").await, "Second take");
    kit.close().await;
}

#[tokio::test]
async fn a_zero_byte_file_waits_and_then_the_real_one_is_read() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", "");
    kit.whole_pass().await;
    assert!(kit.songs().await.is_empty(), "an empty file is not read");
    kit.fs.put("A/1.flac", &song("One", "Al", "Ar", 1));
    kit.whole_pass().await;
    assert_eq!(title_at(&kit, "A/1.flac").await, "One");
    kit.close().await;
}

#[tokio::test]
async fn a_racy_file_is_read_once_more_after_the_window_with_no_listing_then_clean() {
    let kit = Kit::new().await;
    kit.fs
        .write("A/1.flac", &song("One", "Al", "Ar", 1), ns(KIT_START_MS));
    kit.whole_pass().await;
    assert!(racy_at(&kit, "A/1.flac").await);
    kit.fs.reset_counters();
    assert_eq!(kit.reread_pass().await.read, 0, "not before the window");
    kit.advance(2_001);
    let reread = kit.reread_pass().await;
    assert_eq!(reread.read, 1);
    assert_eq!(kit.fs.counters().lists, 0, "the reread pass lists no folder");
    assert!(!racy_at(&kit, "A/1.flac").await);
    assert_eq!(kit.reread_pass().await.read, 0, "clean after one re-read");
    kit.close().await;
}

#[tokio::test]
async fn a_rewrite_inside_the_window_after_the_first_read_is_seen() {
    let kit = Kit::new().await;
    kit.fs
        .write("A/1.flac", &song("One", "Al", "Ar", 1), ns(KIT_START_MS));
    kit.whole_pass().await;
    kit.fs
        .write("A/1.flac", &song("Two", "Al", "Ar", 1), ns(KIT_START_MS));
    kit.advance(2_001);
    kit.reread_pass().await;
    assert_eq!(title_at(&kit, "A/1.flac").await, "Two");
    kit.close().await;
}

#[tokio::test]
async fn a_file_dated_a_year_ahead_is_read_once_more_after_the_window_then_clean() {
    let kit = Kit::new().await;
    let year = 365 * 24 * 3_600_000;
    kit.fs
        .write("A/1.flac", &song("One", "Al", "Ar", 1), ns(KIT_START_MS + year));
    kit.whole_pass().await;
    assert!(racy_at(&kit, "A/1.flac").await);
    kit.advance(2_001);
    assert_eq!(
        kit.reread_pass().await.read,
        1,
        "the wrong clock is waited out from the read"
    );
    assert!(!racy_at(&kit, "A/1.flac").await);
    assert_eq!(kit.reread_pass().await.read, 0);
    assert_eq!(kit.whole_pass().await.read, 0);
    kit.close().await;
}

#[tokio::test]
async fn a_file_dated_a_second_ahead_waits_for_its_time_and_the_window() {
    let kit = Kit::new().await;
    kit.fs
        .write("A/1.flac", &song("One", "Al", "Ar", 1), ns(KIT_START_MS + 1_000));
    kit.whole_pass().await;
    kit.advance(2_001);
    assert_eq!(
        kit.reread_pass().await.read,
        0,
        "not before its time plus the window"
    );
    kit.advance(1_000);
    assert_eq!(kit.reread_pass().await.read, 1);
    kit.close().await;
}

#[tokio::test]
async fn a_file_back_at_its_path_after_any_number_of_passes_keeps_its_id() {
    let kit = Kit::new().await;
    kit.fs.put("Keep/anchor.flac", &song("Anchor", "Keep", "Keep", 1));
    kit.fs.put("A/1.flac", &song("One", "Al", "Ar", 1));
    kit.whole_pass().await;
    let id = kit.id_at("A/1.flac").await.expect("a row");
    kit.fs.remove("A/1.flac");
    for _ in 0..3 {
        kit.whole_pass().await;
    }
    assert!(kit.missing_ids().await.contains(&id));
    kit.fs.put("A/1.flac", &song("One again", "Al", "Ar", 1));
    kit.whole_pass().await;
    assert_eq!(
        kit.id_at("A/1.flac").await,
        Some(id),
        "D10: the path's claim holds"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_failed_listing_keeps_its_rows() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", &song("One", "Al", "Ar", 1));
    kit.fs.put("A/2.flac", &song("Two", "Al", "Ar", 2));
    kit.fs.put("B/1.flac", &song("Three", "Bl", "Ar", 1));
    kit.whole_pass().await;
    kit.fs.fail("A", Op::List, std::io::ErrorKind::Other, None);
    let pass = kit.whole_pass().await;
    assert_eq!(pass.marked, 0);
    assert!(kit.missing_ids().await.is_empty());
    assert_eq!(kit.present().await.len(), 3);
    kit.close().await;
}

#[tokio::test]
async fn a_derive_key_change_derives_again_with_no_file_read() {
    let kit = Kit::new().await;
    for n in 1..=3 {
        kit.fs
            .put(&format!("A/{n}.flac"), &song(&format!("Song {n}"), "Al", "Ar", n));
    }
    kit.whole_pass().await;
    kit.fs.reset_counters();
    let mut options = kit.options.clone();
    options.settings.artist_joiner = " / ".to_owned();
    let readers = Arc::new(readers_for(Arc::clone(&kit.extractor), &options, 1));
    let key = readers.derive_key.clone();
    assert_ne!(
        key, kit.readers.derive_key,
        "a joiner change moves the derive key"
    );
    kit.scanner.set_readers(readers);
    let pass = kit.reread_pass().await;
    assert_eq!(pass.reused, 3);
    assert_eq!(kit.fs.counters().opens, 0, "derived from the stored read");
    let derived: i64 = kit
        .query_with("SELECT COUNT(*) FROM song WHERE derive_key = ?1", key, |row| {
            row.get(0)
        })
        .await;
    assert_eq!(derived, 3);
    kit.close().await;
}

#[tokio::test]
async fn an_extract_version_bump_reads_that_containers_files_again() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", &song("One", "Al", "Ar", 1));
    kit.fs.put("A/2.mp3", &song("Two", "Al", "Ar", 2));
    kit.whole_pass().await;
    kit.fs.reset_counters();
    kit.extractor.set_version(Container::Flac, 2);
    let pass = kit.reread_pass().await;
    assert_eq!(pass.read, 1);
    assert_eq!(kit.fs.counters().opens, 1, "only the FLAC file");
    let key: String = kit
        .query_with(
            "SELECT extract_key FROM song WHERE rel_path = ?1",
            b"A/1.flac".to_vec(),
            |row| row.get(0),
        )
        .await;
    assert_eq!(
        Some(key),
        kit.readers.extract_key_for(&LibPath::from_text("A/1.flac"))
    );
    kit.close().await;
}

#[tokio::test]
async fn three_requests_during_a_pass_give_one_more_pass() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", &song("One", "Al", "Ar", 1));
    let listings = Arc::new(AtomicUsize::new(0));
    let reached = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    kit.scanner.set_phase_hook(Some(hold_at(
        PassPhase::Listing,
        Arc::clone(&listings),
        Arc::clone(&reached),
        Arc::clone(&release),
    )));
    let cancel = CancellationToken::new();
    let scanner = kit.scanner.clone();
    let stop = cancel.clone();
    let task = tokio::spawn(async move { scanner.run(stop).await });
    reached.notified().await;
    for _ in 0..3 {
        kit.scanner.request(PassRequest::Whole {
            full: false,
            accept: AcceptMode::No,
        });
    }
    release.notify_one();
    // Idle again: the loop sleeps on its quick-scan timer.
    kit.timer.wait_sleepers(1).await;
    assert_eq!(
        listings.load(Ordering::SeqCst),
        2,
        "the start's pass and one more"
    );
    assert!(!kit.scanner.has_pending());
    cancel.cancel();
    task.await.expect("the loop ends");
    kit.close().await;
}

#[tokio::test]
async fn watcher_passes_do_not_delay_the_quick_scan() {
    let kit = Kit::with(KitOptions {
        quick_scan_minutes: 1,
        ..KitOptions::default()
    })
    .await;
    kit.fs.put("A/1.flac", &song("One", "Al", "Ar", 1));
    let cancel = CancellationToken::new();
    let scanner = kit.scanner.clone();
    let stop = cancel.clone();
    let task = tokio::spawn(async move { scanner.run(stop).await });
    let first = kit
        .state
        .wait_for(|s| s.last_pass.as_ref().is_some_and(|p| p.kind == PassKind::Whole))
        .await
        .last_pass
        .expect("a pass");
    kit.timer.wait_sleepers(1).await;
    kit.timer.advance(Duration::from_secs(30));
    kit.scanner.request(PassRequest::Watcher {
        targets: [LibPath::from_text("A")].into_iter().collect(),
        window: WindowMark::Closes,
    });
    kit.state
        .wait_for(|s| s.last_pass.as_ref().is_some_and(|p| p.kind == PassKind::Watcher))
        .await;
    kit.timer.wait_sleepers(1).await;
    kit.timer.advance(Duration::from_secs(30));
    let quick = kit
        .state
        .wait_for(|s| {
            s.last_pass
                .as_ref()
                .is_some_and(|p| p.kind == PassKind::Whole && p.pass > first.pass)
        })
        .await;
    assert!(
        quick.last_pass.is_some(),
        "the quick scan ran one interval after the last whole pass"
    );
    cancel.cancel();
    task.await.expect("the loop ends");
    kit.close().await;
}

#[tokio::test]
async fn a_waiter_after_a_pass_ended_sees_it() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", &song("One", "Al", "Ar", 1));
    let pass = kit.whole_pass().await;
    let state = kit.state.wait_for(|s| s.last_pass.is_some()).await;
    assert_eq!(state.last_pass.expect("the pass").pass, pass.end.pass);
    kit.close().await;
}

#[tokio::test]
async fn a_cancel_mid_pass_ends_the_loop_and_the_next_whole_pass_resumes_its_number() {
    let kit = Kit::new().await;
    for n in 1..=3 {
        kit.fs
            .put(&format!("A/{n}.flac"), &song(&format!("Song {n}"), "Al", "Ar", n));
    }
    let count = Arc::new(AtomicUsize::new(0));
    let reached = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    kit.scanner.set_phase_hook(Some(hold_at(
        PassPhase::Reading,
        count,
        Arc::clone(&reached),
        Arc::clone(&release),
    )));
    let cancel = CancellationToken::new();
    let scanner = kit.scanner.clone();
    let stop = cancel.clone();
    let task = tokio::spawn(async move { scanner.run(stop).await });
    reached.notified().await;
    let stopped = kit.state.get().pass.expect("a pass runs").pass;
    cancel.cancel();
    release.notify_one();
    task.await.expect("the loop ends");
    let open: i64 = kit
        .query("SELECT COUNT(*) FROM pass_open", |row| row.get(0))
        .await;
    assert_eq!(open, 1, "the stopped pass stays unfinished");
    kit.scanner.set_phase_hook(None);
    let resumed = kit.whole_pass().await;
    assert_eq!(resumed.end.pass, stopped);
    assert_eq!(kit.present().await.len(), 3);
    kit.close().await;
}

#[tokio::test]
async fn a_retag_on_a_root_with_no_birth_time_keeps_the_birth_time() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", &song("One", "Al", "Ar", 1));
    kit.whole_pass().await;
    let birth: i64 = kit.query("SELECT birth_utc FROM song", |row| row.get(0)).await;
    kit.advance(60_000);
    kit.fs.put("A/1.flac", &song("One retagged", "Al", "Ar", 1));
    kit.whole_pass().await;
    let (after, source): (i64, String) = kit
        .query("SELECT birth_utc, created_source FROM song", |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .await;
    assert_eq!(after, birth);
    assert_eq!(source, "first-sight");
    kit.close().await;
}

#[tokio::test]
async fn symlinks_are_followed_and_a_loop_ends() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", &song("One", "Al", "Ar", 1));
    kit.fs.symlink("Link", "A");
    kit.fs.symlink("A/Back", "A");
    kit.whole_pass().await;
    let present: Vec<String> = kit.present().await.into_keys().collect();
    assert_eq!(present, vec!["A/1.flac".to_owned(), "Link/1.flac".to_owned()]);
    kit.close().await;
}

#[tokio::test]
async fn scoped_watcher_query_touches_only_target_prefix_and_handles_special_chars() {
    let kit = Kit::new().await;
    kit.fs.put("100%_mix\\rock/1.flac", &song("Hit", "Mix", "Ar", 1));
    kit.fs
        .put("100%_mix\\rock/sub/2.flac", &song("Sub", "Mix", "Ar", 2));
    kit.fs
        .put("100%_mix\\rock2/3.flac", &song("Sibling", "Mix", "Ar", 3));
    kit.fs.put("Other/4.flac", &song("Other", "Other", "Ar", 4));
    kit.whole_pass().await;

    let lib = kit.lib;
    let target = LibPath::from_text("100%_mix\\rock");
    let (scoped, _) = kit
        .store
        .read(move |conn| super::known_rows_scoped(conn, lib, &[target]))
        .await
        .expect("scoped query");
    let mut scoped_paths: Vec<String> = scoped
        .into_iter()
        .filter_map(|r| r.path.map(|p| p.display().into_owned()))
        .collect();
    scoped_paths.sort();
    assert_eq!(
        scoped_paths,
        vec![
            "100%_mix\\rock/1.flac".to_owned(),
            "100%_mix\\rock/sub/2.flac".to_owned(),
        ]
    );

    kit.advance(60_000);
    kit.fs
        .put("100%_mix\\rock/1.flac", &song("Hit Edited", "Mix", "Ar", 1));
    let outcome = kit.watcher_pass(&["100%_mix\\rock"], WindowMark::Closes).await;
    assert_eq!(outcome.read, 1);
    assert_eq!(title_at(&kit, "100%_mix\\rock/1.flac").await, "Hit Edited");
    assert_eq!(title_at(&kit, "Other/4.flac").await, "Other");
    kit.close().await;
}

#[tokio::test]
async fn reread_candidates_uses_indexed_filters_and_respects_cap() {
    let kit = Kit::new().await;
    for n in 1..=5 {
        kit.fs.put(
            &format!("A/{n}.flac"),
            &song(&format!("Clean {n}"), "Al", "Ar", n),
        );
    }
    kit.fs
        .write("B/racy.flac", &song("Racy", "Al", "Ar", 6), ns(KIT_START_MS));
    kit.whole_pass().await;

    kit.store
        .write(|tx| {
            tx.execute(
                "UPDATE song SET read_error = 'timeout', read_error_kind = 'deadline'
                 WHERE rel_path = CAST('A/2.flac' AS BLOB)",
                [],
            )?;
            tx.execute(
                "UPDATE song SET derive_key = 'stale-key'
                 WHERE rel_path = CAST('A/3.flac' AS BLOB)",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("mark deadline and stale derive");

    let lib = kit.lib;
    let readers = kit.scanner.readers();
    let window = kit.seam.config().racy_window;
    let now_due = KIT_START_MS + 5_000;

    let readers_all = Arc::clone(&readers);
    let picked = kit
        .store
        .read(move |conn| super::reread_candidates(conn, lib, now_due, window, &readers_all, 10))
        .await
        .expect("reread candidates");
    let mut picked_paths: Vec<(String, bool)> = picked
        .into_iter()
        .map(|(r, full_read)| (r.path.expect("present").display().into_owned(), full_read))
        .collect();
    picked_paths.sort();
    assert_eq!(
        picked_paths,
        vec![
            ("A/2.flac".to_owned(), true),
            ("A/3.flac".to_owned(), false),
            ("B/racy.flac".to_owned(), true),
        ]
    );

    let readers_cap = Arc::clone(&readers);
    let capped = kit
        .store
        .read(move |conn| super::reread_candidates(conn, lib, now_due, window, &readers_cap, 2))
        .await
        .expect("capped reread candidates");
    assert_eq!(capped.len(), 2);

    kit.advance(5_000);
    let reread = kit.reread_pass().await;
    assert_eq!(reread.read, 2);
    assert!(!racy_at(&kit, "B/racy.flac").await);
    let deadline_after: Option<String> = kit
        .query(
            "SELECT read_error_kind FROM song WHERE rel_path = CAST('A/2.flac' AS BLOB)",
            |r| r.get(0),
        )
        .await;
    assert_eq!(deadline_after, None);
    let derive_after: String = kit
        .query(
            "SELECT derive_key FROM song WHERE rel_path = CAST('A/3.flac' AS BLOB)",
            |r| r.get(0),
        )
        .await;
    assert_eq!(derive_after, readers.derive_key);
    kit.close().await;
}

#[tokio::test]
async fn reread_candidates_handles_racy_deadline_overlap_and_returns_full_limit() {
    let kit = Kit::new().await;
    for n in 1..=4 {
        kit.fs.write(
            &format!("O/{n}.flac"),
            &song(&format!("Track {n}"), "Al", "Ar", n),
            ns(KIT_START_MS),
        );
    }
    kit.whole_pass().await;

    kit.store
        .write(|tx| {
            for n in 1..=4 {
                tx.execute(
                    "UPDATE song SET read_error = 'timeout', read_error_kind = 'deadline'
                     WHERE rel_path = CAST(?1 AS BLOB)",
                    [format!("O/{n}.flac")],
                )?;
            }
            for n in 1..=2 {
                tx.execute(
                    "UPDATE song SET racy = 1, read_at = ?1
                     WHERE rel_path = CAST(?2 AS BLOB)",
                    params![KIT_START_MS, format!("O/{n}.flac")],
                )?;
            }
            Ok(())
        })
        .await
        .expect("seed overlapping racy and deadline rows");

    let lib = kit.lib;
    let readers = kit.scanner.readers();
    let window = kit.seam.config().racy_window;
    let now_due = KIT_START_MS + 5_000;

    let picked = kit
        .store
        .read(move |conn| super::reread_candidates(conn, lib, now_due, window, &readers, 3))
        .await
        .expect("reread candidates");
    assert_eq!(picked.len(), 3);
    let unique_sks: std::collections::HashSet<i64> = picked.iter().map(|(r, _)| r.sk).collect();
    assert_eq!(unique_sks.len(), 3);
    kit.close().await;
}

async fn newest_albums(kit: &Kit) -> Vec<String> {
    use crate::services::library_server::query::{AlbumListQuery, AlbumListSort, LibraryQuery, LibraryScope};
    LibraryQuery::new(kit.store.clone())
        .get_album_list(
            AlbumListQuery {
                sort: AlbumListSort::Newest,
                size: 50,
                offset: 0,
                from_year: None,
                to_year: None,
                genre: None,
                seed: 0,
            },
            LibraryScope::All,
        )
        .await
        .expect("the newest albums")
        .into_iter()
        .map(|album| album.name)
        .collect()
}

async fn added_at(kit: &Kit, path: &str) -> i64 {
    kit.query_with(
        "SELECT created_utc FROM song WHERE rel_path = ?1",
        path.as_bytes().to_vec(),
        |row| row.get(0),
    )
    .await
}

#[tokio::test]
async fn a_first_scan_orders_recently_added_by_the_files_times() {
    const YEAR_MS: i64 = 365 * 86_400_000;
    let kit = Kit::new().await;
    for n in 1..=30u32 {
        let made = if n == 30 { 5 } else { 1 } * YEAR_MS;
        kit.fs.write(
            &format!("A/{n:02}.flac"),
            &song(&format!("Song {n}"), "Oldest", "Ar", n),
            ns(KIT_START_MS - made),
        );
    }
    for (folder, album, years) in [("B", "Newest", 1), ("C", "Middle", 3)] {
        kit.fs.write(
            &format!("{folder}/1.flac"),
            &song("One", album, "Ar", 1),
            ns(KIT_START_MS - years * YEAR_MS + 1),
        );
    }
    kit.whole_pass().await;
    assert_eq!(newest_albums(&kit).await, ["Newest", "Middle", "Oldest"]);
    assert_eq!(added_at(&kit, "C/1.flac").await, KIT_START_MS - 3 * YEAR_MS + 1);

    kit.fs.write(
        "D/1.flac",
        &song("One", "Found later", "Ar", 1),
        ns(KIT_START_MS - 9 * YEAR_MS),
    );
    kit.whole_pass().await;
    assert!(
        added_at(&kit, "D/1.flac").await >= KIT_START_MS,
        "a file found later counts as added now"
    );
    assert_eq!(newest_albums(&kit).await[0], "Found later");
    kit.close().await;
}

#[tokio::test]
async fn a_first_scan_takes_the_birth_time_over_the_modification_time() {
    let kit = Kit::with(KitOptions {
        birth_times: true,
        ..KitOptions::default()
    })
    .await;
    kit.fs.write(
        "Z/1.flac",
        &song("One", "Copied first", "Ar", 1),
        ns(KIT_START_MS),
    );
    kit.fs
        .write("A/1.flac", &song("One", "Copied second", "Ar", 1), ns(1_000_000));
    kit.whole_pass().await;
    assert_eq!(newest_albums(&kit).await, ["Copied second", "Copied first"]);
    kit.close().await;
}

#[tokio::test]
async fn a_first_scan_that_was_stopped_goes_on_with_the_files_times() {
    let kit = Kit::new().await;
    for n in 1..=3u32 {
        kit.fs.write(
            &format!("A/{n}.flac"),
            &song(&format!("Song {n}"), "Al", "Ar", n),
            ns(1_600_000_000_000 + i64::from(n)),
        );
    }
    kit.whole_pass_stopped_after_reads().await;
    kit.fs
        .write("B/1.flac", &song("One", "Other", "Ar", 1), ns(1_500_000_000_000));
    kit.whole_pass().await;
    assert_eq!(added_at(&kit, "A/2.flac").await, 1_600_000_000_002);
    assert_eq!(added_at(&kit, "B/1.flac").await, 1_500_000_000_000);
    assert_eq!(newest_albums(&kit).await, ["Al", "Other"]);
    kit.close().await;
}

#[tokio::test]
async fn songs_and_albums_are_found_by_everyone_credited_on_them() {
    let kit = Kit::new().await;
    let tagged = |composer: &str| format!("{};composer={composer}", song("Air", "Suites", "Orchestra", 1));
    kit.fs.write("A/1.flac", &tagged("Johann Sebastian Bach"), ns(1));
    kit.whole_pass().await;
    let found = async |table: &str, name: &str| -> i64 {
        kit.query_with(
            &format!("SELECT COUNT(*) FROM {table}_fts WHERE {table}_fts MATCH ?1"),
            name.to_string(),
            |row| row.get(0),
        )
        .await
    };
    for table in ["song", "album"] {
        assert_eq!(found(table, "bach").await, 1, "{table}");
        assert_eq!(found(table, "orchestra").await, 1, "{table}");
    }
    kit.fs.write("A/1.flac", &tagged("Edvard Grieg"), ns(5_000));
    kit.whole_pass().await;
    for table in ["song", "album"] {
        assert_eq!(found(table, "grieg").await, 1, "{table}");
        assert_eq!(found(table, "bach").await, 0, "{table}");
    }
    kit.close().await;
}

#[tokio::test]
async fn an_artist_keeps_the_sort_name_one_of_their_songs_gives() {
    let kit = Kit::new().await;
    let plain = song("One", "Al", "Glenn Gould", 1);
    let sorted = format!("{};artistsort=Gould, Glenn", song("Two", "Al", "Glenn Gould", 2));
    kit.fs.write("A/1.flac", &sorted, ns(1));
    kit.fs.write("A/2.flac", &plain, ns(1));
    kit.whole_pass().await;
    let sort_name: String = kit
        .query(
            "SELECT sort_artist_name FROM artist WHERE name = 'Glenn Gould'",
            |row| row.get(0),
        )
        .await;
    assert_eq!(sort_name, "Gould, Glenn");
    kit.close().await;
}

#[tokio::test]
async fn a_first_scan_keeps_a_date_from_navidrome_and_never_dates_a_file_ahead_of_now() {
    let kit = Kit::new().await;
    kit.fs.write(
        "A/1.flac",
        &song("One", "Al", "Ar", 1),
        ns(KIT_START_MS + 86_400_000),
    );
    kit.fs.write("B/1.flac", &song("One", "Old", "Ar", 1), 0);
    kit.whole_pass().await;
    let now = kit.clock.now_ms();
    assert!(
        added_at(&kit, "A/1.flac").await <= now,
        "a wrong clock never dates ahead"
    );
    assert!(
        added_at(&kit, "B/1.flac").await >= KIT_START_MS,
        "a file with no time counts as added now"
    );
    kit.store
        .write(|tx| {
            tx.execute(
                "UPDATE album SET created_utc = 5000, created_source = 'adopted'",
                [],
            )?;
            tx.execute("UPDATE song SET created_utc = 1000", [])?;
            let songs: Vec<i64> = tx
                .prepare("SELECT sk FROM song")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            rows::date_albums_by_songs(tx, &songs).expect("dates");
            Ok(())
        })
        .await
        .expect("writes");
    let dates: i64 = kit
        .query("SELECT MIN(created_utc) FROM album", |row| row.get(0))
        .await;
    assert_eq!(dates, 5_000);
    kit.close().await;
}
