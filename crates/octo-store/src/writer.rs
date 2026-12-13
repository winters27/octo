//! The writer thread and what runs on it: transactions, batches with a savepoint per row, and single-connection
//! reads.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "dedicated SQLite writer thread job queue; never crosses a gate root"
)]

use std::io;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use rusqlite::ffi::ErrorCode;
use rusqlite::{Connection, Savepoint, Transaction, TransactionBehavior};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::conn;
use crate::store::{Shared, StoreError};

/// Work for the writer thread.
pub(crate) type Job = Box<dyn FnOnce(&mut WriterCore) + Send>;

/// How many jobs may queue before callers wait to send.
const QUEUE: usize = 64;

/// A row's own failure in a batch.
#[derive(Debug, thiserror::Error)]
pub enum RowError {
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error("{0}")]
    Own(String),
}

/// One row a batch reported and left out.
#[derive(Debug)]
pub struct RowFailure {
    pub index: usize,
    pub error: RowError,
}

/// What a batch committed and what it left out.
#[derive(Debug)]
pub struct BatchOutcome {
    pub committed: usize,
    pub failed: Vec<RowFailure>,
}

/// A write's transaction, with the store's lease and close.
pub struct WriteCtx<'a> {
    tx: Transaction<'a>,
    shared: &'a Shared,
    cancel: &'a CancellationToken,
}

impl<'a> Deref for WriteCtx<'a> {
    type Target = Transaction<'a>;

    fn deref(&self) -> &Transaction<'a> {
        &self.tx
    }
}

impl WriteCtx<'_> {
    /// A savepoint inside the transaction; dropped without a commit, it rolls back.
    pub fn savepoint(&mut self) -> rusqlite::Result<Savepoint<'_>> {
        self.tx.savepoint()
    }

    /// Ok when this server still holds the store; call it per batch in a long transaction.
    pub fn check_lease(&self) -> Result<(), StoreError> {
        self.shared.lease.check(&*self.shared.host, &self.shared.times)
    }

    /// Whether the store began closing.
    pub fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

pub(crate) fn is_constraint(e: &rusqlite::Error) -> bool {
    e.sqlite_error_code() == Some(ErrorCode::ConstraintViolation)
}

/// The writer thread's state.
pub(crate) struct WriterCore {
    conn: Connection,
    shared: Arc<Shared>,
    ending: Arc<AtomicBool>,
    cancel: CancellationToken,
}

/// Starts the writer thread. Answers its queue, a channel that tells when it ended, and its handle.
pub(crate) fn spawn(
    conn: Connection,
    shared: Arc<Shared>,
    ending: Arc<AtomicBool>,
    cancel: CancellationToken,
) -> io::Result<(mpsc::Sender<Job>, std::sync::mpsc::Receiver<()>, JoinHandle<()>)> {
    let (jobs, mut inbox) = mpsc::channel::<Job>(QUEUE);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let join = std::thread::Builder::new()
        .name("octo-store-writer".to_string())
        .spawn(move || {
            let mut core = WriterCore {
                conn,
                shared,
                ending,
                cancel,
            };
            while let Some(job) = inbox.blocking_recv() {
                job(&mut core);
            }
            core.checkpoint_if_clean();
            drop(core);
            let _ = done_tx.send(());
        })?;
    Ok((jobs, done_rx, join))
}

impl WriterCore {
    fn is_ending(&self) -> bool {
        self.ending.load(Ordering::SeqCst)
    }

    /// The connection closes with no checkpoint of its own. On a clean close (the store is closing and this server
    /// still holds it) the log is folded into the file here; a session that was taken over or found damaged leaves
    /// the file and its log as they are.
    fn checkpoint_if_clean(&self) {
        if !self.shared.closing() || !self.shared.lease.held(&*self.shared.host, &self.shared.times) {
            return;
        }
        match self.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        }) {
            Ok((0, _, _)) => {}
            Ok((busy, log, checkpointed)) => {
                warn!(
                    "library database wal_checkpoint(TRUNCATE) at close reported busy={busy} (checkpointed {checkpointed}/{log} frames)"
                );
            }
            Err(e) => {
                warn!("could not fold the library database's write-ahead log in at close: {e}");
            }
        }
    }

    /// Folds the write-ahead log into the file and truncates it, without waiting on a reader: a
    /// reader still in a query leaves it for the next quiet heartbeat. `written` is the write
    /// count it covers.
    pub(crate) fn fold_log(&self, written: u64) {
        if self.ready().is_err() {
            return;
        }
        let _ = self.conn.busy_timeout(Duration::ZERO);
        let folded = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get::<_, i64>(0));
        let _ = self.conn.busy_timeout(conn::BUSY);
        if matches!(folded, Ok(0)) {
            self.shared.folded.fetch_max(written, Ordering::SeqCst);
        }
    }

    fn ready(&self) -> Result<(), StoreError> {
        self.shared.lease.check(&*self.shared.host, &self.shared.times)?;
        if self.is_ending() || self.cancel.is_cancelled() {
            return Err(StoreError::Cancelled);
        }
        Ok(())
    }

    /// Runs `f` in one IMMEDIATE transaction: committed on `Ok` when the lease still holds, rolled back otherwise.
    pub(crate) fn transact<T>(
        &mut self,
        durable: bool,
        f: impl FnOnce(&mut WriteCtx<'_>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.ready()?;
        let shared = Arc::clone(&self.shared);
        if durable && let Err(e) = self.conn.pragma_update(None, "synchronous", "FULL") {
            return Err(shared.write_error(e.into(), self.is_ending()));
        }
        let result = run(&mut self.conn, &shared, &self.cancel, f);
        if durable && let Err(e) = self.conn.pragma_update(None, "synchronous", "NORMAL") {
            warn!("could not set the library database back to synchronous=NORMAL: {e}");
        }
        match result {
            Ok(value) => {
                shared.write_ok();
                Ok(value)
            }
            Err(e) => Err(shared.write_error(e, self.is_ending())),
        }
    }

    /// A batch: one transaction, one savepoint per row.
    pub(crate) fn rows<R, F>(&mut self, rows: Vec<R>, mut each: F) -> Result<BatchOutcome, StoreError>
    where
        F: FnMut(&Savepoint<'_>, &R) -> Result<(), RowError>,
    {
        self.transact(false, move |ctx| {
            let mut outcome = BatchOutcome {
                committed: 0,
                failed: Vec::new(),
            };
            for (index, row) in rows.iter().enumerate() {
                ctx.check_lease()?;
                if ctx.cancelled() {
                    return Err(StoreError::Cancelled);
                }
                let savepoint = ctx.savepoint()?;
                match each(&savepoint, row) {
                    Ok(()) => {
                        savepoint.commit()?;
                        outcome.committed += 1;
                    }
                    Err(RowError::Sql(e)) if is_constraint(&e) => {
                        savepoint.finish()?;
                        outcome.failed.push(RowFailure {
                            index,
                            error: RowError::Sql(e),
                        });
                    }
                    Err(RowError::Own(reason)) => {
                        savepoint.finish()?;
                        outcome.failed.push(RowFailure {
                            index,
                            error: RowError::Own(reason),
                        });
                    }
                    Err(RowError::Sql(e)) => {
                        drop(savepoint);
                        return Err(StoreError::Sql(e));
                    }
                }
            }
            Ok(outcome)
        })
    }

    /// A read on the writer, for a folder that allows one connection.
    pub(crate) fn read<T>(
        &mut self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, StoreError> {
        if self.is_ending() {
            return Err(StoreError::Cancelled);
        }
        let result = f(&self.conn);
        result.map_err(|e| self.shared.read_error(e, self.is_ending()))
    }

    pub(crate) fn snapshot(&mut self, dest: &Path) -> Result<u64, StoreError> {
        if self.is_ending() {
            return Err(StoreError::Cancelled);
        }
        match conn::snapshot_to(&self.conn, dest) {
            Ok(bytes) => Ok(bytes),
            Err(StoreError::Sql(e)) => Err(self.shared.read_error(e, self.is_ending())),
            Err(other) => Err(other),
        }
    }
}

fn run<T>(
    conn: &mut Connection,
    shared: &Shared,
    cancel: &CancellationToken,
    f: impl FnOnce(&mut WriteCtx<'_>) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut ctx = WriteCtx { tx, shared, cancel };
    let result = f(&mut ctx).and_then(|value| ctx.check_lease().map(|()| value));
    match result {
        Ok(value) => {
            shared.host.before_commit();
            ctx.tx.commit()?;
            // A commit a take-over may have overtaken can sit in a generation no server reads again; the check after
            // it answers `LeaseLost` instead of Ok. A close that began meanwhile leaves the commit where it belongs.
            match shared.lease.check(&*shared.host, &shared.times) {
                Ok(()) | Err(StoreError::Cancelled) => Ok(value),
                Err(StoreError::Fenced) => Err(StoreError::LeaseLost),
                Err(other) => Err(other),
            }
        }
        Err(e) => {
            let tx = ctx.tx;
            // SQLite may already have rolled the transaction back (a full disk, an I/O error); then there is
            // nothing to roll back and the drop does nothing.
            if !tx.is_autocommit()
                && let Err(rollback) = tx.rollback()
            {
                warn!("could not roll back a library database transaction: {rollback}");
            }
            Err(e)
        }
    }
}
