//! The release worker: checks each watched artist once a day (spread over the day, backing off
//! 1, 5 and 30 minutes when MusicBrainz is busy), reads ListenBrainz's fresh releases once a day,
//! moves every release request on, and applies download ends and Retry asks that callbacks queued
//! on its wake. It never drops a person's rows.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "release worker wake and pass counter; holds no gate lock"
)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::wanted::{EndNote, FailureNote, PersonAsks, Wanted, WantedError, next_day_start_ms};
use crate::services::own_library::state::WatchCell;
use crate::services::user_data::wanted_store as rows;

/// How long the worker waits for a wake before it looks again anyway.
pub const SAFETY_TICK: Duration = Duration::from_secs(300);
/// The most artists one pass checks.
pub const ARTISTS_PER_PASS: usize = 25;
pub const WORKER_NAME: &str = "Wanted releases";
/// How far into the UTC day the daily refresh runs.
const DAILY_AT_MS: i64 = 2 * 3_600_000;

/// Takes every failed download and not-found import song (Needs attention's list).
pub type FailureFeed = Arc<dyn Fn(Vec<FailureNote>) + Send + Sync>;

/// A Retry asked from Needs attention, run as `user`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryAsk {
    pub user: String,
    pub key: String,
}

/// Tells the worker there is work, and carries what sync callbacks hand it. A wake that comes while
/// the worker is busy is kept for its next wait.
pub struct ReleaseWake {
    notify: Notify,
    ends: Mutex<Vec<EndNote>>,
    retries: Mutex<Vec<RetryAsk>>,
    failures_dirty: AtomicBool,
    feed: OnceLock<FailureFeed>,
    /// Who has held "here" questions; every signed-in Subsonic call checks it.
    pub person_asks: PersonAsks,
    /// How many music folders Octo's scan account last saw in Navidrome, and when it was read
    /// (`wanted_live::music_folder_count`, shared by the worker and the album-heart check).
    pub folders: Mutex<Option<(Instant, usize)>>,
}

impl ReleaseWake {
    pub fn new() -> Arc<ReleaseWake> {
        Arc::new(ReleaseWake {
            notify: Notify::new(),
            ends: Mutex::new(Vec::new()),
            retries: Mutex::new(Vec::new()),
            failures_dirty: AtomicBool::new(false),
            feed: OnceLock::new(),
            person_asks: PersonAsks::default(),
            folders: Mutex::new(None),
        })
    }

    pub fn wake(&self) {
        self.notify.notify_one();
    }

    pub fn push_end(&self, note: EndNote) {
        self.ends.lock().push(note);
        self.wake();
    }

    pub fn ask_retry(&self, user: &str, key: &str) {
        self.retries.lock().push(RetryAsk {
            user: user.to_string(),
            key: key.to_string(),
        });
        self.wake();
    }

    pub fn mark_failures(&self) {
        self.failures_dirty.store(true, Ordering::SeqCst);
        self.wake();
    }

    /// Sets who hears the failure list (once); it hears the whole list at the next pass.
    pub fn set_failure_feed(&self, feed: FailureFeed) {
        let _ = self.feed.set(feed);
        self.mark_failures();
    }

    fn take_ends(&self) -> Vec<EndNote> {
        std::mem::take(&mut *self.ends.lock())
    }

    fn take_retries(&self) -> Vec<RetryAsk> {
        std::mem::take(&mut *self.retries.lock())
    }
}

pub struct ReleaseWorker {
    wanted: Arc<Wanted>,
    wake: Arc<ReleaseWake>,
    /// Passes finished since start.
    passes: WatchCell<u64>,
}

impl ReleaseWorker {
    pub fn new(wanted: Arc<Wanted>, wake: Arc<ReleaseWake>) -> Arc<ReleaseWorker> {
        Arc::new(ReleaseWorker {
            wanted,
            wake,
            passes: WatchCell::new(0),
        })
    }

    /// A pass at start, then one on every wake (and every [`SAFETY_TICK`]) until `stopping`.
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        while !stopping.is_cancelled() {
            self.pass().await;
            self.passes.modify(|count| *count += 1);
            let woken = self.wake.notify.notified();
            tokio::select! {
                _ = stopping.cancelled() => break,
                _ = woken => {}
                _ = tokio::time::sleep(SAFETY_TICK) => {}
            }
        }
        Ok(())
    }

    pub fn pass_count(&self) -> u64 {
        self.passes.get()
    }

    /// Waits until at least `at_least` passes have finished; answers the count.
    pub async fn wait_passes(&self, at_least: u64) -> u64 {
        let mut receiver = self.passes.subscribe();
        *receiver
            .wait_for(|count| *count >= at_least)
            .await
            .expect("the worker holds its sender")
    }

    /// One pass: queued ends and retries, due artist checks, the daily refresh (or the Family
    /// follow-up between days), then the failure list for Needs attention when it changed.
    pub async fn pass(&self) {
        if let Err(error) = self.wanted.begin_pass().await {
            warn!("Wanted could not read who has held questions: {error}");
        }
        let ends = self.wake.take_ends();
        let retries = self.wake.take_retries();
        if !ends.is_empty() || !retries.is_empty() {
            self.wake.failures_dirty.store(true, Ordering::SeqCst);
        }
        for note in ends {
            if let Err(error) = self.wanted.apply_end(note).await {
                warn!("Wanted could not note a finished download: {error}");
            }
        }
        for ask in retries {
            if let Err(error) = self.wanted.retry(&ask.user, std::slice::from_ref(&ask.key)).await {
                warn!("Wanted could not retry {}: {error}", ask.key);
            }
        }
        if let Err(error) = self.scheduled().await {
            warn!("Wanted's release check stopped early: {error}");
        }
        if self.wake.failures_dirty.swap(false, Ordering::SeqCst)
            && let Some(feed) = self.wake.feed.get()
        {
            match self.wanted.failure_notes().await {
                Ok(notes) => feed(notes),
                Err(error) => {
                    self.wake.failures_dirty.store(true, Ordering::SeqCst);
                    warn!("Wanted could not list failed downloads: {error}");
                }
            }
        }
    }

    async fn scheduled(&self) -> Result<(), WantedError> {
        let world = self.wanted.world();
        let now = world.now_ms();
        let store = world.store().await?;
        // No step drops a person's rows: a name Navidrome no longer lists keeps them until an
        // admin gives them to a current account (moveWanted); only Octo's own account removal
        // purges.
        let (due, daily_next) = store
            .read(move |conn| {
                Ok((
                    rows::checks_due(conn, now, ARTISTS_PER_PASS)?,
                    rows::meta(conn, "daily_next")?,
                ))
            })
            .await?;
        for (mbid, fails) in due {
            if let Err(error) = self.wanted.check_artist(&mbid, fails).await {
                warn!("Wanted could not check a watched artist: {error}");
            }
        }
        if daily_next.is_none_or(|at| now >= at) {
            if let Err(error) = self.wanted.fresh_pass().await {
                warn!("Wanted could not read ListenBrainz's fresh releases: {error}");
            }
            self.wanted.advance_all().await?;
            let next = next_day_start_ms(now) + DAILY_AT_MS;
            store
                .write(move |tx| Ok(rows::set_meta(tx, "daily_next", next)?))
                .await?;
        } else {
            self.wanted.advance_family().await?;
        }
        Ok(())
    }
}
