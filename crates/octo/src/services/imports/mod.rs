//! Importing songs from a public Spotify link, an exported file or a pasted list. Reading each
//! list, matching each song against the library, keeping a list as a Navidrome playlist, and the
//! trickle that fetches the missing songs a few an hour; and what the import keeps on disk
//! (`imports.json`, `imports-trickle.json`, `imports-isrc.json`), in the shape existing files already have,
//! beside the likes it gave (`imports-likes.json`).

pub mod import_facts;
pub mod import_file_reader;
pub mod import_keys;
pub mod import_likes;
pub mod import_matcher;
pub mod import_models;
pub mod import_playlists;
pub mod import_service;
pub mod import_store;
pub mod import_streaming;
pub mod import_views;
pub mod like_keeper;
pub mod liked_lists;
pub mod spotify_link_reader;
mod spotify_whole_list;
mod spotify_wire;
pub mod text_list;
pub mod trickle_queue;
pub mod trickle_worker;
pub mod tunemymusic;
pub mod youtube_link_reader;

#[cfg(test)]
pub(crate) mod test_support;

pub use import_file_reader::{FileList, ImportFileReader};
pub use import_keys::ImportKeys;
pub use import_likes::ImportLikes;
pub use import_matcher::{ImportMatcher, LibraryIndex};
pub use import_models::{ImportList, ImportTrack, TrickleJob};
pub use import_playlists::{ImportPlaylists, NavidromePlaylists, PlaylistNavidrome};
pub use import_service::{ImportFamily, ImportParts, ImportService};
pub use import_store::ImportStore;
pub use import_views::ImportActionResult;
pub use spotify_link_reader::{SpotifyException, SpotifyLinkReader};
pub use trickle_queue::TrickleQueue;
pub use trickle_worker::{TrickleServices, TrickleWorker};
pub use tunemymusic::ImportServices;
pub use youtube_link_reader::{YouTubeLinkException, YouTubeLinkReader};

use std::path::Path;

use serde::de::DeserializeOwned;
use tracing::warn;

use super::state_file;

/// How the import stores read their file at start: missing is empty; one that cannot be read
/// is kept aside as `<file>.broken-<time>` with a warning ("the imported lists could not be
/// read: ...") and the store starts empty, so its next save never writes over what could not be
/// read.
pub(crate) fn load_or_default<T: DeserializeOwned + Default>(path: &Path, what: &str) -> T {
    let loaded = (|| -> anyhow::Result<Option<T>> {
        let Some(text) = state_file::read_text(path)? else {
            return Ok(None);
        };
        Ok(serde_json::from_str::<Option<T>>(&text)?)
    })();
    match loaded {
        Ok(value) => value.unwrap_or_default(),
        Err(e) => {
            let kept = crate::services::family::store_file::broken_path(path, chrono::Utc::now().timestamp());
            match state_file::move_aside(path, &kept) {
                Ok(()) => warn!("{what} could not be read: {e}; kept as {}", kept.display()),
                Err(moved) => warn!("{what} could not be read: {e}; nor kept aside: {moved}"),
            }
            T::default()
        }
    }
}

/// How they wrote it: the whole file through `<file>.tmp`, compact, with a warning when it
/// fails. False when it could not be written.
pub(crate) fn save<T: serde::Serialize>(path: &Path, value: &T, what: &str) -> bool {
    match state_file::save_atomic(path, &octo_core::json::to_string(value)) {
        Ok(()) => true,
        Err(e) => {
            warn!("{what} could not be written: {e}");
            false
        }
    }
}

#[cfg(test)]
mod load_tests {
    use super::load_or_default;

    /// A file that cannot be read is kept aside, so the store's next save cannot write over it;
    /// a missing file is simply empty.
    /// Fails without: `mod.rs`.
    #[test]
    fn an_unreadable_file_is_kept_aside_and_the_store_starts_empty() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("imports.json");
        std::fs::write(&path, "{ this is not json").expect("written");
        let loaded: Vec<String> = load_or_default(&path, "the imported lists");
        assert!(loaded.is_empty());
        assert!(!path.exists(), "the unreadable file was moved aside");
        let kept: Vec<_> = std::fs::read_dir(dir.path())
            .expect("the folder")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("imports.json.broken-"))
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(&kept[0])).expect("kept"),
            "{ this is not json"
        );

        let missing: Vec<String> = load_or_default(&dir.path().join("none.json"), "the trickle queue");
        assert!(missing.is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).expect("the folder").count(), 1);
    }
}
