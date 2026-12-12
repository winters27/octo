//! One writer at a time over the music folder.
//!
//! The jobs that rewrite many files (the library tidy, the genre re-tag, the explicit marking)
//! each take the gate whole: a second job is refused while one runs, and the dashboard says
//! which one. A download being placed and lyrics being written beside a song take it shared:
//! many at once, but never while a job holds it, so a file never lands in a folder that is
//! being moved or gets its tags written twice at once. A job waits for the placements already
//! under way to finish before it starts.

use std::sync::{Arc, OnceLock, Weak};

use octo_gate_ticket::{
    GatedExclusiveWrite, GatedOwnedRwLockReadGuard, GatedRwLock, Loan, PausedExclusiveWrite,
};
use parking_lot::Mutex;

use crate::services::gate::check::PoolChecker;
use crate::services::gate::locks::{GateKey, Locks};
use crate::services::gate::{GateParts, LocksRef, Unlocked};

/// The gate. Clones share it.
#[derive(Clone, Default)]
pub struct LibraryWriteGate {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    /// Fallback gated read-write lock used only when `gate_parts` has not been wired (standalone
    /// unit tests). Once `set_gate_parts` runs, all jobs and shares lock `gate_parts.locks.write`.
    lock: Arc<GatedRwLock<()>>,
    /// The job that has the gate, or is waiting for the placements under way to finish so it
    /// can take it, in the words the dashboard shows.
    job: Mutex<Option<JobSlot>>,
    /// Placement gate parts wired by `AppState` so services that already hold a `LibraryWriteGate`
    /// can reach the gate without widening their constructor signatures.
    gate_parts: OnceLock<GateParts>,
    /// Pool checker registered by `FamilyPool` before or after `set_gate_parts` runs. Held weakly:
    /// the pool owns this gate.
    pool_checker: OnceLock<Weak<dyn PoolChecker>>,
}

struct JobSlot {
    name: String,
    /// Whether the job has held the gate yet; until then it is not shown as writing.
    started: bool,
}

/// A job's hold on the gate. Dropping it lets the gate go.
///
/// Holding `&'u mut Unlocked` exclusively inside [`GatedExclusiveWrite`] prevents any gate check
/// or cross-root wait while the whole write lock is held. Call [`Self::pause_for_check`] to
/// release the write lock and borrow `&mut Unlocked` for a check or ticket wait.
pub struct LibraryJob<'u> {
    gate: LibraryWriteGate,
    write: GatedExclusiveWrite<'u, Locks, GateKey, ()>,
}

impl Drop for LibraryJob<'_> {
    fn drop(&mut self) {
        // Release the write lock before waking leftover cleanup so try_write succeeds immediately.
        self.write.pause();
        *self.gate.inner.job.lock() = None;
        if let Some(parts) = self.gate.gate_parts() {
            parts.gate.notify_write_gate_free();
        }
    }
}

impl LibraryJob<'_> {
    /// Lets placements and lyrics writes through while the job waits on something slow (a
    /// Navidrome scan). The job keeps its place: no other job starts meanwhile.
    pub fn pause(&mut self) {
        if self.write.pause()
            && let Some(parts) = self.gate.gate_parts()
        {
            parts.gate.notify_write_gate_free();
        }
    }

    /// Holds the gate whole again, once the placements let in meanwhile are done.
    pub async fn resume(&mut self) {
        self.write.resume().await;
    }

    /// Reports whether the whole write lock is currently released.
    pub fn is_paused(&self) -> bool {
        self.write.is_paused()
    }

    /// Borrows the task's locks for acquiring inner locks (such as the placement lock during
    /// family pool relayout) while the job holds the write gate, without exposing `&mut Unlocked`.
    pub fn locks(&self) -> LocksRef<'_> {
        LocksRef::from_unlocked(self.write.unlocked_ref())
    }

    /// Drops the whole write lock so the caller can run a gate check or park on a ticket holding
    /// nothing, while keeping the job's slot reserved so no second job starts meanwhile.
    pub fn pause_for_check(&mut self) -> Paused<'_> {
        self.pause();
        Paused {
            inner: self.write.pause_for_check(),
        }
    }
}

/// A paused [`LibraryJob`] that has released the whole write lock and lends `&mut Unlocked` for a
/// gate check or ticket wait while keeping the job's slot reserved.
///
/// Call [`Self::resume`] to take the whole write lock again. Dropping `Paused` without resuming
/// leaves the job paused until [`LibraryJob::resume`] is called or the job itself drops.
pub struct Paused<'j> {
    inner: PausedExclusiveWrite<'j, Locks, GateKey, ()>,
}

impl Paused<'_> {
    /// Borrows the task's [`Unlocked`] capability while the whole write lock is released.
    pub fn unlocked(&mut self) -> &mut Unlocked {
        self.inner.unlocked()
    }

    /// Re-acquires the whole write lock once placements let in meanwhile finish.
    pub async fn resume(self) {
        self.inner.resume().await;
    }
}

/// Frees the job's place when it is given up before it holds the gate.
struct Waiting<'a> {
    gate: &'a LibraryWriteGate,
    armed: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.armed {
            *self.gate.inner.job.lock() = None;
        }
    }
}

impl LibraryWriteGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// The job writing to the library now, if any.
    pub fn job(&self) -> Option<String> {
        self.inner
            .job
            .lock()
            .as_ref()
            .filter(|slot| slot.started)
            .map(|slot| slot.name.clone())
    }

    /// The refusal for a job that would start while another holds the gate.
    pub fn busy_message(holder: &str) -> String {
        format!("{holder} is changing the music folder right now. Try again when it is done.")
    }

    /// Take the gate for a job named `name`. Refused, with the running job's name, when
    /// another job holds it; otherwise waits for placements under way and holds the gate.
    pub async fn begin_job<'u>(
        &self,
        unlocked: &'u mut Unlocked,
        name: &str,
    ) -> Result<LibraryJob<'u>, String> {
        {
            let mut job = self.inner.job.lock();
            if let Some(holder) = job.as_ref() {
                return Err(holder.name.clone());
            }
            *job = Some(JobSlot {
                name: name.to_string(),
                started: false,
            });
        }
        let mut waiting = Waiting {
            gate: self,
            armed: true,
        };
        let lock = self.gated_lock();
        let write = lock.write_exclusive(unlocked).await;
        waiting.armed = false;
        if let Some(slot) = self.inner.job.lock().as_mut() {
            slot.started = true;
        }
        Ok(LibraryJob {
            gate: self.clone(),
            write,
        })
    }

    /// Non-blocking share of the gate tied to `loan`: returns `None` while a job holds or is
    /// queued for the whole gate so background cleanup never blocks waiting on a long library job.
    pub fn try_write<'l>(&self, loan: Loan<'l>) -> Option<GatedOwnedRwLockReadGuard<'l, ()>> {
        self.gated_lock().try_read_owned(loan)
    }

    /// Returns the active gated read-write lock shared with `Locks.write` when wired, or this
    /// gate's standalone lock in unwired tests.
    pub(crate) fn gated_lock(&self) -> Arc<GatedRwLock<()>> {
        self.inner
            .gate_parts
            .get()
            .map(|parts| Arc::clone(&parts.locks.write))
            .unwrap_or_else(|| Arc::clone(&self.inner.lock))
    }

    /// Attaches the server's [`GateParts`] once during `AppState` construction and wires any
    /// already-registered pool checker onto the placement gate.
    pub(crate) fn set_gate_parts(&self, parts: GateParts) {
        let _ = self.inner.gate_parts.set(parts);
        self.attach_pool_checker();
    }

    fn attach_pool_checker(&self) {
        let pool = self.inner.pool_checker.get().and_then(Weak::upgrade);
        if let (Some(parts), Some(pool)) = (self.inner.gate_parts.get(), pool) {
            parts.gate.attach_pool_checker(pool);
        }
    }

    /// Registers `FamilyPool`'s checker so it attaches to `PlacementGate` whether registered
    /// before or after `set_gate_parts`.
    pub(crate) fn register_pool_checker(&self, pool: Arc<dyn PoolChecker>) {
        let _ = self.inner.pool_checker.set(Arc::downgrade(&pool));
        self.attach_pool_checker();
    }

    /// Returns the server's [`GateParts`] when wired through `AppState`.
    #[allow(dead_code)]
    pub(crate) fn gate_parts(&self) -> Option<GateParts> {
        self.inner.gate_parts.get().cloned()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::services::gate::test_kit::{TestGate, leaked_unlocked};
    use crate::services::gate::{GateCancel, Target, TargetSet};

    #[tokio::test]
    async fn a_second_job_is_refused_with_the_running_jobs_name() {
        let gate = LibraryWriteGate::new();
        let tidy = gate
            .begin_job(leaked_unlocked(), "Tidy artists")
            .await
            .expect("free");

        let second = tokio::time::timeout(
            Duration::from_secs(1),
            gate.begin_job(leaked_unlocked(), "The genre re-tag"),
        )
        .await
        .expect("refused at once rather than waiting");
        assert_eq!(second.err().as_deref(), Some("Tidy artists"));
        assert_eq!(gate.job().as_deref(), Some("Tidy artists"));

        drop(tidy);
        assert_eq!(gate.job(), None);
        assert!(
            gate.begin_job(leaked_unlocked(), "The genre re-tag")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_placement_waits_while_a_job_writes() {
        let gate = LibraryWriteGate::new();
        let job = gate
            .begin_job(leaked_unlocked(), "Tidy artists")
            .await
            .expect("free");

        let waiting = tokio::time::timeout(
            Duration::from_millis(30),
            gate.gated_lock().read_owned(leaked_unlocked().loan()),
        )
        .await;
        assert!(waiting.is_err(), "a placement went ahead during a job");

        drop(job);
        let placed = tokio::time::timeout(
            Duration::from_secs(1),
            gate.gated_lock().read_owned(leaked_unlocked().loan()),
        )
        .await;
        assert!(placed.is_ok());
    }

    #[tokio::test]
    async fn a_job_shows_as_writing_only_once_it_holds_the_gate() {
        let gate = LibraryWriteGate::new();
        let placing = gate.gated_lock().read_owned(leaked_unlocked().loan()).await;
        let other = gate.clone();
        let job = tokio::spawn(async move { other.begin_job(leaked_unlocked(), "Tidy artists").await });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(gate.job(), None);
        // Its place is taken all the same.
        assert_eq!(
            gate.begin_job(leaked_unlocked(), "The genre re-tag")
                .await
                .err()
                .as_deref(),
            Some("Tidy artists")
        );

        drop(placing);
        let job = job.await.expect("joined").expect("started");
        assert_eq!(gate.job().as_deref(), Some("Tidy artists"));
        drop(job);
    }

    #[tokio::test]
    async fn a_job_given_up_while_it_waits_leaves_the_gate_free() {
        let gate = LibraryWriteGate::new();
        let placing = gate.gated_lock().read_owned(leaked_unlocked().loan()).await;

        let given_up = tokio::time::timeout(
            Duration::from_millis(30),
            gate.begin_job(leaked_unlocked(), "Tidy artists"),
        )
        .await;
        assert!(given_up.is_err(), "it waited for the placement");
        drop(placing);

        assert_eq!(gate.job(), None);
        let next = tokio::time::timeout(
            Duration::from_secs(1),
            gate.begin_job(leaked_unlocked(), "The genre re-tag"),
        )
        .await
        .expect("not waiting");
        assert!(next.is_ok(), "the gate was left taken");
    }

    #[tokio::test]
    async fn a_paused_job_lets_placements_through_and_keeps_its_place() {
        let gate = LibraryWriteGate::new();
        let mut job = gate
            .begin_job(leaked_unlocked(), "Tidy artists")
            .await
            .expect("free");
        job.pause();

        let placed = tokio::time::timeout(
            Duration::from_secs(1),
            gate.gated_lock().read_owned(leaked_unlocked().loan()),
        )
        .await
        .expect("placed while the job waits");
        assert_eq!(gate.job().as_deref(), Some("Tidy artists"));
        assert!(
            gate.begin_job(leaked_unlocked(), "The genre re-tag")
                .await
                .is_err()
        );

        let resuming = tokio::time::timeout(Duration::from_millis(30), job.resume()).await;
        assert!(resuming.is_err(), "resumed over a placement under way");
        drop(placed);
        tokio::time::timeout(Duration::from_secs(1), job.resume())
            .await
            .expect("resumed");
        let waiting = tokio::time::timeout(
            Duration::from_millis(30),
            gate.gated_lock().read_owned(leaked_unlocked().loan()),
        )
        .await;
        assert!(waiting.is_err(), "a placement went ahead after the job resumed");
    }

    #[tokio::test]
    async fn a_job_waits_for_placements_under_way() {
        let gate = LibraryWriteGate::new();
        let placing = gate.gated_lock().read_owned(leaked_unlocked().loan()).await;
        let other = gate.clone();
        let job = tokio::spawn(async move {
            other
                .begin_job(leaked_unlocked(), "Tidy artists")
                .await
                .map(|_| ())
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !job.is_finished(),
            "the job started while a download was being placed"
        );
        drop(placing);
        assert!(job.await.expect("joined").is_ok());
    }

    #[tokio::test]
    async fn try_write_returns_some_when_free_and_none_while_a_job_holds_the_gate() {
        let gate = LibraryWriteGate::new();
        let share = gate.try_write(leaked_unlocked().loan());
        assert!(share.is_some(), "free gate grants a non-blocking share");
        drop(share);

        let mut job = gate
            .begin_job(leaked_unlocked(), "Tidy artists")
            .await
            .expect("free");
        assert!(
            gate.try_write(leaked_unlocked().loan()).is_none(),
            "whole job blocks a non-blocking share"
        );

        job.pause();
        let paused_share = gate.try_write(leaked_unlocked().loan());
        assert!(paused_share.is_some(), "paused job allows try_write");
        drop(paused_share);

        job.resume().await;
        assert!(
            gate.try_write(leaked_unlocked().loan()).is_none(),
            "resumed job blocks try_write"
        );

        drop(job);
        assert!(
            gate.try_write(leaked_unlocked().loan()).is_some(),
            "dropping the job immediately frees try_write"
        );
    }

    #[tokio::test]
    async fn pause_for_check_drops_write_keeps_job_slot_lends_unlocked_and_resumes() {
        let music = tempfile::tempdir().expect("music dir");
        let pool = tempfile::tempdir().expect("pool dir");
        let tg = TestGate::new(music.path(), pool.path());
        let gate = LibraryWriteGate::new();
        gate.set_gate_parts(tg.parts());
        let mut unlocked = tg.mint_unlocked();

        let mut job = gate.begin_job(&mut unlocked, "Tidy artists").await.expect("free");
        assert!(!job.is_paused());
        assert!(gate.try_write(leaked_unlocked().loan()).is_none());

        let mut paused = job.pause_for_check();
        // Whole write is dropped so placements can take a share while the check runs.
        let share = gate
            .try_write(leaked_unlocked().loan())
            .expect("placement share available while paused_for_check");
        assert_eq!(gate.job().as_deref(), Some("Tidy artists"));
        assert!(
            gate.begin_job(leaked_unlocked(), "The genre re-tag")
                .await
                .is_err(),
            "job slot stays reserved while paused_for_check"
        );

        // The lent &mut Unlocked runs a real placement gate check holding nothing.
        let checked = tg
            .gate
            .point_one(
                paused.unlocked(),
                TargetSet::single(Target::MusicRoot),
                &GateCancel::none(),
            )
            .await;
        assert!(matches!(checked, crate::services::gate::PointOneOutcome::Pass(_)));

        drop(share);
        paused.resume().await;
        assert!(!job.is_paused());
        assert!(
            gate.try_write(leaked_unlocked().loan()).is_none(),
            "resumed job re-holds the whole write lock"
        );

        drop(job);
        assert_eq!(gate.job(), None);
        assert!(gate.try_write(leaked_unlocked().loan()).is_some());
    }

    #[tokio::test]
    async fn pause_for_check_dropped_without_resume_leaves_gate_paused_until_job_drops() {
        let gate = LibraryWriteGate::new();
        let mut job = gate
            .begin_job(leaked_unlocked(), "Tidy artists")
            .await
            .expect("free");

        {
            let _paused = job.pause_for_check();
        }

        assert!(job.is_paused());
        assert!(
            gate.try_write(leaked_unlocked().loan()).is_some(),
            "dropping Paused without resume keeps the write lock released"
        );
        assert_eq!(gate.job().as_deref(), Some("Tidy artists"));

        drop(job);
        assert_eq!(gate.job(), None);
        assert!(gate.try_write(leaked_unlocked().loan()).is_some());
    }
}
