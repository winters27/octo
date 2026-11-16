//! The imitation of a play for a heart nobody played: one at a time, in the order they asked,
//! through YouTube's interactive lane, as a person's own play would go.

use std::sync::Arc;

use tokio::sync::{Mutex, OwnedMutexGuard};

/// One imitation at a time, in the order they asked: the pick of the video and the fill of its
/// whole copy run on it, and it is let go before the prints and the lookups.
#[derive(Default)]
pub struct ImitationLane {
    /// A fair lock: a turn goes to the longest waiter.
    turn: Arc<Mutex<()>>,
}

/// An imitation's turn on the lane, held until it drops.
pub struct ImitationTurn {
    _turn: OwnedMutexGuard<()>,
}

impl ImitationLane {
    pub fn new() -> Self {
        Self::default()
    }

    /// Waits for the lane, behind every imitation that asked earlier.
    pub async fn turn(&self) -> ImitationTurn {
        ImitationTurn {
            _turn: Arc::clone(&self.turn).lock_owned().await,
        }
    }

    /// The lane at once when nothing runs on it or waits for it; None when the asker has to wait
    /// its turn.
    pub fn try_turn(&self) -> Option<ImitationTurn> {
        Arc::clone(&self.turn)
            .try_lock_owned()
            .ok()
            .map(|turn| ImitationTurn { _turn: turn })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use parking_lot::Mutex;

    use super::ImitationLane;

    /// Ten imitations asked while one runs take the lane one at a time, in the order they asked,
    /// and every one of them gets its turn.
    #[tokio::test]
    async fn imitations_wait_their_turn() {
        let lane = Arc::new(ImitationLane::new());
        let first = lane.turn().await;
        assert!(lane.try_turn().is_none(), "the lane is taken");
        let order: Arc<Mutex<Vec<usize>>> = Arc::default();
        // How many run now, and the most that ever ran at once.
        let running: Arc<Mutex<(usize, usize)>> = Arc::default();
        let mut imitations = Vec::new();
        for n in 0..10 {
            let (lane, order, running) = (lane.clone(), order.clone(), running.clone());
            imitations.push(tokio::spawn(async move {
                let _turn = lane.turn().await;
                {
                    let mut now = running.lock();
                    now.0 += 1;
                    now.1 = now.1.max(now.0);
                }
                // The pick and the fill.
                tokio::time::sleep(Duration::from_millis(2)).await;
                order.lock().push(n);
                running.lock().0 -= 1;
                n
            }));
            // Each asks before the next one does.
            tokio::task::yield_now().await;
        }
        assert!(lane.try_turn().is_none(), "nobody passes the waiters");
        assert!(order.lock().is_empty(), "nobody passed the running imitation");
        drop(first);
        let mut verdicts = Vec::new();
        for imitation in imitations {
            verdicts.push(imitation.await.expect("it ran"));
        }
        assert_eq!(
            verdicts,
            (0..10).collect::<Vec<_>>(),
            "every one reached its verdict"
        );
        assert_eq!(
            *order.lock(),
            (0..10).collect::<Vec<_>>(),
            "in the order they asked"
        );
        assert_eq!(running.lock().1, 1, "one at a time");
        assert!(lane.try_turn().is_some(), "free once all are done");
    }
}
