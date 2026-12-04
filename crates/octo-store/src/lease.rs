//! The writer's lease: on a folder with an owner file, no transaction begins or commits unless a heartbeat proved,
//! within two intervals on the boot clock, that this server still holds the store.

use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::host::StoreHost;
use crate::store::{StoreError, StoreTimes};

pub(crate) struct Lease {
    state: Mutex<LeaseState>,
    cv: Condvar,
}

#[derive(Default)]
struct LeaseState {
    applies: bool,
    last_good_ms: u64,
    fenced: bool,
    ended: bool,
    waits: u64,
}

impl Lease {
    pub(crate) fn new() -> Lease {
        Lease {
            state: Mutex::new(LeaseState::default()),
            cv: Condvar::new(),
        }
    }

    /// A session begins: the lease applies when it keeps an owner file, and `proved_ms` is the boot time the owner
    /// file was last seen ours.
    pub(crate) fn start(&self, applies: bool, proved_ms: u64) {
        let mut state = self.state.lock();
        state.applies = applies;
        state.last_good_ms = proved_ms;
        state.fenced = false;
        state.ended = false;
    }

    /// A heartbeat found the owner file still ours.
    pub(crate) fn good(&self, now_ms: u64) {
        self.state.lock().last_good_ms = now_ms;
        self.cv.notify_all();
    }

    /// Another server holds the store now.
    pub(crate) fn fence(&self) {
        self.state.lock().fenced = true;
        self.cv.notify_all();
    }

    /// The session is ending.
    pub(crate) fn end(&self) {
        self.state.lock().ended = true;
        self.cv.notify_all();
    }

    /// How many begins or commits have had to wait for a heartbeat.
    pub(crate) fn waits(&self) -> u64 {
        self.state.lock().waits
    }

    /// Whether this session still holds the store, ended or not: never fenced, and proved within two intervals on a
    /// folder where the lease applies. Waits for nothing.
    pub(crate) fn held(&self, host: &dyn StoreHost, times: &StoreTimes) -> bool {
        let state = self.state.lock();
        !state.fenced
            && (!state.applies
                || host.boot_ms().saturating_sub(state.last_good_ms) <= times.heartbeat_ms.saturating_mul(2))
    }

    /// Ok when a transaction may begin or commit now. A stale lease waits for the next good heartbeat, at most the
    /// watchdog, and then answers fenced.
    pub(crate) fn check(&self, host: &dyn StoreHost, times: &StoreTimes) -> Result<(), StoreError> {
        let limit = times.heartbeat_ms.saturating_mul(2);
        let deadline = Instant::now() + Duration::from_millis(times.watchdog_ms);
        let mut counted = false;
        let mut state = self.state.lock();
        loop {
            if state.fenced {
                return Err(StoreError::Fenced);
            }
            if state.ended {
                return Err(StoreError::Cancelled);
            }
            if !state.applies || host.boot_ms().saturating_sub(state.last_good_ms) <= limit {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(StoreError::Fenced);
            }
            if !counted {
                counted = true;
                state.waits += 1;
            }
            self.cv.wait_until(&mut state, deadline);
        }
    }
}
