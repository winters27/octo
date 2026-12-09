//! Wanted's failed downloads and not-found import songs in Needs attention: read from Wanted when
//! the list is built, Retry run as the item's owner, and the list refreshed after each change.

use std::sync::{Arc, Weak};

use futures::future::BoxFuture;

use super::attention::{Refusal, words};
use super::attention::host::{FailureRow, FailureSource};
use super::wanted::{FailureNote, WantedError};
use super::wanted_live::wanted_for;
use crate::app::{AppInner, AppState};

pub const RETRY_STARTED: &str = "Trying again. It shows in Wanted while it runs.";
pub const LOOKING_AGAIN: &str = "Looking again. Octo searches every source from the start.";

pub struct WantedFailures {
    inner: Weak<AppInner>,
}

impl WantedFailures {
    pub fn new(state: &AppState) -> Arc<WantedFailures> {
        Arc::new(WantedFailures {
            inner: Arc::downgrade(&state.inner),
        })
    }

    fn state(&self) -> Option<AppState> {
        self.inner.upgrade().map(|inner| AppState { inner })
    }
}

pub fn row_of(note: FailureNote) -> FailureRow {
    FailureRow {
        user: note.user,
        key: note.key,
        import: note.import,
        title: note.title,
        artist: note.artist,
        album: note.album,
        why: note.why,
        at_ms: note.at_ms,
    }
}

/// Wanted's failures as list rows. A read that failed refuses the whole list, so Needs attention
/// never shows zero failures it could not read.
pub fn failure_rows(read: Result<Vec<FailureNote>, WantedError>) -> Result<Vec<FailureRow>, Refusal> {
    match read {
        Ok(notes) => Ok(notes.into_iter().map(row_of).collect()),
        Err(error) => {
            tracing::warn!("Needs attention could not read Wanted's failures: {error}");
            Err(Refusal::failed(words::TRY_AGAIN))
        }
    }
}

pub fn refusal_of(failure: WantedError) -> Refusal {
    match failure {
        WantedError::NotFound | WantedError::Changed => Refusal::changed(),
        other => Refusal::failed(other.to_string()),
    }
}

/// The words a retry that started answers; `another` asks Octo to look again from the start.
pub fn started_words(another: bool) -> &'static str {
    if another { LOOKING_AGAIN } else { RETRY_STARTED }
}

impl FailureSource for WantedFailures {
    fn failures(&self) -> BoxFuture<'_, Result<Vec<FailureRow>, Refusal>> {
        Box::pin(async move {
            let Some(state) = self.state() else {
                return Ok(Vec::new());
            };
            let wanted = wanted_for(&state);
            drop(state);
            failure_rows(wanted.failure_notes().await)
        })
    }

    fn retry(
        &self,
        user: String,
        key: String,
        another: bool,
        _by: String,
    ) -> BoxFuture<'_, Result<String, Refusal>> {
        Box::pin(async move {
            let state = self.state().ok_or_else(Refusal::not_ready)?;
            let wanted = wanted_for(&state);
            drop(state);
            // Spawned so a closed request never leaves a retry half done.
            let started =
                tokio::spawn(async move { wanted.retry(&user, std::slice::from_ref(&key)).await }).await;
            match started {
                Ok(Ok(0)) => Err(Refusal::changed()),
                Ok(Ok(_)) => Ok(started_words(another).to_string()),
                Ok(Err(failure)) => Err(refusal_of(failure)),
                Err(_) => Err(refusal_of(WantedError::Store)),
            }
        })
    }
}

/// Registers Wanted's failures with Needs attention and refreshes its list after each change.
pub fn wire(state: &AppState) {
    state.attention.set_failures(WantedFailures::new(state));
    let hub = Arc::clone(&state.attention);
    state
        .wanted_wake
        .set_failure_feed(Arc::new(move |_notes: Vec<FailureNote>| hub.bump()));
}
