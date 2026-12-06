//! Thread-local quiet marks read by the process panic hook.
//!
//! Two levels distinguish threads that must never wait during a panic hook (`Guarded`: the
//! action drivers' thread, the journal flusher, any `DataMutex` hold) from main runtime
//! threads that allow a brief bounded acknowledgement wait (`Runtime`). A `Guarded` mark
//! nested inside `Runtime` always reads as `Guarded`, and dropping the `Guarded` hold
//! restores `Runtime`.

use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;

/// Quiet mode active on the current thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuietLevel {
    /// Non-blocking queue send only; the panic hook never waits.
    Guarded,
    /// Queue send followed by a bounded acknowledgement wait on the note writer.
    Runtime,
}

thread_local! {
    static GUARDED_COUNT: Cell<u32> = const { Cell::new(0) };
    static RUNTIME_COUNT: Cell<u32> = const { Cell::new(0) };
    static LABEL: Cell<Option<&'static str>> = const { Cell::new(None) };
}

fn bump_counter(level: QuietLevel) {
    let target = match level {
        QuietLevel::Guarded => &GUARDED_COUNT,
        QuietLevel::Runtime => &RUNTIME_COUNT,
    };
    let _ = target.try_with(|count| {
        count.set(count.get().saturating_add(1));
    });
}

fn lower_counter(level: QuietLevel) {
    let target = match level {
        QuietLevel::Guarded => &GUARDED_COUNT,
        QuietLevel::Runtime => &RUNTIME_COUNT,
    };
    let _ = target.try_with(|count| {
        count.set(count.get().saturating_sub(1));
    });
}

/// Permanently marks the current thread quiet at `level` with fallback name `label`.
pub fn mark_thread(label: &'static str, level: QuietLevel) {
    bump_counter(level);
    let _ = LABEL.try_with(|slot| slot.set(Some(label)));
}

/// Scoped quiet mark for the current thread. `!Send` and `!Sync` so every raise is lowered
/// on the thread that raised it.
#[must_use = "dropping QuietHold immediately ends the scoped quiet mark"]
pub struct QuietHold {
    level: QuietLevel,
    _not_send_or_sync: PhantomData<*const ()>,
}

impl fmt::Debug for QuietHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuietHold").field("level", &self.level).finish()
    }
}

impl QuietHold {
    /// Raises the current thread's quiet counter at `level` until this hold is dropped.
    pub fn new(level: QuietLevel) -> Self {
        bump_counter(level);
        Self {
            level,
            _not_send_or_sync: PhantomData,
        }
    }

    /// Returns the level this hold raised.
    pub fn level(&self) -> QuietLevel {
        self.level
    }
}

impl Drop for QuietHold {
    fn drop(&mut self) {
        lower_counter(self.level);
    }
}

/// Returns the active quiet level on the current thread, or `None` when unmarked.
///
/// `Guarded` takes precedence over `Runtime`. During thread-local destruction, returns
/// `Some(QuietLevel::Guarded)` as the safe non-blocking answer.
pub fn quiet_level() -> Option<QuietLevel> {
    let guarded = match GUARDED_COUNT.try_with(Cell::get) {
        Ok(n) => n,
        Err(_) => return Some(QuietLevel::Guarded),
    };
    if guarded > 0 {
        return Some(QuietLevel::Guarded);
    }
    let runtime = match RUNTIME_COUNT.try_with(Cell::get) {
        Ok(n) => n,
        Err(_) => return Some(QuietLevel::Guarded),
    };
    if runtime > 0 {
        Some(QuietLevel::Runtime)
    } else {
        None
    }
}

/// Reports whether the current thread is currently marked quiet at any level.
pub fn quiet_now() -> bool {
    quiet_level().is_some()
}

/// Returns the fallback thread label installed by [`mark_thread`], if any.
pub fn quiet_label() -> Option<&'static str> {
    LABEL.try_with(Cell::get).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::{QuietHold, QuietLevel, mark_thread, quiet_label, quiet_level, quiet_now};

    #[test]
    fn nested_guarded_inside_runtime_reads_guarded_and_restores_runtime() {
        let handle = std::thread::spawn(|| {
            assert!(!quiet_now());
            assert_eq!(quiet_level(), None);
            assert_eq!(quiet_label(), None);

            mark_thread("worker-thread", QuietLevel::Runtime);
            assert!(quiet_now());
            assert_eq!(quiet_level(), Some(QuietLevel::Runtime));
            assert_eq!(quiet_label(), Some("worker-thread"));

            {
                let outer = QuietHold::new(QuietLevel::Guarded);
                assert_eq!(outer.level(), QuietLevel::Guarded);
                assert_eq!(quiet_level(), Some(QuietLevel::Guarded));
                {
                    let _inner = QuietHold::new(QuietLevel::Guarded);
                    assert_eq!(quiet_level(), Some(QuietLevel::Guarded));
                }
                assert_eq!(quiet_level(), Some(QuietLevel::Guarded));
            }

            assert_eq!(quiet_level(), Some(QuietLevel::Runtime));
            assert!(quiet_now());
        });
        handle.join().expect("thread finished");
    }

    #[test]
    fn nested_holds_on_unmarked_thread_return_to_loud_after_outer_drops() {
        let handle = std::thread::spawn(|| {
            assert_eq!(quiet_level(), None);
            let outer = QuietHold::new(QuietLevel::Guarded);
            assert_eq!(quiet_level(), Some(QuietLevel::Guarded));
            let inner = QuietHold::new(QuietLevel::Guarded);
            assert_eq!(quiet_level(), Some(QuietLevel::Guarded));
            drop(inner);
            assert_eq!(quiet_level(), Some(QuietLevel::Guarded));
            drop(outer);
            assert_eq!(quiet_level(), None);
            assert!(!quiet_now());
        });
        handle.join().expect("thread finished");
    }
}
