//! Per-target probe loop, sleeper seam, ticket release, and leftover folder cleanup.
//!
//! Each target (`MusicRoot`, `Pool`) runs at most one probe loop at a time. The loop owns the
//! waker half of every registered probe ticket for its target, runs exponential backoff from
//! `GateProbeStartMs` to `GateProbeCapMs`, responds immediately to filesystem watch events,
//! cleans queued leftover folders on a release edge without delaying ticket release, and exits
//! only while holding the target's state lock.

#[cfg(test)]
use std::future::Future;
use std::path::PathBuf;
#[cfg(test)]
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use octo_gate_ticket::TicketCell;
use tracing::warn;

use super::check::{CheckAnswer, GateCancel, LastAnswer, PlacementGate};
use super::gated_fs::{self, GatedFsError, Target};
use super::locks::{GateKey, LocksRef, Unlocked};

/// Async hook installed by tests to pause a probe loop at a deterministic boundary.
#[cfg(test)]
pub(in crate::services::gate) type AsyncHook =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Sync hook installed by tests to observe the exact moment before tickets release on an edge.
#[cfg(test)]
pub(in crate::services::gate) type EdgeHook = Arc<dyn Fn(Target) + Send + Sync>;

/// Sleeper seam used by each target's probe loop so tests drive backoff without wall-clock waits.
#[async_trait]
pub trait ProbeSleeper: Send + Sync {
    async fn sleep(&self, target: Target, duration: Duration);
}

/// Production probe sleeper backed by `tokio::time::sleep`.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealProbeSleeper;

#[async_trait]
impl ProbeSleeper for RealProbeSleeper {
    async fn sleep(&self, _target: Target, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

/// Releases a batch of ticket cells outside any gate lock, recording a violation on any double
/// release.
pub(in crate::services::gate) fn release_cells(
    gate: &PlacementGate,
    target: Target,
    cells: Vec<Arc<TicketCell>>,
) {
    for cell in cells {
        if !cell.release() {
            gate.record_violation(format!("probe ticket for {target} was released more than once"));
        }
    }
}

/// Runs the probe loop for `target` until no live tickets, held clocks, or queued leftover
/// folders remain (checked under the target's core lock), or until the app lifetime cancels.
pub(in crate::services::gate) async fn run_probe_loop(gate: Arc<PlacementGate>, target: Target) {
    #[expect(
        clippy::disallowed_methods,
        reason = "reviewed probe loop mint site; the probe loop is a gate-owned root task"
    )]
    let mut unlocked = Unlocked::new(gate.locks().clone(), GateKey::new());
    let app_token = gate.app_token().clone();
    let wake_loop = gate.target_wake_loop(target);
    let watch_notify = gate.target_watch_notify(target);

    loop {
        if app_token.is_cancelled() {
            let cells = gate.finish_probe_loop_shutdown(target);
            release_cells(&gate, target, cells);
            return;
        }

        let (edge_pending, edge_cells, has_leftovers, is_open) = gate.take_probe_edge_work(target);

        if edge_pending || !edge_cells.is_empty() {
            #[cfg(test)]
            gate.fire_before_release_hook(target);

            release_cells(&gate, target, edge_cells);
        }

        if has_leftovers && (edge_pending || is_open) {
            cleanup_leftovers(&gate, target, &mut unlocked).await;
        }

        if edge_pending {
            #[cfg(test)]
            gate.run_before_loop_end_hook().await;

            continue;
        }

        let sleep_dur = match gate.next_probe_step_or_exit(target) {
            ProbeStep::Exit => return,
            ProbeStep::ContinueNow => continue,
            ProbeStep::Sleep(dur) => dur,
        };

        let run_probe = {
            #[allow(
                clippy::disallowed_methods,
                reason = "gate probe loop internal wake and watch signals"
            )]
            let wake_fut = wake_loop.notified();
            #[allow(
                clippy::disallowed_methods,
                reason = "gate probe loop internal wake and watch signals"
            )]
            let watch_fut = watch_notify.notified();
            let sleep_fut = gate.sleeper().sleep(target, sleep_dur);

            tokio::select! {
                biased;
                () = app_token.cancelled() => {
                    let cells = gate.finish_probe_loop_shutdown(target);
                    release_cells(&gate, target, cells);
                    return;
                }
                () = watch_fut => true,
                () = sleep_fut => true,
                () = wake_fut => false,
            }
        };

        if run_probe {
            let _ = gate.check_now(&mut unlocked, target, &GateCancel::none()).await;
        }
    }
}

/// Decision computed under the target's core lock for the probe loop's next iteration.
pub(in crate::services::gate) enum ProbeStep {
    /// Nothing remains waiting (`tickets`, `held_clocks`, `leftovers` all empty) and `looping`
    /// has been cleared under the lock.
    Exit,
    /// An edge or immediate work arrived before sleeping; re-enter the loop body immediately.
    ContinueNow,
    /// Wait up to `Duration` (or until a watch event, wake, or shutdown) before probing again.
    Sleep(Duration),
}

/// Computes the next backoff sleep duration and advances the target's stored backoff state.
pub(in crate::services::gate) fn compute_probe_sleep(
    last_answer: &LastAnswer,
    backoff_ms: &mut u64,
    held_clocks: usize,
    start: Duration,
    cap: Duration,
) -> Duration {
    let start_ms = (start.as_millis() as u64).max(1);
    let cap_ms = (cap.as_millis() as u64).max(start_ms);

    match last_answer {
        LastAnswer::Wait { .. } | LastAnswer::Unknown => {
            let current = (*backoff_ms).clamp(start_ms, cap_ms);
            *backoff_ms = current.saturating_mul(2).min(cap_ms).max(start_ms);
            Duration::from_millis(current)
        }
        LastAnswer::Pass | LastAnswer::NoGuard => {
            let _ = held_clocks;
            Duration::from_millis(cap_ms)
        }
    }
}

/// Attempts to remove queued empty leftover folders for `target` without ever waiting on the
/// write gate or placement mutex, so a long library job or a placement on another root never
/// delays ticket release.
async fn cleanup_leftovers(gate: &Arc<PlacementGate>, target: Target, unlocked: &mut Unlocked) {
    let pass = match gate.check_now(unlocked, target, &GateCancel::none()).await {
        Ok(CheckAnswer::Pass(pass) | CheckAnswer::NoGuard(pass)) => pass,
        Ok(CheckAnswer::Wait(_)) | Err(_) => return,
    };

    let lref = LocksRef::from_unlocked(unlocked);
    let Some(share) = lref.try_write_share() else {
        return;
    };
    let Some(placing) = lref.try_placement_lock() else {
        drop(share);
        return;
    };

    let mut folders = gate.take_leftovers(target);
    // Deepest folders first so nested empty parents remove cleanly in one pass.
    folders.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| b.cmp(a))
    });

    let (requeue, unremovable) = match gated_fs::run_blocking(move || {
        let mut requeue: Vec<PathBuf> = Vec::new();
        let mut unremovable: Vec<(PathBuf, GatedFsError)> = Vec::new();
        let mut lost_disk = false;

        for folder in folders {
            if lost_disk {
                requeue.push(folder);
                continue;
            }
            match gated_fs::remove_dir(&pass, &folder) {
                Ok(()) => {}
                Err(GatedFsError::RootFile(err)) if err.is_not_empty() || err.is_not_found() => {
                    // Re-run placed into it, or already removed; drop from the list.
                }
                Err(GatedFsError::RootFile(err)) if err.is_lost_disk() => {
                    requeue.push(folder);
                    lost_disk = true;
                }
                Err(GatedFsError::Stale(_)) => {
                    requeue.push(folder);
                    lost_disk = true;
                }
                Err(err) => {
                    unremovable.push((folder, err));
                }
            }
        }
        Ok((requeue, unremovable))
    })
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            warn!(
                target = %target,
                error = %err,
                "leftover cleanup blocking task failed"
            );
            drop(placing);
            drop(share);
            return;
        }
    };

    for (folder, err) in unremovable {
        // Non-recoverable permissions or busy error: log and drop so the loop drains.
        warn!(
            folder = %folder.display(),
            error = %err,
            "dropping unremovable leftover folder from gate cleanup list"
        );
    }

    drop(placing);
    drop(share);

    if !requeue.is_empty() {
        gate.requeue_leftovers(target, requeue);
    }
}
