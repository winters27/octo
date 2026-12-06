use std::sync::Arc;
use std::time::Duration;

use octo_library::LibPath;
use tokio::sync::{Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::own_library::kinds::PassKind;
use crate::services::own_library::scanner::{AcceptMode, PassOutcome, ScanDeps, Scanner};
use crate::services::own_library::test_kit::{Kit, KitOptions, song};

const SENTINEL: &str = ".octo-incoming/sentinel";

struct Watching {
    requests: mpsc::UnboundedReceiver<PassRequest>,
    events: mpsc::UnboundedSender<FsEvent>,
    sentinel: Arc<Notify>,
    cancel: CancellationToken,
}

impl Watching {
    /// Every event sent before now has been taken in.
    async fn drain(&self) {
        self.events
            .send(FsEvent {
                kind: FsEventKind::ModifyData,
                paths: vec![LibPath::from_text(SENTINEL)],
            })
            .expect("the watcher runs");
        self.sentinel.notified().await;
    }

    async fn next(&mut self) -> PassRequest {
        self.requests.recv().await.expect("a request")
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn options() -> KitOptions {
    KitOptions {
        watch: true,
        quick_scan_minutes: 0,
        ..KitOptions::default()
    }
}

fn watch_kit(kit: &Kit) -> Watching {
    let (events, received) = mpsc::unbounded_channel();
    kit.fs.set_events(events.clone());
    let (sink, requests) = mpsc::unbounded_channel();
    let skips = kit.readers.skips.clone();
    let sentinel = Arc::new(Notify::new());
    let seen = Arc::clone(&sentinel);
    let deps = WatcherDeps {
        events: received,
        timer: Arc::clone(&kit.timer) as Arc<dyn crate::services::own_library::timer::Timer>,
        settings: kit.settings.subscribe(),
        ignores: Arc::new(move |path: &LibPath| {
            if path.as_bytes() == SENTINEL.as_bytes() {
                seen.notify_one();
            }
            skips.watcher_ignores(path)
        }),
        sink: Arc::new(move |request| {
            let _ = sink.send(request);
        }),
        on_event: None,
    };
    let cancel = CancellationToken::new();
    let (handled, _) = watch::channel(0);
    tokio::spawn(run_watcher(deps, handled, cancel.clone()));
    Watching {
        requests,
        events,
        sentinel,
        cancel,
    }
}

async fn settle(kit: &Kit, watching: &mut Watching) -> (PassRequest, PassOutcome) {
    watching.drain().await;
    kit.timer.advance(Duration::from_millis(5_000));
    let request = watching.next().await;
    let outcome = kit.pass(request.clone()).await.expect("the pass ends");
    (request, outcome)
}

fn library(kit: &Kit) {
    kit.fs.put("Keep/anchor.flac", &song("Anchor", "Keep", "Keep", 1));
    kit.fs.put("Artist/A1/1.flac", &song("One", "A1", "Ar", 1));
    kit.fs.put("Artist/A2/1.flac", &song("Two", "A2", "Ar", 1));
    kit.fs.mkdir_all("Other");
}

#[tokio::test]
async fn a_two_folder_move_settles_in_one_watcher_pass_with_quick_scan_off() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.whole_pass().await;
    let before = kit.present().await;
    let mut watching = watch_kit(&kit);
    kit.fs.rename("Artist/A1", "Other/A1");
    kit.fs.rename("Artist/A2", "Other/A2");
    let (request, outcome) = settle(&kit, &mut watching).await;
    assert!(matches!(
        request,
        PassRequest::Watcher {
            window: WindowMark::Closes,
            ..
        }
    ));
    assert_eq!(outcome.end.kind, PassKind::Watcher);
    assert_eq!(
        kit.present().await.get("Other/A1/1.flac"),
        before.get("Artist/A1/1.flac")
    );
    assert_eq!(
        kit.present().await.get("Other/A2/1.flac"),
        before.get("Artist/A2/1.flac")
    );
    assert!(kit.missing_ids().await.is_empty());
    kit.close().await;
}

#[tokio::test]
async fn a_folder_rename_settles_in_one_watcher_pass() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.whole_pass().await;
    let id = kit.id_at("Artist/A1/1.flac").await;
    let mut watching = watch_kit(&kit);
    kit.fs.rename("Artist/A1", "Artist/A1 (2020)");
    let (_, outcome) = settle(&kit, &mut watching).await;
    assert_eq!(outcome.end.kind, PassKind::Watcher);
    assert_eq!(kit.id_at("Artist/A1 (2020)/1.flac").await, id);
    kit.close().await;
}

#[tokio::test]
async fn an_outside_delete_is_settled_by_one_watcher_pass_with_quick_scan_off() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.whole_pass().await;
    let id = kit.id_at("Artist/A1/1.flac").await.expect("a row");
    let mut watching = watch_kit(&kit);
    kit.fs.remove("Artist/A1");
    let (_, outcome) = settle(&kit, &mut watching).await;
    assert_eq!(outcome.marked, 1);
    assert!(kit.missing_ids().await.contains(&id));
    kit.close().await;
}

#[tokio::test]
async fn events_under_octo_incoming_open_no_window() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.whole_pass().await;
    let mut watching = watch_kit(&kit);
    kit.fs
        .put(".octo-incoming/job/a.flac", &song("Incoming", "In", "Ar", 1));
    watching.drain().await;
    kit.timer.advance(Duration::from_secs(120));
    watching.drain().await;
    assert!(watching.requests.try_recv().is_err(), "no request");
    kit.close().await;
}

#[tokio::test]
async fn a_steady_stream_fires_at_the_cap_and_the_window_stays_open_until_quiet() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.whole_pass().await;
    let mut watching = watch_kit(&kit);
    for n in 0..13 {
        kit.fs.put(
            &format!("Artist/A1/{n}.flac"),
            &song(&format!("New {n}"), "A1", "Ar", 1),
        );
        watching.drain().await;
        kit.timer.advance(Duration::from_millis(4_900));
    }
    let request = watching.next().await;
    assert!(matches!(
        request,
        PassRequest::Watcher {
            window: WindowMark::Open,
            ..
        }
    ));
    kit.pass(request).await.expect("the pass ends");
    let open: i64 = kit
        .query(
            "SELECT COUNT(*) FROM meta WHERE key LIKE 'watch_window:%'",
            |row| row.get(0),
        )
        .await;
    assert_eq!(open, 1);
    kit.timer.advance(Duration::from_millis(5_000));
    let closing = watching.next().await;
    assert!(matches!(
        closing,
        PassRequest::Watcher {
            window: WindowMark::Closes,
            ..
        }
    ));
    kit.pass(closing).await.expect("the pass ends");
    let open: i64 = kit
        .query(
            "SELECT COUNT(*) FROM meta WHERE key LIKE 'watch_window:%'",
            |row| row.get(0),
        )
        .await;
    assert_eq!(open, 0);
    kit.close().await;
}

#[tokio::test]
async fn a_copy_then_delete_longer_than_the_cap_keeps_the_id_and_the_young_id_is_an_alias() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.fs.put("Noise/n.flac", &song("Noise", "Nz", "Ar", 1));
    kit.whole_pass().await;
    let id = kit.id_at("Artist/A1/1.flac").await.expect("a row");
    let mut watching = watch_kit(&kit);
    kit.fs.copy("Artist/A1/1.flac", "Other/A1/1.flac");
    for n in 0..13 {
        kit.fs
            .put("Noise/n.flac", &song(&format!("Noise {n:02}"), "Nz", "Ar", 1));
        watching.drain().await;
        kit.timer.advance(Duration::from_millis(4_900));
    }
    let open = watching.next().await;
    kit.pass(open).await.expect("the pass ends");
    let young = kit.id_at("Other/A1/1.flac").await.expect("the copy has a row");
    assert_ne!(young, id);
    kit.fs.remove("Artist/A1");
    let (_, outcome) = settle(&kit, &mut watching).await;
    assert_eq!(outcome.marked, 0, "the young row merged into the old one");
    assert_eq!(kit.id_at("Other/A1/1.flac").await, Some(id.clone()));
    assert_eq!(
        kit.resolve(&young).await,
        Some((id, true)),
        "the young id is an alias"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_new_folder_then_a_second_file_in_it_is_seen_by_its_own_event() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.whole_pass().await;
    let mut watching = watch_kit(&kit);
    kit.fs.put("Other/New/1.flac", &song("First", "New", "Ar", 1));
    settle(&kit, &mut watching).await;
    kit.fs.put("Other/New/2.flac", &song("Second", "New", "Ar", 2));
    let (request, outcome) = settle(&kit, &mut watching).await;
    let PassRequest::Watcher { targets, .. } = request else {
        panic!("a watcher request");
    };
    assert_eq!(
        targets.into_iter().collect::<Vec<_>>(),
        vec![LibPath::from_text("Other/New")]
    );
    assert_eq!(outcome.end.kind, PassKind::Watcher);
    assert!(kit.id_at("Other/New/2.flac").await.is_some());
    kit.close().await;
}

#[tokio::test]
async fn a_top_level_rename_runs_as_a_whole_pass() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.whole_pass().await;
    let id = kit.id_at("Artist/A1/1.flac").await;
    let mut watching = watch_kit(&kit);
    kit.fs.rename("Artist", "Artist Renamed");
    let (_, outcome) = settle(&kit, &mut watching).await;
    assert_eq!(outcome.end.kind, PassKind::Whole);
    assert_eq!(kit.id_at("Artist Renamed/A1/1.flac").await, id);
    kit.close().await;
}

#[tokio::test]
async fn a_dotted_album_folder_is_indexed_and_a_hidden_one_skipped() {
    let kit = Kit::with(options()).await;
    kit.fs.put("...Album/1.flac", &song("Dots", "Dots", "Ar", 1));
    kit.fs.put(".hidden/1.flac", &song("Hidden", "Hid", "Ar", 1));
    kit.whole_pass().await;
    let present: Vec<String> = kit.present().await.into_keys().collect();
    assert_eq!(present, vec!["...Album/1.flac".to_owned()]);
    kit.close().await;
}

#[tokio::test]
async fn a_full_watch_table_is_noted_on_the_seam() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.fs.set_watch_limit(Some(2));
    kit.whole_pass().await;
    assert!(kit.seam.watches_full());
    assert!(kit.seam.status().line().is_some());
    kit.close().await;
}

#[tokio::test]
async fn a_tree_moved_in_by_one_rename_then_a_file_added_deep_inside_is_seen() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.whole_pass().await;
    let mut watching = watch_kit(&kit);
    kit.fs.put(
        ".octo-incoming/tree/A/B/1.flac",
        &song("Deep one", "Deep", "Ar", 1),
    );
    kit.fs.rename(".octo-incoming/tree", "Other/Tree");
    settle(&kit, &mut watching).await;
    assert!(kit.id_at("Other/Tree/A/B/1.flac").await.is_some());
    kit.fs
        .put("Other/Tree/A/B/2.flac", &song("Deep two", "Deep", "Ar", 2));
    let (_, outcome) = settle(&kit, &mut watching).await;
    assert_eq!(
        outcome.end.kind,
        PassKind::Watcher,
        "the pass watched the new folders"
    );
    assert!(kit.id_at("Other/Tree/A/B/2.flac").await.is_some());
    kit.close().await;
}

#[tokio::test]
async fn a_folder_rename_restarts_the_quiet_window() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.whole_pass().await;
    let mut watching = watch_kit(&kit);
    kit.fs.rename("Artist/A1", "Artist/B1");
    watching.drain().await;
    kit.timer.advance(Duration::from_millis(4_900));
    kit.fs.rename("Artist/A2", "Artist/B2");
    watching.drain().await;
    kit.timer.advance(Duration::from_millis(4_900));
    watching.drain().await;
    assert!(
        watching.requests.try_recv().is_err(),
        "the second rename restarted the wait"
    );
    kit.timer.advance(Duration::from_millis(100));
    assert!(matches!(
        watching.next().await,
        PassRequest::Watcher {
            window: WindowMark::Closes,
            ..
        }
    ));
    kit.close().await;
}

#[tokio::test]
async fn the_root_watch_comes_back_after_a_remount_at_the_next_proven_pass() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.whole_pass().await;
    assert!(kit.fs.watched().contains(&LibPath::root()));
    kit.fs.drop_watches();
    assert!(kit.whole_pass().await.end.proven);
    let watched = kit.fs.watched();
    assert!(watched.contains(&LibPath::root()));
    assert!(watched.contains(&LibPath::from_text("Artist/A1")));
    kit.close().await;
}

/// A scanner over the kit's store and root as a restart builds it (its first whole pass closes
/// a window the old one left open).
fn restarted(kit: &Kit) -> Scanner {
    Scanner::new(ScanDeps {
        lib: kit.lib,
        store: kit.store.clone(),
        state: kit.state.clone(),
        clock: Arc::clone(&kit.clock) as Arc<dyn crate::services::own_library::clock::Clock>,
        timer: Arc::clone(&kit.timer) as Arc<dyn crate::services::own_library::timer::Timer>,
        seam: Arc::clone(&kit.seam),
        readers: Arc::clone(&kit.readers),
        ids: Box::new(octo_library::ids::OsRandom),
        reserved: Arc::new(|_: &str| false),
        settings: kit.settings.subscribe(),
    })
}

async fn open_window_with_a_copy(kit: &Kit, watching: &mut Watching) {
    kit.fs.copy("Artist/A1/1.flac", "Other/A1/1.flac");
    for n in 0..13 {
        kit.fs
            .put("Noise/n.flac", &song(&format!("Noise {n:02}"), "Nz", "Ar", 1));
        watching.drain().await;
        kit.timer.advance(Duration::from_millis(4_900));
    }
    let open = watching.next().await;
    kit.pass(open).await.expect("the pass ends");
}

#[tokio::test]
async fn a_copy_then_delete_split_by_a_restart_keeps_its_id() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.fs.put("Noise/n.flac", &song("Noise", "Nz", "Ar", 1));
    kit.whole_pass().await;
    let id = kit.id_at("Artist/A1/1.flac").await.expect("a row");
    let mut watching = watch_kit(&kit);
    open_window_with_a_copy(&kit, &mut watching).await;
    drop(watching);
    let scanner = restarted(&kit);
    kit.fs.remove("Artist/A1");
    kit.clock.advance(1);
    scanner
        .run_pass(
            PassRequest::Whole {
                full: false,
                accept: AcceptMode::No,
            },
            &CancellationToken::new(),
        )
        .await
        .expect("the first whole pass after the restart");
    assert_eq!(kit.id_at("Other/A1/1.flac").await, Some(id));
    kit.close().await;
}

#[tokio::test]
async fn a_copy_a_restart_a_quiet_whole_pass_then_the_delete_loses_the_id_as_navidrome_does() {
    let kit = Kit::with(options()).await;
    library(&kit);
    kit.fs.put("Noise/n.flac", &song("Noise", "Nz", "Ar", 1));
    kit.whole_pass().await;
    let id = kit.id_at("Artist/A1/1.flac").await.expect("a row");
    let mut watching = watch_kit(&kit);
    open_window_with_a_copy(&kit, &mut watching).await;
    drop(watching);
    let scanner = restarted(&kit);
    let whole = PassRequest::Whole {
        full: false,
        accept: AcceptMode::No,
    };
    kit.clock.advance(1);
    scanner
        .run_pass(whole.clone(), &CancellationToken::new())
        .await
        .expect("the quiet whole pass");
    kit.fs.remove("Artist/A1");
    kit.clock.advance(1);
    scanner
        .run_pass(whole, &CancellationToken::new())
        .await
        .expect("the pass after the delete");
    assert_ne!(kit.id_at("Other/A1/1.flac").await, Some(id.clone()));
    assert!(kit.missing_ids().await.contains(&id));
    kit.close().await;
}

/// Real inotify (the Linux gate runs these): a pass's own listing and reading send no event
/// that reaches the watcher, and mark nothing.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_inotify_a_pass_leaves_the_queue_empty_and_marks_nothing() {
    use crate::services::own_library::disk_fs::DiskFs;
    use crate::services::own_library::seam::RootSeam;
    use crate::services::own_library::seam_types::RootFs;

    let kit = Kit::with(options()).await;
    let dir = tempfile::tempdir().expect("a folder");
    for n in 0..5 {
        let folder = dir.path().join(format!("A{n}"));
        std::fs::create_dir_all(&folder).expect("a folder");
        std::fs::write(folder.join("1.flac"), song(&format!("Song {n}"), "Al", "Ar", 1)).expect("a file");
    }
    let (events, mut received) = mpsc::unbounded_channel();
    let fs = Arc::new(DiskFs::new(dir.path().to_path_buf(), Some(events)));
    let seam = RootSeam::new(
        fs as Arc<dyn RootFs>,
        Arc::clone(&kit.clock) as Arc<dyn crate::services::own_library::clock::Clock>,
        kit.state.clone(),
        kit.seam.config(),
    );
    let scanner = Scanner::new(ScanDeps {
        lib: kit.lib,
        store: kit.store.clone(),
        state: kit.state.clone(),
        clock: Arc::clone(&kit.clock) as Arc<dyn crate::services::own_library::clock::Clock>,
        timer: Arc::clone(&kit.timer) as Arc<dyn crate::services::own_library::timer::Timer>,
        seam,
        readers: Arc::clone(&kit.readers),
        ids: Box::new(octo_library::ids::OsRandom),
        reserved: Arc::new(|_: &str| false),
        settings: kit.settings.subscribe(),
    });
    let whole = PassRequest::Whole {
        full: false,
        accept: AcceptMode::No,
    };
    let first = scanner
        .run_pass(whole.clone(), &CancellationToken::new())
        .await
        .expect("a pass");
    assert_eq!(first.read, 5);
    let second = scanner
        .run_pass(whole, &CancellationToken::new())
        .await
        .expect("a pass");
    assert_eq!(second.marked, 0);
    std::fs::write(dir.path().join("A0").join("sentinel.flac"), "x").expect("the sentinel");
    let mut before_sentinel = Vec::new();
    loop {
        let event = received.recv().await.expect("events flow");
        if event.paths.iter().any(|p| p.as_bytes() == b"A0/sentinel.flac") {
            break;
        }
        before_sentinel.push(event);
    }
    assert!(
        before_sentinel.is_empty(),
        "listing and reading sent {before_sentinel:?}"
    );
    kit.close().await;
}
