//! The playlist step that runs after the scan, Navidrome's `phasePlaylists`: with
//! `OwnLibrary:AutoImportPlaylists` on and an admin to own them, the `.m3u`, `.m3u8` and `.nsp`
//! files in the folders the scan indexed (only the folders `OwnLibrary:PlaylistsPath` names,
//! never a dot file) become playlists of the first admin. A folder is listed again only when its
//! time changed since the last step; every known playlist file is looked at each step and read
//! again when its size or time changed. An unchanged `.m3u` whose last import left entries that
//! matched no song is resolved again when the library changed, so songs added later join it; an
//! `.nsp` is read again only when the file changed. One step builds each library's case-ignoring
//! path map at most once.
//!
//! A file's playlist keeps its own name, comment, owner and sharing once made; the file refills its
//! songs or rules. A removed file leaves its playlist as it is; once the playlist is gone too, the
//! file's row goes. A playlist the owner deleted comes back only when its file changes. Entries
//! that match no song are skipped and named in the log when the file changed; a later read of the
//! same file logs one line, and only when the count moved. An `.m3u` over 5 MB, or a file whose
//! contents Octo can't read, is refused once with a log line and read again only when it changes.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use chrono::{SecondsFormat, Utc};
use octo_core::settings::SettingsStore;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tracing::{info, warn};

use super::glob::folder_allowed;
use super::m3u;
use super::nsp::{self, PlaylistRefs};
use super::resolve::{self, Folded, Library, Resolved};
use super::store::{self, Content, FileRow, ImportWrite, Imported, PlaylistRef};
use crate::services::accounts::AccountService;
use crate::services::manage::rules::RULES_MAX_BYTES;
use crate::services::own_library::service::OwnLibraryService;
use crate::services::own_library::skips::AUDIO_0_65_0;
use crate::services::user_data::UserDataService;

/// What one step did, for the log and for tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepReport {
    /// Why nothing was imported, when nothing could be.
    pub held: Option<&'static str>,
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub unchanged: Vec<String>,
    /// Files the step could not import, with why.
    pub failed: Vec<(String, String)>,
    /// Entries that matched no song in a file read because it changed (each named in the log): the
    /// playlist file and the entry's path.
    pub not_found: Vec<(String, String)>,
    /// Unchanged files read again for their unmatched entries, with how many still match no song
    /// (the log gets one line, and only when that count moved).
    pub still_missing: Vec<(String, usize)>,
    /// How many case-ignoring library maps the step built.
    pub folded_builds: usize,
    /// How many rows of files whose file and playlist are both gone the step dropped.
    pub forgotten: usize,
}

/// The largest `.m3u` the step reads; a bigger one is refused with a log line.
pub const M3U_MAX_BYTES: i64 = 5 * 1024 * 1024;

pub const HELD_OFF: &str = "Playlists will not be imported, AutoImportPlaylists is set to false";
pub const HELD_NO_ADMIN: &str = "Playlists will not be imported, as there are no admin users yet. They will be imported automatically once an admin user is created.";
pub const HELD_NO_LIBRARY: &str = "Playlists will not be imported until Octo's own library is open.";

#[derive(Default)]
struct Memory {
    /// Each indexed folder's time when it was last listed, by library and path.
    folders: HashMap<(i64, Vec<u8>), i64>,
    /// The `PlaylistsPath` the folder times were listed under.
    playlists_path: Option<String>,
    /// Every playlist file found, absolute.
    files: BTreeSet<String>,
    /// The library's commit count at the last step.
    commits: Option<u64>,
    /// Files refused for what they hold (too big, rules Octo can't read), with their size and
    /// time then: read again only once the file changes, so the refusal is logged once.
    refused: HashMap<String, Stat>,
}

/// The playlist step and what it remembers between runs.
pub struct PlaylistFiles {
    own_library: Arc<OwnLibraryService>,
    user_data: Arc<UserDataService>,
    accounts: Arc<AccountService>,
    settings: Arc<SettingsStore>,
    memory: Mutex<Memory>,
}

/// A playlist file's size and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stat {
    size: i64,
    mtime_ns: i64,
}

fn stat_of(path: &str) -> Option<Stat> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| i64::try_from(since.as_nanos()).unwrap_or(i64::MAX));
    Some(Stat {
        size: i64::try_from(meta.len()).unwrap_or(i64::MAX),
        mtime_ns,
    })
}

fn is_playlist_name(name: &str) -> bool {
    !name.starts_with('.')
        && m3u::extension(name).is_some_and(|ext| matches!(ext.as_str(), "m3u" | "m3u8" | "nsp"))
}

fn is_nsp(path: &str) -> bool {
    m3u::extension(path).as_deref() == Some("nsp")
}

/// Navidrome's `IsAudioFile`: an audio file's extension.
pub fn is_audio(entry: &str) -> bool {
    m3u::extension(entry).is_some_and(|ext| AUDIO_0_65_0.contains(&ext.as_str()))
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn stem(path: &str) -> String {
    let name = file_name(path);
    match name.rfind('.') {
        Some(dot) => name[..dot].to_string(),
        None => name.to_string(),
    }
}

fn folder_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(at) => &path[..at],
        None => ".",
    }
}

fn folder_abs(library: &Library, rel: &octo_library::LibPath) -> String {
    if rel.is_root() {
        library.root.clone()
    } else if library.root == "/" {
        format!("/{}", rel.display())
    } else {
        format!("{}/{}", library.root, rel.display())
    }
}

fn now_utc() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// What every import of one step shares.
struct Step<'a> {
    library: &'a octo_store::Store,
    libraries: &'a [Library],
    owner: &'a str,
    /// Whether a new `.m3u` playlist is public (`DefaultPlaylistPublicVisibility`).
    public: bool,
    folded: Arc<Folded>,
}

/// Why an `.m3u` is read: its file changed (or was never imported), or it is unchanged and read
/// again for the entries that matched no song last time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    Changed,
    Misses { before: i64 },
}

/// How an import ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Done,
    /// Refused for what the file holds: not read again until it changes.
    Refused,
}

/// Playlist rules may name the owner's playlists and public ones, never the file's own playlist
/// and never a smart playlist that names another in turn (Octo's one level of nesting).
struct Refs<'a> {
    owner: &'a str,
    own_id: Option<&'a str>,
    playlists: &'a HashMap<String, PlaylistRef>,
    files: &'a HashMap<String, FileRow>,
}

impl Refs<'_> {
    fn usable(&self, id: &str) -> Option<String> {
        if self.own_id == Some(id) {
            return None;
        }
        let found = self.playlists.get(id)?;
        let reachable = found.public || found.owner.trim().eq_ignore_ascii_case(self.owner.trim());
        (reachable && !(found.smart && found.uses_playlists)).then(|| found.id.clone())
    }
}

impl PlaylistRefs for Refs<'_> {
    fn by_id(&self, id: &str) -> Option<String> {
        self.usable(id)
    }

    fn by_path(&self, path: &str) -> Option<String> {
        use unicode_normalization::UnicodeNormalization;
        let nfc: String = path.nfc().collect();
        let nfd: String = path.nfd().collect();
        [path.to_string(), nfc, nfd]
            .iter()
            .find_map(|variant| self.files.get(variant))
            .and_then(|row| self.usable(&row.playlist_id))
    }
}

impl PlaylistFiles {
    pub fn new(
        own_library: Arc<OwnLibraryService>,
        user_data: Arc<UserDataService>,
        accounts: Arc<AccountService>,
        settings: Arc<SettingsStore>,
    ) -> PlaylistFiles {
        PlaylistFiles {
            own_library,
            user_data,
            accounts,
            settings,
            memory: Mutex::new(Memory::default()),
        }
    }

    pub fn own_library(&self) -> &Arc<OwnLibraryService> {
        &self.own_library
    }

    /// Makes the next step see the library as changed, as a commit with no new songs would.
    #[cfg(test)]
    async fn forget_commits(&self) {
        self.memory.lock().await.commits = None;
    }

    /// The first admin, by when the account was made, as Navidrome's `FindFirstAdmin`.
    async fn first_admin(&self) -> Option<String> {
        match self.accounts.list_users().await {
            Ok(users) => users
                .into_iter()
                .find(|user| user.is_admin)
                .map(|user| user.username),
            Err(error) => {
                warn!("Playlists: the accounts could not be read: {error}");
                None
            }
        }
    }

    /// One playlist step.
    pub async fn run_once(&self) -> StepReport {
        let mut report = StepReport::default();
        let own = self.settings.current().own_library.clone();
        if !own.auto_import_playlists {
            report.held = Some(HELD_OFF);
            return report;
        }
        let Some(library) = self.own_library.live_store() else {
            report.held = Some(HELD_NO_LIBRARY);
            return report;
        };
        let Some(owner) = self.first_admin().await else {
            warn!("{HELD_NO_ADMIN}");
            report.held = Some(HELD_NO_ADMIN);
            return report;
        };
        let commits = self.own_library.state().get().commits;
        let read = library
            .read(|conn| Ok((resolve::libraries(conn)?, resolve::folders(conn)?)))
            .await;
        let (libraries, folders) = match read {
            Ok(found) => found,
            Err(error) => {
                warn!("Playlists: the library could not be read: {error}");
                report.held = Some(HELD_NO_LIBRARY);
                return report;
            }
        };
        let mut memory = self.memory.lock().await;
        if memory.playlists_path.as_deref() != Some(own.playlists_path.as_str()) {
            memory.folders.clear();
            memory.playlists_path = Some(own.playlists_path.clone());
        }
        let roots: HashMap<i64, &Library> = libraries.iter().map(|library| (library.lib, library)).collect();
        let mut seen = HashMap::with_capacity(folders.len());
        let mut to_list = Vec::new();
        let mut allowed_folders = BTreeSet::new();
        for folder in &folders {
            let Some(library) = roots.get(&folder.lib) else {
                continue;
            };
            if !folder_allowed(&own.playlists_path, &folder.rel.display()) {
                continue;
            }
            let abs = folder_abs(library, &folder.rel);
            allowed_folders.insert(abs.clone());
            let key = (folder.lib, folder.rel.as_bytes().to_vec());
            if memory.folders.get(&key) != Some(&folder.mtime_ns) {
                to_list.push(abs);
            }
            seen.insert(key, folder.mtime_ns);
        }
        let known: Vec<String> = memory.files.iter().cloned().collect();
        let listed = tokio::task::spawn_blocking(move || list_and_stat(&to_list, &known)).await;
        let (found, stats) = match listed {
            Ok(found) => found,
            Err(error) => {
                warn!("Playlists: the music folder could not be listed: {error}");
                return report;
            }
        };
        memory.files = found
            .into_iter()
            .filter(|path| allowed_folders.contains(folder_of(path)))
            .collect();
        memory.folders = seen;
        let library_changed = memory.commits != Some(commits);
        let files: Vec<String> = memory.files.iter().cloned().collect();
        let mut refused = std::mem::take(&mut memory.refused);
        refused.retain(|path, stat| stats.get(path) == Some(&*stat));
        drop(memory);

        let (mut rows, mut playlists) = match store::load(self.user_data.store()).await {
            Ok(loaded) => loaded,
            Err(error) => {
                warn!("Playlists: the playlists could not be read: {error}");
                self.memory.lock().await.refused = refused;
                return report;
            }
        };
        report.forgotten = self.forget_gone(&rows, &playlists, &stats).await;
        let step = Step {
            library: &library,
            libraries: &libraries,
            owner: &owner,
            public: own.default_playlist_public_visibility,
            folded: Arc::new(Folded::default()),
        };
        let (m3us, nsps): (Vec<String>, Vec<String>) = files.into_iter().partition(|path| !is_nsp(path));
        for path in m3us {
            let Some(stat) = stats.get(&path).copied() else {
                continue;
            };
            if refused.contains_key(&path) {
                continue;
            }
            let row = rows.get(&path);
            let playlist_there = row.is_some_and(|row| playlists.contains_key(&row.playlist_id));
            let same_file = row.is_some_and(|row| row.size == stat.size && row.mtime_ns == stat.mtime_ns);
            if row.is_some_and(|row| !row.sync) && playlist_there {
                continue;
            }
            let reading = match row {
                Some(row) if same_file => {
                    if !playlist_there || !library_changed || row.missing == 0 {
                        continue;
                    }
                    Reading::Misses { before: row.missing }
                }
                _ => Reading::Changed,
            };
            if self.import_m3u(&step, &path, stat, reading, &mut report).await == Outcome::Refused {
                refused.insert(path, stat);
            }
        }
        report.folded_builds = step.folded.builds();
        if !nsps.is_empty() {
            match store::load(self.user_data.store()).await {
                Ok((fresh_rows, fresh_playlists)) => {
                    rows = fresh_rows;
                    playlists = fresh_playlists;
                }
                Err(error) => warn!("Playlists: the playlists could not be read again: {error}"),
            }
        }
        for path in nsps {
            let Some(stat) = stats.get(&path).copied() else {
                continue;
            };
            if refused.contains_key(&path) {
                continue;
            }
            let row = rows.get(&path);
            let same_file = row.is_some_and(|row| row.size == stat.size && row.mtime_ns == stat.mtime_ns);
            if same_file || row.is_some_and(|row| !row.sync && playlists.contains_key(&row.playlist_id)) {
                continue;
            }
            let refs = Refs {
                owner: &owner,
                own_id: row.map(|row| row.playlist_id.as_str()),
                playlists: &playlists,
                files: &rows,
            };
            if self.import_nsp(&step, &path, stat, &refs, &mut report).await == Outcome::Refused {
                refused.insert(path, stat);
            }
        }
        let mut memory = self.memory.lock().await;
        memory.commits = Some(commits);
        memory.refused = refused;
        drop(memory);
        let changed = report.added.len() + report.updated.len();
        if changed > 0 {
            info!("Playlists: finished refreshing playlists, {changed} refreshed");
        }
        report
    }

    /// Drops the rows whose playlist is gone and whose file is gone from the disk.
    async fn forget_gone(
        &self,
        rows: &HashMap<String, FileRow>,
        playlists: &HashMap<String, PlaylistRef>,
        stats: &HashMap<String, Stat>,
    ) -> usize {
        let orphans: Vec<String> = rows
            .values()
            .filter(|row| !playlists.contains_key(&row.playlist_id) && !stats.contains_key(&row.path))
            .map(|row| row.path.clone())
            .collect();
        if orphans.is_empty() {
            return 0;
        }
        let gone = tokio::task::spawn_blocking(move || {
            orphans
                .into_iter()
                .filter(|path| stat_of(path).is_none())
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        match store::forget(self.user_data.store(), gone).await {
            Ok(count) => count,
            Err(error) => {
                warn!("Playlists: the rows of removed playlist files could not be dropped: {error}");
                0
            }
        }
    }

    async fn import_m3u(
        &self,
        step: &Step<'_>,
        path: &str,
        stat: Stat,
        reading: Reading,
        report: &mut StepReport,
    ) -> Outcome {
        if stat.size > M3U_MAX_BYTES {
            let why = format!(
                "The playlist file is {} MB; Octo reads playlist files up to 5 MB.",
                stat.size.unsigned_abs().div_ceil(1024 * 1024)
            );
            warn!("Playlists: {path} not imported: {why}");
            report.failed.push((path.to_string(), why));
            return Outcome::Refused;
        }
        let bytes = match read_file(path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                warn!("Playlists: could not read {path}: {error}");
                report.failed.push((path.to_string(), error));
                return Outcome::Done;
            }
        };
        let hash = hex::encode(Sha256::digest(&bytes));
        let parsed = m3u::parse(&m3u::decode(&bytes), &is_audio);
        let name = match parsed.name.clone() {
            Some(name) if name.is_empty() => now_utc(),
            Some(name) => name,
            None => stem(path),
        };
        let entries = parsed.entries.clone();
        let folder = folder_of(path).to_string();
        let libs = step.libraries.to_vec();
        let folded = Arc::clone(&step.folded);
        let resolved = step
            .library
            .read(move |conn| resolve::resolve_entries(conn, folded, &libs, &folder, &entries))
            .await;
        let resolved = match resolved {
            Ok(resolved) => resolved,
            Err(error) => {
                warn!("Playlists: could not look up the songs of {path}: {error}");
                report.failed.push((path.to_string(), error.to_string()));
                return Outcome::Done;
            }
        };
        let mut songs = Vec::with_capacity(resolved.len());
        let mut missing = 0usize;
        for (entry, result) in parsed.entries.iter().zip(resolved) {
            let abs = match result {
                Resolved::Song(id) => {
                    songs.push(id);
                    continue;
                }
                Resolved::NotInLibrary(abs) | Resolved::NotFound(abs) => abs,
            };
            missing += 1;
            if reading == Reading::Changed {
                warn!("Playlists: path in playlist {name} not found: {entry} ({abs})");
                report.not_found.push((path.to_string(), entry.clone()));
            }
        }
        if let Reading::Misses { before } = reading {
            report.still_missing.push((path.to_string(), missing));
            if i64::try_from(missing).ok() != Some(before) {
                info!("Playlists: {missing} entries in {path} still match no song");
            }
        }
        let write = ImportWrite {
            path: path.to_string(),
            size: stat.size,
            mtime_ns: stat.mtime_ns,
            hash,
            owner: step.owner.to_string(),
            name,
            comment: format!("Auto-imported from '{}'", file_name(path)),
            public: step.public,
            content: Content::Songs(songs),
            missing: i64::try_from(missing).unwrap_or(i64::MAX),
            now_utc: now_utc(),
        };
        self.note(
            path,
            store::write_import(self.user_data.store(), write).await,
            report,
        );
        Outcome::Done
    }

    async fn import_nsp(
        &self,
        step: &Step<'_>,
        path: &str,
        stat: Stat,
        refs: &Refs<'_>,
        report: &mut StepReport,
    ) -> Outcome {
        let bytes = match read_file(path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                warn!("Playlists: could not read {path}: {error}");
                report.failed.push((path.to_string(), error));
                return Outcome::Done;
            }
        };
        let hash = hex::encode(Sha256::digest(&bytes));
        let parsed = match nsp::parse(&m3u::decode(&bytes), refs, true) {
            Ok(parsed) => parsed,
            Err(error) => {
                warn!("Playlists: error parsing smart playlist {path}: {error}");
                report.failed.push((path.to_string(), error.0));
                return Outcome::Refused;
            }
        };
        let rules = parsed.rules.to_value().to_string();
        if rules.len() > RULES_MAX_BYTES {
            let why = crate::services::manage::rules::words::TOO_LONG.to_string();
            warn!("Playlists: smart playlist {path} not imported: {why}");
            report.failed.push((path.to_string(), why));
            return Outcome::Refused;
        }
        let write = ImportWrite {
            path: path.to_string(),
            size: stat.size,
            mtime_ns: stat.mtime_ns,
            hash,
            owner: step.owner.to_string(),
            name: parsed
                .name
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| stem(path)),
            comment: parsed
                .comment
                .filter(|comment| !comment.is_empty())
                .unwrap_or_else(|| format!("Auto-imported from '{}'", file_name(path))),
            public: parsed.public.unwrap_or(step.public),
            content: Content::Rules(rules),
            missing: 0,
            now_utc: now_utc(),
        };
        self.note(
            path,
            store::write_import(self.user_data.store(), write).await,
            report,
        );
        Outcome::Done
    }

    fn note(
        &self,
        path: &str,
        outcome: Result<Imported, crate::services::user_data::UserDataError>,
        report: &mut StepReport,
    ) {
        match outcome {
            Ok(Imported::Added(id)) => {
                info!("Playlists: added playlist {id} from {path}");
                report.added.push(id);
            }
            Ok(Imported::Updated(id)) => {
                info!("Playlists: updated playlist {id} from {path}");
                report.updated.push(id);
            }
            Ok(Imported::Unchanged(id) | Imported::NotSynced(id)) => report.unchanged.push(id),
            Err(error) => {
                warn!("Playlists: could not save the playlist of {path}: {error}");
                report.failed.push((path.to_string(), error.to_string()));
            }
        }
    }
}

async fn read_file(path: &str) -> Result<Vec<u8>, String> {
    let path = path.to_string();
    match tokio::task::spawn_blocking(move || std::fs::read(&path)).await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// Lists the folders for playlist files and stats every file found there and every file known
/// before. Returns the files that are there now and their stats.
fn list_and_stat(folders: &[String], known: &[String]) -> (BTreeSet<String>, HashMap<String, Stat>) {
    let mut found: BTreeSet<String> = BTreeSet::new();
    let listed: BTreeSet<&str> = folders.iter().map(String::as_str).collect();
    for folder in folders {
        let Ok(entries) = std::fs::read_dir(Path::new(folder)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_playlist_name(&name) {
                found.insert(if folder == "/" {
                    format!("/{name}")
                } else {
                    format!("{folder}/{name}")
                });
            }
        }
    }
    for path in known {
        if !listed.contains(folder_of(path)) {
            found.insert(path.clone());
        }
    }
    let mut stats = HashMap::with_capacity(found.len());
    found.retain(|path| match stat_of(path) {
        Some(stat) => {
            stats.insert(path.clone(), stat);
            true
        }
        None => false,
    });
    (found, stats)
}

#[cfg(test)]
#[path = "phase_tests.rs"]
mod tests;
