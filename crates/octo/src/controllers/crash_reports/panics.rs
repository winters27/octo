//! Server panic notes reaching the crash store: the read on the blocking pool, with the scrub
//! built only when a note needs it, and what a read that stopped is answered with.

use tracing::warn;

use super::{folder_inputs, needle_sources};
use crate::app::AppState;
use crate::services::crash_reports::needles::{server_needles, upload_folders};
use crate::services::crash_reports::server_panic::{IngestMode, IngestReport, IngestScrub, overflow_words};

/// The words a dashboard call is answered with when the read of the panic notes stopped.
pub const UNREADABLE: &str = "Crash reports could not be read just now. Try again in a moment.";

/// Reads the waiting notes and counts into the store. A store that cannot answer gives an empty
/// report (the call that follows answers 503 with the store's own words); a read that stopped
/// puts the note it was on aside, writes one line to the log, and answers `Err` with
/// [`UNREADABLE`].
pub async fn ingest_pending(state: &AppState, mode: IngestMode) -> Result<IngestReport, String> {
    let work = state.clone();
    let joined = tokio::task::spawn_blocking(move || {
        let scrub = || IngestScrub {
            folders: upload_folders(&folder_inputs(&work)),
            needles: server_needles(&needle_sources(&work)),
        };
        work.crash_reports.ingest(&work.server_panics, mode, scrub)
    })
    .await;
    match joined {
        Ok(Ok(report)) => {
            if report.overflow > 0 {
                warn!("{}", overflow_words(report.overflow));
            }
            Ok(report)
        }
        Ok(Err(_)) => Ok(IngestReport::default()),
        Err(error) => {
            state
                .server_panics
                .recover_after_panic(&state.crash_reports.pending_dir());
            warn!("Reading the server's panic notes stopped: {error}");
            Err(UNREADABLE.to_string())
        }
    }
}

#[cfg(test)]
#[path = "panics_tests.rs"]
mod tests;
