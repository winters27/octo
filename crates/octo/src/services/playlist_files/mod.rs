//! Playlist files in the music folder, as Navidrome imports them during its scan: `.m3u` and
//! `.m3u8` lists and `.nsp` smart playlists become playlists of the first admin, filled again
//! when their file changes and kept read-only to clients while the file keeps them in step.
//! Settings: `OwnLibrary:AutoImportPlaylists` (on by default), `OwnLibrary:PlaylistsPath` and
//! `OwnLibrary:DefaultPlaylistPublicVisibility`, Navidrome's names.

pub mod glob;
pub mod m3u;
pub mod nsp;
pub mod phase;
pub mod resolve;
pub mod store;

#[cfg(test)]
mod engine_tests;

use std::sync::Arc;

use octo_core::settings::SettingsStore;
use tokio_util::sync::CancellationToken;

use self::phase::PlaylistFiles;
use crate::services::accounts::AccountService;
use crate::services::own_library::service::OwnLibraryService;
use crate::services::own_library::state::{LibraryState, StoreState};
use crate::services::user_data::UserDataService;
use crate::workers::WorkerSupervisor;

/// What a finished scan leaves for the playlist step to look at: the last pass and the commit
/// count.
fn scan_mark(state: &LibraryState) -> (Option<(i64, i64)>, u64) {
    (
        state.last_pass.as_ref().map(|end| (end.lib, end.pass)),
        state.commits,
    )
}

/// Runs the playlist step whenever the library is open, no pass is running, and a pass ended or
/// the library changed since the last step.
pub async fn run(files: Arc<PlaylistFiles>, stopping: CancellationToken) -> anyhow::Result<()> {
    let cell = files.own_library().state();
    let mut last = None;
    loop {
        let ready = tokio::select! {
            state = cell.wait_for(|state| {
                state.store == StoreState::Open
                    && state.pass.is_none()
                    && last != Some(scan_mark(state))
            }) => state,
            () = stopping.cancelled() => return Ok(()),
        };
        last = Some(scan_mark(&ready));
        tokio::select! {
            _ = files.run_once() => {}
            () = stopping.cancelled() => return Ok(()),
        }
    }
}

/// Registers the playlist step as the `PlaylistFiles` worker (Octo mode).
pub fn register(
    workers: &WorkerSupervisor,
    own_library: Arc<OwnLibraryService>,
    user_data: Arc<UserDataService>,
    accounts: Arc<AccountService>,
    settings: Arc<SettingsStore>,
) {
    let files = Arc::new(PlaylistFiles::new(own_library, user_data, accounts, settings));
    workers.register("PlaylistFiles", move |stopping| run(Arc::clone(&files), stopping));
}
