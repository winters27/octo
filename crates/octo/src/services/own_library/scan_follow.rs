//! Following Navidrome's scans in Navidrome mode: `getScanStatus` is read often while
//! a scan runs, seldom otherwise, and soon after Octo starts one; a sync runs when a scan ends
//! and on the quick timer, never while one runs; on `NeedsPass` a whole pass is asked and the
//! sync runs again when it ends.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "Navidrome scan follower wake and settings watch; holds no gate lock"
)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use octo_core::settings::OwnLibrarySettings;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::navidrome_walk::{NavidromeSync, SyncOutcome, SyncTrigger};
use super::state::ScanNoticeCell;
use super::timer::Timer;

/// How often the scan state is read, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FollowTimes {
    /// While no scan runs.
    pub idle_poll_ms: u64,
    /// While a scan runs.
    pub busy_poll_ms: u64,
    /// After Octo starts a scan, before the first read (Navidrome takes a moment to begin).
    pub settle_ms: u64,
}

impl Default for FollowTimes {
    fn default() -> FollowTimes {
        FollowTimes {
            idle_poll_ms: 60_000,
            busy_poll_ms: 2_000,
            settle_ms: 1_000,
        }
    }
}

/// What one sync came to, for the card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FollowStep {
    Adopted,
    NeedsPass,
    /// With the words a person should see, if any.
    Skipped(Option<String>),
    Failed(String),
}

/// Navidrome as the follow sees it.
#[async_trait]
pub trait NavidromeFollow: Send + Sync {
    /// Reads Navidrome's scan state into the scan notice.
    async fn poll(&self) -> Result<(), String>;
    async fn sync(&self, trigger: SyncTrigger) -> FollowStep;
}

/// The follow over the Navidrome sync.
pub struct SyncFollow(pub NavidromeSync);

#[async_trait]
impl NavidromeFollow for SyncFollow {
    async fn poll(&self) -> Result<(), String> {
        self.0
            .poll_scan()
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    async fn sync(&self, trigger: SyncTrigger) -> FollowStep {
        match self.0.sync(trigger).await {
            Ok(SyncOutcome::Adopted(_)) => FollowStep::Adopted,
            Ok(SyncOutcome::NeedsPass) => FollowStep::NeedsPass,
            Ok(SyncOutcome::Skipped(skip)) => FollowStep::Skipped(skip.line()),
            Err(error) => FollowStep::Failed(error.to_string()),
        }
    }
}

/// What the follow asks of the service.
#[async_trait]
pub trait FollowHooks: Send + Sync {
    /// Before a sync: whether adoption may run now (the root's placement is verified).
    async fn ready(&self) -> bool;
    /// After a sync: the readers follow what it stored.
    async fn synced(&self);
    /// The card's line about following Navidrome; `None` clears it.
    fn line(&self, line: Option<String>);
    fn request_whole(&self);
}

pub struct FollowDeps {
    pub follow: Arc<dyn NavidromeFollow>,
    pub hooks: Arc<dyn FollowHooks>,
    pub scan: ScanNoticeCell,
    /// Told whenever Octo starts a Navidrome scan.
    pub kick: Arc<Notify>,
    pub timer: Arc<dyn Timer>,
    pub times: FollowTimes,
    pub settings: watch::Receiver<OwnLibrarySettings>,
    /// Counts the whole passes that ended.
    pub wholes: watch::Receiver<u64>,
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn quick_after(settings: &watch::Receiver<OwnLibrarySettings>, now: Duration) -> Option<Duration> {
    settings.borrow().effective_quick_scan().map(|every| now + every)
}

async fn step(
    follow: &dyn NavidromeFollow,
    hooks: &dyn FollowHooks,
    wholes: &watch::Receiver<u64>,
    trigger: SyncTrigger,
    waiting: &mut Option<u64>,
) {
    if !hooks.ready().await {
        return;
    }
    match follow.sync(trigger).await {
        FollowStep::NeedsPass => {
            *waiting = Some(*wholes.borrow());
            hooks.request_whole();
            hooks.line(None);
        }
        FollowStep::Adopted => hooks.line(None),
        FollowStep::Skipped(line) => hooks.line(line),
        FollowStep::Failed(error) => hooks.line(Some(format!("Taking Navidrome's song ids failed: {error}"))),
    }
    hooks.synced().await;
}

/// The follow of one library, until `cancel`.
pub async fn run(deps: FollowDeps, cancel: CancellationToken) {
    let FollowDeps {
        follow,
        hooks,
        scan,
        kick,
        timer,
        times,
        settings,
        mut wholes,
    } = deps;
    let mut seen = scan.get();
    // The whole pass a `NeedsPass` waits for: one that ends after this count.
    let mut waiting: Option<u64> = None;
    let mut next_poll = timer.now();
    let mut next_quick = quick_after(&settings, timer.now());
    loop {
        let at = next_quick.map_or(next_poll, |quick| quick.min(next_poll));
        let sleep = timer.sleep_until(at);
        tokio::select! {
            () = cancel.cancelled() => return,
            () = kick.notified() => {
                next_poll = next_poll.min(timer.now() + ms(times.settle_ms));
                continue;
            }
            changed = wholes.changed() => {
                if changed.is_err() {
                    return;
                }
                let ended = *wholes.borrow_and_update();
                if waiting.is_some_and(|since| ended > since) {
                    waiting = None;
                    step(&*follow, &*hooks, &wholes, SyncTrigger::ScanEnded, &mut waiting).await;
                }
                continue;
            }
            () = sleep => {}
        }
        let now = timer.now();
        let quick_due = next_quick.is_some_and(|quick| quick <= now);
        match follow.poll().await {
            Ok(()) => {
                let notice = scan.get();
                let ended = !notice.scanning
                    && (seen.scanning || (notice.last_scan.is_some() && notice.last_scan != seen.last_scan));
                seen = notice.clone();
                if ended {
                    step(&*follow, &*hooks, &wholes, SyncTrigger::ScanEnded, &mut waiting).await;
                } else if quick_due && !notice.scanning {
                    step(&*follow, &*hooks, &wholes, SyncTrigger::Timer, &mut waiting).await;
                }
                next_poll = now
                    + ms(if notice.scanning {
                        times.busy_poll_ms
                    } else {
                        times.idle_poll_ms
                    });
            }
            Err(error) => {
                hooks.line(Some(format!("Octo cannot read Navidrome's scan state: {error}")));
                next_poll = now + ms(times.idle_poll_ms);
            }
        }
        if quick_due {
            next_quick = quick_after(&settings, now);
        }
    }
}

#[cfg(test)]
#[path = "scan_follow_tests.rs"]
mod tests;
