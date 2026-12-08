//! Tests of the genre backfill's undo and of its walk.
//!
//! Undo is the only thing that makes an apply reversible, so what it keeps in the journal is
//! pinned here. Before this, any undo cleared the whole journal when it finished, including one
//! that was canceled half way, hit an unreadable file, or ran while the music folder's mount
//! was down, and the undo for everything it had not reached was gone.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use octo_core::settings::{AppSettings, GenreMappingSettings, GenreSettings, SettingsStore};
use octo_media::tags::TagFile;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::local::LocalSongMapping;
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::test_audio::audio_or_skip;

struct Dir {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Dir {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a temp dir");
        Self {
            root: dir.path().to_path_buf(),
            _dir: dir,
        }
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).to_string_lossy().into_owned()
    }
}

fn entry(path: &str, before: &str, after: &str, minute: u32) -> GenreJournalEntry {
    GenreJournalEntry::new(
        path,
        vec![before.to_string()],
        vec![after.to_string()],
        Utc.with_ymd_and_hms(2026, 9, 22, 12, minute, 0).unwrap(),
        "run",
    )
}

fn settings(genre: GenreSettings, music: Option<&Path>) -> Arc<SettingsStore> {
    let store = SettingsStore::for_tests(AppSettings {
        genre,
        ..AppSettings::default()
    });
    if let Some(music) = music {
        store.set_raw("Library:DownloadPath", Some(&music.to_string_lossy()));
    }
    Arc::new(store)
}

fn worker(
    music: Option<&Path>,
    store: &Arc<GenreBackfillStore>,
    journal: &Arc<GenreBackfillJournal>,
) -> Arc<GenreBackfillWorker> {
    Arc::new(GenreBackfillWorker::new(
        store.clone(),
        journal.clone(),
        settings(GenreSettings::default(), music),
        None,
    ))
}

/// Starts the worker, hands it `request`, waits for the run to leave Idle and Running (Replace
/// flips the status to Running as it starts), and stops the worker.
async fn run_until_idle(
    worker: &Arc<GenreBackfillWorker>,
    store: &GenreBackfillStore,
    request: GenreBackfillRequest,
) {
    let stopping = CancellationToken::new();
    let task = tokio::spawn(worker.clone().run(stopping.clone()));
    assert!(worker.try_enqueue(request), "the request was taken");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline
        && (worker.pending.load(Ordering::SeqCst)
            || matches!(
                store.read(|run| run.status),
                GenreBackfillStatus::Idle | GenreBackfillStatus::Running
            ))
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    stopping.cancel();
    task.await
        .expect("the worker ends")
        .expect("the worker ends cleanly");
}

fn undo() -> GenreBackfillRequest {
    GenreBackfillRequest::undo()
}

/// A file that cannot be read and a file that is not there are both left for a later undo
/// rather than dropped.
#[tokio::test]
async fn undo_keeps_entries_it_could_not_restore() {
    let dir = Dir::new();
    let unreadable = dir.path("not-audio.xyz");
    std::fs::write(&unreadable, [0u8; 16]).expect("written");
    let missing = dir.path("moved-away.flac");

    let store = Arc::new(GenreBackfillStore::new(Some(dir.root.join("state.json"))));
    let journal = Arc::new(GenreBackfillJournal::new(Some(dir.root.join("journal.jsonl"))));
    journal.append(&entry(&missing, "Rock", "Metal", 1));
    journal.append(&entry(&unreadable, "Jazz", "Blues", 2));

    let worker = worker(Some(&dir.root), &store, &journal);
    run_until_idle(&worker, &store, undo()).await;

    assert_eq!(store.current().status, GenreBackfillStatus::Completed);
    let mut left: Vec<String> = journal.read_all().into_iter().map(|entry| entry.path).collect();
    left.sort();
    let mut expected = vec![missing, unreadable];
    expected.sort();
    assert_eq!(left, expected);
    assert!(
        store
            .current()
            .reason
            .unwrap_or_default()
            .contains("stay in the journal"),
        "the reason says so"
    );
}

/// Undo restores a writable file and drops its entry. The song is a real MP3 made by ffmpeg.
#[tokio::test]
async fn undo_restores_a_writable_file_and_drops_its_entry() {
    let bytes = audio_or_skip!("mp3");
    let dir = Dir::new();
    let song = dir.path("tiny.mp3");
    std::fs::write(&song, bytes).expect("written");
    {
        let mut file = TagFile::open(&song).expect("opens");
        file.set_genres(&["Metal".to_string()]);
        file.save_fixture().expect("saved");
    }

    let store = Arc::new(GenreBackfillStore::new(Some(dir.root.join("state.json"))));
    let journal = Arc::new(GenreBackfillJournal::new(Some(dir.root.join("journal.jsonl"))));
    journal.append(&entry(&song, "Rock", "Metal", 1));

    // The file was last written with a fraction of a second.
    let fraction = std::time::SystemTime::now() + std::time::Duration::from_millis(250);
    std::fs::File::options()
        .write(true)
        .open(&song)
        .and_then(|file| file.set_modified(fraction))
        .expect("touched");
    let worker = worker(Some(&dir.root), &store, &journal);
    run_until_idle(&worker, &store, undo()).await;

    assert!(!journal.exists());
    assert_eq!(TagFile::open(&song).expect("opens").genres(), ["Rock"]);
    // The undo's write is stamped: a whole second later than the time before it.
    let since = |time: std::time::SystemTime| time.duration_since(std::time::UNIX_EPOCH).expect("after 1970");
    let after = since(
        std::fs::metadata(&song)
            .and_then(|m| m.modified())
            .expect("a time"),
    );
    assert_eq!(after.subsec_nanos(), 0);
    assert!(after.as_secs() > since(fraction).as_secs());
    assert_eq!(store.current().changed, 1);
}

/// Two runs changed one song (Rock to Pop, then Pop to its genre now): the compacted journal
/// holds one entry whose `before` is the first run's, and Undo puts Rock back.
#[tokio::test]
async fn a_compacted_journal_still_undoes_to_the_first_genre() {
    let bytes = audio_or_skip!("mp3");
    let dir = Dir::new();
    let song = dir.path("tiny.mp3");
    std::fs::write(&song, bytes).expect("written");
    {
        let mut file = TagFile::open(&song).expect("opens");
        file.set_genres(&["Jazz".to_string()]);
        file.save_fixture().expect("saved");
    }
    let store = Arc::new(GenreBackfillStore::new(Some(dir.root.join("state.json"))));
    let journal = Arc::new(GenreBackfillJournal::new(Some(dir.root.join("journal.jsonl"))));
    journal.append(&entry(&song, "Rock", "Pop", 1));
    journal.append(&entry(&song, "Pop", "Jazz", 2));

    assert_eq!(
        journal.compact(),
        crate::services::journal_lines::Compacted::Written { from: 2, to: 1 }
    );
    let kept = journal.read_all();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        (kept[0].before.as_slice(), kept[0].after.as_slice()),
        (&["Rock".to_string()][..], &["Jazz".to_string()][..])
    );

    let worker = worker(Some(&dir.root), &store, &journal);
    run_until_idle(&worker, &store, undo()).await;

    assert_eq!(TagFile::open(&song).expect("opens").genres(), ["Rock"]);
    assert!(!journal.exists());
}

/// The worker compacts its journal when it starts, before it takes any work.
#[tokio::test]
async fn the_worker_compacts_its_journal_when_it_starts() {
    let dir = Dir::new();
    let store = Arc::new(GenreBackfillStore::new(None));
    let journal = Arc::new(GenreBackfillJournal::new(Some(dir.root.join("journal.jsonl"))));
    journal.append(&entry("/music/a.flac", "Rock", "Pop", 1));
    journal.append(&entry("/music/a.flac", "Pop", "Jazz", 2));
    let stopping = CancellationToken::new();
    stopping.cancel();

    worker(None, &store, &journal)
        .run(stopping)
        .await
        .expect("the worker ends cleanly");

    let kept = journal.read_all();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].before, ["Rock"]);
}

/// A second request while the first is still enumerating is refused, rather than answered 202
/// and then dropped, or run afterwards without a second confirmation.
#[test]
fn try_enqueue_refuses_while_a_request_is_waiting() {
    let store = Arc::new(GenreBackfillStore::new(None));
    let worker = worker(None, &store, &Arc::new(GenreBackfillJournal::new(None)));

    assert!(worker.try_enqueue(GenreBackfillRequest::new(GenreBackfillScope::OctoDownloads, true)));
    assert!(!worker.try_enqueue(GenreBackfillRequest::new(
        GenreBackfillScope::OctoDownloads,
        false
    )));
}

#[test]
fn remaining_keeps_failed_skipped_and_unreached_entries_oldest_first() {
    let newest_first = [
        entry("/m/c.flac", "C0", "C1", 3), // restored
        entry("/m/b.flac", "B0", "B1", 2), // failed
        entry("/m/a.flac", "A0", "A1", 1), // never reached
    ];
    let outcomes = HashMap::from([(0, Some(true)), (1, Some(false))]);

    let left = GenreBackfillWorker::remaining(&newest_first, &outcomes);

    let paths: Vec<&str> = left.iter().map(|entry| entry.path.as_str()).collect();
    assert_eq!(paths, ["/m/a.flac", "/m/b.flac"]);
}

/// A file changed twice: the newer entry failed, the older one restored the original. Keeping
/// the newer one would put the in-between genre back on the next undo.
#[test]
fn remaining_drops_newer_entries_an_older_restore_superseded() {
    let newest_first = [
        entry("/m/x.flac", "Mid", "Final", 2),    // failed
        entry("/m/x.flac", "Original", "Mid", 1), // restored
    ];
    let outcomes = HashMap::from([(0, Some(false)), (1, Some(true))]);

    assert!(GenreBackfillWorker::remaining(&newest_first, &outcomes).is_empty());
}

#[test]
fn rewrite_round_trips_oldest_first() {
    let dir = Dir::new();
    let journal = GenreBackfillJournal::new(Some(dir.root.join("journal.jsonl")));
    journal.rewrite(&[
        entry("/m/old.flac", "A", "B", 1),
        entry("/m/new.flac", "C", "D", 2),
    ]);

    // ReadAll is newest first.
    let paths: Vec<String> = journal.read_all().into_iter().map(|entry| entry.path).collect();
    assert_eq!(paths, ["/m/new.flac", "/m/old.flac"]);

    journal.rewrite(&[]);
    assert!(!journal.exists());
}

#[test]
fn hash_settings_is_stable() {
    assert_eq!(
        GenreBackfillWorker::hash_settings(&GenreSettings::default()),
        GenreBackfillWorker::hash_settings(&GenreSettings::default())
    );
}

/// How long a run keeps trying is not what it writes, so changing it must not withdraw a
/// preview's Apply.
#[test]
fn hash_settings_ignores_the_failure_ceiling() {
    assert_eq!(
        GenreBackfillWorker::hash_settings(&GenreSettings::default()),
        GenreBackfillWorker::hash_settings(&GenreSettings {
            backfill_max_consecutive_failures: 3,
            ..GenreSettings::default()
        })
    );
}

/// Journal paths come from one walk; on Linux a.flac and A.flac are two files.
#[test]
fn remaining_compares_paths_exactly() {
    let newest_first = [
        entry("/m/A.flac", "X", "Y", 2), // failed
        entry("/m/a.flac", "P", "Q", 1), // restored
    ];
    let outcomes = HashMap::from([(0, Some(false)), (1, Some(true))]);

    let left = GenreBackfillWorker::remaining(&newest_first, &outcomes);
    let paths: Vec<&str> = left.iter().map(|entry| entry.path.as_str()).collect();
    assert_eq!(paths, ["/m/A.flac"]);
}

fn garage() -> GenreSettings {
    let mut edited = GenreSettings::default();
    edited.mappings.push(GenreMappingSettings {
        pattern: "garage".into(),
        genre: "Rock".into(),
        ..GenreMappingSettings::default()
    });
    edited
}

#[test]
fn hash_settings_changes_with_a_mapping() {
    assert_ne!(
        GenreBackfillWorker::hash_settings(&GenreSettings::default()),
        GenreBackfillWorker::hash_settings(&garage())
    );
}

/// The reference hashes for these settings stay fixed, so a run already recorded in the state
/// file still resumes.
#[test]
fn hash_settings_matches_the_reference_hashes() {
    let mut rich = GenreSettings {
        enabled: true,
        fallback: octo_core::settings::GenreFallbackSource::MusicBrainz,
        max_genres: 3,
        on_empty: octo_core::settings::GenreEmptyBehavior::Unknown,
        unknown_label: "Ünbekannt <&>".into(),
        blocklist: vec!["People & Blogs".into(), "Mötley".into()],
        backfill_extensions: vec!["FLAC".into(), ".mp3".into()],
        ..GenreSettings::default()
    };
    rich.mappings.push(GenreMappingSettings {
        id: "x1".into(),
        pattern: "hip hop".into(),
        genre: "Hip-Hop/Rap".into(),
        match_mode: octo_core::settings::GenreMatchMode::Exact,
        enabled: false,
    });
    let cases = [
        ("default", GenreSettings::default(), "5BCCD5FD6152B8B3"),
        ("a mapping", garage(), "9C05A11CD29110F8"),
        ("every field, escaped", rich, "EF59CB540DF26B84"),
    ];
    for (name, settings, expected) in cases {
        assert_eq!(GenreBackfillWorker::hash_settings(&settings), expected, "{name}");
    }
}

// ---- The walk ------------------------------------------------------------------------------

/// A library of MP3s tagged with these genre frames, under `<dir>/music`.
fn library(dir: &Dir, bytes: &[u8], songs: &[(&str, &[&str])]) -> PathBuf {
    let music = dir.root.join("music");
    std::fs::create_dir_all(music.join("sub")).expect("created");
    for (name, genres) in songs {
        let path = music.join(name);
        std::fs::write(&path, bytes).expect("written");
        let mut file = TagFile::open(&path).expect("opens");
        file.set_genres(&genres.iter().map(|genre| genre.to_string()).collect::<Vec<_>>());
        file.save_fixture().expect("saved");
    }
    music
}

fn genres_of(path: &Path) -> Vec<String> {
    TagFile::open(path).expect("opens").genres()
}

fn walk_worker(
    dir: &Dir,
    genre: GenreSettings,
    music: &Path,
    library: Option<Arc<dyn ILocalLibraryService>>,
) -> (
    Arc<GenreBackfillWorker>,
    Arc<GenreBackfillStore>,
    Arc<GenreBackfillJournal>,
) {
    let store = Arc::new(GenreBackfillStore::new(Some(
        dir.root.join("genre-backfill.json"),
    )));
    let journal = Arc::new(GenreBackfillJournal::new(Some(
        dir.root.join("genre-backfill-journal.jsonl"),
    )));
    let worker = Arc::new(GenreBackfillWorker::new(
        store.clone(),
        journal.clone(),
        settings(genre, Some(music)),
        library,
    ));
    (worker, store, journal)
}

/// A preview writes nothing and lists the changes; Apply writes them in ordinal order with a
/// journal line each, asks for a scan, and Undo puts every frame back.
#[tokio::test]
async fn a_whole_library_preview_apply_and_undo() {
    let bytes = audio_or_skip!("mp3");
    let dir = Dir::new();
    let music = library(
        &dir,
        &bytes,
        &[
            ("b.mp3", &["UK Garage"]),
            ("a.mp3", &["People & Blogs"]),
            ("sub/c.mp3", &["Rock"]),
        ],
    );
    std::fs::write(music.join("notes.txt"), "not a song").expect("written");
    let fake = Arc::new(FakeLocalLibrary::default());
    let (worker, store, journal) = walk_worker(&dir, garage(), &music, Some(fake.clone()));

    run_until_idle(
        &worker,
        &store,
        GenreBackfillRequest::new(GenreBackfillScope::WholeLibrary, true),
    )
    .await;
    let run = store.current();
    assert_eq!(run.status, GenreBackfillStatus::Completed);
    assert_eq!((run.total, run.processed, run.changed, run.cleared), (3, 3, 2, 1));
    let rows: Vec<(String, Vec<String>, String)> = run
        .preview
        .iter()
        .map(|row| {
            (
                Path::new(&row.path)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                row.after.clone(),
                row.action.clone(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("a.mp3".to_string(), vec![], "Clear".to_string()),
            ("b.mp3".to_string(), vec!["Rock".to_string()], "Write".to_string())
        ]
    );
    assert_eq!(
        run.settings_hash.as_deref(),
        Some(GenreBackfillWorker::hash_settings(&garage()).as_str())
    );
    assert_eq!(genres_of(&music.join("b.mp3")), ["UK Garage"]);
    assert!(!journal.exists());
    assert_eq!(fake.scans(), 0);

    run_until_idle(
        &worker,
        &store,
        GenreBackfillRequest::new(GenreBackfillScope::WholeLibrary, false),
    )
    .await;
    assert_eq!(store.current().changed, 2);
    assert_eq!(genres_of(&music.join("b.mp3")), ["Rock"]);
    assert!(genres_of(&music.join("a.mp3")).is_empty());
    assert_eq!(journal.read_all().len(), 2);
    assert_eq!(fake.scans(), 1);
    // The state file was written on Replace, and the flush writes the rest.
    store.flush();
    let on_disk = std::fs::read_to_string(dir.root.join("genre-backfill.json")).expect("written");
    assert!(on_disk.contains("\"Status\":2"), "{on_disk}");

    run_until_idle(&worker, &store, undo()).await;
    assert_eq!(store.current().status, GenreBackfillStatus::Completed);
    assert_eq!(
        store.current().reason.as_deref(),
        Some("Restored the genre frame on 2 file(s).")
    );
    assert_eq!(genres_of(&music.join("b.mp3")), ["UK Garage"]);
    assert_eq!(genres_of(&music.join("a.mp3")), ["People & Blogs"]);
    assert!(!journal.exists());
    assert_eq!(fake.scans(), 2);
}

/// An apply compacts the journal when it ends: a file an earlier run changed keeps one entry,
/// with that run's `before` and this run's `after`.
#[tokio::test]
async fn an_apply_compacts_the_journal_when_it_ends() {
    let bytes = audio_or_skip!("mp3");
    let dir = Dir::new();
    let music = library(&dir, &bytes, &[("b.mp3", &["UK Garage"])]);
    let (worker, store, journal) = walk_worker(&dir, garage(), &music, None);
    let b = music.join("b.mp3").to_string_lossy().into_owned();
    journal.append(&entry(&b, "Original", "UK Garage", 1));

    run_until_idle(
        &worker,
        &store,
        GenreBackfillRequest::new(GenreBackfillScope::WholeLibrary, false),
    )
    .await;

    assert_eq!(store.current().changed, 1);
    let kept = journal.read_all();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].path, b);
    assert_eq!(kept[0].before, ["Original"]);
    assert_eq!(kept[0].after, ["Rock"]);
}

/// A canceled run resumes where it stopped under the same settings, and starts afresh once
/// the rules changed.
#[tokio::test]
async fn a_canceled_run_resumes_unless_the_rules_changed() {
    let bytes = audio_or_skip!("mp3");
    let dir = Dir::new();
    let music = library(
        &dir,
        &bytes,
        &[("a.mp3", &["UK Garage"]), ("b.mp3", &["Garage Rock"])],
    );
    let (worker, store, _journal) = walk_worker(&dir, garage(), &music, None);
    let queue: Vec<String> = ["a.mp3", "b.mp3"]
        .iter()
        .map(|name| music.join(name).to_string_lossy().into_owned())
        .collect();
    store.replace(GenreBackfillRun {
        run_id: "r1".into(),
        status: GenreBackfillStatus::Cancelled,
        scope: GenreBackfillScope::WholeLibrary,
        dry_run: true,
        total: 2,
        processed: 1,
        cursor: 1,
        queue: queue.clone(),
        settings_hash: Some(GenreBackfillWorker::hash_settings(&garage())),
        ..GenreBackfillRun::default()
    });

    run_until_idle(
        &worker,
        &store,
        GenreBackfillRequest::new(GenreBackfillScope::WholeLibrary, true),
    )
    .await;
    let run = store.current();
    assert_eq!((run.run_id.as_str(), run.processed, run.changed), ("r1", 2, 1));
    assert_eq!(run.preview[0].path, queue[1]);

    // Another table: the hash differs, so the run starts again from the first file.
    store.update(|run| {
        run.status = GenreBackfillStatus::Cancelled;
        run.cursor = 1;
        run.settings_hash = Some("0000000000000000".into());
    });
    run_until_idle(
        &worker,
        &store,
        GenreBackfillRequest::new(GenreBackfillScope::WholeLibrary, true),
    )
    .await;
    let run = store.current();
    assert_ne!(run.run_id, "r1");
    assert_eq!((run.processed, run.changed), (2, 2));
}

/// Octo's downloads come from the mappings (existing files only, once each), and without a
/// library service the run fails with the missing-service message.
#[tokio::test]
async fn octo_downloads_walks_the_mappings_and_fails_without_a_library() {
    let bytes = audio_or_skip!("mp3");
    let dir = Dir::new();
    let music = library(&dir, &bytes, &[("a.mp3", &["UK Garage"])]);
    let song = music.join("a.mp3").to_string_lossy().into_owned();
    let fake = Arc::new(FakeLocalLibrary::default());
    for (path, title) in [
        (song.as_str(), "A"),
        (song.as_str(), "A again"),
        ("/nowhere/x.mp3", "X"),
    ] {
        let mapping = LocalSongMapping {
            local_path: path.to_string(),
            ..LocalSongMapping::default()
        };
        fake.by_tags
            .lock()
            .push(("Artist".into(), title.into(), None, mapping));
    }
    let (worker, store, _journal) = walk_worker(&dir, garage(), &music, Some(fake));
    run_until_idle(
        &worker,
        &store,
        GenreBackfillRequest::new(GenreBackfillScope::OctoDownloads, true),
    )
    .await;
    assert_eq!(store.current().queue, [song]);

    // A fresh config folder: this one holds a run the store would resume.
    let other = Dir::new();
    let (worker, store, _journal) = walk_worker(&other, garage(), &music, None);
    run_until_idle(
        &worker,
        &store,
        GenreBackfillRequest::new(GenreBackfillScope::OctoDownloads, true),
    )
    .await;
    let run = store.current();
    assert_eq!(run.status, GenreBackfillStatus::Failed);
    assert_eq!(run.reason.as_deref(), Some(NO_LIBRARY_SERVICE));
}

/// Files that cannot be written stop the run at the consecutive-failure ceiling; a file that is
/// not audio is skipped, not failed.
#[tokio::test]
async fn unwritable_files_stop_the_run_and_strangers_are_skipped() {
    let dir = Dir::new();
    let music = dir.root.join("music");
    std::fs::create_dir_all(&music).expect("created");
    // MP3s that cannot be parsed are skipped; a ".flac" that is a folder cannot be opened.
    std::fs::write(music.join("junk.mp3"), b"not audio").expect("written");
    for name in ["x1.flac", "x2.flac", "x3.flac"] {
        std::fs::create_dir_all(music.join(name)).expect("created");
    }
    let genre = GenreSettings {
        backfill_max_consecutive_failures: 2,
        ..garage()
    };
    let (worker, store, _journal) = walk_worker(&dir, genre, &music, None);
    store.replace(GenreBackfillRun {
        run_id: "r".into(),
        status: GenreBackfillStatus::Interrupted,
        scope: GenreBackfillScope::WholeLibrary,
        dry_run: false,
        queue: ["junk.mp3", "x1.flac", "x2.flac", "x3.flac"]
            .iter()
            .map(|name| music.join(name).to_string_lossy().into_owned())
            .collect(),
        total: 4,
        ..GenreBackfillRun::default()
    });
    run_until_idle(
        &worker,
        &store,
        GenreBackfillRequest::new(GenreBackfillScope::WholeLibrary, false),
    )
    .await;
    let run = store.current();
    assert_eq!(run.status, GenreBackfillStatus::Failed);
    assert_eq!((run.skipped, run.failed, run.cursor), (1, 2, 3));
    assert_eq!(
        run.reason.as_deref(),
        Some("2 files in a row could not be written. Is the music directory read-only?")
    );
}

/// An apply that finds another library job holding the music folder writes nothing and says
/// which job it waited on.
#[tokio::test]
async fn an_apply_while_another_library_job_writes_changes_nothing() {
    let bytes = audio_or_skip!("mp3");
    let dir = Dir::new();
    let music = library(&dir, &bytes, &[("b.mp3", &["UK Garage"])]);
    let (worker, store, journal) = walk_worker(&dir, garage(), &music, None);
    let gate = crate::services::library::library_write_gate::LibraryWriteGate::new();
    let worker = Arc::new(
        Arc::try_unwrap(worker)
            .ok()
            .expect("only this test holds the worker")
            .with_write_gate(gate.clone()),
    );
    run_until_idle(
        &worker,
        &store,
        GenreBackfillRequest::new(GenreBackfillScope::WholeLibrary, true),
    )
    .await;
    let tidy = gate
        .begin_job(crate::services::gate::test_kit::leaked_unlocked(), "Tidy artists")
        .await
        .expect("free");

    run_until_idle(
        &worker,
        &store,
        GenreBackfillRequest::new(GenreBackfillScope::WholeLibrary, false),
    )
    .await;

    assert_eq!(genres_of(&music.join("b.mp3")), ["UK Garage"]);
    assert!(!journal.exists());
    assert!(
        store
            .current()
            .reason
            .is_some_and(|why| why.contains("Tidy artists is changing the music folder"))
    );
    drop(tidy);
}

#[tokio::test]
async fn whole_library_follows_music_folder_detection_and_ignores_pending_save() {
    use octo_core::settings::SubsonicSettings;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let start = Dir::new();
    let detected = Dir::new();
    let pending = Dir::new();
    let start_song = start.root.join("start.mp3");
    let detected_song = detected.root.join("detected.mp3");
    let pending_song = pending.root.join("pending.mp3");
    let mp3 = crate::services::test_support::mp3();
    std::fs::write(&start_song, &mp3).expect("start written");
    std::fs::write(&detected_song, &mp3).expect("detected written");
    std::fs::write(&pending_song, &mp3).expect("pending written");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .and(body_json(
            serde_json::json!({ "username": "admin", "password": "pw" }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "token": "jwt-1",
            "isAdmin": true,
            "username": "admin",
            "subsonicToken": "tok",
            "subsonicSalt": "salt",
        })))
        .mount(&server)
        .await;
    let detected_text = detected.root.to_string_lossy().into_owned();
    Mock::given(method("GET"))
        .and(path("/api/library"))
        .and(header("X-Nd-Authorization", "Bearer jwt-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            { "id": 1, "name": "Music", "path": "/music", "remotePath": detected_text },
        ])))
        .mount(&server)
        .await;

    let store_settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            admin_username: Some("admin".into()),
            admin_password: Some("pw".into()),
            auto_detect_download_path: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    store_settings.set_raw("Library:DownloadPath", Some(&start.root.to_string_lossy()));
    let identity = crate::services::subsonic::NavidromeIdentityService::new(
        Arc::clone(&store_settings),
        crate::services::http_client_factory::default_client(),
    );
    let music_folder = MusicFolder::with_identity(&store_settings, identity.clone());
    let worker = GenreBackfillWorker::new(
        Arc::new(GenreBackfillStore::new(None)),
        Arc::new(GenreBackfillJournal::new(None)),
        Arc::clone(&store_settings),
        None,
    )
    .with_music_folder(music_folder);

    store_settings.set_raw("Library:DownloadPath", Some(&pending.root.to_string_lossy()));

    let before_detect = worker
        .enumerate(GenreBackfillScope::WholeLibrary)
        .await
        .expect("enumerated before detect");
    assert_eq!(before_detect.len(), 1);
    assert_eq!(Path::new(&before_detect[0]), start_song.as_path());

    assert_eq!(
        identity.detect_music_folder(true).await.as_deref(),
        Some(detected_text.as_str())
    );

    let after_detect = worker
        .enumerate(GenreBackfillScope::WholeLibrary)
        .await
        .expect("enumerated after detect");
    assert_eq!(after_detect.len(), 1);
    assert_eq!(Path::new(&after_detect[0]), detected_song.as_path());
}

#[tokio::test]
async fn apply_awaits_mappings_loaded_and_checks_music_root_before_write_gate() {
    use crate::services::gate::{RootSend, RootSignal, Unlocked, root_channel};
    use crate::services::local::{LoadState, LocalSongMapping, ParsedExternalId, ParsedSongId};
    use octo_core::models::domain::Song;

    struct LoadingLibrary {
        signal: RootSignal<LoadState>,
        mappings: Vec<LocalSongMapping>,
        awaited: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ILocalLibraryService for LoadingLibrary {
        fn kept_version(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: bool,
        ) -> Option<crate::services::local::KeptFile> {
            None
        }
        async fn get_local_path_for_external_song(&self, _: &str, _: &str) -> Option<String> {
            None
        }
        async fn register_downloaded_song(&self, _: &Song, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get_local_id_for_external_song(&self, _: &str, _: &str) -> Option<String> {
            None
        }
        fn parse_song_id(&self, _: &str) -> ParsedSongId {
            (false, None, None)
        }
        fn parse_external_id(&self, _: &str) -> ParsedExternalId {
            (false, None, None, None)
        }
        async fn get_mappings(&self) -> Vec<LocalSongMapping> {
            assert!(
                self.awaited.load(Ordering::Acquire),
                "get_mappings called before await_loaded completed"
            );
            self.mappings.clone()
        }
        async fn find_mapping_by_tags(
            &self,
            _: Option<&str>,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Option<LocalSongMapping> {
            None
        }
        async fn forget_mapping(&self, _: &str) -> anyhow::Result<Vec<LocalSongMapping>> {
            Ok(Vec::new())
        }
        async fn trigger_library_scan(&self, _: bool) -> bool {
            true
        }
        async fn get_scan_status(&self) -> Option<octo_core::models::subsonic::ScanStatus> {
            None
        }
        fn loaded_signal(&self) -> RootSignal<LoadState> {
            self.signal.clone()
        }
        async fn await_loaded(&self, unlocked: &mut Unlocked) -> LoadState {
            let rx = self.signal.clone();
            let state = match rx.wait_for(unlocked, |s| *s != LoadState::Loading).await {
                Ok(r) => r,
                Err(_) => LoadState::Failed,
            };
            self.awaited.store(true, Ordering::Release);
            state
        }
    }

    let bytes = audio_or_skip!("mp3");
    let dir = Dir::new();
    let music = library(&dir, &bytes, &[("track.mp3", &["UK Garage"])]);
    let song_path = music.join("track.mp3").to_string_lossy().into_owned();

    let (tx, rx): (RootSend<LoadState>, RootSignal<LoadState>) = root_channel(LoadState::Loading);
    let lib = Arc::new(LoadingLibrary {
        signal: rx,
        mappings: vec![LocalSongMapping {
            local_path: song_path.clone(),
            ..LocalSongMapping::default()
        }],
        awaited: AtomicBool::new(false),
    });

    let store = Arc::new(GenreBackfillStore::new(None));
    let journal = Arc::new(GenreBackfillJournal::new(None));
    let gate = crate::services::library::library_write_gate::LibraryWriteGate::new();
    let worker = Arc::new(
        GenreBackfillWorker::new(
            Arc::clone(&store),
            Arc::clone(&journal),
            settings(garage(), Some(&music)),
            Some(Arc::clone(&lib) as Arc<dyn ILocalLibraryService>),
        )
        .with_write_gate(gate.clone()),
    );

    let stopping = CancellationToken::new();
    let task = tokio::spawn(worker.clone().run(stopping.clone()));
    assert!(worker.try_enqueue(GenreBackfillRequest::new(
        GenreBackfillScope::OctoDownloads,
        false,
    )));

    tokio::task::yield_now().await;
    // While mappings are still Loading, the worker has not taken the write gate yet.
    assert_eq!(gate.job(), None);
    assert!(
        gate.try_write(crate::services::gate::test_kit::leaked_unlocked().loan())
            .is_some()
    );

    tx.send(LoadState::Loaded);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && worker.is_pending() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    stopping.cancel();
    task.await.expect("joined").expect("clean");

    assert!(lib.awaited.load(Ordering::Acquire));
    assert_eq!(store.current().status, GenreBackfillStatus::Completed);
    assert_eq!(genres_of(&music.join("track.mp3")), ["Rock"]);
}

/// A wired apply and its undo write inside their own library job: each save takes the job's
/// passes, never a second hold on the write lock the job already has, so both finish.
#[tokio::test]
async fn a_wired_apply_and_undo_write_under_their_own_job() {
    let bytes = audio_or_skip!("mp3");
    let dir = Dir::new();
    let music = library(&dir, &bytes, &[("b.mp3", &["UK Garage"])]);
    let pool = dir.root.join("pool");
    std::fs::create_dir_all(&pool).expect("pool");
    let test_gate = crate::services::gate::TestGate::new(&music, &pool);
    let write_gate = crate::services::library::library_write_gate::LibraryWriteGate::new();
    write_gate.set_gate_parts(test_gate.parts());
    let (worker, store, journal) = walk_worker(&dir, garage(), &music, None);
    let worker = Arc::new(
        Arc::try_unwrap(worker)
            .ok()
            .expect("only this test holds the worker")
            .with_write_gate(write_gate),
    );

    tokio::time::timeout(
        Duration::from_secs(20),
        run_until_idle(
            &worker,
            &store,
            GenreBackfillRequest::new(GenreBackfillScope::WholeLibrary, false),
        ),
    )
    .await
    .expect("the apply finishes under its own job");
    assert_eq!(store.current().status, GenreBackfillStatus::Completed);
    assert_eq!(genres_of(&music.join("b.mp3")), ["Rock"]);
    assert!(journal.exists());

    tokio::time::timeout(Duration::from_secs(20), run_until_idle(&worker, &store, undo()))
        .await
        .expect("the undo finishes under its own job");
    assert_eq!(store.current().status, GenreBackfillStatus::Completed);
    assert_eq!(genres_of(&music.join("b.mp3")), ["UK Garage"]);
}

/// A write the gate refused is the one kind a fresh check retries; a file's own error and a
/// format the funnel does not write keep today's handling.
#[test]
fn only_a_write_the_gate_refused_is_retried() {
    use crate::services::gate::Target;

    let stale = || CommitError::Gate(GatedFsError::Stale(Target::MusicRoot));
    assert!(is_gate_lost(&Err(stale())));
    assert!(matches!(
        commit_outcome("a.mp3", stale()),
        FileOutcome::GateLost(_)
    ));
    assert!(!is_gate_lost(&Err(CommitError::Playing)));
    assert!(matches!(
        commit_outcome("a.mp3", CommitError::Playing),
        FileOutcome::Failed(_)
    ));
    assert!(matches!(
        commit_outcome("a.mp3", CommitError::Unsupported),
        FileOutcome::Skipped
    ));
    assert!(matches!(
        commit_outcome("a.mp3", CommitError::Tags(TagError::Io(io::Error::other("gone")))),
        FileOutcome::Failed(_)
    ));
}
