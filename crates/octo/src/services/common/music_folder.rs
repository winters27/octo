//! The music folder Octo writes into and reads from.
//!
//! `Library:DownloadPath` takes a restart, so it is read once when `MusicFolder` is constructed
//! (defaulting to `./downloads`). Once `NavidromeIdentityService` is attached, `current`
//! resolves through `effective_download_path` on every call so live `Subsonic:AutoDetectDownloadPath`
//! changes and Navidrome's detected library folder update every writer and reader together, while
//! a saved `Library:DownloadPath` waits for the restart.
//!
//! `configured_at_start` returns the start-time configured value without auto-detection, for sites
//! that follow the setting itself (such as `.mappings.json` and the Windows-path startup warning).

use std::fmt;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use octo_core::settings::SettingsStore;
#[cfg(test)]
use parking_lot::Mutex;

use crate::services::subsonic::NavidromeIdentityService;

/// Fallback music folder when `Library:DownloadPath` is unset.
pub const DEFAULT_DOWNLOAD_PATH: &str = "./downloads";

/// Cheap handle to the server's shared music folder. Every clone observes the same start-time
/// configuration and the same attached `NavidromeIdentityService`.
#[derive(Clone)]
pub struct MusicFolder {
    inner: Arc<Inner>,
}

struct Inner {
    configured: String,
    identity: OnceLock<NavidromeIdentityService>,
    #[cfg(test)]
    test_configured: Mutex<Option<String>>,
}

impl fmt::Debug for MusicFolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MusicFolder")
            .field("configured_at_start", &self.configured_at_start_string())
            .field("has_identity", &self.inner.identity.get().is_some())
            .finish()
    }
}

impl MusicFolder {
    /// Reads `Library:DownloadPath` once from `settings` (defaulting to `./downloads`).
    pub fn new(settings: &SettingsStore) -> Self {
        let configured = settings
            .raw("Library:DownloadPath")
            .unwrap_or_else(|| DEFAULT_DOWNLOAD_PATH.to_string());
        MusicFolder {
            inner: Arc::new(Inner {
                configured,
                identity: OnceLock::new(),
                #[cfg(test)]
                test_configured: Mutex::new(None),
            }),
        }
    }

    /// Reads `Library:DownloadPath` once and attaches `identity` right away.
    pub fn with_identity(settings: &SettingsStore, identity: NavidromeIdentityService) -> Self {
        let folder = Self::new(settings);
        folder.attach_identity(identity);
        folder
    }

    /// Attaches the standing `NavidromeIdentityService` so `current` follows auto-detection live.
    /// Calling this more than once keeps the first attached identity.
    pub fn attach_identity(&self, identity: NavidromeIdentityService) {
        let _ = self.inner.identity.set(identity);
    }

    /// The active music folder right now, following Navidrome's detected folder when auto-detect
    /// is on and an identity is attached, else the start-time `Library:DownloadPath`.
    pub fn current(&self) -> PathBuf {
        PathBuf::from(self.current_string())
    }

    /// [`Self::current`] as a `String`.
    pub fn current_string(&self) -> String {
        let configured = self.configured_at_start_string();
        match self.inner.identity.get() {
            Some(identity) => identity.effective_download_path(&configured),
            None => configured,
        }
    }

    /// `Library:DownloadPath` as it stood when this `MusicFolder` was constructed, ignoring
    /// Navidrome auto-detection and later saves to the setting.
    pub fn configured_at_start(&self) -> PathBuf {
        PathBuf::from(self.configured_at_start_string())
    }

    /// [`Self::configured_at_start`] as a `String`.
    pub fn configured_at_start_string(&self) -> String {
        #[cfg(test)]
        if let Some(overridden) = self.inner.test_configured.lock().clone() {
            return overridden;
        }
        self.inner.configured.clone()
    }

    /// Replaces the start-time configured path across every clone of this handle, for tests that
    /// point an already-built `AppState` at a temporary folder.
    #[cfg(test)]
    pub fn set_for_tests(&self, path: impl AsRef<Path>) {
        *self.inner.test_configured.lock() = Some(path.as_ref().to_string_lossy().into_owned());
    }
}

#[cfg(test)]
#[path = "music_folder_tests.rs"]
mod tests;
