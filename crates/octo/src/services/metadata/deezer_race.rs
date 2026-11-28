//! Racing Apple's catalog against a Deezer search that has gone quiet.
//!
//! A search a person waits on runs its normal call, Deezer's own, in a task of its own, so the
//! call always finishes, the reach hears its outcome and Deezer's answer is kept for everyone.
//! The search watches the door's board for the request that call sends. If Deezer has not
//! answered a head start after the request left, or the call says it could not ask, Apple's
//! catalog is asked for the same search, and the first usable answer is this search's answer:
//! Deezer's (even with no rows) if it lands first, else Apple's rows when it has some. Apple's
//! rows belong to that one answer: they are never kept, shared or remembered.

use std::future::Future;

use tokio::task::JoinError;
use tokio::time::Instant;

use super::deezer_rate_limit_handler::{DeezerRateLimitHandler, SentWatch};

/// How a catalog search ended: the rows it found (none when the catalog has none), or that it
/// could not ask (a refusal, a limiter that gave up, a network failure, an answer that could not
/// be read). Only the first may be remembered as "nothing found".
#[derive(Debug, Clone, PartialEq)]
pub enum Searched<T> {
    Answered(T),
    CouldNotAsk,
}

/// A search whose task ended early (a flight that panicked) never asked.
impl<T> Default for Searched<T> {
    fn default() -> Self {
        Self::CouldNotAsk
    }
}

impl<T> Searched<T> {
    /// The rows, or none when the search could not ask.
    pub fn unwrap_or_default(self) -> T
    where
        T: Default,
    {
        match self {
            Self::Answered(rows) => rows,
            Self::CouldNotAsk => T::default(),
        }
    }
}

/// The rows of a raced search, and whether Apple's catalog gave them while Deezer was quiet.
/// Rows from Apple are for the one answer they were made for.
#[derive(Debug, Clone, PartialEq)]
pub struct Raced<T> {
    pub rows: T,
    pub from_apple: bool,
}

impl<T> Raced<T> {
    /// Rows from the search's normal call.
    pub fn deezer(rows: T) -> Self {
        Self {
            rows,
            from_apple: false,
        }
    }
}

/// The rows of a search's normal call, whatever it ended as: none when it could not ask.
fn rows_of<T: Default>(joined: Result<Searched<T>, JoinError>) -> T {
    match joined {
        Ok(Searched::Answered(rows)) => rows,
        Ok(Searched::CouldNotAsk) | Err(_) => T::default(),
    }
}

/// Waits until `at`, or for ever when there is none.
async fn wait_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Runs `normal` (the search's own call to Deezer) in a task of its own and races Apple against
/// it. `watch` is the search's watch on the request `normal` will send, taken before `normal` was
/// built; None (no stand-in wired, or a request that is not to the API) means nothing races and
/// the answer is `normal`'s. `apple` asks Apple's catalog and says Some(rows) only for rows it
/// found; it is not started until the race starts.
///
/// Apple is asked when Deezer has been quiet for the door's head start since its request left,
/// or at once when `normal` says it could not ask. While the request waits for a permit nothing
/// has left, so nothing races. Apple's call is bound by the request's own deadline (a call that
/// never sent has the door's whole time from now). An empty or failed answer from Apple keeps
/// waiting for Deezer.
pub(crate) async fn race_with_apple<T, N, A>(
    door: &DeezerRateLimitHandler,
    watch: Option<SentWatch>,
    normal: N,
    apple: A,
) -> Raced<T>
where
    T: Default + Send + 'static,
    N: Future<Output = Searched<T>> + Send + 'static,
    A: Future<Output = Option<T>> + Send,
{
    let started = Instant::now();
    let mut normal = tokio::spawn(normal);
    let Some(mut watch) = watch else {
        return Raced::deezer(rows_of(normal.await));
    };

    // Until Deezer answers, or has been quiet for the head start since its request left.
    let mut sent = watch.current();
    let mut last_sent = sent;
    let mut updates = true;
    let mut normal_open = true;
    loop {
        let wake = sent.map(|(at, deadline)| at + door.head_start_for(at, deadline));
        tokio::select! {
            result = &mut normal => {
                normal_open = false;
                if let Ok(Searched::Answered(rows)) = result {
                    return Raced::deezer(rows);
                }
                break;
            }
            () = wait_until(wake) => break,
            changed = watch.changed(), if updates => {
                if changed {
                    sent = watch.current();
                    last_sent = sent.or(last_sent);
                } else {
                    updates = false;
                }
            }
        }
    }

    // Apple is asked now, inside the time the request had.
    let reserve = door.reserve();
    let bound = last_sent
        .map_or(started + door.timeout(), |(_, deadline)| deadline)
        .max(Instant::now() + reserve);
    let mut apple = std::pin::pin!(tokio::time::timeout_at(bound, apple));
    let mut apple_open = true;
    let mut giveup = std::pin::pin!(tokio::time::sleep_until(bound + reserve));
    loop {
        tokio::select! {
            result = &mut normal, if normal_open => {
                normal_open = false;
                if let Ok(Searched::Answered(rows)) = result {
                    return Raced::deezer(rows);
                }
            }
            found = &mut apple, if apple_open => {
                apple_open = false;
                if let Ok(Some(rows)) = found {
                    return Raced { rows, from_apple: true };
                }
            }
            () = &mut giveup => return Raced::deezer(T::default()),
        }
        if !normal_open && !apple_open {
            return Raced::deezer(T::default());
        }
    }
}

#[cfg(test)]
#[path = "deezer_race_tests.rs"]
mod tests;
