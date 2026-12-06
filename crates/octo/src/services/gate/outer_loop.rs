//! Shared outer loop around gated work parts and their `Exit` enum.
//!
//! `PlacementGate::outer_loop` acquires fresh passes holding nothing, runs the caller's part with
//! a shared `LocksRef<'p>` borrow and `&'p PassSet`, and handles `Exit::Stale`, `Exit::NeedsGate`,
//! and `Exit::Judge` holding nothing so every re-check and error judgment obeys the lock-free rule.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::check::{CheckAbort, GateCancel, JudgeOutcome, PlacementGate, TargetSet, WaitAnswer};
use super::gated_fs::{GatedFsError, PassSet, RootMoved, Target};
use super::locks::{LocksRef, Unlocked};

/// How one attempt of a gated part ends without completing its work.
#[derive(Debug)]
pub enum Exit {
    /// A pass went stale mid-part (target closed or root moved); drop locks and check again.
    Stale(Target),
    /// The part touched a path under `Target` without a pass for it; add `Target` and check again.
    NeedsGate(Target),
    /// A file or service error occurred; drop locks and run one fresh check to judge whether it
    /// came from a closed root or a healthy disk.
    Judge(anyhow::Error),
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stale(target) => write!(f, "gate pass became stale for {target}"),
            Self::NeedsGate(target) => write!(f, "work requires a gate pass for {target}"),
            Self::Judge(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for Exit {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Judge(err) => Some(err.as_ref()),
            Self::Stale(_) | Self::NeedsGate(_) => None,
        }
    }
}

impl From<GatedFsError> for Exit {
    fn from(err: GatedFsError) -> Self {
        match err {
            GatedFsError::Stale(target) => Self::Stale(target),
            GatedFsError::NeedsGate(target) => Self::NeedsGate(target),
            other => Self::Judge(other.into_anyhow()),
        }
    }
}

impl From<RootMoved> for Exit {
    fn from(moved: RootMoved) -> Self {
        Self::Stale(moved.target)
    }
}

impl From<anyhow::Error> for Exit {
    fn from(err: anyhow::Error) -> Self {
        Self::Judge(err)
    }
}

/// Final outcome of [`PlacementGate::outer_loop`].
#[derive(Debug)]
pub enum LoopOutcome<T> {
    /// The part completed and returned `T`.
    Done(T),
    /// A part error occurred while every required root passed a fresh check (real error on a
    /// healthy disk; never retried).
    JudgedError(anyhow::Error),
    /// A required root failed its check; park on the returned [`WaitAnswer`].
    GateClosed(WaitAnswer),
    /// Shutdown or run cancellation ended the loop.
    GateCancelled,
    /// The last asker took the run back.
    TakenBack,
}

/// Boxed future returned by one attempt of [`PlacementGate::outer_loop`], borrowing `LocksRef<'p>`,
/// `&'p PassSet`, and `&'p mut S`.
pub type PartFuture<'p, T> = Pin<Box<dyn Future<Output = Result<T, Exit>> + Send + 'p>>;

impl PlacementGate {
    /// Runs `part` under fresh gate passes for `targets`, dropping all locks before any re-check
    /// or error judgment.
    ///
    /// - `Ok(value)` returns [`LoopOutcome::Done(value)`].
    /// - `Err(Exit::Stale(target))` adds `target` to the set and re-checks holding nothing.
    /// - `Err(Exit::NeedsGate(target))` adds `target` to the set and re-checks holding nothing.
    /// - `Err(Exit::Judge(err))` runs one fresh check over the target set holding nothing: if any
    ///   target fails, returns [`LoopOutcome::GateClosed`]; if all pass, returns
    ///   [`LoopOutcome::JudgedError(err)`] without looping.
    pub async fn outer_loop<S, T, F>(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        initial_targets: TargetSet,
        cancel: &GateCancel,
        state: &mut S,
        mut part: F,
    ) -> LoopOutcome<T>
    where
        F: for<'p> FnMut(LocksRef<'p>, &'p PassSet, &'p mut S) -> PartFuture<'p, T>,
    {
        let mut targets = initial_targets;
        let app_token = self.app_token().clone();

        loop {
            if cancel.is_cancelled(&app_token) {
                return LoopOutcome::GateCancelled;
            }
            if cancel.is_taken_back() {
                return LoopOutcome::TakenBack;
            }

            let passes = match self.check_targets(unlocked, targets, cancel).await {
                Ok(Ok(passes)) => passes,
                Ok(Err(wait)) => return LoopOutcome::GateClosed(wait),
                Err(CheckAbort::Cancelled) => return LoopOutcome::GateCancelled,
                Err(CheckAbort::TakenBack) => return LoopOutcome::TakenBack,
            };

            let result = {
                let locks = LocksRef::from_unlocked(unlocked);
                part(locks, &passes, state).await
            };
            // All locks borrowed through `locks` and all borrows of `passes` have dropped here.
            drop(passes);

            match result {
                Ok(value) => return LoopOutcome::Done(value),
                Err(Exit::Stale(target)) | Err(Exit::NeedsGate(target)) => {
                    targets.insert(target);
                }
                Err(Exit::Judge(err)) => {
                    return match self.judge_error(unlocked, targets, err, cancel).await {
                        JudgeOutcome::Pass(err) => LoopOutcome::JudgedError(err),
                        JudgeOutcome::GateClosed(wait) => LoopOutcome::GateClosed(wait),
                        JudgeOutcome::Cancelled => LoopOutcome::GateCancelled,
                        JudgeOutcome::TakenBack => LoopOutcome::TakenBack,
                    };
                }
            }
        }
    }
}
