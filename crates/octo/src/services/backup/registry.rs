//! What goes in Octo's backups: the files and folders [`crate::services::config_folder`] says are
//! kept and the SQLite stores registered here, paired with explicit cache/runtime exclusions.

use std::path::PathBuf;
use std::sync::Arc;

use octo_store::Store;
use parking_lot::Mutex;

use crate::services::config_folder::{ENTRIES, Entry};

/// Exact top-level or segment names that are NEVER included in a backup or accepted on restore.
const EXCLUDED_SEGMENTS: &[&str] = &[
    "backups",
    "pending-restore",
    "prefetch",
    "preview-copies",
    "cover-cache",
    "covers",
    "heard-samples",
    "crash-reports",
    "update",
    "browse-sessions.json",
    "admin-recovery-code",
    "server.log",
];

/// Segment prefixes that denote runtime staging, rollback, or temporary directories.
const EXCLUDED_PREFIXES: &[&str] = &[
    "before-restore-",
    ".pending-restore-tmp-",
    "pending-restore.failed-",
    ".tmp-",
];

/// Filename suffixes that denote SQLite sidecars, locks, owner files, or temporary writes.
const EXCLUDED_SUFFIXES: &[&str] = &[
    "-wal",
    "-shm",
    ".wal",
    ".shm",
    ".lock",
    ".owner",
    ".tmp",
    ".gen",
    ".before-migration",
];

/// How a registered SQLite database is snapshotted.
#[derive(Clone)]
pub enum StoreSource {
    /// A live `octo_store::Store` getter, falling back to `fallback_path` when the store is not
    /// currently open.
    Live {
        get_store: Arc<dyn Fn() -> Option<Store> + Send + Sync>,
        fallback_path: PathBuf,
    },
    /// A SQLite database file on disk without a live `Store` handle.
    PathOnly(PathBuf),
}

/// One SQLite database registered for snapshots and encrypted backups.
#[derive(Clone)]
pub struct RegisteredStore {
    pub name: String,
    pub filename: String,
    pub source: StoreSource,
}

/// Extensible registry of SQLite stores, config files, and config subdirectories that belong in
/// Octo's backups. Later subsystems can register additional stores or files in one line.
pub struct BackupRegistry {
    stores: Mutex<Vec<RegisteredStore>>,
    files: Mutex<Vec<String>>,
    dirs: Mutex<Vec<String>>,
}

impl Default for BackupRegistry {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl BackupRegistry {
    /// Creates an empty registry with no pre-registered files or stores (for focused tests).
    #[cfg(test)]
    pub fn empty() -> Self {
        Self {
            stores: Mutex::new(Vec::new()),
            files: Mutex::new(Vec::new()),
            dirs: Mutex::new(Vec::new()),
        }
    }

    /// Creates a registry holding every file and folder [`ENTRIES`] keeps, in its order.
    pub fn with_defaults() -> Self {
        let kept = |folder: bool| {
            ENTRIES
                .iter()
                .filter(|entry| entry.is_kept() && entry.folder == folder)
                .map(|entry: &Entry| entry.name.to_string())
                .collect()
        };
        Self {
            stores: Mutex::new(Vec::new()),
            files: Mutex::new(kept(false)),
            dirs: Mutex::new(kept(true)),
        }
    }

    /// Registers a SQLite database by logical `name` and archive `filename` (e.g. `"library"`,
    /// `"library.db"`). Replaces any existing entry with the same `name`.
    pub fn register_store(&self, name: impl Into<String>, filename: impl Into<String>, source: StoreSource) {
        let name = name.into();
        let filename = filename.into();
        let mut stores = self.stores.lock();
        stores.retain(|s| !s.name.eq_ignore_ascii_case(&name));
        stores.push(RegisteredStore {
            name,
            filename,
            source,
        });
    }

    /// Registers an additional relative config file to include when present.
    pub fn register_file(&self, rel_path: impl Into<String>) {
        let rel_path = rel_path.into();
        if is_excluded_rel_path(&rel_path) {
            return;
        }
        let mut files = self.files.lock();
        if !files.iter().any(|existing| existing == &rel_path) {
            files.push(rel_path);
        }
    }

    /// Registers an additional relative config directory to walk and include when present.
    pub fn register_dir(&self, rel_path: impl Into<String>) {
        let rel_path = rel_path.into();
        if is_excluded_rel_path(&rel_path) {
            return;
        }
        let mut dirs = self.dirs.lock();
        if !dirs.iter().any(|existing| existing == &rel_path) {
            dirs.push(rel_path);
        }
    }

    pub fn stores(&self) -> Vec<RegisteredStore> {
        self.stores.lock().clone()
    }

    pub fn files(&self) -> Vec<String> {
        self.files.lock().clone()
    }

    pub fn dirs(&self) -> Vec<String> {
        self.dirs.lock().clone()
    }
}

/// Returns `true` if `rel` is malformed, traversal-unsafe, or names an excluded cache, staging,
/// session, recovery-code, log, or SQLite sidecar artifact.
pub fn is_excluded_rel_path(rel: &str) -> bool {
    if rel.is_empty()
        || rel.contains('\0')
        || rel.contains('\\')
        || rel.starts_with('/')
        || rel.ends_with('/')
    {
        return true;
    }

    let mut first = true;
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return true;
        }
        if first && seg.contains(':') {
            return true;
        }
        first = false;

        let lower = seg.to_ascii_lowercase();
        if EXCLUDED_SEGMENTS.contains(&lower.as_str()) {
            return true;
        }
        if EXCLUDED_PREFIXES.iter().any(|prefix| lower.starts_with(prefix)) {
            return true;
        }
        if lower.contains(".owner.") || EXCLUDED_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix)) {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_music_graph_file_is_ever_backed_up() {
        let reg = BackupRegistry::with_defaults();
        let graph = crate::services::radio::open_music_graph_store::GRAPH_FILENAME;
        assert!(
            !reg.files()
                .iter()
                .any(|f| f == graph || f.ends_with(".octograph")),
            "{:?}",
            reg.files()
        );
        assert!(
            !reg.dirs().iter().any(|d| d == "data" || d.starts_with("data/")),
            "{:?}",
            reg.dirs()
        );
        assert!(
            reg.files().iter().any(|f| f == "open-music-graph-overlay.json"),
            "the learned links stay backed up"
        );
    }

    #[test]
    fn exclusions_reject_caches_runtime_files_sidecars_and_traversals() {
        for bad in [
            "backups",
            "backups/2026-12-01-000000/library.db",
            "pending-restore",
            "pending-restore/ready.json",
            "before-restore-2026-12-01-000000/settings.json",
            "prefetch/song.flac",
            "preview-copies/clip.mp3",
            "cover-cache/abc.jpg",
            "covers/abc.jpg",
            "heard-samples/sample.wav",
            "crash-reports/panic.json",
            "update/release.json",
            "browse-sessions.json",
            "admin-recovery-code",
            "server.log",
            "library.db-wal",
            "library.db-shm",
            "library.db.wal",
            "library.db.shm",
            "library.db.lock",
            "library.db.owner",
            "library.db.owner.abc123.1",
            "library.gen",
            "settings.json.tmp",
            "library.db.before-migration",
            "../etc/passwd",
            "/etc/passwd",
            "C:/Windows/win.ini",
            "octo-playlists\\a.m3u",
        ] {
            assert!(is_excluded_rel_path(bad), "expected excluded: {bad}");
        }

        for good in [
            "settings.json",
            "family.key",
            "places.bin",
            "octo-playlists/favorites.m3u8",
            "listening/2026-12.jsonl",
        ] {
            assert!(!is_excluded_rel_path(good), "expected allowed: {good}");
        }
    }

    #[test]
    fn default_registry_contains_core_files_and_no_excluded_entries() {
        let reg = BackupRegistry::with_defaults();
        for f in reg.files() {
            assert!(!is_excluded_rel_path(&f), "default file excluded: {f}");
        }
        for d in reg.dirs() {
            assert!(!is_excluded_rel_path(&d), "default dir excluded: {d}");
        }
        assert!(reg.files().contains(&"settings.json".to_string()));
        assert!(reg.files().contains(&"bad-copies.json".to_string()));
        assert!(reg.files().contains(&"family.key".to_string()));
        assert!(reg.dirs().contains(&"octo-playlists".to_string()));
        assert!(reg.dirs().contains(&"listening".to_string()));
    }
}
