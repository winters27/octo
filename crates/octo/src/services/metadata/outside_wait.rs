//! How long a page waits for an outside catalog (Deezer, Apple) before it answers with the library
//! alone. The full wait while the outside answers; after two waits in a row miss, a short one for
//! a while, so a server with no internet answers searches and album pages at library speed instead
//! of paying the full wait on every request, while one slow query does not hide discovery for a
//! minute.

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// The wait used for a while after the outside missed twice in a row.
pub const SHORT: Duration = Duration::from_millis(150);
/// How long the short wait lasts after the second miss.
pub const SLOW_FOR: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
struct WaitState {
    slow_until: Option<Instant>,
    misses: u32,
}

#[derive(Clone, Default)]
pub struct OutsideWait {
    state: Arc<Mutex<WaitState>>,
}

impl OutsideWait {
    pub fn new() -> Self {
        Self::default()
    }

    /// The wait to use now for a page whose full wait is `full`.
    pub fn budget(&self, full: Duration, now: Instant) -> Duration {
        match self.state.lock().slow_until {
            Some(until) if until > now => full.min(SHORT),
            _ => full,
        }
    }

    /// The outside did not answer within a page's wait. The short wait starts after the second
    /// miss in a row; an answer between them clears the count.
    pub fn missed(&self, now: Instant) {
        let mut state = self.state.lock();
        state.misses = state.misses.saturating_add(1);
        if state.misses >= 2 || state.slow_until.is_some_and(|until| until > now) {
            state.slow_until = Some(now + SLOW_FOR);
        }
    }

    /// The outside answered within a page's wait.
    pub fn answered(&self) {
        *self.state.lock() = WaitState::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_misses_shorten_the_wait_for_a_minute_and_an_answer_restores_it() {
        let wait = OutsideWait::new();
        let now = Instant::now();
        let full = Duration::from_millis(2500);
        assert_eq!(wait.budget(full, now), full);
        wait.missed(now);
        assert_eq!(
            wait.budget(full, now + Duration::from_secs(1)),
            full,
            "one miss leaves the next page its full wait"
        );
        wait.missed(now);
        assert_eq!(wait.budget(full, now + Duration::from_secs(59)), SHORT);
        assert_eq!(wait.budget(full, now + SLOW_FOR), full, "the short wait runs out");
        wait.missed(now);
        wait.answered();
        assert_eq!(wait.budget(full, now), full);
        wait.missed(now);
        assert_eq!(
            wait.budget(full, now + Duration::from_secs(1)),
            full,
            "the answer cleared the misses"
        );
        assert_eq!(
            wait.budget(Duration::from_millis(80), now),
            Duration::from_millis(80),
            "a wait already shorter stays as it is"
        );
    }
}
