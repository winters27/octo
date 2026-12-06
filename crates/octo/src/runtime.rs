//! Main Tokio runtime builder shared by the binary entry point and tests that exercise real
//! runtime threads.

use octo_gate_ticket::quiet::{QuietLevel, mark_thread};

use crate::services::crash_reports::server_panic::set_thread_name;

/// Thread name recorded in panic notes for main runtime worker and blocking-pool threads.
pub const RUNTIME_THREAD_NAME: &str = "tokio-runtime-worker";

/// Returns a multi-thread Tokio runtime builder with every driver enabled and every worker and
/// blocking-pool thread named and marked quiet at [`QuietLevel::Runtime`].
pub fn builder() -> tokio::runtime::Builder {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .enable_all()
        .thread_name(RUNTIME_THREAD_NAME)
        .on_thread_start(|| {
            set_thread_name(RUNTIME_THREAD_NAME);
            mark_thread(RUNTIME_THREAD_NAME, QuietLevel::Runtime);
        });
    builder
}
