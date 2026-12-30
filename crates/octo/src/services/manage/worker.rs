//! The one worker. Small runs (50 files or fewer) go first, file by file; one big run works at a
//! time between them and the other big runs wait in order. A big run's door commits wait in one
//! batch, committed with the items' `done` rows every 50 files or 250 ms.
//!
//! The worker never waits on a closed root. A file whose root is closed (Family off, a disk not
//! reachable) is set aside and the worker goes on; a run all of whose files left wait is set
//! aside too, after its open batch commits, and the next run works meanwhile. One watcher per
//! root waits on the gate's ticket and wakes the engine when the gate opens the root again.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use octo_library::LibPath;
use parking_lot::Mutex;
use rusqlite::Connection;
use tokio_util::sync::CancellationToken;

use super::claims::ClaimKey;
use super::edit_journal::EditJournal;
use super::io::{Also, FileOutcome, FileTask, Job, Place, Reopen, path_of};
use super::ledger::{self, ItemEnd, ItemRow, RunRow, error_kind, file_state, role, run_kind, run_state};
use super::pool_trash;
use super::remove;
use super::runs::{BATCH_FILES, BATCH_MS, ParkedItem, RunEngine, kind_of, words};
use crate::services::gate::gated_fs::Target;
use crate::services::own_library::id_moves::Origin;
use crate::services::own_library::report::BatchHold;

/// A big run's written files whose door commits wait for one commit.
pub(super) struct Pending {
    pub(super) run: String,
    pub(super) lib: i64,
    pub(super) hold: Arc<BatchHold>,
    pub(super) ends: Vec<(i64, ItemEnd)>,
    pub(super) started_ms: i64,
}

/// What one step did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do.
    Idle,
    /// One file's item ended (or was handed to the open batch).
    Worked,
    /// The open batch was committed.
    Flushed,
    /// A run ended or left the queue.
    Ended(String),
    /// Every file the run has left waits on a closed root: the run is set aside until the gate
    /// opens it, and other runs work meanwhile.
    SetAside(String),
    /// The library's store could not be read or written now; nothing changed.
    NotNow,
}

/// Where a file is and what is checked before it is written.
struct Checked {
    abs: PathBuf,
    place: Option<Place>,
    pool: Option<PathBuf>,
    expect: Option<(u64, i64)>,
    target: Target,
}

fn failed(message: &str, kind: &'static str) -> ItemEnd {
    ItemEnd::Failed {
        message: message.to_string(),
        error_kind: kind,
    }
}

/// Records the items' ends. A Rename that failed or was stopped can still need its copy's ids
/// for recovery.
pub(crate) fn close_items(conn: &Connection, ends: &[(i64, ItemEnd)], now_ms: i64) -> rusqlite::Result<()> {
    for (pk, end) in ends {
        ledger::finish_item(conn, *pk, end, now_ms)?;
        if matches!(end, ItemEnd::Done { .. }) {
            EditJournal::finish_in(conn, *pk)?;
        } else {
            // A rolled-back in-place write can still have a batch hold. Close it before
            // settle_one drops its backups, but leave an interrupted Rename to the funnel.
            conn.execute(
                "UPDATE edit_file SET intent = NULL WHERE pk = ?1 AND tier IS NOT 'rename'",
                [*pk],
            )?;
        }
    }
    Ok(())
}

/// A written file whose row did not take it now says so.
fn shortly(end: ItemEnd) -> ItemEnd {
    match end {
        ItemEnd::Done {
            changed,
            before,
            after,
            error_kind,
            trash_path,
            ..
        } => ItemEnd::Done {
            changed,
            before,
            after,
            message: Some(words::SHORTLY.to_string()),
            error_kind,
            trash_path,
        },
        other => other,
    }
}

/// Names the item being written while it lives; clears it when dropped, also when the step's
/// future is dropped mid-write.
struct Current<'a>(&'a Mutex<Option<i64>>);

impl<'a> Current<'a> {
    fn set(slot: &'a Mutex<Option<i64>>, pk: i64) -> Current<'a> {
        *slot.lock() = Some(pk);
        Current(slot)
    }
}

impl Drop for Current<'_> {
    fn drop(&mut self) {
        *self.0.lock() = None;
    }
}

impl RunEngine {
    /// The worker loop: steps until `stopping` fires, sleeping while there is nothing to do.
    /// What a batch holds is committed before it returns.
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) {
        loop {
            if stopping.is_cancelled() {
                break;
            }
            #[allow(
                clippy::disallowed_methods,
                reason = "the idle worker holds no pass while it waits for work; no root is crossed"
            )]
            let woken = self.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            match self.step().await {
                Step::Idle => {
                    self.prune_if_due().await;
                    tokio::select! {
                        () = &mut woken => {}
                        () = tokio::time::sleep(Duration::from_secs(3600)) => {}
                        () = stopping.cancelled() => break,
                    }
                }
                Step::NotNow => tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(1)) => {}
                    () = stopping.cancelled() => break,
                },
                _ => tokio::task::yield_now().await,
            }
        }
        {
            let _turn = self.turn.lock().await;
            self.flush().await;
        }
        self.lifetime.cancel();
    }

    /// One unit of work: a due batch commit, one file, or the end of a run.
    pub async fn step(&self) -> Step {
        let _turn = self.turn.lock().await;
        self.step_locked().await
    }

    async fn step_locked(&self) -> Step {
        if !self.record_unrecorded().await {
            return Step::NotNow;
        }
        if self.batch_due() {
            self.flush().await;
            return Step::Flushed;
        }
        let Some(run) = self.pick() else {
            if self.pending.lock().is_some() {
                self.flush().await;
                return Step::Flushed;
            }
            return Step::Idle;
        };
        let wanted = run.clone();
        let Ok(row) = self.read(move |conn| ledger::run(conn, &wanted)).await else {
            return Step::NotNow;
        };
        let Some(row) = row else {
            self.drop_run(&run);
            return Step::Ended(run);
        };
        if row.ended() {
            self.flush_run(&run).await;
            self.settle_kept(&run).await;
            self.drop_run(&run);
            self.changed();
            return Step::Ended(run);
        }
        if row.state == run_state::QUEUED {
            let (wanted, now) = (run.clone(), self.clock.now_ms());
            if self
                .write(move |conn| ledger::set_run_state(conn, &wanted, run_state::RUNNING, now))
                .await
                .is_err()
            {
                return Step::NotNow;
            }
            self.changed();
        }
        // Items set aside on a closed root are passed over (`next_queued_skipping`'s empty
        // `skip` is the plain read).
        let (wanted, skip) = (run.clone(), self.parked_items());
        let Ok(next) = self
            .read(move |conn| {
                let next = ledger::next_queued_skipping(conn, &wanted, &skip)?;
                let any_left = next.is_some() || ledger::next_queued(conn, &wanted)?.is_some();
                Ok((next, any_left))
            })
            .await
        else {
            return Step::NotNow;
        };
        match next {
            (Some(item), _) => self.work_one(&row, item).await,
            (None, false) => {
                self.flush_run(&run).await;
                self.end_run(&run).await;
                Step::Ended(run)
            }
            (None, true) => self.set_aside(&run).await,
        }
    }

    async fn record_unrecorded(&self) -> bool {
        let ends = self.unrecorded.lock().clone();
        if ends.is_empty() {
            return true;
        }
        let now = self.clock.now_ms();
        let recording = ends.clone();
        if let Err(error) = self.write(move |conn| close_items(conn, &recording, now)).await {
            tracing::warn!(
                "Octo could not record {} edit items yet: {}",
                ends.len(),
                error.message
            );
            return false;
        }
        self.unrecorded.lock().clear();
        self.changed();
        true
    }

    /// The pks of every item set aside now.
    fn parked_items(&self) -> Vec<i64> {
        self.parked.lock().items.keys().copied().collect()
    }

    /// Every file `run` has left waits on a closed root: its open batch commits, then the run is
    /// set aside on those roots and the worker picks the next run. A root the gate opened in the
    /// meantime left nothing of the run set aside, so the run is simply tried again.
    async fn set_aside(&self, run: &str) -> Step {
        self.flush_run(run).await;
        let set_aside = {
            let mut parked = self.parked.lock();
            let roots: HashSet<_> = parked
                .items
                .values()
                .filter(|item| item.run == run)
                .map(|item| item.target)
                .collect();
            let any = !roots.is_empty();
            if any {
                parked.runs.insert(run.to_string(), roots);
            }
            any
        };
        if !set_aside {
            return Step::Worked;
        }
        self.changed();
        Step::SetAside(run.to_string())
    }

    /// Sets item `pk` aside on its closed root. The first item set aside on a root starts that
    /// root's one watcher: it waits on the gate's ticket (or Octo stopping) on its own task, never
    /// under the worker's turn, then wakes the engine for the root. Without a ticket (tests) the
    /// engine is woken by [`RunEngine::wake_target`] directly.
    fn park_item(&self, pk: i64, parked: ParkedItem, ticket: Option<Reopen>) {
        let target = parked.target;
        let watch = {
            let mut set = self.parked.lock();
            set.items.insert(pk, parked);
            ticket.filter(|_| set.watching.insert(target))
        };
        self.changed();
        let Some(ticket) = watch else {
            return;
        };
        let (engine, lifetime) = (self.me.clone(), self.lifetime.clone());
        tokio::spawn(async move {
            tokio::select! {
                () = ticket.0.wait() => {}
                () = lifetime.cancelled() => return,
            }
            if let Some(engine) = engine.upgrade() {
                engine.wake_target(target);
            }
        });
    }

    /// Small runs first; then the big run working now, or the next big run. A run set aside on a
    /// closed root is passed over, each list keeping its order; while the big run working now is
    /// set aside, the next big run that is not works meanwhile.
    fn pick(&self) -> Option<String> {
        let parked = self.parked.lock();
        let ready = |run: &String| !parked.runs.contains_key(run);
        let mut queue = self.queue.lock();
        if let Some(run) = queue.small.iter().find(|run| ready(run)) {
            return Some(run.clone());
        }
        if queue.big_now.is_none() {
            queue.big_now = queue.big.pop_front();
        }
        if let Some(run) = queue.big_now.as_ref().filter(|run| ready(run)) {
            return Some(run.clone());
        }
        queue.big.iter().find(|run| ready(run)).cloned()
    }

    fn batch_due(&self) -> bool {
        let now = self.clock.now_ms();
        self.pending
            .lock()
            .as_ref()
            .is_some_and(|pending| now - pending.started_ms >= BATCH_MS)
    }

    /// Commits the open batch when it is `run`'s.
    pub(super) async fn flush_run(&self, run: &str) {
        let open = self
            .pending
            .lock()
            .as_ref()
            .is_some_and(|pending| pending.run == run);
        if open {
            self.flush().await;
        }
    }

    /// Commits the open batch: its door commits and its items' ends in one commit. When the
    /// door commit fails the files are still written, so the items end `done` with words that
    /// the library shows the change shortly (the next scan reads the files).
    pub(super) async fn flush(&self) {
        let Some(pending) = self.pending.lock().take() else {
            return;
        };
        let held = pending.hold.take();
        let pks: Vec<i64> = pending.ends.iter().map(|(pk, _)| *pk).collect();
        if pks.is_empty() && held.is_empty() {
            return;
        }
        let now = self.clock.now_ms();
        let ends = pending.ends.clone();
        let also: Also = Box::new(move |conn: &Connection| close_items(conn, &ends, now));
        let committed = self
            .io
            .commit_batch(pending.lib, held, Origin::run(&pending.run), also)
            .await;
        if let Err(error) = committed {
            tracing::warn!("Octo could not commit a batch of change {}: {error}", pending.run);
            let ends: Vec<(i64, ItemEnd)> = pending
                .ends
                .into_iter()
                .map(|(pk, end)| (pk, shortly(end)))
                .collect();
            let recording = ends.clone();
            if let Err(error) = self.write(move |conn| close_items(conn, &recording, now)).await {
                tracing::warn!(
                    "Octo could not record a batch of change {}: {}",
                    pending.run,
                    error.message
                );
                self.unrecorded.lock().extend(ends);
            }
        }
        self.io.settle(&pending.run, &pks).await;
        self.claims.release(&pks);
        self.changed();
    }

    fn hold_for(&self, run: &str, lib: i64) -> Arc<BatchHold> {
        let started_ms = self.clock.now_ms();
        let mut pending = self.pending.lock();
        let open = pending.get_or_insert_with(|| Pending {
            run: run.to_string(),
            lib,
            hold: BatchHold::new(),
            ends: Vec::new(),
            started_ms,
        });
        Arc::clone(&open.hold)
    }

    async fn work_one(&self, row: &RunRow, item: ItemRow) -> Step {
        let pk = item.pk;
        let job = match self.job_of(row, &item).await {
            Ok(job) => job,
            Err(end) => {
                self.end_item(pk, end).await;
                return Step::Worked;
            }
        };
        // A write of a file whose door commit waits in the batch commits the batch first, so the
        // row checks below read the row the earlier write left.
        if let Some((abs, _)) = self.place_of(&item)
            && let Some(holder) = self.claims.holder(&ClaimKey::of(target_of(&item), &abs))
            && holder != pk
        {
            self.flush().await;
        }
        let checked = match self.check_item(&item, &job).await {
            Ok(checked) => checked,
            Err(end) => {
                self.end_item(pk, end).await;
                return Step::Worked;
            }
        };
        let key = ClaimKey::of(checked.target, &checked.abs);
        if self.claims.holder(&key).is_some_and(|holder| holder != pk) {
            self.flush().await;
        }
        let batched = row.big && item.role == role::SONG && job.writes_tags();
        let lib = checked.place.as_ref().map_or(0, |place| place.lib);
        let batch = if batched {
            let other = self
                .pending
                .lock()
                .as_ref()
                .is_some_and(|pending| pending.run != row.run || pending.lib != lib);
            if other {
                self.flush().await;
            }
            Some(self.hold_for(&row.run, lib))
        } else {
            None
        };
        let task = FileTask {
            run: row.run.clone(),
            item: item.clone(),
            job,
            abs: checked.abs,
            place: checked.place,
            pool: checked.pool,
            expect: checked.expect,
            batch,
            stop: self.stop_token(&row.run),
        };
        let current = Current::set(&self.current, pk);
        // A Stop that came after this item was picked: the file is not written.
        let outcome = if task.stop.is_cancelled() {
            FileOutcome::Cancelled
        } else {
            self.io.work(task).await
        };
        drop(current);
        match outcome {
            FileOutcome::NotNow => Step::NotNow,
            FileOutcome::Waiting { target, why, ticket } => {
                // Set aside, not ended: the worker goes on, and the item is tried again once the
                // gate opens `target`.
                let parked = ParkedItem {
                    run: row.run.clone(),
                    target,
                    why,
                };
                self.park_item(pk, parked, ticket);
                Step::Worked
            }
            FileOutcome::ReadOnly => {
                // The first read-only answer ends the run: every file left fails with the words.
                self.flush().await;
                let (run, now) = (row.run.clone(), self.clock.now_ms());
                let end = failed(words::READ_ONLY, error_kind::READ_ONLY);
                let ended = self
                    .write(move |conn| {
                        ledger::finish_item(conn, pk, &end, now)?;
                        ledger::fail_remaining(conn, &run, words::READ_ONLY, error_kind::READ_ONLY, now)?;
                        ledger::set_run_state(conn, &run, run_state::DONE, now)
                    })
                    .await;
                if let Err(error) = ended {
                    tracing::warn!("Octo could not record change {}: {}", row.run, error.message);
                }
                self.drop_run(&row.run);
                self.changed();
                Step::Ended(row.run.clone())
            }
            outcome => {
                let Some(end) = outcome.end() else {
                    return Step::NotNow;
                };
                // Only a file the write changed has a door commit (and a journal record) to hold;
                // any other end is recorded now.
                let wrote = matches!(end, ItemEnd::Done { changed: true, .. });
                if batched && wrote {
                    let pushed = self.pending.lock().as_mut().map(|pending| {
                        pending.ends.push((pk, end.clone()));
                        pending.ends.len()
                    });
                    match pushed {
                        Some(count) => {
                            self.claims.take(key, pk);
                            if count >= BATCH_FILES {
                                self.flush().await;
                            }
                        }
                        None => {
                            self.end_item(pk, end).await;
                            self.io.settle_one(&row.run, pk).await;
                        }
                    }
                } else {
                    let pool_failed = item.role == role::POOL && matches!(end, ItemEnd::Failed { .. });
                    self.end_item(pk, end).await;
                    // A batched item that ends outside a batch commit lets its journal hold and
                    // its backups go now: no batch commit will.
                    if batched {
                        self.io.settle_one(&row.run, pk).await;
                    }
                    if pool_failed {
                        self.fail_copies(pk).await;
                    }
                }
                Step::Worked
            }
        }
    }

    /// The job of `item` in a run of `row`'s kind; an item that cannot run ends with its words.
    #[allow(
        clippy::result_large_err,
        reason = "the error is the item's own end, handed straight to the ledger"
    )]
    async fn job_of(&self, row: &RunRow, item: &ItemRow) -> Result<Job, ItemEnd> {
        let set = || {
            row.set_json
                .as_deref()
                .and_then(|text| serde_json::from_str(text).ok())
        };
        match row.kind.as_str() {
            run_kind::EDIT | run_kind::APP | run_kind::APP_JOIN => match set() {
                Some(set) => Ok(Job::Edit { set }),
                None => Err(failed(words::NOT_SUPPORTED, error_kind::NOT_SUPPORTED)),
            },
            run_kind::MERGE | run_kind::SPLIT | run_kind::MATCH => {
                let (Some(kind), Some(sets)) = (kind_of(&row.kind), self.plan_sets.get().cloned()) else {
                    return Err(failed(words::NOT_READY, error_kind::NOT_SUPPORTED));
                };
                Ok(Job::Plan {
                    kind,
                    plan: set().unwrap_or_default(),
                    sets,
                })
            }
            run_kind::REMOVE => Ok(Job::Remove),
            run_kind::UNDO => {
                let (Some(of), Some(target_run)) = (item.undo_of, row.target_run.clone()) else {
                    return Err(failed(words::NOT_SUPPORTED, error_kind::NOT_SUPPORTED));
                };
                let found = self
                    .read(move |conn| Ok((ledger::item(conn, of)?, ledger::run(conn, &target_run)?)))
                    .await;
                match found {
                    Ok((Some(target), Some(target_row))) if target_row.kind == run_kind::REMOVE => {
                        match target.trash_path {
                            Some(ref trash) => {
                                let pool = pool_trash::removed_of(&target.before_map());
                                Ok(Job::Restore {
                                    trash: LibPath::from_bytes(trash.clone()),
                                    pool,
                                })
                            }
                            None => Err(failed(words::NOT_IN_TRASH, error_kind::NOT_IN_TRASH)),
                        }
                    }
                    Ok((Some(target), Some(_))) => Ok(Job::Undo {
                        before: target.before_map(),
                        after: target.after_map(),
                    }),
                    Ok(_) => Err(failed(words::NOT_SUPPORTED, error_kind::NOT_SUPPORTED)),
                    Err(_) => Err(failed(words::NOT_READY, error_kind::WRITE)),
                }
            }
            _ => Err(failed(words::NOT_SUPPORTED, error_kind::NOT_SUPPORTED)),
        }
    }

    /// The row checks of a library song (missing, trashed, unreadable, changed since opened) and
    /// where each kind of item's file is.
    #[allow(
        clippy::result_large_err,
        reason = "the error is the item's own end, handed straight to the ledger"
    )]
    async fn check_item(&self, item: &ItemRow, job: &Job) -> Result<Checked, ItemEnd> {
        match item.role.as_str() {
            role::SONG => {
                let Some(sk) = item.sk else {
                    return Err(failed(words::MISSING, error_kind::MISSING));
                };
                let song = self
                    .read(move |conn| ledger::song_now(conn, sk))
                    .await
                    .map_err(|_| failed(words::NOT_READY, error_kind::WRITE))?
                    .ok_or_else(|| failed(words::MISSING, error_kind::MISSING))?;
                if !matches!(job, Job::Restore { .. }) {
                    if song.missing {
                        return Err(if song.missing_kind.as_deref() == Some("trashed") {
                            failed(words::TRASHED, error_kind::TRASHED)
                        } else {
                            failed(words::MISSING, error_kind::MISSING)
                        });
                    }
                    if song.read_error && job.writes_tags() {
                        return Err(failed(words::UNREADABLE, error_kind::UNREADABLE));
                    }
                    if item.stamp.as_ref().is_some_and(|stamp| *stamp != song.stamp()) {
                        return Err(failed(words::STAMP, error_kind::STALE));
                    }
                }
                let root = self
                    .io
                    .root_of(song.lib)
                    .ok_or_else(|| failed(words::NO_LIBRARY, error_kind::MISSING))?;
                let rel = LibPath::from_bytes(
                    song.rel_path
                        .clone()
                        .unwrap_or_else(|| song.last_rel_path.clone()),
                );
                let expect = matches!(job, Job::Edit { .. } | Job::Plan { .. })
                    .then(|| (u64::try_from(song.size).unwrap_or(0), song.mtime_ns));
                Ok(Checked {
                    abs: remove::abs_of(&root, &rel),
                    place: Some(Place {
                        lib: song.lib,
                        root,
                        rel,
                    }),
                    pool: None,
                    expect,
                    target: Target::MusicRoot,
                })
            }
            role::POOL => Ok(Checked {
                abs: path_of(item.rel_path.as_deref().unwrap_or_default()),
                place: None,
                pool: None,
                expect: None,
                target: Target::Pool,
            }),
            _ => {
                let pool = match item.group_item {
                    Some(group) => self
                        .read(move |conn| ledger::item(conn, group))
                        .await
                        .ok()
                        .flatten(),
                    None => None,
                };
                if pool.as_ref().is_some_and(|pool| pool.state == file_state::FAILED) {
                    return Err(failed(words::POOL_FAILED, error_kind::POOL_FAILED));
                }
                Ok(Checked {
                    abs: path_of(item.rel_path.as_deref().unwrap_or_default()),
                    place: None,
                    pool: pool.and_then(|pool| pool.rel_path).map(|bytes| path_of(&bytes)),
                    expect: None,
                    target: Target::MusicRoot,
                })
            }
        }
    }

    /// Where an item's file is, from what freeze recorded.
    pub(super) fn place_of(&self, item: &ItemRow) -> Option<(PathBuf, Option<Place>)> {
        let bytes = item.rel_path.clone()?;
        if item.role != role::SONG {
            return Some((path_of(&bytes), None));
        }
        let lib = item.lib?;
        let root = self.io.root_of(lib)?;
        let rel = LibPath::from_bytes(bytes);
        Some((remove::abs_of(&root, &rel), Some(Place { lib, root, rel })))
    }

    /// Records how item `pk` ended, leaving an interrupted Rename for recovery.
    pub(super) async fn end_item(&self, pk: i64, end: ItemEnd) {
        let now = self.clock.now_ms();
        let ends = vec![(pk, end)];
        let recording = ends.clone();
        let ended = self.write(move |conn| close_items(conn, &recording, now)).await;
        if let Err(error) = ended {
            tracing::warn!("Octo could not record edit item {pk}: {}", error.message);
            self.unrecorded.lock().extend(ends);
        }
    }

    async fn fail_copies(&self, pool_pk: i64) {
        let now = self.clock.now_ms();
        let failed = self
            .write(move |conn| ledger::fail_copies(conn, pool_pk, words::POOL_FAILED, now))
            .await;
        if let Err(error) = failed {
            tracing::warn!(
                "Octo could not record the copies of edit item {pool_pk}: {}",
                error.message
            );
        }
    }

    async fn end_run(&self, run: &str) {
        let (wanted, now) = (run.to_string(), self.clock.now_ms());
        let ended = self
            .write(move |conn| {
                let counts = ledger::counts(conn, &wanted)?;
                let state = if counts.open == 0 {
                    run_state::DONE
                } else {
                    run_state::INTERRUPTED
                };
                ledger::set_run_state(conn, &wanted, state, now)?;
                remove::keep_marks::settle(conn, &wanted, now)
            })
            .await;
        match ended {
            Ok(queued) if queued > 0 => self.io.wake_carry(),
            Ok(_) => {}
            Err(error) => tracing::warn!("Octo could not end change {run}: {}", error.message),
        }
        self.drop_run(run);
        self.changed();
    }

    /// A run that stopped or was kept as it is: what it moved so far owes the kept copy too.
    pub(super) async fn settle_kept(&self, run: &str) {
        let (wanted, now) = (run.to_string(), self.clock.now_ms());
        match self
            .write(move |conn| remove::keep_marks::settle(conn, &wanted, now))
            .await
        {
            Ok(queued) if queued > 0 => self.io.wake_carry(),
            Ok(_) => {}
            Err(error) => tracing::warn!(
                "Octo could not carry the marks of change {run}: {}",
                error.message
            ),
        }
    }
}

fn target_of(item: &ItemRow) -> Target {
    if item.role == role::POOL {
        Target::Pool
    } else {
        Target::MusicRoot
    }
}
