//! Root task spawner, awaited child task helper, and detached held-file task set.
//!
//! Only `RootSpawner` (inside `services::gate`) mints `Unlocked` for spawned tasks, and only
//! `child` mints `LockOnly` for awaited subtasks.

use std::future::Future;

use octo_gate_ticket::{RootHandle, ViolationLog};
use parking_lot::Mutex;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use super::gated_fs::PassSet;
use super::locks::{GateKey, LockOnly, Locks, LocksRef, Unlocked};
use super::outer_loop::Exit;

/// Spawns root tasks, each receiving its own freshly minted [`Unlocked`] capability.
#[derive(Clone, Debug)]
pub struct RootSpawner {
    locks: Locks,
    app_token: CancellationToken,
    #[allow(dead_code)]
    violations: Option<ViolationLog>,
}

impl RootSpawner {
    pub(crate) fn new(locks: Locks, app_token: CancellationToken) -> Self {
        Self {
            locks,
            app_token,
            violations: None,
        }
    }

    pub(crate) fn with_violations(
        locks: Locks,
        app_token: CancellationToken,
        violations: ViolationLog,
    ) -> Self {
        Self {
            locks,
            app_token,
            violations: Some(violations),
        }
    }

    /// Spawns a new root task from inside an existing root task. Requiring `&mut Unlocked` proves
    /// the caller holds no gated lock guard at the spawn point.
    pub fn spawn<F, Fut, T>(&self, _unlocked: &mut Unlocked, f: F) -> RootHandle<T>
    where
        F: FnOnce(Unlocked) -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        self.spawn_inner(f)
    }

    /// Spawns a top-level root task from a service worker loop, startup hook, or callback that
    /// does not run inside a parent root.
    pub fn spawn_top<F, Fut, T>(&self, f: F) -> RootHandle<T>
    where
        F: FnOnce(Unlocked) -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        self.spawn_inner(f)
    }

    /// Runs a top-level root task on its own Tokio task and awaits its output directly.
    #[allow(dead_code)]
    pub(crate) async fn run_top<F, Fut, T>(&self, f: F) -> T
    where
        F: FnOnce(Unlocked) -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "reviewed RootSpawner::run_top mint site; each top-level root starts holding no guard"
        )]
        let unlocked = Unlocked::new(self.locks.clone(), GateKey::new());
        match tokio::spawn(async move { f(unlocked).await }).await {
            Ok(value) => value,
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            Err(err) => panic!("top-level root task cancelled: {err}"),
        }
    }

    fn spawn_inner<F, Fut, T>(&self, f: F) -> RootHandle<T>
    where
        F: FnOnce(Unlocked) -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "reviewed RootSpawner mint site; each root task starts holding no guard"
        )]
        let unlocked = Unlocked::new(self.locks.clone(), GateKey::new());
        RootHandle::spawn(async move { f(unlocked).await })
    }

    /// Returns the lock bundle shared with spawned roots.
    pub fn locks(&self) -> &Locks {
        &self.locks
    }

    /// Returns the process lifetime cancellation token.
    pub fn app_token(&self) -> &CancellationToken {
        &self.app_token
    }

    /// Returns the test violation log when attached.
    #[allow(dead_code)]
    pub(in crate::services::gate) fn violation_log(&self) -> Option<&ViolationLog> {
        self.violations.as_ref()
    }
}

/// Spawns an awaited child task that may take gated locks via [`LockOnly`] and execute rooted
/// file operations via `passes`, but cannot run gate checks or wait on other roots.
///
/// The child returns `Result<T, Exit>` so its parent's outer loop can re-check holding no locks.
pub fn child<F, Fut, T>(locks: LocksRef<'_>, passes: PassSet, f: F) -> JoinHandle<Result<T, Exit>>
where
    F: FnOnce(LockOnly, PassSet) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, Exit>> + Send + 'static,
    T: Send + 'static,
{
    #[expect(
        clippy::disallowed_methods,
        reason = "reviewed gate::child mint site; children receive LockOnly and cannot check"
    )]
    let lock_only = LockOnly::new(locks.locks().clone(), GateKey::new());
    tokio::spawn(async move { f(lock_only, passes).await })
}

/// Task set owned by `PlacementGate` for detached placement tasks (such as Lidarr held-file
/// placements) that outlive their originating follow and cancel only on the app lifetime token.
#[derive(Clone, Debug)]
pub struct HeldTasks {
    spawner: RootSpawner,
    tasks: std::sync::Arc<Mutex<JoinSet<()>>>,
}

impl HeldTasks {
    pub(in crate::services::gate) fn new(spawner: RootSpawner) -> Self {
        Self {
            spawner,
            tasks: std::sync::Arc::new(Mutex::new(JoinSet::new())),
        }
    }

    /// Spawns a root task into this set, reaping any already-finished handles first so the set
    /// never grows without bound.
    pub fn spawn<F, Fut>(&self, f: F)
    where
        F: FnOnce(Unlocked, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "reviewed HeldTasks mint site; each detached task starts holding no guard"
        )]
        let unlocked = Unlocked::new(self.spawner.locks().clone(), GateKey::new());
        let app_token = self.spawner.app_token().clone();
        let mut set = self.tasks.lock();
        while set.try_join_next().is_some() {}
        set.spawn(async move { f(unlocked, app_token).await });
    }

    /// Number of task handles currently tracked (reaping completed tasks first).
    pub fn len(&self) -> usize {
        let mut set = self.tasks.lock();
        while set.try_join_next().is_some() {}
        set.len()
    }

    /// Whether no held tasks are active.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Aborts every tracked task immediately (used during forced teardown in tests).
    pub fn abort_all(&self) {
        self.tasks.lock().abort_all();
    }
}
