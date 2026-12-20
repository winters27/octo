//! Everything Octo keeps in its config folder, and whether a backup holds it. A file or folder is
//! reached through [`ConfigFolder::join`] or [`at`], which take only names in [`ENTRIES`], so
//! nothing new is kept without saying whether a backup must hold it.
//! A backup copies the folders, then the files in [`ENTRIES`]' order, then the databases, while Octo
//! runs on. So a file that says what was already done comes before what it was done to, and what
//! names something (a song id, a member) before the file that knows it.

use std::ops::Deref;
use std::path::{Path, PathBuf};

/// Whether a backup holds an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InBackup {
    /// People made or chose what is in it, or it took long to learn.
    Kept,
    /// [`InBackup::Kept`], holding a key: restored readable by its owner only.
    KeptSecret,
    /// A SQLite database, backed up through its own snapshot.
    Database,
    LeftOut(Why),
}

/// Why a backup leaves an entry out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Octo fetches, draws or reads it again by itself.
    MadeAgain,
    /// It describes files on this disk as a run left them: wrong beside another server's files or
    /// another day's, where it would move, undo or skip the wrong ones.
    DescribesThisDisk,
    /// It belongs to this running server: its sessions, logs, updates and backups.
    ThisServer,
}

/// One file or folder directly under the config folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub name: &'static str,
    pub folder: bool,
    pub in_backup: InBackup,
}

impl Entry {
    pub fn is_kept(&self) -> bool {
        matches!(self.in_backup, InBackup::Kept | InBackup::KeptSecret)
    }
}

const fn file(name: &'static str, in_backup: InBackup) -> Entry {
    Entry {
        name,
        folder: false,
        in_backup,
    }
}

const fn folder(name: &'static str, in_backup: InBackup) -> Entry {
    Entry {
        name,
        folder: true,
        in_backup,
    }
}

use InBackup::{Database, Kept, KeptSecret, LeftOut};
use Why::{DescribesThisDisk, MadeAgain, ThisServer};

pub const ENTRIES: &[Entry] = &[
    file("settings.json", Kept),
    file(".listenbrainz-library-plays-migrated", Kept),
    file("layout-caps.json", Kept),
    file("accounts.key", KeptSecret),
    file("family.key", KeptSecret),
    file("acoustid-link.json", KeptSecret),
    file("sendspin.json", KeptSecret),
    file("family-requests.json", Kept),
    file("family-saved.json", Kept),
    file("family-playlists.json", Kept),
    file("family-pool.json", Kept),
    file("family.json", Kept),
    file("imports-likes.json", Kept),
    file("imports.json", Kept),
    file("imports-trickle.json", Kept),
    file("imports-isrc.json", Kept),
    file("playlist-folders.json", Kept),
    folder("octo-playlists", Kept),
    file("generated-playlists.json", Kept),
    file("list-changed.json", Kept),
    folder("artist-images", Kept),
    folder("playlist-images", Kept),
    folder("station-images", Kept),
    file("lyrics-choices.json", Kept),
    file("rejections.json", Kept),
    file("library-answer-journal.json", Kept),
    file("library-actions.json", Kept),
    file("tag-edits.json", Kept),
    file("album-rules.json", Kept),
    file("trash-folders.json", Kept),
    file("keep-ready.json", Kept),
    file("chart-countries.json", Kept),
    folder("listening", Kept),
    file("lastfm-radio-state.json", Kept),
    file("radio-outcomes.json", Kept),
    file("open-music-graph-overlay.json", Kept),
    file("album-hearts.json", Kept),
    file("album-walks.json", Kept),
    file("upgrades.json", Kept),
    file("quality-upgrade.json", Kept),
    file("lidarr-pending.json", Kept),
    file("lidarr-albums.json", Kept),
    file("soulseek-holds.json", Kept),
    file("gate-parked.json", Kept),
    file("recent-placements.json", Kept),
    file("notice-queue.json", Kept),
    file("downloads-history.json", Kept),
    file("rejected-peers.json", Kept),
    file("bad-copies.json", Kept),
    file("stream-choices.json", Kept),
    file("refused-videos.json", Kept),
    file("other-takes.json", Kept),
    file("external-ids.json", Kept),
    file("review-sweep.json", Kept),
    file("youtube-check.json", Kept),
    file("identity-sweep.json", Kept),
    file("sonic-features.json", Kept),
    file("mornye-check.json", Kept),
    file("artist-countries.json", Kept),
    file("genre-names.json", Kept),
    file("animated-art.json", Kept),
    file("itunes-masters.json", Kept),
    file("apple-store.json", Kept),
    file("lastfm-key.json", Kept),
    file("places.bin", Kept),
    file("library.db", Database),
    file("accounts.db", Database),
    file("userdata.db", Database),
    folder("tag-writes", LeftOut(DescribesThisDisk)),
    folder("edit-runs", LeftOut(DescribesThisDisk)),
    file("edit-written-v2.json", LeftOut(DescribesThisDisk)),
    file("edit-written-v2.log", LeftOut(DescribesThisDisk)),
    file("edit-written.json", LeftOut(DescribesThisDisk)),
    file("library-witnesses.json", LeftOut(DescribesThisDisk)),
    file("health-undo.json", LeftOut(DescribesThisDisk)),
    file("tidy-run.json", LeftOut(DescribesThisDisk)),
    file("tidy-plan.json", LeftOut(DescribesThisDisk)),
    file("tidy-journal.jsonl", LeftOut(DescribesThisDisk)),
    file("genre-backfill.json", LeftOut(DescribesThisDisk)),
    file("genre-backfill-journal.jsonl", LeftOut(DescribesThisDisk)),
    file("explicit-backfill.json", LeftOut(DescribesThisDisk)),
    file("cover-upgrade.json", LeftOut(DescribesThisDisk)),
    file("cover-upgrade-journal.jsonl", LeftOut(DescribesThisDisk)),
    folder("cover-upgrade-found", LeftOut(DescribesThisDisk)),
    folder("cover-backups", LeftOut(DescribesThisDisk)),
    file("lyrics-library.json", LeftOut(DescribesThisDisk)),
    file("lyrics-undo.jsonl", LeftOut(DescribesThisDisk)),
    file("stream-plays.json", LeftOut(MadeAgain)),
    file("mix-draws.json", LeftOut(MadeAgain)),
    file("transition-profiles.json", LeftOut(MadeAgain)),
    folder("transition-profiles", LeftOut(MadeAgain)),
    file("info-cache.db", LeftOut(MadeAgain)),
    folder("artist-info", LeftOut(MadeAgain)),
    folder("prefetch", LeftOut(MadeAgain)),
    folder("preview-copies", LeftOut(MadeAgain)),
    folder("heard-samples", LeftOut(MadeAgain)),
    folder("cover-cache", LeftOut(MadeAgain)),
    folder("covers", LeftOut(MadeAgain)),
    file("octo-music-graph-v1.octograph", LeftOut(MadeAgain)),
    file(".octo-music-graph.tmp", LeftOut(MadeAgain)),
    file(".octo-music-graph.dl.tmp", LeftOut(MadeAgain)),
    file("browse-sessions.json", LeftOut(ThisServer)),
    file("admin-recovery-code", LeftOut(ThisServer)),
    file("server.log", LeftOut(ThisServer)),
    folder("crash-reports", LeftOut(ThisServer)),
    folder("update", LeftOut(ThisServer)),
    folder("backups", LeftOut(ThisServer)),
    folder("pending-restore", LeftOut(ThisServer)),
    file("restore-result.json", LeftOut(ThisServer)),
];

/// The entry called `name`.
pub fn entry(name: &str) -> Option<&'static Entry> {
    ENTRIES.iter().find(|entry| entry.name == name)
}

/// The entry something found in the config folder belongs to: itself, a database's generations
/// and sidecars, a log that was rolled, or a copy being written or set aside.
pub fn entry_of(found: &str) -> Option<&'static Entry> {
    if found.starts_with("before-restore-")
        || found.starts_with(".pending-restore-tmp-")
        || found.starts_with("pending-restore.failed-")
    {
        return entry("pending-restore");
    }
    entry(found).or_else(|| {
        ENTRIES.iter().filter(|entry| !entry.folder).find(|entry| {
            let of_database = entry.name.strip_suffix(".db").is_some_and(|stem| {
                found
                    .strip_prefix(stem)
                    .and_then(|rest| rest.strip_prefix('.'))
                    .is_some_and(|rest| {
                        rest.starts_with("gen") || rest.starts_with(|c: char| c.is_ascii_digit())
                    })
            });
            of_database
                || found
                    .strip_prefix(entry.name)
                    .is_some_and(|rest| rest.starts_with(['.', '-']))
        })
    })
}

/// `<folder>/<name>`, for a `name` in [`ENTRIES`].
///
/// # Panics
///
/// In a debug build (every test), when `name` is not in [`ENTRIES`].
pub fn at(folder: &Path, name: &str) -> PathBuf {
    if entry(name).is_none() {
        let unlisted = format!(
            "'{name}' is not in services::config_folder::ENTRIES. Add it there and say whether a \
             backup holds it: Kept when people made or chose what is in it or it took long to \
             learn, KeptSecret when it holds a key, LeftOut(why) otherwise."
        );
        debug_assert!(false, "{unlisted}");
        tracing::error!("{unlisted}");
    }
    folder.join(name)
}

/// Octo's config folder, whose files and folders are named in [`ENTRIES`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFolder(PathBuf);

impl ConfigFolder {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    /// [`at`] in this folder, in place of [`Path::join`].
    pub fn join(&self, name: &str) -> PathBuf {
        at(&self.0, name)
    }
}

impl Deref for ConfigFolder {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for ConfigFolder {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
#[path = "config_folder_tests.rs"]
mod tests;
