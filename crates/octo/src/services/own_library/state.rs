//! The library's state for everyone who waits on it, on watch channels so no change is missed.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "own-library state watch broadcast; holds no gate lock"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use serde::Serialize;
use tokio::sync::watch;

use super::kinds::{PassKind, PassPhase};
use super::seam_types::CallKind;

/// Whether the root is proven to be the library.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mounted {
    Proven,
    Unproven,
    /// The library is off, the store is closed, or no whole listing finished since start.
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreState {
    #[default]
    Closed,
    Open,
    Held,
    Corrupt,
    Fenced,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Breaker {
    #[default]
    Closed,
    /// Opened by strikes; the probe repeats this kind of call to close it.
    Open { kind: CallKind },
}

/// Navidrome mode's adoption of Navidrome's ids.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Adoption {
    /// Octo mode: nothing to adopt.
    #[default]
    Off,
    Waiting,
    Running,
    Adopted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PassNow {
    pub lib: i64,
    pub pass: i64,
    pub kind: PassKind,
    pub phase: PassPhase,
    pub started_ms: i64,
    pub listed: u64,
    pub to_read: u64,
    pub read: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PassEnd {
    pub lib: i64,
    pub pass: i64,
    pub kind: PassKind,
    pub ended_ms: i64,
    pub proven: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub present: u64,
    pub missing: u64,
    pub tainted: u64,
    pub unreadable: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryState {
    /// Moves on every change of this state.
    pub generation: u64,
    /// Moves on every store commit.
    pub commits: u64,
    pub enabled: bool,
    pub mounted: Mounted,
    pub store: StoreState,
    pub breaker: Breaker,
    pub pass: Option<PassNow>,
    pub last_pass: Option<PassEnd>,
    pub counts: Counts,
    /// Absences held for the next whole pass.
    pub held: u64,
    pub proof_epoch: i64,
    pub adoption: Adoption,
}

impl LibraryState {
    pub fn live_present_count(&self) -> u64 {
        match &self.pass {
            Some(pass) => self.counts.present.max(pass.read),
            None => self.counts.present,
        }
    }
}

/// A value on a watch channel that stays open as long as the cell lives.
pub struct WatchCell<T> {
    sender: Arc<watch::Sender<T>>,
}

impl<T> Clone for WatchCell<T> {
    fn clone(&self) -> Self {
        WatchCell {
            sender: Arc::clone(&self.sender),
        }
    }
}

impl<T: Clone> WatchCell<T> {
    pub fn new(value: T) -> WatchCell<T> {
        let (sender, _) = watch::channel(value);
        WatchCell {
            sender: Arc::new(sender),
        }
    }

    pub fn get(&self) -> T {
        self.sender.borrow().clone()
    }

    pub fn set(&self, value: T) {
        self.sender.send_replace(value);
    }

    pub fn modify(&self, change: impl FnOnce(&mut T)) {
        self.sender.send_modify(change);
    }

    pub fn subscribe(&self) -> watch::Receiver<T> {
        self.sender.subscribe()
    }
}

/// Reads a pass has finished, counted as each ends rather than when its batch commits.
#[derive(Default)]
struct ReadsFinished {
    lib: AtomicI64,
    pass: AtomicI64,
    count: AtomicU64,
}

/// The library's state; every update moves its generation.
#[derive(Clone)]
pub struct LibraryStateCell {
    cell: WatchCell<LibraryState>,
    reads: Arc<ReadsFinished>,
}

impl Default for LibraryStateCell {
    fn default() -> Self {
        LibraryStateCell::new()
    }
}

impl LibraryStateCell {
    pub fn new() -> LibraryStateCell {
        LibraryStateCell {
            cell: WatchCell::new(LibraryState::default()),
            reads: Arc::new(ReadsFinished::default()),
        }
    }

    pub fn note_read_finished(&self, lib: i64, pass: i64) {
        let same_lib = self.reads.lib.swap(lib, Ordering::AcqRel) == lib;
        let same_pass = self.reads.pass.swap(pass, Ordering::AcqRel) == pass;
        if !(same_lib && same_pass) {
            self.reads.count.store(0, Ordering::Release);
        }
        self.reads.count.fetch_add(1, Ordering::AcqRel);
    }

    /// Reads finished so far in `pass` of `lib`, or 0 when none of its reads has ended yet.
    pub fn reads_finished(&self, lib: i64, pass: i64) -> u64 {
        if self.reads.lib.load(Ordering::Acquire) == lib && self.reads.pass.load(Ordering::Acquire) == pass {
            self.reads.count.load(Ordering::Acquire)
        } else {
            0
        }
    }

    pub fn get(&self) -> LibraryState {
        self.cell.get()
    }

    pub fn update(&self, change: impl FnOnce(&mut LibraryState)) {
        self.cell.modify(|state| {
            change(state);
            state.generation += 1;
        });
    }

    pub fn subscribe(&self) -> watch::Receiver<LibraryState> {
        self.cell.subscribe()
    }

    /// Waits until the state satisfies `ready`, which it may already.
    pub async fn wait_for(&self, mut ready: impl FnMut(&LibraryState) -> bool) -> LibraryState {
        let mut receiver = self.subscribe();
        let state = receiver
            .wait_for(|state| ready(state))
            .await
            .expect("the cell holds its sender");
        state.clone()
    }
}

/// Navidrome's scan notice, as Octo's own library keeps it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanNotice {
    pub scanning: bool,
    /// When the last pass ended, as Navidrome writes `lastScan`.
    pub last_scan: Option<String>,
}

pub type ScanNoticeCell = WatchCell<ScanNotice>;

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
