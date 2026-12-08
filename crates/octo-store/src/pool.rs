//! The readers: a fixed set of `query_only` connections lent to blocking threads.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use rusqlite::{Connection, InterruptHandle};

use crate::conn;
use crate::store::StoreError;

pub(crate) struct Pool {
    state: Mutex<PoolState>,
    cv: Condvar,
    interrupts: Vec<InterruptHandle>,
}

struct PoolState {
    idle: Vec<Connection>,
    out: usize,
    open: bool,
}

impl Pool {
    pub(crate) fn open(
        db: &Path,
        vfs: Option<&str>,
        count: usize,
        init: Option<fn(&Connection) -> rusqlite::Result<()>>,
    ) -> rusqlite::Result<Pool> {
        let mut idle = Vec::new();
        let mut interrupts = Vec::new();
        for _ in 0..count.max(1) {
            let conn = conn::open_reader(db, vfs)?;
            if let Some(init) = init {
                init(&conn)?;
            }
            interrupts.push(conn.get_interrupt_handle());
            idle.push(conn);
        }
        Ok(Pool {
            state: Mutex::new(PoolState {
                idle,
                out: 0,
                open: true,
            }),
            cv: Condvar::new(),
            interrupts,
        })
    }

    /// A connection, waiting for one to come back when all are lent. Fails once the pool is shutting.
    pub(crate) fn take(self: &Arc<Self>) -> Result<Lent, StoreError> {
        let mut state = self.state.lock();
        loop {
            if !state.open {
                return Err(StoreError::Cancelled);
            }
            if let Some(conn) = state.idle.pop() {
                state.out += 1;
                return Ok(Lent {
                    pool: Arc::clone(self),
                    conn: Some(conn),
                });
            }
            self.cv.wait(&mut state);
        }
    }

    fn give(&self, conn: Connection) {
        let mut state = self.state.lock();
        state.out -= 1;
        state.idle.push(conn);
        self.cv.notify_all();
    }

    pub(crate) fn is_shut(&self) -> bool {
        !self.state.lock().open
    }

    /// Lends nothing more, waits for every lent connection, interrupting their work every `grace`, and closes all.
    pub(crate) fn shut(&self, grace: Duration) {
        let mut state = self.state.lock();
        state.open = false;
        self.cv.notify_all();
        while state.out > 0 {
            if self.cv.wait_for(&mut state, grace).timed_out() && state.out > 0 {
                for interrupt in &self.interrupts {
                    interrupt.interrupt();
                }
            }
        }
        state.idle.clear();
    }
}

/// A lent connection; it goes back to the pool when dropped, a panic included.
pub(crate) struct Lent {
    pool: Arc<Pool>,
    conn: Option<Connection>,
}

impl Lent {
    pub(crate) fn conn(&self) -> &Connection {
        self.conn
            .as_ref()
            .expect("a lent connection is present until it is dropped")
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.pool.give(conn);
        }
    }
}
