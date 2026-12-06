//! Test-owned violation guard so detached tasks cannot record gate violations silently.

use core::fmt;
use core::ops::{Deref, DerefMut};
use std::io::Write;
use std::sync::{Arc, Mutex as StdMutex};

struct ViolationInner {
    test_thread: String,
    state: StdMutex<ViolationState>,
}

struct ViolationState {
    recorded: Vec<String>,
    guard_dropped: bool,
}

/// Shared sink held by a test gate to record invariant violations.
///
/// Violations recorded while the matching [`ViolationGuard`] is alive cause that guard to
/// panic on drop (unless the test thread is already panicking). Any violation recorded after
/// the guard has dropped writes directly to raw stderr naming the test thread and violation
/// and aborts the test process.
#[derive(Clone)]
pub struct ViolationLog {
    inner: Arc<ViolationInner>,
}

impl fmt::Debug for ViolationLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ViolationLog")
            .field("test_thread", &self.inner.test_thread)
            .finish()
    }
}

impl ViolationLog {
    /// Records an invariant violation. Aborts immediately if the owning test's guard already
    /// dropped.
    pub fn record(&self, message: impl Into<String>) {
        let msg = message.into();
        let after_drop = {
            let mut state = match self.inner.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    self.inner.state.clear_poison();
                    poisoned.into_inner()
                }
            };
            if state.guard_dropped {
                true
            } else {
                state.recorded.push(msg.clone());
                false
            }
        };
        if after_drop {
            let line = format!(
                "gate violation after test '{}' ended: {msg}\n",
                self.inner.test_thread
            );
            let _ = std::io::stderr().write_all(line.as_bytes());
            let _ = std::io::stderr().flush();
            std::process::abort();
        }
    }

    /// Returns a snapshot of violations recorded so far.
    pub fn recorded(&self) -> Vec<String> {
        let state = match self.inner.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                self.inner.state.clear_poison();
                poisoned.into_inner()
            }
        };
        state.recorded.clone()
    }
}

/// Drop guard owned by a test body that asserts zero recorded gate violations when it drops.
#[must_use = "dropping a ViolationGuard immediately ends violation tracking for the test body"]
pub struct ViolationGuard {
    inner: Arc<ViolationInner>,
}

impl fmt::Debug for ViolationGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ViolationGuard")
            .field("test_thread", &self.inner.test_thread)
            .finish()
    }
}

impl ViolationGuard {
    /// Creates a paired [`ViolationLog`] and [`ViolationGuard`], recording the current thread
    /// name as the owning test name.
    pub fn pair() -> (ViolationLog, Self) {
        let test_thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let inner = Arc::new(ViolationInner {
            test_thread,
            state: StdMutex::new(ViolationState {
                recorded: Vec::new(),
                guard_dropped: false,
            }),
        });
        (
            ViolationLog {
                inner: Arc::clone(&inner),
            },
            Self { inner },
        )
    }

    /// Explicitly ends violation tracking and asserts that no violations were recorded.
    pub fn assert_clean(self) {
        drop(self);
    }
}

impl Drop for ViolationGuard {
    fn drop(&mut self) {
        let recorded = {
            let mut state = match self.inner.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    self.inner.state.clear_poison();
                    poisoned.into_inner()
                }
            };
            state.guard_dropped = true;
            core::mem::take(&mut state.recorded)
        };
        if !recorded.is_empty() && !std::thread::panicking() {
            panic!(
                "gate violations recorded in test '{}':\n{}",
                self.inner.test_thread,
                recorded.join("\n")
            );
        }
    }
}

/// Test-builder wrapper that keeps its [`ViolationGuard`] alive for the duration of the test
/// body and exposes the inner value only by reference.
///
/// Field declaration order drops `value` before `guards` so any violation recorded while
/// tearing down `value` is reported as a panic rather than a post-test abort.
#[must_use = "bind Guarded to a named variable for the whole test body"]
pub struct Guarded<T> {
    value: T,
    guards: Vec<ViolationGuard>,
}

impl<T: fmt::Debug> fmt::Debug for Guarded<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Guarded").field("value", &self.value).finish()
    }
}

impl<T> Guarded<T> {
    /// Wraps `value` with `guard`. No accessor returns `T` without its guard.
    pub fn new(value: T, guard: ViolationGuard) -> Self {
        Self {
            value,
            guards: vec![guard],
        }
    }

    /// Transforms the inner value while preserving every attached [`ViolationGuard`].
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Guarded<U> {
        Guarded {
            value: f(self.value),
            guards: self.guards,
        }
    }

    /// Attaches an additional [`ViolationGuard`] to this wrapper.
    pub fn and_guard(mut self, guard: ViolationGuard) -> Self {
        self.guards.push(guard);
        self
    }
}

impl<T> Deref for Guarded<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T> DerefMut for Guarded<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

#[cfg(test)]
mod tests {
    use super::{Guarded, ViolationGuard};

    #[test]
    fn clean_guarded_drops_without_panic_and_map_preserves_guard() {
        let (log, guard) = ViolationGuard::pair();
        let guarded = Guarded::new(10u32, guard).map(|v| v + 5);
        assert_eq!(*guarded, 15);
        assert!(log.recorded().is_empty());
        drop(guarded);
    }

    #[test]
    fn violation_before_drop_panics_with_violation_text() {
        let result = std::panic::catch_unwind(|| {
            let (log, guard) = ViolationGuard::pair();
            let _guarded = Guarded::new((), guard);
            log.record("ticket released twice");
        });
        let payload = result.expect_err("guard must panic on violation");
        let text = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .unwrap_or_default();
        assert!(text.contains("ticket released twice"), "got: {text}");
    }

    #[test]
    fn violation_during_existing_panic_does_not_double_panic() {
        let result = std::panic::catch_unwind(|| {
            let (log, guard) = ViolationGuard::pair();
            let _guarded = Guarded::new((), guard);
            log.record("secondary violation");
            panic!("primary test failure");
        });
        let payload = result.expect_err("primary panic propagates");
        let text = payload.downcast_ref::<&str>().copied().unwrap_or_default();
        assert_eq!(text, "primary test failure");
    }

    #[test]
    fn violation_after_guard_drop_aborts_writing_raw_stderr_with_test_name() {
        const ENV_KEY: &str = "OCTO_TICKET_ABORT_CHILD";
        if std::env::var_os(ENV_KEY).is_some() {
            let (log, guard) = ViolationGuard::pair();
            drop(guard);
            log.record("late detached violation");
            return;
        }
        let exe = std::env::current_exe().expect("test executable path");
        let output = std::process::Command::new(exe)
            .env(ENV_KEY, "1")
            .args([
                "--exact",
                "guarded::tests::violation_after_guard_drop_aborts_writing_raw_stderr_with_test_name",
            ])
            .output()
            .expect("spawn child test");
        assert!(
            !output.status.success(),
            "child must exit non-zero on post-drop violation"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("late detached violation"),
            "stderr missing violation text: {stderr}"
        );
        assert!(
            stderr.contains("violation_after_guard_drop_aborts_writing_raw_stderr_with_test_name"),
            "stderr missing test thread name: {stderr}"
        );
    }
}
