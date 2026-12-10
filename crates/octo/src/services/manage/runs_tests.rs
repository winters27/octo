//! The run engine over a test library: freeze, the one-big-run order, Stop, Finish, Keep, Put
//! back, start-up recovery, batches, members' copies, the trash and the stamp check.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use octo_library::LibPath;
use octo_library::ids::OsRandom;
use octo_store::{Store, WriteOptions};
use parking_lot::Mutex;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::copies::Group;
use super::errors::octo_code;
use super::io::{
    Also, Expanded, Fields, FileOutcome, FileTask, Job, Place, RunIo, Saved, SongAt, Waits, commit_end,
    fields_for, same_value, undo_set,
};
use super::ledger::{self, error_kind, run_kind, run_state};
use super::mem_room::{MemShort, NOT_ENOUGH_MEMORY};
use super::remove;
use super::runs::{
    BATCH_MS, EngineParts, QUEUE_LIMIT, RunEngine, SongRun, finish_rows, keep_rows, undo_guard, words,
};
use super::service::{ManageClock, TestClock, TrashedSong};
use super::tag_write::{ALBUM_KEYS, SetValue, TagValues};
use super::worker::Step;
use crate::services::gate::gated_fs::Target;
use crate::services::gate::tag_commit::{self, CommitError};
use crate::services::library::own_library_api::LibraryStore;
use crate::services::own_library::id_moves::Origin;
use crate::services::own_library::ingest::{Ingest, IngestParts};
use crate::services::own_library::mem_fs::MemFs;
use crate::services::own_library::report::Held;
use crate::services::own_library::test_kit::{Kit, song};

const ROOT: &str = "/music";
const POOL: &str = "/pool/A/0001.flac";
const ALICE: &str = "/members/alice/A/0001.flac";
const BOB: &str = "/members/bob/A/0001.flac";

fn path(n: usize) -> String {
    format!("A/{n:04}.flac")
}

fn text(rel: &LibPath) -> String {
    String::from_utf8_lossy(rel.as_bytes()).into_owned()
}

/// A path under the test library's root, as the test root names it.
fn rel_of(abs: &Path) -> Option<String> {
    abs.strip_prefix(ROOT)
        .ok()
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
}

fn body(n: usize, album: &str) -> String {
    song(
        &format!("Song {n}"),
        album,
        "Band",
        u32::try_from(n).expect("small"),
    )
}

/// The tag values a scripted body holds.
fn values_of(body: &str) -> TagValues {
    body.split(';')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_string(), json!(value)))
        .collect()
}

fn body_of(values: &TagValues) -> String {
    ["title", "album", "artist", "track"]
        .iter()
        .filter_map(|key| {
            values
                .get(*key)
                .and_then(Value::as_str)
                .map(|value| format!("{key}={value}"))
        })
        .collect::<Vec<_>>()
        .join(";")
}

fn album_in(values: &TagValues) -> String {
    values
        .get("album")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

#[derive(Default)]
struct Knobs {
    /// Song id to the pool file and members' copies it expands into.
    groups: HashMap<String, Group>,
    /// Pool files and members' copies: their tag values.
    outside: HashMap<PathBuf, TagValues>,
    /// Copies whose audio changed since they were made.
    diverged: HashSet<PathBuf>,
    /// Files whose write fails.
    fail: HashSet<PathBuf>,
    /// Files whose next write lands while the library does not take the change yet; each
    /// answers so once.
    saved_not_listed: HashSet<PathBuf>,
    /// After this many writes, the library answers read-only.
    read_only_after: Option<usize>,
    /// The next write fires the first token, then waits for the second before it writes.
    hold: Option<(CancellationToken, CancellationToken)>,
    /// Start-up recovery runs 7.17's order over a music pass that left a pool intent open, with
    /// Family on or off as given.
    boot_family_on: Option<bool>,
    /// Whether that recovery asked for the pass over both folders.
    pool_pass_asked: bool,
    /// Trashed files (by their place in the trash) whose look answers that they wait, as
    /// `LiveIo::in_trash` answers for a closed folder.
    trash_waits: HashMap<String, Saved>,
    /// Files whose root is closed: their write answers `Waiting`, as `LiveIo::work` does when
    /// the gate answers `GateClosed`, without a ticket (the test wakes the engine).
    closed: HashMap<PathBuf, (Target, Waits)>,
}

/// The file side over the kit's in-memory root and its real door.
struct FakeIo {
    fs: Arc<MemFs>,
    store: Store,
    ingest: Ingest,
    lib: i64,
    knobs: Mutex<Knobs>,
    writes: AtomicUsize,
    batches: Mutex<Vec<usize>>,
    settled: Mutex<Vec<i64>>,
    recovered: AtomicUsize,
    purged: Mutex<Vec<String>>,
    carry_wakes: AtomicUsize,
    /// `(target, kind)` of each whole put back started.
    undone: Mutex<Vec<(String, String)>>,
}

impl FakeIo {
    fn new(kit: &Kit) -> Arc<FakeIo> {
        Arc::new(FakeIo {
            fs: Arc::clone(&kit.fs),
            store: kit.store.clone(),
            ingest: Ingest::new(IngestParts {
                lib: kit.lib,
                store: kit.store.clone(),
                seam: Arc::clone(&kit.seam),
                readers: Arc::clone(&kit.readers),
                state: kit.state.clone(),
                clock: kit.clock.clone(),
                reserved: Arc::new(|_: &str| false),
                ids: Box::new(OsRandom),
            }),
            lib: kit.lib,
            knobs: Mutex::new(Knobs::default()),
            writes: AtomicUsize::new(0),
            batches: Mutex::new(Vec::new()),
            settled: Mutex::new(Vec::new()),
            recovered: AtomicUsize::new(0),
            purged: Mutex::new(Vec::new()),
            carry_wakes: AtomicUsize::new(0),
            undone: Mutex::new(Vec::new()),
        })
    }

    fn album_at(&self, abs: &str) -> String {
        album_in(&self.knobs.lock().outside[&PathBuf::from(abs)])
    }

    fn values(&self, abs: &Path, place: Option<&Place>) -> Option<TagValues> {
        match place {
            Some(place) => {
                let path = text(&place.rel);
                self.fs.exists(&path).then(|| values_of(&self.fs.body_of(&path)))
            }
            None => self.knobs.lock().outside.get(abs).cloned(),
        }
    }

    /// What the run journal's arm records before a write: the values before and being set.
    async fn mark_intent(&self, pk: i64, before: &Value, after: &Value) {
        let (before, after) = (before.to_string(), after.to_string());
        self.store
            .write_with(WriteOptions { durable: true }, move |ctx| {
                ctx.execute(
                    "UPDATE edit_file SET state = 'intent', before = ?2, after = ?3 WHERE pk = ?1",
                    params![pk, before, after],
                )?;
                Ok(())
            })
            .await
            .expect("the intent is recorded");
    }

    async fn write_tags(&self, task: &FileTask) -> FileOutcome {
        let Some(current) = self.values(&task.abs, task.place.as_ref()) else {
            return FileOutcome::failed(words::MISSING, error_kind::MISSING);
        };
        if let (Some((size, mtime_ns)), Some(place)) = (task.expect, &task.place) {
            let stat = self.fs.stat_of(&text(&place.rel));
            if (stat.size, stat.mtime_ns) != (size, mtime_ns) {
                return FileOutcome::failed(words::STAMP, error_kind::STALE);
            }
        }
        if self.knobs.lock().diverged.contains(&task.abs) {
            return FileOutcome::Skipped {
                message: words::DIVERGED.to_string(),
                kind: error_kind::COPY_CHANGED,
            };
        }
        let set: Map<String, Value> = match &task.job {
            Job::Edit { set } => set.as_object().cloned().unwrap_or_default(),
            Job::Undo { before, after } => match undo_set(&current, before, after) {
                Some(set) => set,
                None => {
                    return FileOutcome::Skipped {
                        message: words::CHANGED_SINCE.to_string(),
                        kind: error_kind::CHANGED_SINCE,
                    };
                }
            },
            _ => Map::new(),
        };
        if set.is_empty() {
            return FileOutcome::Done {
                changed: false,
                before: None,
                after: None,
                message: None,
                trash: None,
            };
        }
        let before: Map<String, Value> = set
            .keys()
            .map(|key| (key.clone(), current.get(key).cloned().unwrap_or(Value::Null)))
            .collect();
        let (before, after) = (Value::Object(before), Value::Object(set.clone()));
        self.mark_intent(task.item.pk, &before, &after).await;
        let mut values = current;
        values.extend(set);
        if self.knobs.lock().saved_not_listed.remove(&task.abs) {
            match &task.place {
                Some(place) => {
                    self.fs.put(&text(&place.rel), &body_of(&values));
                }
                None => {
                    self.knobs.lock().outside.insert(task.abs.clone(), values);
                }
            }
            return commit_end(
                CommitError::SavedNotListed("the library's store is busy".to_string()),
                None,
                false,
                before,
                after,
                || None,
            )
            .expect("a written file has an end");
        }
        match &task.place {
            None => {
                self.knobs.lock().outside.insert(task.abs.clone(), values);
            }
            Some(place) => {
                let path = text(&place.rel);
                let old = self.fs.stat_of(&path);
                self.fs.put(&path, &body_of(&values));
                match &task.batch {
                    Some(hold) => hold.push(Held {
                        lib: place.lib,
                        rel: place.rel.clone(),
                        before: old,
                    }),
                    None => {
                        self.ingest
                            .replaced_as(&place.rel, old, Origin::run(&task.run))
                            .await
                            .expect("the door commits");
                    }
                }
            }
        }
        FileOutcome::Done {
            changed: true,
            before: Some(before),
            after: Some(after),
            message: None,
            trash: None,
        }
    }

    async fn trash(&self, task: &FileTask) -> FileOutcome {
        let Some(place) = &task.place else {
            return FileOutcome::failed(words::NOT_SUPPORTED, error_kind::NOT_SUPPORTED);
        };
        let (from, trash) = (text(&place.rel), remove::trash_rel(&task.run, &place.rel));
        if !self.fs.exists(&from) {
            return FileOutcome::failed(words::MISSING, error_kind::MISSING);
        }
        let moved = self.fs.body_of(&from);
        self.fs.put(&text(&trash), &moved);
        self.fs.remove(&from);
        self.ingest
            .removed(&place.rel)
            .await
            .expect("the row goes to the trash");
        FileOutcome::Done {
            changed: true,
            before: None,
            after: None,
            message: None,
            trash: Some(trash.into_bytes()),
        }
    }

    async fn untrash(&self, task: &FileTask, trash: &LibPath) -> FileOutcome {
        let Some(place) = &task.place else {
            return FileOutcome::failed(words::NOT_SUPPORTED, error_kind::NOT_SUPPORTED);
        };
        let (from, to) = (text(trash), text(&place.rel));
        if !self.fs.exists(&from) {
            return FileOutcome::failed(words::NOT_IN_TRASH, error_kind::NOT_IN_TRASH);
        }
        if self.fs.exists(&to) {
            return FileOutcome::failed(words::PLACE_TAKEN, error_kind::PLACE_TAKEN);
        }
        let moved = self.fs.body_of(&from);
        self.fs.put(&to, &moved);
        self.fs.remove(&from);
        self.ingest
            .restored(&place.rel)
            .await
            .expect("the row comes back");
        FileOutcome::Done {
            changed: true,
            before: None,
            after: None,
            message: None,
            trash: None,
        }
    }
}

#[async_trait]
impl RunIo for FakeIo {
    fn root_of(&self, lib: i64) -> Option<PathBuf> {
        (lib == self.lib).then(|| PathBuf::from(ROOT))
    }

    async fn expand(&self, songs: Vec<SongAt>, groups: bool) -> Vec<Expanded> {
        let known = self.knobs.lock().groups.clone();
        songs
            .into_iter()
            .map(|song| match known.get(&song.id) {
                Some(group) if groups => Expanded::Group {
                    group: group.clone(),
                    song,
                },
                _ => Expanded::Song(song),
            })
            .collect()
    }

    async fn work(&self, task: FileTask) -> FileOutcome {
        let hold = self.knobs.lock().hold.take();
        if let Some((entered, release)) = hold {
            entered.cancel();
            release.cancelled().await;
        }
        let closed = self.knobs.lock().closed.get(&task.abs).copied();
        if let Some((target, why)) = closed {
            return FileOutcome::Waiting {
                target,
                why,
                ticket: None,
            };
        }
        let tried = self.writes.fetch_add(1, Ordering::SeqCst);
        let (fail, read_only) = {
            let knobs = self.knobs.lock();
            (
                knobs.fail.contains(&task.abs),
                knobs.read_only_after.is_some_and(|after| tried >= after),
            )
        };
        if read_only {
            return FileOutcome::ReadOnly;
        }
        if fail {
            return FileOutcome::failed("The disk refused the write.", error_kind::WRITE);
        }
        match &task.job {
            Job::Remove => self.trash(&task).await,
            Job::Restore { trash, .. } => self.untrash(&task, trash).await,
            _ => self.write_tags(&task).await,
        }
    }

    async fn commit_batch(
        &self,
        lib: i64,
        held: Vec<Held>,
        origin: Origin,
        also: Also,
    ) -> Result<(), String> {
        assert_eq!(lib, self.lib, "one library in these tests");
        self.batches.lock().push(held.len());
        let items = held.into_iter().map(|held| (held.rel, held.before)).collect();
        self.ingest
            .replaced_batch(items, origin, also)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    async fn settle(&self, _run: &str, pks: &[i64]) {
        self.settled.lock().extend_from_slice(pks);
    }

    async fn recover(&self) {
        self.recovered.fetch_add(1, Ordering::SeqCst);
        let family_on = self.knobs.lock().boot_family_on;
        if let Some(family_on) = family_on {
            // The music pass handled nothing and left an intent that needs the pool.
            let music: anyhow::Result<Option<(Result<tag_commit::Recovered, CommitError>, bool)>> =
                Ok(Some((Ok(tag_commit::Recovered::default()), true)));
            let _ = tag_commit::recover_in_order(music, family_on, || {
                self.knobs.lock().pool_pass_asked = true;
                std::future::ready::<tag_commit::RecoveryPass>(Ok(None))
            })
            .await;
        }
    }

    async fn read_now(&self, abs: PathBuf) -> Result<TagValues, String> {
        match rel_of(&abs) {
            Some(rel) if self.fs.exists(&rel) => Ok(values_of(&self.fs.body_of(&rel))),
            Some(_) => Err("gone".to_string()),
            None => self
                .knobs
                .lock()
                .outside
                .get(&abs)
                .cloned()
                .ok_or_else(|| "gone".to_string()),
        }
    }

    async fn in_trash(&self, _lib: i64, trash: LibPath) -> Saved {
        let at = text(&trash);
        if let Some(waits) = self.knobs.lock().trash_waits.get(&at).copied() {
            return waits;
        }
        if self.fs.exists(&at) {
            Saved::There
        } else {
            Saved::Gone
        }
    }

    async fn run_undone(&self, target: &str, kind: &str) -> Option<String> {
        self.undone.lock().push((target.to_string(), kind.to_string()));
        None
    }

    async fn purge(&self, _place: Place, trash: LibPath, song_id: Option<String>) -> Result<(), String> {
        self.fs.remove(&text(&trash));
        if let Some(id) = song_id {
            self.ingest.purge(&id).await.map_err(|error| error.to_string())?;
            self.purged.lock().push(id);
        }
        Ok(())
    }

    fn wake_carry(&self) {
        self.carry_wakes.fetch_add(1, Ordering::SeqCst);
    }
}

struct Rig {
    kit: Kit,
    io: Arc<FakeIo>,
    clock: Arc<TestClock>,
    engine: Arc<RunEngine>,
}

fn engine_over(kit: &Kit, io: &Arc<FakeIo>, clock: &Arc<TestClock>) -> Arc<RunEngine> {
    let store = kit.store.clone();
    let library: LibraryStore = Arc::new(move || Some(store.clone()));
    let io: Arc<dyn RunIo> = io.clone();
    let clock: Arc<dyn ManageClock> = clock.clone();
    RunEngine::new(EngineParts {
        library,
        io,
        clock,
        data_dir: None,
        lifetime: CancellationToken::new(),
    })
}

impl Rig {
    /// A library of `count` songs, all on the album "Alpha".
    async fn new(count: usize) -> Rig {
        let kit = Kit::new().await;
        for n in 1..=count {
            kit.fs.put(&path(n), &body(n, "Alpha"));
        }
        kit.whole_pass().await;
        let io = FakeIo::new(&kit);
        let clock = TestClock::new(1_000_000);
        let engine = engine_over(&kit, &io, &clock);
        Rig {
            kit,
            io,
            clock,
            engine,
        }
    }

    /// A new engine over the same library and files, as after a restart.
    fn restart(&mut self) {
        self.engine = engine_over(&self.kit, &self.io, &self.clock);
    }

    async fn id(&self, n: usize) -> String {
        self.kit.id_at(&path(n)).await.expect("a song")
    }

    async fn ids(&self, range: RangeInclusive<usize>) -> Vec<String> {
        let mut ids = Vec::new();
        for n in range {
            ids.push(self.id(n).await);
        }
        ids
    }

    /// The album song `n`'s file holds.
    fn album(&self, n: usize) -> String {
        album_in(&values_of(&self.kit.fs.body_of(&path(n))))
    }

    /// The album song `n`'s library row holds.
    async fn row_album(&self, n: usize) -> String {
        let id = self.id(n).await;
        self.read(move |conn| conn.query_row("SELECT album FROM song WHERE id = ?1", [&id], |row| row.get(0)))
            .await
    }

    async fn read<T, F>(&self, work: F) -> T
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        self.kit.store.read(work).await.expect("reads")
    }

    async fn item_states(&self, run: &str) -> Vec<String> {
        let run = run.to_string();
        self.read(move |conn| {
            conn.prepare("SELECT state FROM edit_file WHERE run = ?1 ORDER BY seq")?
                .query_map([run], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .await
    }

    async fn item_keys(&self, run: &str) -> Vec<i64> {
        let run = run.to_string();
        self.read(move |conn| {
            conn.prepare("SELECT pk FROM edit_file WHERE run = ?1 ORDER BY seq")?
                .query_map([run], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .await
    }

    async fn start(&self, songs: Vec<String>, album: &str, groups: bool) -> String {
        self.engine
            .start_songs(edit_of(songs, album, groups))
            .await
            .expect("frozen")
    }

    async fn remove(&self, songs: Vec<String>) -> String {
        let count = songs.len();
        self.engine
            .start_songs(SongRun {
                run_id: None,
                kind: run_kind::REMOVE,
                label: words::remove_label(count),
                by: "admin".to_string(),
                set: None,
                songs,
                stamps: BTreeMap::new(),
                groups: false,
            })
            .await
            .expect("frozen")
    }

    async fn trashed(&self) -> Vec<TrashedSong> {
        self.read(|conn| ledger::trashed(conn, None, 10)).await
    }

    /// The song and undo-carry `id_merge` rows a run wrote: `(kind, old_id, new_id, target_seq)`.
    async fn merges(&self, origin: &str) -> Vec<(String, String, String, Option<i64>)> {
        let origin = origin.to_string();
        self.read(move |conn| {
            conn.prepare(
                "SELECT kind, old_id, new_id, target_seq FROM id_merge
                 WHERE origin = ?1 AND kind IN ('song', 'undo_carry') ORDER BY seq",
            )?
            .query_map([origin], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()
        })
        .await
    }
}

fn edit_of(songs: Vec<String>, album: &str, groups: bool) -> SongRun {
    SongRun {
        run_id: None,
        kind: run_kind::EDIT,
        label: words::change_label(songs.len()),
        by: "admin".to_string(),
        set: Some(json!({ "album": album })),
        songs,
        stamps: BTreeMap::new(),
        groups,
    }
}

/// Steps the engine until it has nothing to do; answers every step but the last.
async fn drain(engine: &RunEngine) -> Vec<Step> {
    let mut steps = Vec::new();
    loop {
        let step = engine.step().await;
        if step == Step::Idle {
            return steps;
        }
        assert_ne!(step, Step::NotNow, "the test library is always open");
        steps.push(step);
        assert!(steps.len() < 10_000, "the engine keeps stepping");
    }
}

#[tokio::test]
async fn a_small_run_finishes_between_files_of_a_big_one_and_big_runs_wait_in_order() {
    let rig = Rig::new(61).await;
    let big = rig.start(rig.ids(1..=60).await, "Beta", false).await;
    for _ in 0..5 {
        assert_eq!(rig.engine.step().await, Step::Worked);
    }
    let next_big = rig.start(rig.ids(1..=60).await, "Gamma", false).await;
    let small = rig.start(rig.ids(61..=61).await, "Beta", false).await;
    assert_eq!(rig.engine.step().await, Step::Worked, "the small run's one file");
    assert_eq!(rig.engine.step().await, Step::Ended(small.clone()));
    assert_eq!(
        rig.engine.view(&small).await.expect("view").state,
        run_state::DONE
    );
    assert_eq!(
        rig.engine.view(&big).await.expect("view").state,
        run_state::RUNNING
    );
    assert_eq!(
        (rig.album(5), rig.album(6), rig.album(61)),
        ("Beta".into(), "Alpha".into(), "Beta".into())
    );
    for _ in 0..10 {
        rig.engine.step().await;
    }
    assert_eq!(
        rig.engine.view(&next_big).await.expect("view").state,
        run_state::QUEUED
    );
    let steps = drain(&rig.engine).await;
    let ended = |run: &String| steps.iter().position(|step| *step == Step::Ended(run.clone()));
    assert!(
        ended(&big) < ended(&next_big),
        "big runs work in the order they started"
    );
    assert!((1..=60).all(|n| rig.album(n) == "Gamma"));
    assert_eq!(rig.engine.view(&big).await.expect("view").changed, 60);
    assert_eq!(rig.engine.view(&next_big).await.expect("view").changed, 60);
    rig.kit.close().await;
}

#[tokio::test]
async fn stop_leaves_the_files_not_reached_then_finish_writes_them_and_put_back_restores_all() {
    let rig = Rig::new(60).await;
    let run = rig.start(rig.ids(1..=60).await, "Beta", false).await;
    for _ in 0..20 {
        assert_eq!(rig.engine.step().await, Step::Worked);
    }
    assert_eq!(rig.engine.cancel(&run).await.expect("stops"), 40);
    assert_eq!(
        rig.engine.step().await,
        Step::Ended(run.clone()),
        "a stopped run leaves the queue"
    );
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!(
        (view.state.as_str(), view.changed, view.cancelled_count),
        (run_state::CANCELLED, 20, 40)
    );
    assert!(view.undoable);
    assert_eq!((rig.album(20), rig.album(21)), ("Beta".into(), "Alpha".into()));
    assert_eq!(
        rig.engine.cancel(&run).await.expect("answers"),
        40,
        "a run that ended answers its count"
    );
    rig.engine.finish(&run).await.expect("finishes");
    drain(&rig.engine).await;
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!(
        (view.state.as_str(), view.changed, view.cancelled_count),
        (run_state::DONE, 60, 0)
    );
    assert!((1..=60).all(|n| rig.album(n) == "Beta"));
    let undo = rig.engine.undo(&run, None, "admin").await.expect("puts back");
    drain(&rig.engine).await;
    assert!((1..=60).all(|n| rig.album(n) == "Alpha"));
    assert_eq!(rig.row_album(60).await, "Alpha", "the rows follow the files");
    assert_eq!(rig.engine.view(&undo).await.expect("view").changed, 60);
    assert!(
        !rig.engine.view(&run).await.expect("view").undoable,
        "a run is put back once"
    );
    let again = rig.engine.undo(&run, None, "admin").await.expect_err("refused");
    assert_eq!(
        (again.octo_code, again.message.as_str()),
        (octo_code::RUN_BUSY, words::ALREADY_PUT_BACK)
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn a_stopped_run_that_never_started_changes_nothing() {
    let rig = Rig::new(3).await;
    let run = rig.start(rig.ids(1..=3).await, "Beta", false).await;
    assert_eq!(rig.engine.cancel(&run).await.expect("stops"), 3);
    assert_eq!(drain(&rig.engine).await, vec![Step::Ended(run.clone())]);
    assert_eq!(rig.io.writes.load(Ordering::SeqCst), 0);
    assert!((1..=3).all(|n| rig.album(n) == "Alpha"));
    let unknown = rig.engine.cancel("no-such-run").await.expect_err("unknown");
    assert_eq!(unknown.octo_code, octo_code::RUN_NOT_FOUND);
    rig.kit.close().await;
}

#[tokio::test]
async fn a_stop_while_a_file_is_written_waits_for_it_and_its_batch_and_put_back_is_offered_at_once() {
    let rig = Rig::new(60).await;
    let run = rig.start(rig.ids(1..=60).await, "Beta", false).await;
    for _ in 0..10 {
        assert_eq!(rig.engine.step().await, Step::Worked);
    }
    let (entered, release) = (CancellationToken::new(), CancellationToken::new());
    rig.io.knobs.lock().hold = Some((entered.clone(), release.clone()));
    let stepping = tokio::spawn({
        let engine = Arc::clone(&rig.engine);
        async move { engine.step().await }
    });
    entered.cancelled().await;
    let stopping = tokio::spawn({
        let (engine, run) = (Arc::clone(&rig.engine), run.clone());
        async move { engine.cancel(&run).await }
    });
    // The Stop fired the run's stop; it now waits for the file being written.
    rig.engine.stop_token(&run).cancelled().await;
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!(
        view.state,
        run_state::RUNNING,
        "a run is not marked stopped while one of its files is written"
    );
    release.cancel();
    assert_eq!(stepping.await.expect("the step ends"), Step::Worked);
    assert_eq!(stopping.await.expect("the stop ends").expect("stops"), 49);
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!(
        (view.state.as_str(), view.changed, view.cancelled_count),
        (run_state::CANCELLED, 11, 49)
    );
    assert!(
        view.undoable,
        "Put back is offered at once for the 11 files written"
    );
    assert_eq!(
        rig.row_album(11).await,
        "Beta",
        "the run's held batch committed before the run was marked stopped"
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn a_stop_that_lands_before_a_file_is_written_leaves_it_unwritten() {
    let rig = Rig::new(2).await;
    let run = rig.start(rig.ids(1..=2).await, "Beta", false).await;
    // The run's stop fired, as a Stop's first act does, before the run's rows say so.
    rig.engine.stop_token(&run).cancel();
    assert_eq!(rig.engine.step().await, Step::Worked);
    assert_eq!(
        rig.io.writes.load(Ordering::SeqCst),
        0,
        "the picked file is not written"
    );
    assert_eq!(rig.item_states(&run).await[0], "cancelled");
    assert_eq!(rig.engine.cancel(&run).await.expect("stops"), 2);
    assert_eq!(drain(&rig.engine).await, vec![Step::Ended(run.clone())]);
    assert_eq!((rig.album(1), rig.album(2)), ("Alpha".into(), "Alpha".into()));
    rig.kit.close().await;
}

#[tokio::test]
async fn finish_and_keep_check_the_run_in_the_write_that_changes_it() {
    let mut rig = Rig::new(4).await;
    let run = interrupted(&mut rig).await;
    let now = rig.clock.now_ms();
    // A second Finish whose read came before the first one's write: its own write sees the run
    // queued again and refuses.
    let wanted = run.clone();
    let (first, second) = rig
        .kit
        .store
        .write_with(WriteOptions { durable: true }, move |ctx| {
            let first = finish_rows(ctx, &wanted, now)?;
            let second = finish_rows(ctx, &wanted, now)?;
            Ok((first, second))
        })
        .await
        .expect("writes");
    assert_eq!(first.expect("finishes"), (2, false));
    assert_eq!(second.expect_err("refused").octo_code, octo_code::RUN_BUSY);
    let wanted = run.clone();
    let kept = rig
        .kit
        .store
        .write_with(WriteOptions { durable: true }, move |ctx| {
            Ok(keep_rows(ctx, &wanted, now)?)
        })
        .await
        .expect("writes");
    assert_eq!(
        kept.expect_err("refused").octo_code,
        octo_code::RUN_BUSY,
        "a run queued again is not kept"
    );
    assert_eq!(
        rig.engine.view(&run).await.expect("view").state,
        run_state::QUEUED
    );
    assert_eq!(rig.item_states(&run).await, ["done", "done", "queued", "queued"]);
    rig.kit.close().await;
}

#[tokio::test]
async fn a_put_back_is_checked_again_in_the_write_that_freezes_it() {
    let rig = Rig::new(2).await;
    let run = rig.start(rig.ids(1..=2).await, "Beta", false).await;
    drain(&rig.engine).await;
    let pks = rig.item_keys(&run).await;
    let (wanted, all) = (run.clone(), pks.clone());
    assert!(
        rig.read(move |conn| undo_guard(conn, &wanted, true, &all))
            .await
            .is_none(),
        "nothing put back yet"
    );
    rig.engine.undo(&run, None, "admin").await.expect("puts back");
    let (wanted, all) = (run.clone(), pks.clone());
    let whole = rig
        .read(move |conn| undo_guard(conn, &wanted, true, &all))
        .await
        .expect("a second whole put back is refused");
    assert_eq!(whole.message, words::ALREADY_PUT_BACK);
    let (wanted, one) = (run.clone(), vec![pks[0]]);
    let named = rig
        .read(move |conn| undo_guard(conn, &wanted, false, &one))
        .await
        .expect("a file whose put back waits is refused");
    assert_eq!(named.message, words::NOTHING_TO_PUT_BACK);
    rig.kit.close().await;
}

#[tokio::test]
async fn put_back_leaves_a_song_changed_since_as_it_is_and_puts_it_back_when_named() {
    let rig = Rig::new(3).await;
    let run = rig.start(rig.ids(1..=3).await, "Beta", false).await;
    drain(&rig.engine).await;
    // Someone changes song 2 after the run.
    rig.kit.fs.put(&path(2), &body(2, "Delta"));
    let undo = rig.engine.undo(&run, None, "admin").await.expect("puts back");
    drain(&rig.engine).await;
    assert_eq!(
        [rig.album(1), rig.album(2), rig.album(3)],
        ["Alpha", "Delta", "Alpha"]
    );
    let view = rig.engine.view(&undo).await.expect("view");
    assert_eq!((view.changed, view.skipped_changed_since_count), (2, 1));
    assert_eq!(view.changed_since[0]["id"], json!(rig.id(2).await));
    assert_eq!(view.changed_since[0]["message"], json!(words::CHANGED_SINCE));
    // Song 2 holds the edit's value again; naming its item puts it back.
    rig.kit.fs.put(&path(2), &body(2, "Beta"));
    let item = rig.item_keys(&run).await[1];
    rig.engine
        .undo(&run, Some(vec![item]), "admin")
        .await
        .expect("puts back one");
    drain(&rig.engine).await;
    assert_eq!(rig.album(2), "Alpha");
    rig.kit.close().await;
}

/// A 4-song run as a stop left it, then a start-up over it: song 1 written and recorded, song
/// 2's file written with its item still `intent`, song 3's item `intent` with its file not
/// reached, song 4 queued. Answers the run.
async fn interrupted(rig: &mut Rig) -> String {
    let run = rig.start(rig.ids(1..=4).await, "Beta", false).await;
    assert_eq!(rig.engine.step().await, Step::Worked);
    let pks = rig.item_keys(&run).await;
    rig.kit.fs.put(&path(2), &body(2, "Beta"));
    let open = pks[1..3].to_vec();
    let (before, after) = (
        json!({"album": "Alpha"}).to_string(),
        json!({"album": "Beta"}).to_string(),
    );
    rig.kit
        .store
        .write_with(WriteOptions { durable: true }, move |ctx| {
            for pk in &open {
                ctx.execute(
                    "UPDATE edit_file SET state = 'intent', before = ?2, after = ?3 WHERE pk = ?1",
                    params![pk, before, after],
                )?;
            }
            Ok(())
        })
        .await
        .expect("the stop's state");
    rig.restart();
    rig.engine.recover_at_start().await;
    run
}

#[tokio::test]
async fn start_up_settles_mid_write_files_from_the_files_and_finish_writes_the_rest() {
    let mut rig = Rig::new(4).await;
    let run = interrupted(&mut rig).await;
    assert_eq!(
        rig.io.recovered.load(Ordering::SeqCst),
        1,
        "the tag funnel's own recovery ran first"
    );
    assert_eq!(rig.item_states(&run).await, ["done", "done", "queued", "queued"]);
    assert_eq!(
        rig.engine.view(&run).await.expect("view").state,
        run_state::INTERRUPTED
    );
    assert_eq!(
        rig.row_album(2).await,
        "Beta",
        "the written file's row took it under the run"
    );
    let pk = rig.item_keys(&run).await[1];
    let settled = rig
        .read(move |conn| ledger::item(conn, pk))
        .await
        .expect("an item");
    assert_eq!(settled.after_map().get("album"), Some(&json!("Beta")));
    assert_eq!(
        rig.engine.step().await,
        Step::Idle,
        "an interrupted run waits for Finish or Keep"
    );
    rig.engine.finish(&run).await.expect("finishes");
    drain(&rig.engine).await;
    assert!((1..=4).all(|n| rig.album(n) == "Beta"));
    assert_eq!(rig.engine.view(&run).await.expect("view").state, run_state::DONE);
    rig.kit.close().await;
}

#[tokio::test]
async fn keep_ends_an_interrupted_run_partial_and_put_back_includes_the_mid_write_file() {
    let mut rig = Rig::new(4).await;
    let run = interrupted(&mut rig).await;
    rig.engine.keep(&run).await.expect("keeps");
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!(
        (view.state.as_str(), view.changed, view.cancelled_count),
        (run_state::PARTIAL, 2, 2)
    );
    assert!(view.undoable);
    let undo = rig.engine.undo(&run, None, "admin").await.expect("puts back");
    drain(&rig.engine).await;
    assert!((1..=4).all(|n| rig.album(n) == "Alpha"));
    assert_eq!(
        rig.engine.view(&undo).await.expect("view").changed,
        2,
        "songs 1 and 2"
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn putting_back_named_files_of_an_interrupted_run_leaves_the_rest_for_finish() {
    let mut rig = Rig::new(4).await;
    let run = interrupted(&mut rig).await;
    let item = rig.item_keys(&run).await[0];
    rig.engine
        .undo(&run, Some(vec![item]), "admin")
        .await
        .expect("puts back one");
    drain(&rig.engine).await;
    assert_eq!(rig.album(1), "Alpha");
    assert_eq!(
        rig.engine.view(&run).await.expect("view").state,
        run_state::INTERRUPTED,
        "the files not reached still wait for Finish or Keep"
    );
    assert_eq!(rig.item_states(&run).await, ["done", "done", "queued", "queued"]);
    rig.engine.finish(&run).await.expect("finishes");
    drain(&rig.engine).await;
    assert_eq!((rig.album(3), rig.album(4)), ("Beta".into(), "Beta".into()));
    rig.kit.close().await;
}

#[tokio::test]
async fn a_recovery_record_survives_the_start_up_settle() {
    let mut rig = Rig::new(2).await;
    let run = rig.start(rig.ids(1..=2).await, "Beta", false).await;
    let pk = rig.item_keys(&run).await[0];
    // Song 1's write stopped mid-way and the tag funnel's recovery could not finish or put back
    // its file this start: the item's journal record is still open.
    let record = json!({ "run": run, "path": "/music/A/0001.flac" }).to_string();
    let (before, after, open) = (
        json!({"album": "Alpha"}).to_string(),
        json!({"album": "Beta"}).to_string(),
        record.clone(),
    );
    rig.kit
        .store
        .write_with(WriteOptions { durable: true }, move |ctx| {
            ctx.execute(
                "UPDATE edit_file SET state = 'intent', before = ?2, after = ?3, intent = ?4 WHERE pk = ?1",
                params![pk, before, after, open],
            )?;
            Ok(())
        })
        .await
        .expect("the stop's state");
    rig.restart();
    rig.engine.recover_at_start().await;
    let (state, intent): (String, Option<String>) = rig
        .read(move |conn| {
            conn.query_row("SELECT state, intent FROM edit_file WHERE pk = ?1", [pk], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
        })
        .await;
    assert_eq!(
        state, "intent",
        "the item waits for the recovery of a later start"
    );
    assert_eq!(
        intent,
        Some(record),
        "its journal record, and so its backups, are kept"
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn with_family_off_a_leftover_pool_intent_never_holds_up_the_runs_at_start() {
    let mut rig = Rig::new(2).await;
    let run = rig.start(rig.ids(1..=2).await, "Beta", false).await;
    rig.io.knobs.lock().boot_family_on = Some(false);
    rig.restart();
    rig.engine.recover_at_start().await;
    assert!(
        !rig.io.knobs.lock().pool_pass_asked,
        "the pass over both folders, which waits for the pool, never starts"
    );
    let steps = drain(&rig.engine).await;
    assert_eq!(
        steps.last(),
        Some(&Step::Ended(run.clone())),
        "the queued run works at once"
    );
    assert_eq!((rig.album(1), rig.album(2)), ("Beta".into(), "Beta".into()));
    rig.kit.close().await;
}

#[tokio::test]
async fn a_big_run_commits_its_files_fifty_at_a_time() {
    let rig = Rig::new(120).await;
    let run = rig.start(rig.ids(1..=120).await, "Beta", false).await;
    drain(&rig.engine).await;
    assert_eq!(*rig.io.batches.lock(), vec![50, 50, 20]);
    assert_eq!(
        rig.io.settled.lock().len(),
        120,
        "every written file's backup is let go"
    );
    assert_eq!(rig.row_album(120).await, "Beta");
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!((view.state.as_str(), view.changed), (run_state::DONE, 120));
    rig.kit.close().await;
}

#[tokio::test]
async fn a_big_run_commits_what_it_holds_after_a_quarter_second() {
    let rig = Rig::new(60).await;
    rig.start(rig.ids(1..=60).await, "Beta", false).await;
    for _ in 0..10 {
        assert_eq!(rig.engine.step().await, Step::Worked);
    }
    assert!(rig.io.batches.lock().is_empty());
    assert_eq!(rig.row_album(10).await, "Alpha", "held, not yet committed");
    rig.clock.advance(BATCH_MS);
    assert_eq!(rig.engine.step().await, Step::Flushed);
    assert_eq!(*rig.io.batches.lock(), vec![10]);
    assert_eq!(rig.row_album(10).await, "Beta");
    drain(&rig.engine).await;
    assert_eq!(*rig.io.batches.lock(), vec![10, 50]);
    rig.kit.close().await;
}

/// Song 1 is a Family pool song: its pool file and two members' copies, all on "Alpha".
async fn pooled(rig: &Rig, diverged: bool, pool_fails: bool) -> String {
    let id = rig.id(1).await;
    let alpha = values_of(&body(1, "Alpha"));
    {
        let mut knobs = rig.io.knobs.lock();
        knobs.groups.insert(
            id.clone(),
            Group {
                pool: PathBuf::from(POOL),
                copies: vec![PathBuf::from(ALICE), PathBuf::from(BOB)],
                links: Vec::new(),
            },
        );
        for file in [POOL, ALICE, BOB] {
            knobs.outside.insert(PathBuf::from(file), alpha.clone());
        }
        if diverged {
            knobs.diverged.insert(PathBuf::from(BOB));
        }
        if pool_fails {
            knobs.fail.insert(PathBuf::from(POOL));
        }
    }
    rig.start(vec![id], "Beta", true).await
}

#[tokio::test]
async fn a_pool_song_edits_the_pool_file_then_each_copy_and_leaves_a_changed_copy() {
    let rig = Rig::new(1).await;
    let run = pooled(&rig, true, false).await;
    let wanted = run.clone();
    let roles: Vec<String> = rig
        .read(move |conn| {
            conn.prepare("SELECT role FROM edit_file WHERE run = ?1 ORDER BY seq")?
                .query_map([wanted], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .await;
    assert_eq!(roles, ["pool", "member_copy", "member_copy"]);
    drain(&rig.engine).await;
    assert_eq!(
        [
            rig.io.album_at(POOL),
            rig.io.album_at(ALICE),
            rig.io.album_at(BOB)
        ],
        ["Beta", "Beta", "Alpha"]
    );
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!((view.changed, view.skipped_count), (2, 1));
    assert_eq!(view.skipped[0]["message"], json!(words::DIVERGED));
    rig.engine.undo(&run, None, "admin").await.expect("puts back");
    drain(&rig.engine).await;
    assert_eq!(
        [
            rig.io.album_at(POOL),
            rig.io.album_at(ALICE),
            rig.io.album_at(BOB)
        ],
        ["Alpha", "Alpha", "Alpha"]
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn a_failed_pool_file_leaves_every_copy_as_it_is() {
    let rig = Rig::new(1).await;
    let run = pooled(&rig, false, true).await;
    drain(&rig.engine).await;
    assert_eq!(
        rig.io.writes.load(Ordering::SeqCst),
        1,
        "only the pool file was tried"
    );
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!((view.changed, view.failed_count), (0, 3));
    assert_eq!(view.failed[1]["message"], json!(words::POOL_FAILED));
    assert_eq!(rig.io.album_at(ALICE), "Alpha");
    rig.kit.close().await;
}

#[tokio::test]
async fn a_pool_file_whose_write_fails_fails_its_copies_in_the_same_step_so_a_stop_never_counts_them() {
    let rig = Rig::new(1).await;
    let run = pooled(&rig, false, true).await;
    assert_eq!(rig.engine.step().await, Step::Worked);
    assert_eq!(
        rig.io.writes.load(Ordering::SeqCst),
        1,
        "the pool file's write was tried and refused"
    );
    assert_eq!(
        rig.item_states(&run).await,
        ["failed", "failed", "failed"],
        "the copies fail with their pool file, before the worker reaches them"
    );
    assert_eq!(
        rig.engine.cancel(&run).await.expect("stops"),
        0,
        "no copy is left for a Stop to count as stopped"
    );
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!((view.changed, view.failed_count, view.cancelled_count), (0, 3, 0));
    for copy in [1, 2] {
        assert_eq!(view.failed[copy]["message"], json!(words::POOL_FAILED));
    }
    drain(&rig.engine).await;
    assert_eq!(rig.io.writes.load(Ordering::SeqCst), 1, "no copy was written");
    assert_eq!([rig.io.album_at(ALICE), rig.io.album_at(BOB)], ["Alpha", "Alpha"]);
    rig.kit.close().await;
}

#[tokio::test]
async fn a_song_changed_since_it_was_listed_is_left_as_it_is() {
    let rig = Rig::new(3).await;
    let ids = rig.ids(1..=3).await;
    let wanted = ids.clone();
    let mut stamps: BTreeMap<String, String> = rig
        .read(move |conn| {
            let mut stamps = BTreeMap::new();
            for id in &wanted {
                let stamp = conn.query_row(
                    "SELECT generation, mtime_ns, size FROM song WHERE id = ?1",
                    [id],
                    |row| Ok(ledger::stamp_of(row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                stamps.insert(id.clone(), stamp);
            }
            Ok(stamps)
        })
        .await;
    // Song 1: the list showed an older row. Song 3: its file changed and no pass read it yet.
    stamps.insert(ids[0].clone(), ledger::stamp_of(0, 0, 0));
    rig.kit.fs.put(&path(3), &body(3, "Delta"));
    let mut start = edit_of(ids, "Beta", false);
    start.stamps = stamps;
    let run = rig.engine.start_songs(start).await.expect("frozen");
    drain(&rig.engine).await;
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!((view.changed, view.failed_count), (1, 2));
    assert!(
        view.failed
            .iter()
            .all(|entry| entry["message"] == json!(words::STAMP))
    );
    assert_eq!(
        [rig.album(1), rig.album(2), rig.album(3)],
        ["Alpha", "Beta", "Delta"]
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn a_read_only_library_ends_the_run_and_fails_the_rest_with_its_words() {
    let rig = Rig::new(5).await;
    rig.io.knobs.lock().read_only_after = Some(2);
    let run = rig.start(rig.ids(1..=5).await, "Beta", false).await;
    let steps = drain(&rig.engine).await;
    assert_eq!(steps.last(), Some(&Step::Ended(run.clone())));
    assert_eq!(
        rig.io.writes.load(Ordering::SeqCst),
        3,
        "no file is tried after the first read-only answer"
    );
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!(
        (view.state.as_str(), view.changed, view.failed_count),
        (run_state::DONE, 2, 3)
    );
    assert!(
        view.failed
            .iter()
            .all(|entry| entry["message"] == json!(words::READ_ONLY))
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn remove_moves_songs_to_the_trash_and_put_back_brings_them_home_with_their_ids() {
    let rig = Rig::new(2).await;
    let ids = rig.ids(1..=2).await;
    let run = rig.remove(ids.clone()).await;
    drain(&rig.engine).await;
    let trashed_at = text(&remove::trash_rel(&run, &LibPath::from_text(&path(1))));
    assert!(trashed_at.starts_with(&format!("{}/{run}/", remove::TRASH_DIR)));
    assert!(!rig.kit.fs.exists(&path(1)) && rig.kit.fs.exists(&trashed_at));
    let listed = rig.trashed().await;
    assert_eq!(
        listed.iter().map(|song| song.song_id.clone()).collect::<Vec<_>>(),
        ids
    );
    assert!(
        listed.windows(2).all(|pair| pair[0].pk < pair[1].pk),
        "pk ascending"
    );
    assert!(
        listed
            .iter()
            .all(|song| song.removed_at > 0 && song.removed_by == "admin" && song.run == run)
    );
    let after_first = rig.read({
        let first = listed[0].pk;
        move |conn| ledger::trashed(conn, Some(first), 10)
    });
    assert_eq!(after_first.await.len(), 1, "`after` is exclusive");
    let first = ids[0].clone();
    let kind: Option<String> = rig
        .read(move |conn| {
            conn.query_row("SELECT missing_kind FROM song WHERE id = ?1", [&first], |row| {
                row.get(0)
            })
        })
        .await;
    assert_eq!(kind.as_deref(), Some("trashed"));
    let undo = rig.engine.undo(&run, None, "admin").await.expect("puts back");
    drain(&rig.engine).await;
    assert!(rig.kit.fs.exists(&path(1)) && !rig.kit.fs.exists(&trashed_at));
    assert_eq!(
        rig.kit.id_at(&path(1)).await,
        Some(ids[0].clone()),
        "the song keeps its id"
    );
    assert!(rig.trashed().await.is_empty());
    assert_eq!(rig.engine.view(&undo).await.expect("view").changed, 2);
    rig.kit.close().await;
}

#[tokio::test]
async fn only_a_whole_put_back_hands_the_run_to_the_outside_put_back() {
    let rig = Rig::new(2).await;
    let ids = rig.ids(1..=2).await;
    let run = rig.start(ids, "Beta", false).await;
    drain(&rig.engine).await;
    let item = rig.item_keys(&run).await[0];
    rig.engine
        .undo(&run, Some(vec![item]), "admin")
        .await
        .expect("puts back one");
    drain(&rig.engine).await;
    assert!(
        rig.io.undone.lock().is_empty(),
        "a put back of named files leaves the rest of the run"
    );
    let second = rig.start(rig.ids(1..=2).await, "Gamma", false).await;
    drain(&rig.engine).await;
    rig.engine.undo(&second, None, "admin").await.expect("puts back");
    assert_eq!(
        *rig.io.undone.lock(),
        vec![(second.clone(), run_kind::EDIT.to_string())]
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn put_back_works_on_a_remove_run_finished_forty_days_ago() {
    let rig = Rig::new(2).await;
    let ids = rig.ids(1..=2).await;
    let run = rig.remove(ids.clone()).await;
    drain(&rig.engine).await;
    rig.clock.advance(40 * 24 * 60 * 60 * 1000);
    assert!(
        rig.engine.view(&run).await.expect("view").undoable,
        "the trash keeps the files, so age does not matter"
    );
    let undo = rig.engine.undo(&run, None, "admin").await.expect("puts back");
    drain(&rig.engine).await;
    assert!(rig.kit.fs.exists(&path(1)) && rig.kit.fs.exists(&path(2)));
    assert_eq!(
        rig.kit.id_at(&path(2)).await,
        Some(ids[1].clone()),
        "the song keeps its id"
    );
    let view = rig.engine.view(&undo).await.expect("view");
    assert_eq!((view.changed, view.failed_count, view.note.clone()), (2, 0, None));
    rig.kit.close().await;
}

#[tokio::test]
async fn a_partial_put_back_restores_what_is_left_and_counts_the_rest_in_one_line() {
    let rig = Rig::new(3).await;
    let ids = rig.ids(1..=3).await;
    let run = rig.remove(ids).await;
    drain(&rig.engine).await;
    for n in [2, 3] {
        rig.kit
            .fs
            .remove(&text(&remove::trash_rel(&run, &LibPath::from_text(&path(n)))));
    }
    let put_back = rig
        .engine
        .undo_counted(&run, None, "admin")
        .await
        .expect("puts back what is there");
    assert_eq!(
        put_back.words.as_deref(),
        Some("2 could not be put back because their saved copy is gone.")
    );
    drain(&rig.engine).await;
    assert!(
        rig.kit.fs.exists(&path(1)),
        "the song still in the trash comes home"
    );
    assert!(!rig.kit.fs.exists(&path(2)) && !rig.kit.fs.exists(&path(3)));
    let view = rig.engine.view(&put_back.run).await.expect("view");
    assert_eq!((view.changed, view.failed_count), (1, 2));
    assert!(
        view.failed
            .iter()
            .all(|entry| entry["message"] == json!(words::SAVED_GONE))
    );
    assert_eq!(
        view.note.as_deref(),
        Some("2 could not be put back because their saved copy is gone.")
    );
    assert_eq!(
        rig.io.writes.load(Ordering::SeqCst),
        3 + 1,
        "the gone items are never worked"
    );
    assert!(
        rig.trashed().await.is_empty(),
        "a song whose trashed file is gone leaves the Trash list"
    );
    assert_eq!(
        words::not_put_back(1),
        "1 could not be put back because its saved copy is gone."
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn a_put_back_with_every_saved_copy_gone_starts_nothing_and_says_so() {
    let rig = Rig::new(2).await;
    let ids = rig.ids(1..=2).await;
    let run = rig.remove(ids).await;
    drain(&rig.engine).await;
    for n in [1, 2] {
        rig.kit
            .fs
            .remove(&text(&remove::trash_rel(&run, &LibPath::from_text(&path(n)))));
    }
    let refused = rig
        .engine
        .undo_counted(&run, None, "admin")
        .await
        .expect_err("nothing to put back");
    assert_eq!((refused.code, refused.octo_code), (70, octo_code::SAVED_GONE));
    assert_eq!(
        refused.message,
        "The saved copy is gone, so this can't be undone."
    );
    assert!(
        rig.engine.view(&run).await.expect("view").undoable,
        "the run itself is left as it was"
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn a_put_back_whose_saved_copies_wait_says_why_at_once_and_queues_them() {
    let rig = Rig::new(4).await;
    let ids = rig.ids(1..=4).await;
    let run = rig.remove(ids).await;
    drain(&rig.engine).await;
    let trashed = |n: usize| text(&remove::trash_rel(&run, &LibPath::from_text(&path(n))));
    {
        let mut knobs = rig.io.knobs.lock();
        knobs.trash_waits.insert(trashed(2), Saved::WaitsForFamily);
        knobs.trash_waits.insert(trashed(3), Saved::WaitsForFamily);
        knobs.trash_waits.insert(trashed(4), Saved::WaitsForFolder);
    }
    // The answer comes back from the look alone, before the worker takes any item.
    let put_back = rig
        .engine
        .undo_counted(&run, None, "admin")
        .await
        .expect("puts back");
    assert_eq!(
        put_back.words.as_deref(),
        Some("2 wait for Family to be turned back on. 1 waits for its folder to be reachable again."),
        "the answer says at once why those songs wait"
    );
    let view = rig.engine.view(&put_back.run).await.expect("view");
    assert_eq!(view.failed_count, 0, "a song that waits is never failed as gone");
    drain(&rig.engine).await;
    assert!(
        (1..=4).all(|n| rig.kit.fs.exists(&path(n))),
        "every waiting song is queued and goes back"
    );
    assert_eq!(rig.engine.view(&put_back.run).await.expect("view").changed, 4);
    assert_eq!(
        words::waits_for_family(1),
        "1 waits for Family to be turned back on."
    );
    assert_eq!(
        words::waits_for_folder(2),
        "2 wait for their folder to be reachable again."
    );
    rig.kit.close().await;
}

/// Where song `n`'s file is, as the engine hands it to the file side.
fn abs(n: usize) -> PathBuf {
    Path::new(ROOT).join(path(n))
}

#[tokio::test]
async fn a_run_waiting_on_family_off_does_not_block_another_run_and_finishes_when_family_returns() {
    let rig = Rig::new(2).await;
    let (one, two) = (rig.id(1).await, rig.id(2).await);
    // Song 1 is in a member's library and Family is off: its root is closed.
    rig.io
        .knobs
        .lock()
        .closed
        .insert(abs(1), (Target::Pool, Waits::Family));
    let waiting = rig.start(vec![one], "Beta", false).await;
    let other = rig.start(vec![two], "Gamma", false).await;

    let steps = drain(&rig.engine).await;
    assert!(
        steps.contains(&Step::SetAside(waiting.clone())),
        "the waiting run is set aside"
    );
    assert!(
        steps.contains(&Step::Ended(other.clone())),
        "the run behind it works meanwhile"
    );
    assert_eq!(rig.album(2), "Gamma");
    assert_eq!(rig.album(1), "Alpha", "nothing of the waiting run is written");
    let view = rig.engine.view(&waiting).await.expect("view");
    assert_eq!(view.state, run_state::RUNNING);
    assert_eq!(
        view.waiting.as_deref(),
        Some("Waiting for Family to be turned back on.")
    );
    let active = rig
        .engine
        .list()
        .await
        .expect("list")
        .active
        .expect("the waiting run shows");
    assert_eq!(
        (active.run_id.as_str(), active.waiting.as_deref()),
        (waiting.as_str(), Some(words::WAITING_FAMILY))
    );
    // Nothing holds the worker's turn: a put back of the finished run is answered at once.
    rig.engine
        .undo(&other, None, "admin")
        .await
        .expect("a put back starts");

    // Family comes back: the gate opens the pool's folder and its watcher wakes the engine.
    rig.io.knobs.lock().closed.clear();
    rig.engine.wake_target(Target::Pool);
    drain(&rig.engine).await;
    assert_eq!(rig.album(1), "Beta");
    let view = rig.engine.view(&waiting).await.expect("view");
    assert_eq!(
        (view.state.as_str(), view.changed, view.waiting),
        (run_state::DONE, 1, None)
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn stopping_a_waiting_run_answers_at_once_and_offers_put_back_for_what_it_changed() {
    let rig = Rig::new(2).await;
    let ids = rig.ids(1..=2).await;
    // Song 2's disk is not reachable.
    rig.io
        .knobs
        .lock()
        .closed
        .insert(abs(2), (Target::MusicRoot, Waits::Folder));
    let run = rig.start(ids, "Beta", false).await;
    let steps = drain(&rig.engine).await;
    assert_eq!(steps.last(), Some(&Step::SetAside(run.clone())));
    assert_eq!(rig.album(1), "Beta", "the song whose folder is open is written");
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!(
        view.waiting.as_deref(),
        Some("Waiting for its folder to be reachable again.")
    );

    // Stop gets the worker's turn at once: the run waits without holding it.
    assert_eq!(
        rig.engine.cancel(&run).await.expect("stops"),
        1,
        "the waiting song is left unchanged"
    );
    assert_eq!(drain(&rig.engine).await, vec![Step::Ended(run.clone())]);
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!(
        (
            view.state.as_str(),
            view.changed,
            view.cancelled_count,
            view.waiting
        ),
        (run_state::CANCELLED, 1, 1, None)
    );
    assert!(view.undoable, "Put back is offered for the song the run changed");
    assert_eq!(
        rig.io.writes.load(Ordering::SeqCst),
        1,
        "the waiting song was never written"
    );
    rig.kit.close().await;
}

/// The gate calls that park on a closed root.
const PARKING: [&str; 2] = ["on_passes", "on_music_passes"];
/// The gate's own loop and wait, named only by the one try in `TRY_FILE`.
const GATE_LOOP: [&str; 2] = ["outer_loop", "Park"];
const TRY_FILE: &str = "src/services/manage/io.rs";
const MANAGE_DIRS: [&str; 2] = ["src/services/manage", "src/controllers/subsonic/manage"];

/// Where the comment or literal starting at `at` ends (one past its last char), or None when
/// code starts there. One left open runs to the end of the source.
fn literal_or_comment_end(chars: &[char], at: usize) -> Option<usize> {
    let is = |offset: usize, want: char| chars.get(at + offset) == Some(&want);
    let close = |from: usize, want: &[char]| {
        (from..chars.len())
            .find(|&i| chars[i..].starts_with(want))
            .map_or(chars.len(), |i| i + want.len())
    };
    if is(0, '/') && is(1, '/') {
        return Some(
            (at..chars.len())
                .find(|&i| chars[i] == '\n')
                .unwrap_or(chars.len()),
        );
    }
    if is(0, '/') && is(1, '*') {
        let (mut depth, mut i) = (0usize, at);
        while i < chars.len() {
            if chars[i..].starts_with(&['/', '*']) {
                depth += 1;
                i += 2;
            } else if chars[i..].starts_with(&['*', '/']) {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return Some(i);
                }
            } else {
                i += 1;
            }
        }
        return Some(chars.len());
    }
    if is(0, '"') {
        let mut i = at + 1;
        while i < chars.len() {
            match chars[i] {
                '\\' => i += 2,
                '"' => return Some(i + 1),
                _ => i += 1,
            }
        }
        return Some(chars.len());
    }
    if is(0, '\'') {
        if is(1, '\\') {
            return Some(close(at + 3, &['\'']));
        }
        if is(2, '\'') {
            return Some(at + 3);
        }
        return None;
    }
    if at > 0 && (chars[at - 1].is_alphanumeric() || chars[at - 1] == '_') {
        return None;
    }
    if is(0, 'r') || (is(0, 'b') && is(1, 'r')) {
        let start = if is(0, 'b') { at + 2 } else { at + 1 };
        let hashes = chars[start..].iter().take_while(|&&ch| ch == '#').count();
        if chars.get(start + hashes) == Some(&'"') {
            let mut want = vec!['"'];
            want.extend(std::iter::repeat_n('#', hashes));
            return Some(close(start + hashes + 1, &want));
        }
    }
    None
}

/// `source` with its comments (line, block, nested and doc) and its string and char literals
/// blanked to spaces, so only code is left to match. Line breaks stay.
fn code_only(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut at = 0;
    while at < chars.len() {
        match literal_or_comment_end(&chars, at) {
            Some(end) => {
                out.extend(
                    chars[at..end]
                        .iter()
                        .map(|&ch| if ch == '\n' { '\n' } else { ' ' }),
                );
                at = end;
            }
            None => {
                out.push(chars[at]);
                at += 1;
            }
        }
    }
    out
}

/// What in `files` (a path under the crate with `/` separators, and its source) parks on the gate
/// or runs the gate's own loop: one `path: name` line each. Names count as whole identifiers, so
/// an alias, a turbofish or a space before `(` still names them; comments and literals do not.
fn parking_calls(files: &[(String, String)]) -> Vec<String> {
    let mut found = Vec::new();
    for (path, source) in files {
        let code = code_only(source);
        for word in code.split(|ch: char| !(ch.is_alphanumeric() || ch == '_')) {
            if PARKING.contains(&word) || (GATE_LOOP.contains(&word) && path != TRY_FILE) {
                found.push(format!("{path}: {word}"));
            }
        }
    }
    found
}

/// Every `.rs` file under `MANAGE_DIRS`, as `parking_calls` reads them.
fn manage_sources() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut paths: Vec<PathBuf> = MANAGE_DIRS.iter().map(|dir| root.join(dir)).collect();
    let mut files = Vec::new();
    while let Some(path) = paths.pop() {
        if path.is_dir() {
            for entry in std::fs::read_dir(&path).expect("a manage folder reads") {
                paths.push(entry.expect("an entry").path());
            }
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let rel = path.strip_prefix(root).expect("under the crate");
        let rel: Vec<String> = rel
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect();
        files.push((
            rel.join("/"),
            std::fs::read_to_string(&path).expect("a source file reads"),
        ));
    }
    files
}

/// Every gate call under the manage folders is one try (`io::try_on_passes`): a call that parks
/// would hold the worker's turn, or a request, on a closed root. This file is scanned too; its
/// names sit in string literals, which the scan blanks.
#[test]
fn no_manage_code_parks_on_the_gate() {
    let files = manage_sources();
    assert!(
        files.iter().any(|(path, _)| path == TRY_FILE),
        "the scan reads io.rs"
    );
    assert!(
        files
            .iter()
            .any(|(path, _)| path.starts_with("src/controllers/subsonic/manage/")),
        "the scan reads the manage endpoints"
    );
    let parks = parking_calls(&files);
    assert!(parks.is_empty(), "manage code that parks on the gate: {parks:?}");
}

#[test]
fn the_parking_scan_sees_through_each_dodge() {
    let file = |path: &str, source: &str| (path.to_string(), source.to_string());
    let dodges = [
        file(
            "src/services/manage/alias.rs",
            "use crate::services::gate::tag_commit::on_passes as try_it;\n",
        ),
        file(
            "src/services/manage/turbofish.rs",
            "let x = tag_commit::on_music_passes::<(), _>(gate, &stop, work).await;\n",
        ),
        file(
            "src/services/manage/spaced.rs",
            "let x = on_passes (gate, targets, &stop, work).await;\n",
        ),
        file(
            "src/services/manage/own_loop.rs",
            "let out = gate.outer_loop(&mut unlocked, targets, &cancel, &mut state, step);\n",
        ),
        file(
            "src/controllers/subsonic/manage/own_park.rs",
            "Park::new((), wait.ticket).wait().await;\n",
        ),
        file(
            "src/services/manage/park_alias.rs",
            "use octo_gate_ticket::Park as Hold;\nHold::new((), ticket);\n",
        ),
        file(
            "src/services/manage/after_text.rs",
            "let url = \"http://a\"; on_passes(gate, targets, &stop, work).await;\n",
        ),
    ];
    for dodge in &dodges {
        assert!(
            !parking_calls(std::slice::from_ref(dodge)).is_empty(),
            "the scan misses {}",
            dodge.0
        );
    }
    let clean = [
        file(
            TRY_FILE,
            "let out = gate.outer_loop(&mut unlocked, targets, &cancel, &mut state, step);\nlet park = Park::new((), ticket);\n",
        ),
        file(
            "src/services/manage/clean.rs",
            "// on_passes(gate) was the old call\n/// [`on_music_passes`]\n/* outer_loop /* nested */ Park::new */\n\
             let words = \"on_passes(\"; let quote = '\"'; let raw = r#\"Park::new\"#;\n\
             io::try_on_passes(parts, targets, &stop, work).await;\n",
        ),
    ];
    assert_eq!(parking_calls(&clean), Vec::<String>::new());
}

#[tokio::test]
async fn emptying_the_trash_deletes_the_file_and_marks_it_purged() {
    let rig = Rig::new(1).await;
    let id = rig.id(1).await;
    let run = rig.remove(vec![id.clone()]).await;
    drain(&rig.engine).await;
    let trashed_at = text(&remove::trash_rel(&run, &LibPath::from_text(&path(1))));
    let pk = rig.trashed().await[0].pk;
    assert_eq!(rig.engine.purge(&[pk]).await.expect("purges"), 1);
    assert!(!rig.kit.fs.exists(&trashed_at));
    assert_eq!(*rig.io.purged.lock(), vec![id.clone()]);
    assert!(rig.trashed().await.is_empty());
    rig.engine.purge(&[pk]).await.expect("purges");
    assert_eq!(
        *rig.io.purged.lock(),
        vec![id],
        "a purged song is gone for good: no second delete"
    );
    let refused = rig
        .engine
        .undo(&run, None, "admin")
        .await
        .expect_err("nothing to put back");
    assert_eq!(refused.message, words::NOTHING_TO_PUT_BACK);
    rig.kit.close().await;
}

#[tokio::test]
async fn the_empty_count_is_every_requested_song_out_of_the_trash_however_often_it_runs() {
    let rig = Rig::new(3).await;
    let ids = rig.ids(1..=3).await;
    rig.remove(ids.clone()).await;
    drain(&rig.engine).await;
    let pks: Vec<i64> = rig.trashed().await.iter().map(|song| song.pk).collect();
    assert_eq!(pks.len(), 3);
    let request = [pks[0], pks[1], pks[0]];

    assert_eq!(
        rig.engine.purge(&request).await.expect("purges"),
        2,
        "each requested song once"
    );
    assert_eq!(
        rig.engine.purge(&request).await.expect("purges"),
        2,
        "the same request again: both are still out of the trash"
    );
    assert_eq!(rig.io.purged.lock().len(), 2, "nothing was deleted twice");
    assert_eq!(
        rig.trashed().await.iter().map(|song| song.pk).collect::<Vec<_>>(),
        vec![pks[2]]
    );
    assert_eq!(
        rig.engine.purge(&[999_999]).await.expect("purges"),
        0,
        "a number that names no song counts nothing"
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn a_staged_run_id_starts_once_and_only_for_its_admin() {
    let rig = Rig::new(1).await;
    let mut start = edit_of(vec![rig.id(1).await], "Beta", false);
    start.run_id = Some("stage-0001".to_string());
    assert_eq!(rig.engine.start_songs(start).await.expect("frozen"), "stage-0001");
    assert_eq!(
        rig.engine.existing("stage-0001", "admin").await.expect("reads"),
        Some("stage-0001".to_string())
    );
    let other = rig
        .engine
        .existing("stage-0001", "someone")
        .await
        .expect_err("refused");
    assert_eq!(other.octo_code, octo_code::STAGE_STARTED);
    assert_eq!(
        rig.engine.existing("stage-0002", "admin").await.expect("reads"),
        None
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn an_end_the_store_refused_is_recorded_before_any_other_file_is_written() {
    let rig = Rig::new(2).await;
    let run = rig.start(rig.ids(1..=2).await, "Beta", false).await;
    rig.kit
        .store
        .write(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER hold_end BEFORE UPDATE OF state ON edit_file WHEN NEW.state = 'done'
                 BEGIN SELECT RAISE(ABORT, 'the end is held'); END;",
            )?;
            Ok(())
        })
        .await
        .expect("the trigger");
    assert_eq!(rig.engine.step().await, Step::Worked);
    assert_eq!(rig.io.writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        rig.engine.step().await,
        Step::NotNow,
        "the end is recorded before anything else"
    );
    assert_eq!(
        rig.io.writes.load(Ordering::SeqCst),
        1,
        "no file is written meanwhile"
    );
    rig.kit
        .store
        .write(|tx| {
            tx.execute_batch("DROP TRIGGER hold_end;")?;
            Ok(())
        })
        .await
        .expect("the trigger goes");
    drain(&rig.engine).await;
    assert_eq!(
        rig.io.writes.load(Ordering::SeqCst),
        2,
        "each file is written once"
    );
    assert_eq!(rig.item_states(&run).await, ["done", "done"]);
    assert_eq!([rig.album(1), rig.album(2)], ["Beta", "Beta"]);
    rig.kit.close().await;
}

#[tokio::test]
async fn a_full_queue_refuses_another_change() {
    let rig = Rig::new(1).await;
    let id = rig.id(1).await;
    for _ in 0..QUEUE_LIMIT {
        rig.start(vec![id.clone()], "Beta", false).await;
    }
    let refused = rig
        .engine
        .start_songs(edit_of(vec![id], "Beta", false))
        .await
        .expect_err("refused");
    assert_eq!(
        (refused.octo_code, refused.message.as_str()),
        (octo_code::RUN_BUSY, words::QUEUE_FULL)
    );
    rig.kit.close().await;
}

#[test]
fn a_commit_error_becomes_the_words_a_person_reads() {
    let end = |error: CommitError, short: Option<MemShort>, stopped: bool| {
        commit_end(error, short, stopped, Value::Null, Value::Null, || None)
    };
    let read_only = std::io::Error::from_raw_os_error(30);
    assert!(matches!(
        end(CommitError::Io(read_only), None, false),
        Ok(FileOutcome::ReadOnly)
    ));
    assert!(matches!(
        end(CommitError::Playing, None, false),
        Ok(FileOutcome::Failed {
            kind: error_kind::PLAYING,
            ..
        })
    ));
    assert!(matches!(
        end(CommitError::OutsideLink, None, false),
        Ok(FileOutcome::Failed {
            kind: error_kind::OUTSIDE_LINK,
            ..
        })
    ));
    assert!(matches!(
        end(CommitError::NotSafe("busy".into()), None, true),
        Ok(FileOutcome::Cancelled)
    ));
    assert!(matches!(
        end(CommitError::Playing, Some(MemShort::Stopped), false),
        Ok(FileOutcome::Cancelled)
    ));
    assert_eq!(
        end(CommitError::Playing, Some(MemShort::NoRoom), false).ok(),
        Some(FileOutcome::failed(NOT_ENOUGH_MEMORY, error_kind::MEMORY))
    );
}

#[test]
fn a_file_saved_before_the_library_took_the_change_is_done() {
    let saved = || CommitError::SavedNotListed("the library's store is busy".into());
    let done = Some(FileOutcome::Done {
        changed: true,
        before: Some(json!({"album": "Alpha"})),
        after: Some(json!({"album": "Beta"})),
        message: Some(tag_commit::words::SAVED_NOT_LISTED.to_string()),
        trash: None,
    });
    let end = |short: Option<MemShort>, stopped: bool| {
        commit_end(
            saved(),
            short,
            stopped,
            json!({"album": "Alpha"}),
            json!({"album": "Beta"}),
            || None,
        )
        .ok()
    };
    assert_eq!(
        end(None, false),
        done,
        "the file holds the change, and the run keeps its values"
    );
    assert_eq!(
        end(Some(MemShort::NoRoom), true),
        done,
        "a stop or a memory refusal after the write does not undo it"
    );
    assert_eq!(
        commit_end(
            saved(),
            None,
            false,
            json!({"album": "Alpha"}),
            json!({"album": " Beta "}),
            || Some(json!({"album": "Beta"})),
        )
        .ok(),
        done,
        "the run keeps the value as the writer saved it, so a later Undo finds it unchanged"
    );
}

#[tokio::test]
async fn a_change_saved_before_the_library_took_it_keeps_its_values_and_puts_back() {
    let rig = Rig::new(1).await;
    rig.io.knobs.lock().saved_not_listed.insert(abs(1));
    let run = rig.start(rig.ids(1..=1).await, "Beta", false).await;
    drain(&rig.engine).await;
    assert_eq!(rig.item_states(&run).await, ["done"]);
    assert_eq!(rig.album(1), "Beta", "the file holds the change");
    let wanted = run.clone();
    let (before, after, message): (Option<String>, Option<String>, Option<String>) = rig
        .read(move |conn| {
            conn.query_row(
                "SELECT before, after, message FROM edit_file WHERE run = ?1",
                [wanted],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
        .await;
    let kept = |text: Option<String>| text.and_then(|t| serde_json::from_str::<Value>(&t).ok());
    assert_eq!(
        (kept(before), kept(after)),
        (Some(json!({"album": "Alpha"})), Some(json!({"album": "Beta"}))),
        "the run keeps the file's old and new values"
    );
    assert_eq!(message.as_deref(), Some(tag_commit::words::SAVED_NOT_LISTED));
    let undo = rig.engine.undo(&run, None, "admin").await.expect("puts back");
    drain(&rig.engine).await;
    assert_eq!(rig.item_states(&undo).await, ["done"]);
    assert_eq!(rig.album(1), "Alpha", "Undo puts the old value back");
    rig.kit.close().await;
}

#[test]
fn put_back_writes_only_what_the_edit_changed() {
    let object = |value: Value| value.as_object().cloned().expect("an object");
    let current: TagValues = [
        ("album".to_string(), json!("Beta")),
        ("title".to_string(), json!("")),
    ]
    .into_iter()
    .collect();
    let before = object(json!({"album": "Alpha", "title": null}));
    let after = object(json!({"album": "Beta", "title": ""}));
    assert_eq!(
        undo_set(&current, &before, &after),
        Some(object(json!({"album": "Alpha"})))
    );
    let changed: TagValues = [("album".to_string(), json!("Delta"))].into_iter().collect();
    assert_eq!(
        undo_set(&changed, &before, &after),
        None,
        "a value changed since is left"
    );
    assert!(same_value(&json!([]), &Value::Null));
    assert!(!same_value(&json!("a"), &json!("b")));
    assert_eq!(
        (words::songs(1), words::songs(12), words::songs(1_200)),
        ("1 song".into(), "12 songs".into(), "1,200 songs".into())
    );
}

#[test]
fn a_file_that_already_holds_the_old_values_has_nothing_to_put_back() {
    let object = |value: Value| value.as_object().cloned().expect("an object");
    let current: TagValues = [("album".to_string(), json!("Alpha"))].into_iter().collect();
    let job = Job::Undo {
        before: object(json!({"album": "Alpha"})),
        after: object(json!({"album": "Beta"})),
    };
    assert!(matches!(fields_for(&job, None, &current), Fields::Nothing));
}

#[tokio::test]
async fn a_put_back_whose_file_already_holds_the_old_values_is_done() {
    let rig = Rig::new(1).await;
    let run = rig.start(rig.ids(1..=1).await, "Beta", false).await;
    drain(&rig.engine).await;
    rig.kit.fs.put(&path(1), &body(1, "Alpha"));
    let undo = rig.engine.undo(&run, None, "admin").await.expect("puts back");
    drain(&rig.engine).await;
    let view = rig.engine.view(&undo).await.expect("view");
    assert_eq!(
        view.skipped_changed_since_count, 0,
        "the old values are not a change since"
    );
    assert_eq!(rig.item_states(&undo).await, ["done"]);
    assert_eq!(rig.album(1), "Alpha");
    rig.kit.close().await;
}

#[test]
fn a_put_back_writes_a_track_number_the_file_held_past_the_tables_top() {
    let object = |value: Value| value.as_object().cloned().expect("an object");
    let current: TagValues = [("track".to_string(), json!(5))].into_iter().collect();
    let job = Job::Undo {
        before: object(json!({"track": 1200})),
        after: object(json!({"track": 5})),
    };
    match fields_for(&job, None, &current) {
        Fields::Write(fields) => {
            assert_eq!(fields.len(), 1);
            assert_eq!(
                (fields[0].key, &fields[0].value),
                ("track", &SetValue::Number(1200))
            );
        }
        _ => panic!("a put back writes the track number the file held before"),
    }
    let edit = Job::Edit {
        set: json!({"track": 1200}),
    };
    assert!(
        matches!(fields_for(&edit, None, &current), Fields::Refused(_)),
        "an edit stays inside the table's top"
    );
}

#[test]
fn a_put_back_of_the_year_writes_the_whole_recording_date_the_file_held() {
    use std::io::Cursor;

    use octo_media::tags::TagFile;

    use super::io::{holds, to_value};
    use super::rules_sql::ListKind;
    use super::tag_write::{
        RECORDING_DATE, SetField, apply_set, before_of, parse_set, pick, read_dated, spare_extractor,
    };

    let fixture = |name: &str| {
        std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../octo-library/testdata/taglib")
                .join(name),
        )
        .expect("the fixture")
    };
    let write = |name: &str, bytes: Vec<u8>, fields: &[SetField]| {
        let mut cursor = Cursor::new(bytes);
        let mut file = TagFile::open_handle(Path::new(name), &mut cursor).expect("tags open");
        apply_set(&mut file, fields).expect("applies");
        file.save_to_handle(&mut cursor).expect("saves");
        cursor.into_inner()
    };
    let read = |name: &str, bytes: &[u8]| {
        read_dated(
            &*spare_extractor(),
            &mut Cursor::new(bytes.to_vec()),
            Path::new(name),
        )
        .expect("reads back")
    };
    let object = |value: Value| value.as_object().cloned().expect("an object");
    // eg.mp3's audio under an ID3v2.3 tag holding a title, with 1 KiB of padding.
    let mp3_v23 = {
        let bytes = fixture("eg.mp3");
        let size = bytes[6..10]
            .iter()
            .fold(0usize, |sum, byte| (sum << 7) | usize::from(*byte));
        let mut frames = b"TIT2\x00\x00\x00\x04\x00\x00\x00Old".to_vec();
        frames.resize(frames.len() + 1024, 0);
        let len = frames.len() as u32;
        let mut out = b"ID3\x03\x00\x00".to_vec();
        out.extend([21, 14, 7, 0].map(|shift| ((len >> shift) & 0x7f) as u8));
        out.extend_from_slice(&frames);
        out.extend_from_slice(&bytes[10 + size..]);
        out
    };
    for (name, bytes) in [
        ("a.flac", fixture("eg.flac")),
        ("a.mp3", fixture("eg.mp3")),
        ("a.mp3", mp3_v23),
        ("a.m4a", fixture("eg.m4a")),
        ("a.wav", fixture("eg.wav")),
    ] {
        let dated = write(
            name,
            bytes,
            &[SetField {
                key: "year",
                value: SetValue::Text(Some("1999-04-05".to_string())),
            }],
        );
        let (held, recorded) = read(name, &dated);
        assert_eq!(recorded, "1999-04-05", "{name}: the whole date is written");
        assert_eq!(held["year"], json!(1999), "{name}");

        let edit = parse_set(ListKind::Song, &json!({ "year": 2001 })).expect("valid");
        let before = object(to_value(&before_of(&held, &edit, &recorded)));
        assert_eq!(before[RECORDING_DATE], json!("1999-04-05"), "{name}");
        let edited = write(name, dated, &edit);
        let (now, recorded) = read(name, &edited);
        assert_eq!(
            (now["year"].clone(), recorded.as_str()),
            (json!(2001), "2001"),
            "{name}"
        );
        assert!(!holds(&now, &before), "{name}: the edit changed the year");

        let job = Job::Undo {
            before: before.clone(),
            after: object(to_value(&pick(&now, &edit))),
        };
        let Fields::Write(fields) = fields_for(&job, None, &now) else {
            panic!("{name}: a put back writes the year");
        };
        assert_eq!(
            fields[0].value,
            SetValue::Text(Some("1999-04-05".to_string())),
            "{name}"
        );
        let (back, recorded) = read(name, &write(name, edited, &fields));
        assert_eq!(
            recorded, "1999-04-05",
            "{name}: the put back keeps the month and day"
        );
        assert_eq!(back["year"], json!(1999), "{name}");
        assert!(
            holds(&back, &before),
            "{name}: the file holds its values before again"
        );
    }
    // A date that says no more than its year keeps no date of its own.
    let held: TagValues = [("year".to_string(), json!(1999))].into_iter().collect();
    let edit = parse_set(ListKind::Song, &json!({ "year": 2001 })).expect("valid");
    assert!(!before_of(&held, &edit, "1999").contains_key(RECORDING_DATE));
}

#[tokio::test]
async fn keeping_one_copy_carries_the_removed_songs_marks_onto_it_and_put_back_takes_them_off() {
    let rig = Rig::new(3).await;
    let ids = rig.ids(1..=3).await;
    let (kept, removed) = (ids[0].clone(), ids[1..].to_vec());
    let refused = rig
        .engine
        .start_remove("admin", None, ids.clone(), BTreeMap::new(), Some(kept.clone()))
        .await
        .expect_err("the kept copy can't go too");
    assert_eq!(refused.message, words::KEEP_IS_REMOVED);
    let gone = rig
        .engine
        .start_remove(
            "admin",
            None,
            removed.clone(),
            BTreeMap::new(),
            Some("so-nobody".to_string()),
        )
        .await
        .expect_err("the kept copy must be there");
    assert_eq!(gone.message, words::KEEP_NOT_FOUND);
    let run = rig
        .engine
        .start_remove(
            "admin",
            None,
            removed.clone(),
            BTreeMap::new(),
            Some(kept.clone()),
        )
        .await
        .expect("frozen");
    assert_eq!(
        rig.engine.view(&run).await.expect("view").label,
        words::keep_label(2)
    );
    drain(&rig.engine).await;
    let carried = rig.merges(&run).await;
    assert_eq!(
        carried,
        removed
            .iter()
            .map(|id| ("song".to_string(), id.clone(), kept.clone(), None))
            .collect::<Vec<_>>(),
        "one song merge per removed copy, onto the kept one"
    );
    assert_eq!(rig.io.carry_wakes.load(Ordering::SeqCst), 1);
    rig.engine
        .cancel(&run)
        .await
        .expect("a done run answers its count");
    assert_eq!(
        rig.merges(&run).await.len(),
        2,
        "settling again queues nothing twice"
    );
    assert_eq!(
        rig.io.carry_wakes.load(Ordering::SeqCst),
        1,
        "nothing new, no wake"
    );
    let seqs: Vec<i64> = rig
        .read({
            let run = run.clone();
            move |conn| {
                conn.prepare("SELECT seq FROM id_merge WHERE origin = ?1 AND kind = 'song' ORDER BY seq")?
                    .query_map([run], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            }
        })
        .await;
    let first_item = rig.item_keys(&run).await[0];
    let undo = rig
        .engine
        .undo(&run, Some(vec![first_item]), "admin")
        .await
        .expect("puts back one");
    drain(&rig.engine).await;
    assert_eq!(
        rig.merges(&undo).await,
        vec![(
            "undo_carry".to_string(),
            removed[0].clone(),
            kept.clone(),
            Some(seqs[0])
        )],
        "only the song put back takes its marks off"
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn joining_an_album_gives_each_song_the_lead_songs_album_tags() {
    let rig = Rig::new(3).await;
    rig.kit.fs.put(&path(1), &body(1, "Lead"));
    rig.kit.whole_pass().await;
    let ids = rig.ids(1..=3).await;
    let set = rig.engine.album_set_of(&ids[0]).await.expect("reads the lead");
    let mut keys: Vec<&str> = set
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut wanted = ALBUM_KEYS.to_vec();
    wanted.sort_unstable();
    assert_eq!(keys, wanted, "every album tag, a missing one as null");
    assert_eq!(set["album"], json!("Lead"));
    let none = rig
        .engine
        .start_join("admin", &ids[0], vec![ids[0].clone()])
        .await
        .expect_err("nothing moves");
    assert_eq!(none.message, words::NOTHING_CHOSEN);
    let run = rig
        .engine
        .start_join(
            "admin",
            &ids[0],
            vec![ids[1].clone(), ids[2].clone(), ids[1].clone()],
        )
        .await
        .expect("frozen");
    drain(&rig.engine).await;
    let view = rig.engine.view(&run).await.expect("view");
    assert_eq!(
        (view.kind.as_str(), view.total, view.changed),
        (run_kind::EDIT, 2, 2)
    );
    assert_eq!(
        (rig.album(2), rig.album(3)),
        ("Lead".to_string(), "Lead".to_string())
    );
    assert_eq!(rig.row_album(3).await, "Lead");
    rig.kit.close().await;
}

#[tokio::test]
async fn needs_attention_lists_interrupted_runs_with_their_counts() {
    let mut rig = Rig::new(4).await;
    let run = interrupted(&mut rig).await;
    let label = rig.engine.view(&run).await.expect("view").label;
    let listed = rig.read(ledger::interrupted).await;
    assert_eq!(listed.len(), 1);
    let entry = &listed[0];
    assert_eq!(
        (entry.run_id.as_str(), entry.label.as_str()),
        (run.as_str(), label.as_str())
    );
    assert_eq!(
        (entry.started_by.as_str(), entry.done, entry.total),
        ("admin", 2, 4)
    );
    assert!(entry.created_at > 0);
    rig.engine.keep(&run).await.expect("keeps");
    assert!(
        rig.read(ledger::interrupted).await.is_empty(),
        "a kept run leaves the list"
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn prune_if_due_drops_expired_runs_merge_pictures_and_empty_dirs_while_keeping_recent_and_active() {
    let rig = Rig::new(2).await;
    let data = tempfile::tempdir().expect("data tempdir");
    let day_ms: i64 = 24 * 60 * 60 * 1000;
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("unix epoch")
            .as_millis(),
    )
    .expect("now ms")
        + 95 * day_ms;
    let old_ms = now_ms - 91 * day_ms;
    let recent_ms = now_ms - 10 * day_ms;

    rig.kit
        .store
        .write_with(WriteOptions { durable: true }, move |ctx| {
            ctx.execute(
                "INSERT INTO edit_run (run, kind, state, label, started_by, total, created_at, finished_at)
                 VALUES ('expired-done', 'merge', 'done', 'Old merge', 'admin', 1, ?1, ?1)",
                [old_ms],
            )?;
            ctx.execute(
                "INSERT INTO edit_file (run, seq, role, state, changed, at)
                 VALUES ('expired-done', 0, 'song', 'done', 1, ?1)",
                [old_ms],
            )?;
            ctx.execute(
                "INSERT INTO edit_run (run, kind, state, label, started_by, total, created_at, finished_at)
                 VALUES ('recent-done', 'merge', 'done', 'Recent merge', 'admin', 1, ?1, ?1)",
                [recent_ms],
            )?;
            ctx.execute(
                "INSERT INTO edit_file (run, seq, role, state, changed, at)
                 VALUES ('recent-done', 0, 'song', 'done', 1, ?1)",
                [recent_ms],
            )?;
            ctx.execute(
                "INSERT INTO edit_run (run, kind, state, label, started_by, total, created_at)
                 VALUES ('active-queued', 'edit', 'queued', 'Active edit', 'admin', 1, ?1)",
                [old_ms],
            )?;
            Ok(())
        })
        .await
        .expect("seed edit runs");

    let expired_merge = crate::services::manage::artist_images::merge_dir(data.path(), "expired-done");
    std::fs::create_dir_all(&expired_merge).expect("expired merge dir");
    std::fs::write(expired_merge.join("record.json"), b"{}").expect("expired merge record");

    let expired_covers = crate::services::manage::art::covers_dir(data.path(), "expired-done");
    std::fs::create_dir_all(&expired_covers).expect("expired covers dir");
    std::fs::write(expired_covers.join("1.json"), b"[]").expect("expired cover file");

    let empty_orphan = data.path().join("edit-runs").join("empty-orphan");
    std::fs::create_dir_all(&empty_orphan).expect("empty orphan dir");

    let active_dir = data.path().join("edit-runs").join("active-queued");
    std::fs::create_dir_all(&active_dir).expect("active dir");

    let recent_backup_dir = data.path().join("edit-runs").join("recent-done");
    std::fs::create_dir_all(&recent_backup_dir).expect("recent dir");
    std::fs::write(recent_backup_dir.join("7.orig"), b"keep").expect("recent backup");

    let store = rig.kit.store.clone();
    let library: LibraryStore = Arc::new(move || Some(store.clone()));
    let clock = TestClock::new(now_ms);
    let engine = RunEngine::new(EngineParts {
        library,
        io: rig.io.clone(),
        clock: clock.clone(),
        data_dir: Some(data.path().to_path_buf()),
        lifetime: CancellationToken::new(),
    });

    assert_eq!(engine.prune_if_due().await, 1);

    let remaining_runs: Vec<String> = rig
        .kit
        .store
        .read(|conn| {
            let mut stmt = conn.prepare("SELECT run FROM edit_run ORDER BY run")?;
            stmt.query_map([], |r| r.get(0))?.collect()
        })
        .await
        .expect("query remaining runs");
    assert_eq!(remaining_runs, vec!["active-queued", "recent-done"]);

    let expired_files: i64 = rig
        .kit
        .store
        .read(|conn| {
            conn.query_row(
                "SELECT count(*) FROM edit_file WHERE run = 'expired-done'",
                [],
                |r| r.get(0),
            )
        })
        .await
        .expect("query expired files");
    assert_eq!(expired_files, 0);

    assert!(!expired_merge.exists());
    assert!(!data.path().join("edit-runs").join("expired-done").exists());
    assert!(!empty_orphan.exists());
    assert!(active_dir.is_dir());
    assert!(recent_backup_dir.join("7.orig").is_file());

    assert_eq!(
        engine.prune_if_due().await,
        0,
        "throttled within 24 hours"
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn cancel_interrupted_run_clears_stop_token_entry() {
    let mut rig = Rig::new(4).await;
    let run = interrupted(&mut rig).await;
    assert_eq!(
        rig.engine.view(&run).await.expect("view").state,
        run_state::INTERRUPTED
    );

    let unchanged = rig.engine.cancel(&run).await.expect("cancel interrupted run");
    assert_eq!(unchanged, 0);
    assert_eq!(
        rig.engine.view(&run).await.expect("view").state,
        run_state::INTERRUPTED
    );
    assert_eq!(
        rig.engine.stops_len(),
        0,
        "cancelling an interrupted run must not leak an entry in stops"
    );
    rig.kit.close().await;
}

#[tokio::test]
async fn cancel_ended_run_does_not_remove_replaced_stop_token() {
    let mut rig = Rig::new(4).await;
    let run = interrupted(&mut rig).await;

    let turn = rig.engine.turn.lock().await;
    let cancelling = tokio::spawn({
        let (engine, run) = (Arc::clone(&rig.engine), run.clone());
        async move { engine.cancel(&run).await }
    });

    while !rig
        .engine
        .stops
        .lock()
        .get(&run)
        .is_some_and(|tok| tok.is_cancelled())
    {
        tokio::task::yield_now().await;
    }

    let fresh = Arc::new(CancellationToken::new());
    rig.engine.stops.lock().insert(run.clone(), Arc::clone(&fresh));
    drop(turn);

    let unchanged = cancelling
        .await
        .expect("cancel task joined")
        .expect("cancel ended run");
    assert_eq!(unchanged, 0);
    assert_eq!(rig.engine.stops_len(), 1);
    let installed = rig
        .engine
        .stops
        .lock()
        .get(&run)
        .cloned()
        .expect("fresh token must stay installed");
    assert!(
        Arc::ptr_eq(&installed, &fresh),
        "cancel must not remove a fresh stop token installed for the same run id"
    );
    assert!(!fresh.is_cancelled());
    rig.kit.close().await;
}
