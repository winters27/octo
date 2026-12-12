//! The `OwnLibrary` section: Octo's own index of the music folder. `Enabled` applies live; the
//! rest are read at each pass.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct OwnLibrarySettings {
    /// Whether Octo keeps its own index of the music folder. OWN_LIBRARY_ENABLED.
    pub enabled: bool,

    /// How many files a pass reads at once (1 to 6). OWN_LIBRARY_SCAN_THREADS.
    pub scan_threads: i32,

    /// Minutes from the end of one whole pass to the next (0 off, up to 1,440); file events do
    /// not move it. OWN_LIBRARY_QUICK_SCAN_MINUTES.
    pub quick_scan_minutes: i32,

    /// Whether changes in the music folder start a pass of the folders they touched.
    /// OWN_LIBRARY_WATCH.
    pub watch: bool,

    /// Seconds between checks of a music folder that is not answering or not proven (5 to 600).
    /// OWN_LIBRARY_PROOF_RETRY_SECONDS.
    pub proof_retry_seconds: i32,

    /// Config only: how long the folder stays quiet after a change before its pass starts.
    pub watcher_wait_ms: i64,

    /// Config only: the longest a stream of changes holds a pass back.
    pub watcher_cap_ms: i64,

    /// Config only: a file changed this close to its read is read again at the next pass.
    pub racy_window_ms: i64,

    /// Config only: how long one filesystem call may take before it counts against the folder.
    pub watchdog_ms: i64,

    /// Config only: how long one file's parse may take.
    pub parse_deadline_ms: i64,

    /// Whether the `.m3u`, `.m3u8` and `.nsp` files in the music folder become playlists of the
    /// first admin after each scan, Navidrome's `AutoImportPlaylists`.
    pub auto_import_playlists: bool,

    /// The folders playlist files are imported from: doublestar patterns relative to the music
    /// folder, separated by `:` (`;` on Windows); empty for every folder. Navidrome's
    /// `PlaylistsPath`.
    pub playlists_path: String,

    /// Whether a playlist made from an `.m3u` file is public. Navidrome's
    /// `DefaultPlaylistPublicVisibility`.
    pub default_playlist_public_visibility: bool,
}

impl Default for OwnLibrarySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            scan_threads: 6,
            quick_scan_minutes: 15,
            watch: true,
            proof_retry_seconds: 30,
            watcher_wait_ms: 5_000,
            watcher_cap_ms: 60_000,
            racy_window_ms: 2_000,
            watchdog_ms: 60_000,
            parse_deadline_ms: 10_000,
            auto_import_playlists: true,
            playlists_path: String::new(),
            default_playlist_public_visibility: false,
        }
    }
}

fn millis(ms: i64) -> Duration {
    Duration::from_millis(ms.max(1) as u64)
}

impl OwnLibrarySettings {
    pub fn effective_scan_threads(&self) -> usize {
        self.scan_threads.clamp(1, 6) as usize
    }

    /// `None` when quick scans are off.
    pub fn effective_quick_scan(&self) -> Option<Duration> {
        if self.quick_scan_minutes <= 0 {
            None
        } else {
            Some(Duration::from_secs(
                self.quick_scan_minutes.min(1_440) as u64 * 60,
            ))
        }
    }

    pub fn effective_proof_retry(&self) -> Duration {
        Duration::from_secs(self.proof_retry_seconds.clamp(5, 600) as u64)
    }

    pub fn watcher_wait(&self) -> Duration {
        millis(self.watcher_wait_ms)
    }

    pub fn watcher_cap(&self) -> Duration {
        millis(self.watcher_cap_ms)
    }

    pub fn racy_window(&self) -> Duration {
        millis(self.racy_window_ms)
    }

    pub fn watchdog(&self) -> Duration {
        millis(self.watchdog_ms)
    }

    pub fn parse_deadline(&self) -> Duration {
        millis(self.parse_deadline_ms)
    }
}

#[cfg(test)]
#[path = "own_library_tests.rs"]
mod tests;
