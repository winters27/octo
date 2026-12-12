//! The trash's retention sweep. Every server empties its trash by the retention setting, whatever
//! library actions, action playlists or Family are set to: the music folder's trash and the
//! members' folder's, two minutes after start and then hourly.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::future::BoxFuture;
use octo_core::settings::SettingsStore;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::{LibraryActionJournal, LibraryActionQuarantine, MissingRows, Swept};
use crate::services::gate::{
    Exit, GateCancel, GatedFsError, LoopOutcome, PlacementGate, Target, TargetSet, gated_fs,
};

/// How long after start the first sweep waits, so it never runs beside start-up's own disk work.
pub const START_DELAY: Duration = Duration::from_secs(2 * 60);

/// How often the sweep runs after the first.
pub const EVERY: Duration = Duration::from_secs(60 * 60);

/// A step run after each tick with the full path of every day folder the tick deleted, and the
/// worker's stop token.
pub type AfterSweep = Arc<dyn Fn(Vec<String>, CancellationToken) -> BoxFuture<'static, ()> + Send + Sync>;

/// Makes an [`AfterSweep`] from an async step.
pub fn after_sweep_step<F, Fut>(step: F) -> AfterSweep
where
    F: Fn(Vec<String>, CancellationToken) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    Arc::new(
        move |folders: Vec<String>, stop: CancellationToken| -> BoxFuture<'static, ()> {
            Box::pin(step(folders, stop))
        },
    )
}

/// The folders whose trash a tick sweeps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrashRoots {
    /// The music folder. Its trash's note index is filled again after each sweep.
    pub music: String,
    /// The members' folder, whether Family is on or off: its trash still expires once Family is
    /// turned off.
    pub members: Option<String>,
}

/// Where the trash roots are, read at each tick, so a moved music folder or members' folder is
/// followed without a restart.
pub type TrashRootsFn = Arc<dyn Fn() -> TrashRoots + Send + Sync>;

/// What one tick did over every root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Trashed files deleted, notes not counted.
    pub files: i32,
    /// The full path of each day folder deleted.
    pub folders: Vec<String>,
    /// What could not be read or swept, one line each, each also logged.
    pub failed: Vec<String>,
}

/// What the worker sweeps with.
pub struct QuarantineSweepParts {
    pub quarantine: Arc<LibraryActionQuarantine>,
    pub journal: Arc<LibraryActionJournal>,
    pub missing_rows: Arc<MissingRows>,
    pub settings: Arc<SettingsStore>,
    pub roots: TrashRootsFn,
    pub placement_gate: Arc<PlacementGate>,
}

/// Empties the trash by its retention setting. It is the only caller of the retention sweep, so
/// two sweeps never race on one day folder.
pub struct QuarantineSweepWorker {
    quarantine: Arc<LibraryActionQuarantine>,
    journal: Arc<LibraryActionJournal>,
    /// Removes the Navidrome rows of songs the sweep deleted for good.
    missing_rows: Arc<MissingRows>,
    settings: Arc<SettingsStore>,
    roots: TrashRootsFn,
    placement_gate: Arc<PlacementGate>,
    after_sweep: Option<AfterSweep>,
    start_delay: Duration,
    every: Duration,
    /// Held through one sweep, timed or Empty trash, so two never run on one day folder.
    sweeping: tokio::sync::Mutex<()>,
    #[cfg(test)]
    ticks: tokio::sync::watch::Sender<u32>,
    #[cfg(test)]
    hold: parking_lot::Mutex<Option<TickHold>>,
    #[cfg(test)]
    sweep_hold: parking_lot::Mutex<Option<TickHold>>,
}

impl QuarantineSweepWorker {
    pub fn new(parts: QuarantineSweepParts) -> Self {
        QuarantineSweepWorker {
            quarantine: parts.quarantine,
            journal: parts.journal,
            missing_rows: parts.missing_rows,
            settings: parts.settings,
            roots: parts.roots,
            placement_gate: parts.placement_gate,
            after_sweep: None,
            start_delay: START_DELAY,
            every: EVERY,
            sweeping: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            #[allow(
                clippy::disallowed_types,
                clippy::disallowed_methods,
                reason = "test harness hold points; the test body holds no gate guard at these waits"
            )]
            ticks: tokio::sync::watch::channel(0).0,
            #[cfg(test)]
            hold: parking_lot::Mutex::new(None),
            #[cfg(test)]
            sweep_hold: parking_lot::Mutex::new(None),
        }
    }

    /// Runs `step` after each tick with the day folders the tick deleted.
    pub fn with_after_sweep(mut self, step: AfterSweep) -> Self {
        self.after_sweep = Some(step);
        self
    }

    /// The wait before the first tick, and between ticks.
    pub fn with_timing(mut self, start_delay: Duration, every: Duration) -> Self {
        self.start_delay = start_delay;
        self.every = every;
        self
    }

    /// The worker loop: the first tick `start_delay` after start, then one every `every`, until
    /// the host stops. A stop during a tick lets that tick finish, then the loop returns.
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        let first = tokio::time::Instant::now() + self.start_delay;
        let mut timer = tokio::time::interval_at(first, self.every);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = timer.tick() => {}
                _ = stopping.cancelled() => return Ok(()),
            }
            self.tick(&stopping).await;
            if stopping.is_cancelled() {
                return Ok(());
            }
        }
    }

    /// One timed sweep: by the retention setting in Navidrome mode; nothing in Octo mode, where
    /// only Empty trash deletes.
    pub(crate) async fn tick(&self, stopping: &CancellationToken) -> TickReport {
        #[cfg(test)]
        {
            let hold = self.hold.lock().take();
            if let Some(hold) = hold {
                let _ = hold.reached.send(());
                let _ = hold.release.await;
            }
        }

        let report = if self.settings.startup_mode().is_octo() {
            TickReport::default()
        } else {
            self.sweep(Reach::ByAge, stopping).await
        };
        #[cfg(test)]
        self.ticks.send_modify(|ticks| *ticks += 1);
        report
    }

    /// Empty trash: every trashed file under every trash root deleted for good, whatever its age
    /// and whatever the mode, with the same steps after as a timed sweep. Waits for a sweep that
    /// is running.
    pub async fn empty_all(&self) -> TickReport {
        self.sweep(Reach::Everything, &CancellationToken::new()).await
    }

    /// One sweep of every trash root, on the blocking pool, by age with the retention read from
    /// the live settings or of everything. The music folder's note index is filled again after
    /// its sweep, the swept songs' Navidrome rows are forgotten, and the after-sweep step hears
    /// the deleted day folders.
    async fn sweep(&self, reach: Reach, stopping: &CancellationToken) -> TickReport {
        let _one = self.sweeping.lock().await;
        #[cfg(test)]
        {
            let hold = self.sweep_hold.lock().take();
            if let Some(hold) = hold {
                let _ = hold.reached.send(());
                let _ = hold.release.await;
            }
        }
        let roots = (self.roots)();
        let members = roots
            .members
            .filter(|members| !members.is_empty() && *members != roots.music);
        let mut sweeps = vec![(roots.music.clone(), true)];
        if let Some(members) = members {
            sweeps.push((members, false));
        }
        let days = self
            .settings
            .current()
            .library_actions
            .effective_quarantine_retention_days();

        let mut report = TickReport::default();
        let mut open_roots: Vec<String> = Vec::new();
        for (root, is_music) in sweeps.iter().cloned() {
            if root.is_empty() {
                continue;
            }
            let target = if is_music {
                Target::MusicRoot
            } else {
                self.placement_gate
                    .root_of(Path::new(&root))
                    .unwrap_or(Target::Pool)
            };
            let targets = TargetSet::single(target);
            let gate = Arc::clone(&self.placement_gate);
            let gate_inner = Arc::clone(&gate);
            let quarantine = Arc::clone(&self.quarantine);
            let at = root.clone();
            let cancel = GateCancel::none().with_run(stopping.clone());
            let outcome = gate
                .run_root(|mut unlocked| async move {
                    gate_inner
                        .outer_loop(
                            &mut unlocked,
                            targets,
                            &cancel,
                            &mut (),
                            |_locks, passes, ()| {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&quarantine);
                                let at = at.clone();
                                Box::pin(async move {
                                    let swept = gated_fs::run_blocking(move || {
                                        let swept = match reach {
                                            Reach::ByAge => {
                                                quarantine.sweep_gone_at_with_pass(&child, &at, Utc::now())?
                                            }
                                            Reach::Everything => quarantine.sweep_all_with_pass(&child, &at)?,
                                        };
                                        Ok::<_, GatedFsError>(swept)
                                    })
                                    .await
                                    .map_err(Exit::from)?;
                                    Ok(swept)
                                })
                            },
                        )
                        .await
                })
                .await;
            let swept = match outcome {
                LoopOutcome::Done(swept) => {
                    open_roots.push(root.clone());
                    swept
                }
                LoopOutcome::GateClosed(wait) => {
                    if !is_music && !self.settings.current().family.enabled {
                        debug!(
                            "Trash: skipped members folder {root} while gate is closed ({})",
                            wait.line
                        );
                        Swept::default()
                    } else {
                        Swept {
                            failed: vec![format!("could not sweep the trash of {root} ({})", wait.line)],
                            ..Swept::default()
                        }
                    }
                }
                LoopOutcome::JudgedError(err) => Swept {
                    failed: vec![format!("could not sweep the trash of {root} ({err})")],
                    ..Swept::default()
                },
                LoopOutcome::GateCancelled | LoopOutcome::TakenBack => Swept::default(),
            };
            for line in &swept.failed {
                warn!("Trash: {line}");
            }
            if !swept.folders.is_empty() {
                match reach {
                    Reach::ByAge => info!(
                        "Trash: cleared {} file(s) older than {days} days from {root}.",
                        swept.files
                    ),
                    Reach::Everything => {
                        info!("Trash: emptied {} file(s) from {root}.", swept.files);
                    }
                }
            }
            self.missing_rows.forget(swept.navidrome_ids).await;
            report.files += swept.files;
            report.folders.extend(swept.folders);
            report.failed.extend(swept.failed);
        }

        // Fill the note index ONCE across all distinct non-nested trash roots after sweeping them.
        let mut index_roots = vec![roots.music.clone()];
        if let Some((members, _)) = sweeps.get(1)
            && !super::navidrome_song_path_resolver::is_inside(
                &super::navidrome_song_path_resolver::get_full_path(members),
                &roots.music,
            )
            && super::navidrome_song_path_resolver::get_full_path(members)
                != super::navidrome_song_path_resolver::get_full_path(&roots.music)
        {
            index_roots.push(members.clone());
        }
        index_roots.retain(|root| open_roots.contains(root));
        if !index_roots.is_empty() {
            let quarantine = Arc::clone(&self.quarantine);
            let journal = Arc::clone(&self.journal);
            let _ = tokio::task::spawn_blocking(move || quarantine.fill_index_roots(&index_roots, &journal))
                .await;
        }

        let step = self.after_sweep.as_ref().filter(|_| !stopping.is_cancelled());
        if let Some(step) = step {
            step(report.folders.clone(), stopping.clone()).await;
        }
        report
    }
}

/// How far a sweep reaches: past the retention, or everything (Empty trash).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    ByAge,
    Everything,
}

/// A tick held at its start, for a test.
#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
pub(crate) struct HeldTick {
    /// Answers once the tick is held.
    pub(crate) reached: tokio::sync::oneshot::Receiver<()>,
    /// Lets the tick go on; dropping it does too.
    pub(crate) release: tokio::sync::oneshot::Sender<()>,
}

#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
struct TickHold {
    reached: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
impl QuarantineSweepWorker {
    /// How many ticks have finished.
    pub(crate) fn ticks(&self) -> tokio::sync::watch::Receiver<u32> {
        self.ticks.subscribe()
    }

    /// Holds the next tick at its start until the returned `release` is sent or dropped.
    pub(crate) fn hold_next_tick(&self) -> HeldTick {
        let (reached_tx, reached) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        *self.hold.lock() = Some(TickHold {
            reached: reached_tx,
            release: release_rx,
        });
        HeldTick { reached, release }
    }

    /// Holds the next sweep, timed or Empty trash, once it has the sweep lock, until the returned
    /// `release` is sent or dropped.
    pub(crate) fn hold_next_sweep(&self) -> HeldTick {
        let (reached_tx, reached) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        *self.sweep_hold.lock() = Some(TickHold {
            reached: reached_tx,
            release: release_rx,
        });
        HeldTick { reached, release }
    }

    /// Whether a sweep holds the sweep lock now.
    pub(crate) fn is_sweeping(&self) -> bool {
        self.sweeping.try_lock().is_err()
    }
}

#[cfg(test)]
#[path = "quarantine_sweep_worker_tests.rs"]
mod tests;
