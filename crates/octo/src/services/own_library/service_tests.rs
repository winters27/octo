use std::time::Duration;

use octo_library::LibPath;
use octo_store::Store;

use super::service_kit::{MUSIC, ServiceKit, Setup};
use super::*;
use crate::services::own_library::card::Tone;
use crate::services::own_library::state::StoreState as Mirrored;
use crate::services::own_library::test_kit::song;

fn body(title: &str, track: u32) -> String {
    song(title, "Album", "Artist", track)
}

#[tokio::test]
async fn off_opens_nothing_and_every_action_answers_off() {
    let kit = ServiceKit::start(Setup {
        enabled: false,
        ..Setup::default()
    })
    .await;
    kit.fs(MUSIC).put("A/a.flac", &body("a", 1));
    kit.apply().await;

    assert!(!kit.db_path().exists(), "no store file while off");
    assert_eq!(kit.opens(), 0);
    assert_eq!(kit.service.scan(false), Err(Refusal::Off));
    assert_eq!(kit.service.accept(AcceptAsk::Preview), Err(Refusal::Off));
    assert_eq!(kit.service.rebuild().await, Err(Refusal::Off));
    assert_eq!(
        kit.service.reports(ReportKind::Unreadable, 10).await,
        Err(Refusal::Off)
    );
    assert!(kit.service.ingest().is_none());
    let status = kit.service.status().await;
    assert!(!status.enabled);
    assert!(status.store.is_none());
    assert_eq!(status.card.tone, Tone::Off);
    assert!(status.card.actions.is_empty());
    assert_eq!(kit.service.state().get().mounted, Mounted::Unknown);
    kit.stop().await;
}

#[tokio::test]
async fn on_indexes_off_closes_and_on_again_keeps_every_id() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    fs.put("A/a.flac", &body("a", 1));
    fs.put("A/b.flac", &body("b", 2));

    kit.apply().await;
    kit.wholes(1).await;
    let state = kit.service.state().get();
    assert!(state.enabled);
    assert_eq!(state.mounted, Mounted::Proven);
    let before = kit.ids().await;
    assert_eq!(before.len(), 2);
    assert_eq!(
        kit.service.ingest_calls(),
        0,
        "a pass never goes through S3's door"
    );
    let status = kit.service.status().await;
    assert_eq!(status.card.tone, Tone::Ok);
    assert_eq!(status.card.headline, "Up to date");
    assert_eq!(status.root.as_deref(), Some(MUSIC));
    assert_eq!(kit.service.rebuild().await, Err(Refusal::NotDamaged));

    kit.set_enabled(false).await;
    let state = kit.service.state().get();
    assert!(!state.enabled);
    assert_eq!(state.mounted, Mounted::Unknown);
    assert!(state.pass.is_none());
    assert!(state.commits > 0, "the commit count keeps moving forward");
    assert_eq!(kit.shutdowns(), 1, "the extractor stops with the library");
    // The lock and the owner file are gone: another store opens the file.
    let other = Store::open(kit.db_path(), schema::schema()).expect("the store starts");
    other.opened().await.expect("the file is free");
    other.close().await;

    kit.set_enabled(true).await;
    kit.wholes(2).await;
    assert_eq!(kit.ids().await, before, "the same songs keep the same ids");
    assert_eq!(kit.opens(), 2);
    assert_eq!(kit.service.state().get().mounted, Mounted::Proven);
    kit.stop().await;
}

#[tokio::test]
async fn the_worker_follows_the_switch_live() {
    let mut kit = ServiceKit::start(Setup {
        enabled: false,
        ..Setup::default()
    })
    .await;
    kit.fs(MUSIC).put("A/a.flac", &body("a", 1));
    kit.run_worker();

    kit.switch(true);
    kit.until("on", |state| state.enabled).await;
    kit.wholes(1).await;
    kit.switch(false);
    kit.until("off", |state| !state.enabled).await;
    assert!(kit.service.ingest().is_none());
    kit.switch(true);
    kit.wholes(2).await;
    kit.stop().await;
}

#[tokio::test]
async fn the_root_waits_until_the_music_folder_is_known() {
    let kit = ServiceKit::start(Setup {
        folder_known: false,
        ..Setup::default()
    })
    .await;
    kit.fs(MUSIC).put("A/a.flac", &body("a", 1));
    kit.apply().await;
    kit.until("the store opens", |state| state.store == Mirrored::Open)
        .await;

    let status = kit.service.status().await;
    assert_eq!(status.card.headline, "Waiting for the music folder");
    assert!(kit.service.ingest().is_none(), "no root runs before first_run");
    assert_eq!(
        kit.service.scan(false).map_err(|refusal| refusal.status_code()),
        Err(axum::http::StatusCode::CONFLICT)
    );

    kit.service.music_folder_known();
    kit.wholes(1).await;
    assert_eq!(kit.service.state().get().mounted, Mounted::Proven);
    kit.stop().await;
}

#[tokio::test]
async fn a_pass_writes_its_reports_once_and_the_card_points_at_them() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    fs.put("A/a.flac", &body("a", 1));
    fs.put("A/bad.flac", "unreadable");

    kit.apply().await;
    kit.wholes(1).await;
    let reports = kit
        .service
        .reports(ReportKind::Unreadable, 10)
        .await
        .expect("listed");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].body["count"], 1);
    assert_eq!(reports[0].body["files"][0]["path"], "A/bad.flac");

    kit.service.scan(false).expect("asked");
    kit.wholes(2).await;
    let again = kit
        .service
        .reports(ReportKind::Unreadable, 10)
        .await
        .expect("listed");
    assert_eq!(again.len(), 1, "an unchanged report is not written again");

    let card = kit.service.status().await.card;
    let line = card
        .lines
        .iter()
        .find(|line| line.report == Some(ReportKind::Unreadable))
        .expect("the unreadable line");
    assert_eq!(line.text, "1 file could not be read.");
    assert!(
        card.facts
            .iter()
            .any(|fact| fact.label == "Unreadable" && fact.value == "1")
    );
    kit.stop().await;
}

#[tokio::test]
async fn an_apply_runs_only_on_the_counts_the_admin_saw() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    fs.put("A/a.flac", &body("a", 1));
    fs.put("A/b.flac", &body("b", 2));
    kit.apply().await;
    kit.wholes(1).await;
    assert_eq!(
        kit.service.accept(AcceptAsk::Apply(RootCounts::default())),
        Err(Refusal::NotUnproven),
        "a proven root has nothing to accept"
    );

    // Every file the root was proven by is gone; another is there.
    fs.remove("A/a.flac");
    fs.remove("A/b.flac");
    fs.put("B/c.flac", &body("c", 1));
    kit.service.scan(false).expect("asked");
    kit.wholes(2).await;
    assert_eq!(kit.service.state().get().mounted, Mounted::Unproven);
    let seen = kit.service.facts.lock().last_root.expect("the counts");
    assert_eq!(
        seen,
        RootCounts {
            files_here: 1,
            known_found: 0,
            known: 2
        }
    );
    let card = kit.service.status().await.card;
    assert_eq!(card.headline, "The music folder looks different");
    let apply = card
        .actions
        .iter()
        .find(|action| action.id == "accept-apply")
        .expect("the apply button");
    assert_eq!(apply.expect, Some(seen.into()));

    // The folder changes between the check and the apply: that pass runs as a preview.
    fs.put("B/d.flac", &body("d", 2));
    kit.service.accept(AcceptAsk::Apply(seen)).expect("asked");
    kit.wholes(3).await;
    let accept = kit.service.facts.lock().accept.expect("the accept result");
    assert!(accept.changed);
    assert!(!accept.accepted);
    assert_eq!(kit.service.state().get().mounted, Mounted::Unproven);
    let card = kit.service.status().await.card;
    assert!(
        card.lines
            .iter()
            .any(|line| line.text.starts_with("The folder changed before Octo used it")),
        "{:?}",
        card.lines
    );

    let now = kit.service.facts.lock().last_root.expect("the new counts");
    assert_eq!(now.files_here, 2);
    kit.service.accept(AcceptAsk::Apply(now)).expect("asked");
    kit.wholes(4).await;
    assert!(
        kit.service
            .facts
            .lock()
            .accept
            .expect("the accept result")
            .accepted
    );
    assert_eq!(kit.service.state().get().mounted, Mounted::Proven);
    kit.stop().await;
}

#[tokio::test]
async fn a_reader_change_reaches_the_same_ingest() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/a.flac", &body("a", 1));
    kit.apply().await;
    kit.wholes(1).await;
    let first = kit.service.ingest().expect("the root runs");
    let lib = kit.main_row().await.lib;
    let stored = kit
        .store()
        .read(move |conn| Ok(navidrome_walk::stored_readers(conn, lib)))
        .await
        .expect("read")
        .expect("stored readers");
    assert!(
        !kit.service.take_stored_readers(&stored),
        "the same readers change nothing"
    );

    let mut changed = stored.clone();
    changed.rules.group_album_releases = !changed.rules.group_album_releases;
    assert!(kit.service.take_stored_readers(&changed));
    let second = kit.service.ingest().expect("the root runs");
    assert!(
        first.ptr_eq(&second),
        "the ingest keeps its intents: it is the same one"
    );
    let root = kit.service.live.lock().root.clone().expect("the root runs");
    assert_eq!(root.scanner.readers().rules, changed.rules);
    assert_ne!(root.scanner.readers().derive_key, String::new());
    assert_eq!(kit.service.ingest_calls(), 2);
    kit.stop().await;
}

#[tokio::test]
async fn a_moved_music_folder_keeps_its_songs_and_their_ids() {
    let kit = ServiceKit::start(Setup::default()).await;
    let old = kit.fs(MUSIC);
    let text = body("a", 1);
    let mtime = old.put("A/a.flac", &text);
    kit.apply().await;
    kit.wholes(1).await;
    let before = kit.ids().await;

    // The same file, at the same size and time, under another folder name.
    let new = kit.fs("/srv/music");
    new.write_bytes(&LibPath::from_text("A/a.flac"), text.as_bytes(), mtime);
    kit.move_music("/srv/music");
    kit.apply().await;
    kit.wholes(2).await;

    assert_eq!(kit.ids().await, before);
    assert_eq!(kit.main_row().await.root, std::path::PathBuf::from("/srv/music"));
    assert_eq!(kit.service.state().get().mounted, Mounted::Proven);
    assert_eq!(kit.service.status().await.root.as_deref(), Some("/srv/music"));
    kit.stop().await;
}

#[tokio::test]
async fn a_folder_whose_songs_are_not_there_says_so_until_a_pass_proves_it() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/a.flac", &body("a", 1));
    kit.apply().await;
    kit.wholes(1).await;

    kit.fs("/elsewhere").put("Z/z.flac", &body("z", 1));
    kit.move_music("/elsewhere");
    kit.apply().await;
    kit.wholes(2).await;
    assert_eq!(kit.service.facts.lock().root_line.as_deref(), Some(NONE_FITS));
    assert_eq!(kit.service.state().get().mounted, Mounted::Unproven);
    let card = kit.service.status().await.card;
    assert!(
        card.lines.iter().any(|line| line.text == NONE_FITS),
        "{:?}",
        card.lines
    );

    let counts = kit.service.facts.lock().last_root.expect("the counts");
    kit.service.accept(AcceptAsk::Apply(counts)).expect("asked");
    kit.wholes(3).await;
    assert_eq!(kit.service.facts.lock().root_line, None);
    kit.stop().await;
}

#[tokio::test]
async fn a_subfolder_move_with_missing_files_keeps_the_stored_root_until_they_fit() {
    let kit = ServiceKit::start(Setup::default()).await;
    let music = kit.fs(MUSIC);
    let body_a = body("a", 1);
    let mtime_a = music.put("sub/A/a.flac", &body_a);
    music.put("other/b.flac", &body("b", 1));
    kit.apply().await;
    kit.wholes(1).await;
    let original_root = kit.main_row().await.root;
    assert_eq!(original_root, std::path::PathBuf::from(MUSIC));

    // Move target into `/music/sub` while `/music/sub` is empty (e.g. share unmounted).
    let sub_root = format!("{MUSIC}/sub");
    kit.move_music(&sub_root);
    kit.apply().await;
    kit.wholes(2).await;
    assert_eq!(kit.main_row().await.root, original_root);
    assert_eq!(kit.service.state().get().mounted, Mounted::Unproven);
    assert_eq!(kit.service.facts.lock().root_line.as_deref(), Some(NONE_FITS));
    let card = kit.service.status().await.card;
    let ids: Vec<&str> = card.actions.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids, ["accept-preview", "accept-apply"]);

    // Files become visible at `/music/sub`: re-applying rebases cleanly and parks `other/b.flac`.
    kit.fs(&sub_root).write_bytes(
        &octo_library::LibPath::from_text("A/a.flac"),
        body_a.as_bytes(),
        mtime_a,
    );
    kit.apply().await;
    kit.wholes(3).await;
    assert_eq!(kit.main_row().await.root, std::path::PathBuf::from(&sub_root));
    assert_eq!(kit.service.state().get().mounted, Mounted::Proven);
    kit.stop().await;
}

#[tokio::test]
async fn parent_child_root_move_with_shifted_timestamps_offers_actionable_unproven_flow() {
    let kit = ServiceKit::start(Setup::default()).await;
    let music = kit.fs(MUSIC);
    let body_a = body("a", 1);
    let mtime_a = music.put("sub/A/a.flac", &body_a);
    music.put("other/b.flac", &body("b", 1));
    kit.apply().await;
    kit.wholes(1).await;

    // Move to `/music/sub` where the file's timestamp shifted by 5 seconds (non-zero ns),
    // so `judge` returns `NoneFits`. Admin must get actionable buttons instead of infinite retry.
    let sub_root = format!("{MUSIC}/sub");
    kit.fs(&sub_root).write_bytes(
        &LibPath::from_text("A/a.flac"),
        body_a.as_bytes(),
        mtime_a + 5_000_000_000,
    );
    kit.move_music(&sub_root);
    kit.apply().await;
    kit.wholes(2).await;

    assert_eq!(kit.service.state().get().mounted, Mounted::Unproven);
    let card = kit.service.status().await.card;
    assert_eq!(card.headline, "The music folder looks different");
    let action_ids: Vec<&str> = card.actions.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(action_ids, ["accept-preview", "accept-apply"]);

    // Confirming "Use this folder as the library" accepts the new root cleanly.
    let counts = kit.service.facts.lock().last_root.expect("counts");
    kit.service.accept(AcceptAsk::Apply(counts)).expect("apply");
    kit.wholes(3).await;
    assert_eq!(kit.main_row().await.root, PathBuf::from(&sub_root));
    assert_eq!(kit.service.state().get().mounted, Mounted::Proven);
    assert_eq!(kit.service.facts.lock().root_line, None);
    kit.stop().await;
}

#[tokio::test]
async fn octo_mode_follows_no_pairing() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/a.flac", &body("a", 1));
    kit.apply().await;
    kit.wholes(1).await;
    // A new store follows pairing until a start says otherwise.
    let followed = kit.store().read(meta::pairing_followed).await.expect("read");
    assert!(!followed, "the start in Octo mode turned pairing off");
    kit.stop().await;
}

#[tokio::test]
async fn a_saved_download_path_waits_for_the_restart() {
    let kit = ServiceKit::start(Setup {
        music_from_settings: true,
        ..Setup::default()
    })
    .await;
    // `AppState::for_tests_with` sets `Library:DownloadPath` to `<config_dir>/music` when none is
    // configured, so tests never write into `./downloads`.
    let configured = kit
        .state
        .settings
        .raw("Library:DownloadPath")
        .expect("the test download path");
    let landing = std::path::absolute(configured).expect("an absolute folder");
    let landing_text = landing.to_string_lossy().into_owned();
    kit.fs(&landing_text).put("A/a.flac", &body("a", 1));
    kit.apply().await;
    kit.wholes(1).await;
    assert_eq!(kit.main_row().await.root, landing);
    assert_eq!(kit.service.state().get().mounted, Mounted::Proven);

    // The admin saves a new path; downloads keep landing in the old folder until a restart.
    kit.fs("/other").put("Z/z.flac", &body("z", 1));
    kit.state.settings.set_raw("Library:DownloadPath", Some("/other"));
    kit.apply().await;

    assert_eq!(
        kit.main_row().await.root,
        landing,
        "the root stays where downloads land"
    );
    assert_eq!(kit.service.state().get().mounted, Mounted::Proven);
    assert_eq!(
        kit.service.facts.lock().root_line,
        None,
        "no folder change is offered"
    );
    assert_eq!(
        kit.service.status().await.root.as_deref(),
        Some(landing_text.as_str())
    );
    kit.stop().await;
}

#[test]
fn an_unknown_music_folder_names_where_each_mode_learns_it() {
    assert_eq!(
        no_folder_words(true),
        "Octo does not know the music folder yet. Choose it on the Library folder page."
    );
    assert!(!no_folder_words(true).contains("Navidrome"));
    assert_eq!(
        no_folder_words(false),
        "Octo does not know the music folder yet. It learns it from Navidrome, or from the download path."
    );
}

#[tokio::test]
async fn shutdown_stops_the_passes_and_keeps_the_store_for_the_drain() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/a.flac", &body("a", 1));
    kit.apply().await;
    kit.wholes(1).await;

    kit.service.stop_work().await;
    assert!(kit.service.state().get().pass.is_none());
    assert!(
        kit.store().status().state.is_usable(),
        "requests in flight still read"
    );
    assert!(kit.service.reports(ReportKind::Unreadable, 1).await.is_ok());

    kit.service
        .close_after_drain(std::future::ready(()), Duration::from_secs(8))
        .await;
    assert_eq!(kit.shutdowns(), 1);
    let other = Store::open(kit.db_path(), schema::schema()).expect("the store starts");
    other.opened().await.expect("the file is free");
    other.close().await;
    kit.stop().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn another_server_on_the_same_file_shows_on_the_card_and_nothing_runs() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/a.flac", &body("a", 1));
    let holder = Store::open(kit.db_path(), schema::schema()).expect("the store starts");
    holder.opened().await.expect("the first holder opens");

    kit.apply().await;
    kit.until("held", |state| state.store == Mirrored::Held).await;
    let card = kit.service.status().await.card;
    assert_eq!(card.headline, "Another Octo is using this library");
    assert_eq!(card.tone, Tone::Warn);
    assert!(kit.service.ingest().is_none());
    assert!(matches!(kit.service.scan(false), Err(Refusal::NotOpen(_))));

    kit.set_enabled(false).await;
    holder.close().await;
    kit.stop().await;
}

struct MultiLibraries(Vec<NavLibrary>);

#[async_trait]
impl LibraryList for MultiLibraries {
    async fn libraries(&self) -> Result<Vec<NavLibrary>, String> {
        Ok(self.0.clone())
    }

    async fn sample(&self, _library: &NavLibrary) -> Result<Vec<placement::SampleSong>, String> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn multi_library_navidrome_discloses_indexed_library_and_excluded_count() {
    let libraries = Arc::new(MultiLibraries(vec![
        NavLibrary {
            id: 1,
            name: "Main Music".to_owned(),
            folder: PathBuf::from(MUSIC),
            path: MUSIC.to_owned(),
        },
        NavLibrary {
            id: 2,
            name: "Kids".to_owned(),
            folder: PathBuf::from("/kids"),
            path: "/kids".to_owned(),
        },
    ]));
    let kit = ServiceKit::start(Setup {
        mode: Mode::Navidrome,
        libraries: Some(libraries),
        ..Setup::default()
    })
    .await;
    kit.fs(MUSIC).put("A/a.flac", &body("a", 1));
    kit.apply().await;
    kit.wholes(1).await;

    let card = kit.service.status().await.card;
    assert!(
        card.lines.iter().any(|line| {
            line.text == "Indexing Navidrome library 'Main Music'; 1 other library stays on Navidrome only."
        }),
        "{:?}",
        card.lines
    );
    kit.stop().await;
}

#[tokio::test]
async fn initial_open_store_failure_exposes_retry_and_recovers_without_toggling() {
    let fail = Arc::new(AtomicBool::new(true));
    let fail_seam = Arc::clone(&fail);
    let kit = ServiceKit::start(Setup {
        open_store: Some(Arc::new(move |path: &Path| {
            if fail_seam.load(Ordering::Acquire) {
                Err(StoreError::NotOpen("disk full".to_owned()))
            } else {
                Store::open(path, schema::schema())
            }
        })),
        ..Setup::default()
    })
    .await;
    kit.fs(MUSIC).put("A/a.flac", &body("a", 1));
    kit.apply().await;

    let card = kit.service.status().await.card;
    assert_eq!(card.tone, Tone::Bad);
    assert_eq!(card.headline, "The library database could not be opened");
    assert!(card.busy, "card polls while open retries");
    assert_eq!(
        card.actions.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
        ["retry"]
    );

    // Retry while still failing reports the error without losing the retry path.
    assert!(matches!(kit.service.retry_open().await, Err(Refusal::Store(_))));

    // Once the disk is healthy again, automatic timer retry recovers without toggling off/on.
    fail.store(false, Ordering::Release);
    kit.timer().wait_sleepers(1).await;
    kit.timer().advance(Duration::from_secs(31));
    kit.wholes(1).await;

    let recovered = kit.service.status().await.card;
    assert_eq!(recovered.tone, Tone::Ok);
    assert_eq!(recovered.headline, "Up to date");
    assert_eq!(kit.service.state().get().mounted, Mounted::Proven);
    kit.stop().await;
}

#[tokio::test]
async fn concurrent_sync_secondary_libraries_and_stop_all_never_leak_roots() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/a.flac", &body("a", 1));
    kit.apply().await;
    kit.wholes(1).await;

    let member_root = "/members/race";
    kit.fs(member_root).put("B/b.flac", &body("b", 1));
    kit.store()
        .write(move |tx| {
            tx.execute(
                "INSERT INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                 VALUES (2, 2, x'', 'member race', ?1, 0)",
                rusqlite::params![member_root.as_bytes()],
            )?;
            Ok(())
        })
        .await
        .expect("insert secondary library");

    for _ in 0..8 {
        let svc_sync = Arc::clone(&kit.service);
        let svc_stop = Arc::clone(&kit.service);
        tokio::join!(
            svc_sync.sync_secondary_libraries(),
            svc_stop.stop_all_secondary_roots()
        );
    }

    kit.service.sync_secondary_libraries().await;
    let cancel_before = kit
        .service
        .secondary_roots
        .lock()
        .get(&2)
        .expect("secondary root running")
        .cancel
        .clone();
    assert!(!cancel_before.is_cancelled());

    kit.service.live.lock().root = None;
    let svc_sync = Arc::clone(&kit.service);
    let svc_stop = Arc::clone(&kit.service);
    tokio::join!(
        svc_sync.sync_secondary_libraries(),
        svc_stop.stop_all_secondary_roots()
    );
    assert!(
        kit.service.secondary_roots.lock().is_empty(),
        "no secondary root may remain after main root stops"
    );
    assert!(
        cancel_before.is_cancelled(),
        "stopped secondary root token must be cancelled"
    );
    kit.stop().await;
}
