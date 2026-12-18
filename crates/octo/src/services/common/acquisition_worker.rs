//! The acquisition worker, a worker of the supervisor.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use octo_core::fingerprint::heart_gate::AcquisitionOrigin;
use octo_core::notifications::notification_event::{NotificationEvent, NotificationEventType};
use octo_core::settings::SettingsStore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use super::acquisition_tracker::{AcquisitionTracker, key_of};
use super::gate_parked_store::SettleOrigin;
use super::shown_names;
use super::track_acquisition_queue::SettleMember;
use super::{
    AcquisitionPlace, AcquisitionRequest, BaseDownloadService, DownloadConcurrency, DownloadGateClosed,
    DownloadOptions, OperationCanceled, ParkResult, ParkStage, QueueCancelled, QueueGateClosed,
    QueueTakenBack, RunOwner, TrackAcquisitionQueue,
};
use crate::services::family::FamilyPlacement;
use crate::services::family::pool::PoolMoveOutcome;
use crate::services::gate::{GateCancel, PointOneOutcome, TargetSet, is_gate_cancelled};
use crate::services::i_download_service::IDownloadService;
use crate::services::library::ReplacementRejectedException;
use crate::services::notifications::NotificationService;
use crate::services::outside_music::until_saves;
use crate::services::soulseek::ExternalIdRegistry;

/// Drains [`TrackAcquisitionQueue`].
///
/// One dispatcher. Up to `DownloadConcurrency.current()` requests run at once, and that is 1
/// until slskd has proven it puts each download in its own folder: before job folders,
/// ResolveLocalPath matched a finished file by leaf name with a 64KB size tolerance across the
/// whole music directory, so two transfers could claim and move each other's files. The
/// existence check and the in-progress marker stay together under DownloadLock, and so does
/// placing the file.
pub struct AcquisitionWorker {
    queue: Arc<TrackAcquisitionQueue>,
    downloads: Arc<dyn IDownloadService>,
    /// Concrete download service when built over `BaseDownloadService`, giving direct access to
    /// point 1, owner-record lifecycle, and `download_song_internal`.
    base_download: Option<Arc<BaseDownloadService>>,
    id_registry: Arc<ExternalIdRegistry>,
    notifications: Arc<NotificationService>,

    /// Optional: without it the worker runs one request at a time, as it always did.
    concurrency: Option<Arc<DownloadConcurrency>>,

    /// The family pool: a finished download is linked for every member who asked, however
    /// late they joined. Without it, or with Family off, nothing changes.
    family: Option<Arc<dyn FamilyPlacement>>,

    /// Frees the heard-copy places the rounds of a finished download hold, by its key.
    end_rounds: Option<EndRounds>,

    /// Told where a settled download's file is and who has a copy of it, so a request several
    /// people joined ends for each of them.
    tracker: Option<Arc<AcquisitionTracker>>,

    /// Read when a failed download's push is made: it names who asked only while Show who asked
    /// is on.
    settings: Arc<SettingsStore>,
}

/// Frees the heard-copy places the open rounds of an acquisition hold, by the acquisition's key.
pub type EndRounds = Arc<dyn Fn(&str) + Send + Sync>;

impl AcquisitionWorker {
    pub fn new(
        queue: Arc<TrackAcquisitionQueue>,
        downloads: Arc<dyn IDownloadService>,
        id_registry: Arc<ExternalIdRegistry>,
        notifications: Arc<NotificationService>,
        concurrency: Option<Arc<DownloadConcurrency>>,
        settings: Arc<SettingsStore>,
    ) -> Self {
        AcquisitionWorker {
            queue,
            downloads,
            base_download: None,
            id_registry,
            notifications,
            concurrency,
            family: None,
            end_rounds: None,
            tracker: None,
            settings,
        }
    }

    /// Attaches the concrete [`BaseDownloadService`] so `run_one` runs point 1 before entering
    /// `download_song_internal` and manages parked record ownership directly.
    pub fn with_base_download(mut self, base: Arc<BaseDownloadService>) -> Self {
        self.base_download = Some(base);
        self
    }

    /// The same worker, telling `tracker` where each settled download's file is.
    pub fn with_tracker(mut self, tracker: Arc<AcquisitionTracker>) -> Self {
        self.tracker = Some(tracker);
        self
    }

    /// The same worker, settling members' downloads in the family pool.
    pub fn with_family(mut self, family: Arc<dyn FamilyPlacement>) -> Self {
        self.family = Some(family);
        self
    }

    /// The same worker, freeing each finished download's heard-copy places with `end_rounds`:
    /// a chain waiting in the queue for its next step never keeps one.
    pub fn with_end_rounds(mut self, end_rounds: EndRounds) -> Self {
        self.end_rounds = Some(end_rounds);
        self
    }

    /// The worker's loop, until `stopping`.
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        info!("Acquisition worker started");

        let mut running = JoinSet::new();
        while !stopping.is_cancelled() {
            while running.try_join_next().is_some() {}
            self.drain_released_settles(&mut running);
            // Read every time: the setting is live, and the width stays 1 until job folders are proven.
            let width = self.concurrency.as_ref().map_or(1, |c| c.current()).max(1) as usize;
            while running.len() >= width {
                running.join_next().await;
            }

            if !until_saves(&self.settings, &stopping, None).await {
                break;
            }
            let Some(request) = self.queue.dequeue(&stopping).await else {
                break;
            };
            self.drain_released_settles(&mut running);

            // Off the loop, so the next request can start while this one transfers.
            let worker = Arc::clone(&self);
            running.spawn(async move { worker.run_one(request).await });
        }
        while running.join_next().await.is_some() {}

        info!("Acquisition worker stopped");
        Ok(())
    }

    fn drain_released_settles(self: &Arc<Self>, running: &mut JoinSet<()>) {
        let Some(family) = self.family.as_ref() else {
            return;
        };
        let released = self.queue.take_released_settles();
        for settle in released {
            let family = Arc::clone(family);
            let tracker = self.tracker.clone();
            let queue = Arc::clone(&self.queue);
            let base = self.base_download.clone();
            running.spawn(async move {
                let members: Vec<String> = settle.members.iter().map(|m| m.person.clone()).collect();
                let key = key_of(&settle.provider, &settle.external_id);
                let outcome = if let Some(base) = base {
                    let spawner = base.gate_parts().spawner.clone();
                    let placed_path = settle.placed_path.clone();
                    let members_for_task = members.clone();
                    let key_for_task = key.clone();
                    let family_for_task = Arc::clone(&family);
                    spawner
                        .run_top(move |mut unlocked| async move {
                            family_for_task
                                .settle_unlocked(
                                    &mut unlocked,
                                    &GateCancel::none(),
                                    &placed_path,
                                    &members_for_task,
                                    false,
                                    Some(&key_for_task),
                                )
                                .await
                        })
                        .await
                } else {
                    PoolMoveOutcome::Done(
                        family
                            .settle(&settle.placed_path, &members, false, Some(&key))
                            .await,
                    )
                };
                match outcome {
                    PoolMoveOutcome::Done(settled) => {
                        if let Some(tracker) = &tracker {
                            let moved = Some(settled.as_str()).filter(|now| *now != settle.placed_path);
                            tracker
                                .settled(&settle.provider, &settle.external_id, moved)
                                .await;
                        }
                        drop(settle.heart_runs);
                    }
                    PoolMoveOutcome::GateClosed(wait) => {
                        let _ = queue
                            .park_settle(
                                settle.provider,
                                settle.external_id,
                                settle.placed_path,
                                settle.size,
                                settle.mtime_ns,
                                settle.targets,
                                wait.target,
                                settle.members,
                                settle.heart_runs,
                                wait.ticket,
                            )
                            .await;
                    }
                    PoolMoveOutcome::GateCancelled | PoolMoveOutcome::TakenBack => {
                        drop(settle.heart_runs);
                    }
                }
            });
        }
    }

    async fn run_one(&self, request: Arc<AcquisitionRequest>) {
        if request.is_cancelled() || request.is_dropped() {
            if let Some(end_rounds) = &self.end_rounds {
                end_rounds(&request.key());
            }
            self.queue.release(&request);
            request
                .completion
                .try_set_error(anyhow::Error::new(QueueCancelled));
            return;
        }
        let place = request.place();
        let token = request.cancel_token();
        let owner = RunOwner::from_request(&request);
        let song_id = format!("ext-{}-{}", request.provider, request.external_id);

        let attempt = if let Some(base) = self.base_download.as_ref() {
            let gate_parts = base.gate_parts().clone();
            let taken_back = request.taken_back_signal();
            let cancel = GateCancel::none()
                .with_run(token.clone())
                .with_taken_back(taken_back.clone());
            let targets = request.live_target_set();
            let options = DownloadOptions {
                trigger_album_download: request.trigger_album_download,
                force_permanent: request.force_permanent,
                source_override: request.source_override,
                requested_by: Some(request.requested_by()),
                upgrade_search: request.upgrade_search(),
                replacement: request.replacement.clone(),
                place,
                owner: Some(owner),
                taken_back: Some(taken_back),
                ..Default::default()
            };

            let gate = Arc::clone(&gate_parts.gate);
            let req = Arc::clone(&request);
            AssertUnwindSafe(gate_parts.gate.run_root(|mut unlocked| async move {
                let _ = base.local_library().await_loaded(&mut unlocked).await;
                base.release_owner_followers(&song_id, owner);

                let point_one = match gate.point_one(&mut unlocked, targets, &cancel).await {
                    PointOneOutcome::Pass(pass) => {
                        if let Some(tracker) = &self.tracker {
                            tracker.unpark_row(&req.provider, &req.external_id);
                        }
                        pass
                    }
                    PointOneOutcome::Closed(wait) => {
                        if let Some(parked_err) =
                            base.resolve_parked_record(&song_id, owner, targets, &options)
                        {
                            return Err(parked_err);
                        }
                        return Err(base.park_or_close_on_wait(wait, &song_id, owner, None));
                    }
                    PointOneOutcome::Cancelled => {
                        return Err(crate::services::gate::GateCancelled::new().into());
                    }
                    PointOneOutcome::TakenBack => {
                        base.end_parked_record(&song_id, owner);
                        return Err(QueueTakenBack.into());
                    }
                };

                base.download_song_internal(
                    &mut unlocked,
                    point_one,
                    &req.provider,
                    &req.external_id,
                    options,
                    &token,
                )
                .await
            }))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the acquisition panicked")))
        } else if place == AcquisitionPlace::default() {
            AssertUnwindSafe(self.downloads.execute_acquisition(
                &request.provider,
                &request.external_id,
                request.trigger_album_download,
                request.force_permanent,
                request.source_override,
                &token,
                Some(request.requested_by()),
                request.upgrade_search(),
                request.replacement.clone(),
            ))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the acquisition panicked")))
        } else {
            AssertUnwindSafe(self.downloads.execute_acquisition_to(
                &request.provider,
                &request.external_id,
                request.trigger_album_download,
                request.force_permanent,
                request.source_override,
                &token,
                Some(request.requested_by()),
                request.upgrade_search(),
                request.replacement.clone(),
                place,
            ))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the acquisition panicked")))
        };

        // Handle explicit admin cancel before gate-closed, shutdown, or post-download settlement so
        // completion waiters never deadlock and cancelled downloads never notify as failures.
        let cancelled = request.is_cancelled()
            || attempt.as_ref().err().is_some_and(|err| {
                err.downcast_ref::<QueueCancelled>().is_some()
                    || (request.cancel_token().is_cancelled()
                        && (err.downcast_ref::<OperationCanceled>().is_some() || is_gate_cancelled(err)))
            });
        if cancelled {
            info!(
                "Acquisition cancelled for {}:{}",
                request.provider, request.external_id
            );
            if let Some(end_rounds) = &self.end_rounds {
                end_rounds(&request.key());
            }
            self.queue.release(&request);
            request
                .completion
                .try_set_error(anyhow::Error::new(QueueCancelled));
            return;
        }

        // Handle gate-closed, shutdown, and take-back outcomes before touching end_rounds or
        // failure notifications.
        if let Err(err) = &attempt {
            if let Some(closed) = err.downcast_ref::<DownloadGateClosed>() {
                let ticket = closed.take_ticket();
                let on_drop = closed.take_on_drop_record();
                if let Some(ticket) = ticket {
                    let result = self
                        .queue
                        .park(
                            Arc::clone(&request),
                            ParkStage::Start,
                            closed.target,
                            closed.line.clone(),
                            ticket,
                            closed.is_follower,
                            closed.owns_parked_record,
                            on_drop,
                        )
                        .await;
                    match result {
                        ParkResult::Parked { .. } => {
                            // Parked requests keep their queue entry and tracker row and never
                            // send failure pushes.
                            if let Some(tracker) = &self.tracker {
                                let line = if closed.line.trim().is_empty() {
                                    format!("Waiting for the {}", closed.target.label())
                                } else {
                                    closed.line.clone()
                                };
                                tracker.park_row(&request.provider, &request.external_id, &line);
                            }
                            return;
                        }
                        ParkResult::TakenBack | ParkResult::PlayOnlyClosed => {
                            // `queue.park` already released the request and settled its completion.
                            if let Some(tracker) = &self.tracker {
                                tracker.unpark_row(&request.provider, &request.external_id);
                            }
                            if let Some(end_rounds) = &self.end_rounds {
                                end_rounds(&request.key());
                            }
                            return;
                        }
                    }
                }
                if let Some(cleanup) = on_drop {
                    cleanup();
                }
                if let Some(end_rounds) = &self.end_rounds {
                    end_rounds(&request.key());
                }
                self.queue.release(&request);
                request
                    .completion
                    .try_set_error(anyhow::Error::new(QueueGateClosed {
                        target: closed.target,
                        line: closed.line.clone(),
                    }));
                return;
            }
            if is_gate_cancelled(err) {
                if let Some(end_rounds) = &self.end_rounds {
                    end_rounds(&request.key());
                }
                self.queue.release(&request);
                return;
            }
            if err.downcast_ref::<QueueTakenBack>().is_some() {
                if let Some(end_rounds) = &self.end_rounds {
                    end_rounds(&request.key());
                }
                self.queue.release(&request);
                request
                    .completion
                    .try_set_error(anyhow::Error::new(QueueTakenBack));
                return;
            }
        }

        if let Some(end_rounds) = &self.end_rounds {
            end_rounds(&request.key());
        }

        // Hearts and plays that joined with a gate of their own count the file only when that
        // gate passed it.
        if attempt.is_ok() {
            request.settle_joiners();
        }

        // Members who joined while it ran get their link too, a file the shared library came to
        // want moves there, and a member who cannot see the shared library a file landed in
        // gets a pool copy of it.
        let attempt = match (attempt, &self.family) {
            (Ok(path), Some(family)) if request.replacement.is_none() => {
                let members = request.pool_members();
                if members.is_empty() && !request.wants_shared() {
                    Ok(path)
                } else {
                    let key = key_of(&request.provider, &request.external_id);
                    let outcome = if let Some(base) = self.base_download.as_ref() {
                        let spawner = base.gate_parts().spawner.clone();
                        let path_for_task = path.clone();
                        let members_for_task = members.clone();
                        let wants_shared = request.wants_shared();
                        let key_for_task = key.clone();
                        let family_for_task = Arc::clone(family);
                        spawner
                            .run_top(move |mut unlocked| async move {
                                family_for_task
                                    .settle_unlocked(
                                        &mut unlocked,
                                        &GateCancel::none(),
                                        &path_for_task,
                                        &members_for_task,
                                        wants_shared,
                                        Some(&key_for_task),
                                    )
                                    .await
                            })
                            .await
                    } else {
                        PoolMoveOutcome::Done(
                            family
                                .settle(&path, &members, request.wants_shared(), Some(&key))
                                .await,
                        )
                    };
                    match outcome {
                        PoolMoveOutcome::Done(settled) => {
                            if let Some(tracker) = &self.tracker {
                                let moved = Some(settled.as_str()).filter(|now| *now != path);
                                tracker
                                    .settled(&request.provider, &request.external_id, moved)
                                    .await;
                            }
                            Ok(settled)
                        }
                        PoolMoveOutcome::GateClosed(wait) => {
                            let (size, mtime_ns) = std::fs::metadata(&path)
                                .map(|meta| {
                                    let ns = meta
                                        .modified()
                                        .ok()
                                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                        .map_or(0, |d| d.as_nanos() as i64);
                                    (meta.len(), ns)
                                })
                                .unwrap_or((0, 0));
                            let settle_members: Vec<SettleMember> = members
                                .iter()
                                .map(|person| SettleMember {
                                    person: person.clone(),
                                    origin: SettleOrigin::Heart,
                                    pool_path: path.clone(),
                                })
                                .collect();
                            let _ = self
                                .queue
                                .park_settle(
                                    request.provider.clone(),
                                    request.external_id.clone(),
                                    path.clone(),
                                    size,
                                    mtime_ns,
                                    TargetSet::both(),
                                    wait.target,
                                    settle_members,
                                    Vec::new(),
                                    wait.ticket,
                                )
                                .await;
                            Ok(path)
                        }
                        PoolMoveOutcome::GateCancelled | PoolMoveOutcome::TakenBack => Ok(path),
                    }
                }
            }
            (attempt, _) => attempt,
        };

        match attempt {
            Ok(path) => {
                self.queue.release_landed(&request, Some(&path));
                request.completion.try_set_result(path.clone());
                info!(
                    "Acquisition finished for {}:{} -> {path}",
                    request.provider, request.external_id
                );
            }
            Err(e) => {
                if e.downcast_ref::<ReplacementRejectedException>().is_some() {
                    info!(
                        "Replacement for {}:{} refused: {e}",
                        request.provider, request.external_id
                    );
                } else if request.is_star || request.heart_joined() {
                    error!(error = ?e, "Acquisition failed for {}:{}", request.provider, request.external_id);
                } else {
                    warn!(
                        "Play acquisition failed for {}:{}: {e}",
                        request.provider, request.external_id
                    );
                }
                if request.notifies_on_failure() {
                    self.notify_failed(&request, &e);
                }
                self.queue.release(&request);
                request.completion.try_set_error(e);
            }
        }
        self.queue.release(&request);
    }

    /// Kept apart on purpose: a notification error must never disturb the bookkeeping around it
    /// (`notify` cannot fail). Metadata comes from the same routing pair the download path itself
    /// uses, so the names match what the user starred.
    fn notify_failed(&self, request: &AcquisitionRequest, error: &anyhow::Error) {
        if let Some(event) = self.failed_event(request, error) {
            self.notifications.notify(event);
        }
    }

    /// The push a failed request sends, or None when Mornye's check kept the song: its one push
    /// per stretch of failing says so, not a push per song. It names who asked only while Show
    /// who asked is on.
    fn failed_event(&self, request: &AcquisitionRequest, error: &anyhow::Error) -> Option<NotificationEvent> {
        if crate::services::spotiflac::mornye_waited(error).is_some() {
            return None;
        }
        // A heart's or a play's song is kept in the registry; any other id is read unsaved.
        let register = matches!(
            request.origin,
            Some(AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart | AcquisitionOrigin::Play)
        );
        let routing = self
            .id_registry
            .resolve_song(&request.external_id, register)
            .map(|shared| shared.snapshot());
        let askers = shown_names::shown(&self.settings.current(), &request.requested_by());
        Some(NotificationEvent {
            artist: routing.as_ref().and_then(|r| r.artist.clone()),
            title: routing.as_ref().and_then(|r| r.title.clone()),
            album: routing.as_ref().and_then(|r| r.album.clone()),
            detail: Some(error.to_string()),
            // A failed star is the one notification where knowing whose it was
            // matters most, since nothing else will tell them.
            requested_by: (!askers.is_empty()).then_some(askers),
            ..NotificationEvent::new(NotificationEventType::DownloadFailed)
        })
    }
}

#[cfg(test)]
#[path = "acquisition_worker_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "acquisition_worker_family_tests.rs"]
mod family_tests;
