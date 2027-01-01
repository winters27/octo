//! The local library: `.mappings.json` in the download directory, and the Subsonic scan trigger.
//!
//! The file is written atomically (`.mappings.json.tmp`, then a rename), and a file that does not
//! parse is moved aside to `.mappings.json.corrupt-<UtcTicks>` and the service starts empty,
//! rather than failing every caller until the file is fixed by hand.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use indexmap::IndexMap;
use octo_core::common::dotnet::{self, eq_ignore_case, escape_data_string};
use octo_core::common::{CatalogNames, LayoutValues, PathHelper, SongIdentity};
use octo_core::fingerprint::heart_gate::{HeardRecord, HeardRecording, HeardSource};
use octo_core::fingerprint::verification::marks_octo_plays;
use octo_core::json::{self, datetime};
use octo_core::models::domain::Song;
use octo_core::models::subsonic::ScanStatus;
use octo_core::settings::SettingsStore;
use parking_lot::Mutex;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use tracing::{debug, error, info, warn};

use super::ILocalLibraryService;
use super::i_local_library_service::{ParsedExternalId, ParsedSongId};
use super::scan_wait::ScanHold;
use crate::services::common::MusicFolder;
use crate::services::family::NavidromeAdmin;
use crate::services::framework::DotnetDictionary;
use crate::services::gate::{
    Exit, GateCancel, GateParts, GatedFsError, LoopOutcome, Park, PassSet, RootMatch, RootSend, RootSignal,
    TargetSet, UNROOTED, Unlocked, gated_fs, root_channel,
};
#[cfg(test)]
use crate::services::gate::{FileOps, OpPath, OsErrno, RootFileError};
use crate::services::own_library::service::OwnLibraryService;
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::state_file;
use crate::services::subsonic::NavidromeIdentityService;
use crate::services::subsonic::navidrome_version::ServerInfo;

/// Represents the mapping between an external song and its local file
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct LocalSongMapping {
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub external_provider: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub external_id: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub local_path: String,
    pub local_subsonic_id: Option<String>,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub title: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub artist: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub album: String,
    #[serde(with = "datetime::utc")]
    pub downloaded_at: DateTime<Utc>,

    /// Who delivered this file, when it came from Soulseek. Optional, so mappings
    /// written before this existed still load.
    pub source_peer: Option<String>,
    pub source_file: Option<String>,

    /// The MusicBrainz recording a fingerprint confirmed this file is. Optional, like
    /// `source_peer`; it is what lets a later download of the same recording replace this file
    /// rather than sit beside it.
    pub music_brainz_recording_id: Option<String>,

    /// What the file was likely made from when its spectrum said it is a lossy file converted to
    /// lossless ("about 128 kbps MP3"). Optional, like `source_peer`; None for a genuine file and
    /// for every mapping written before the check existed.
    pub transcoded_from: Option<String>,

    /// What its sound proved the file is when that is less than a recording: "as heard", "as
    /// heard on YouTube", "version not proven" or "kept by you, version not proven". Written only
    /// when set, so a mapping without it is written as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof_mark: Option<String>,

    /// The hearts and plays whose own gate passed this file, with what they heard. Written only
    /// when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heart: Option<KeptHeart>,

    /// What the file layout's names were filled from when Octo placed the file, so the Tidy's
    /// File layout task files it again from the same names. Written only when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<LayoutValues>,

    /// What the catalog calls the song, when Octo filed it under its names in their own language
    /// (`title`, `artist` and `album` are those). Written only when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_names: Option<CatalogNames>,
}

/// The hearts and plays a file was kept for: who, the recording their gate judged it against, and
/// for a file kept as heard what they heard and the file's own print, so a later check of it sends
/// one lookup and runs no `fpcalc`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct KeptHeart {
    /// The people whose own gate passed the file.
    pub users: Vec<String>,
    /// R, the recording the file was judged against.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording: Option<HeardRecording>,
    /// What the person heard of the song.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heard: Option<HeardRecord>,
    /// The file is the very audio that played, or its master, and no clear reading said which
    /// recording it is.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub as_heard: bool,
    /// The file's compressed print and the seconds it covers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub print: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seconds: Option<i32>,
    /// The heard record is Octo's own imitation of a play, not a listen. Written only when true;
    /// an older build that drops it keeps the mapping's mark ("as Octo plays it"), which says the
    /// same.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub server_made: bool,
}

impl KeptHeart {
    /// Whether `user` is one of the people this file was kept for.
    pub fn is_for(&self, user: &str) -> bool {
        self.users
            .iter()
            .any(|known| eq_ignore_case(known.trim(), user.trim()))
    }
}

impl LocalSongMapping {
    /// The catalog's name for one of the file's, or the file's own where Octo changed none.
    fn in_the_catalog<'a>(&'a self, name: impl Fn(&'a CatalogNames) -> &'a String, own: &'a str) -> &'a str {
        self.catalog_names
            .as_ref()
            .map(name)
            .filter(|name| !name.is_empty())
            .map_or(own, String::as_str)
    }

    pub fn catalog_title(&self) -> &str {
        self.in_the_catalog(|names| &names.title, &self.title)
    }

    pub fn catalog_artist(&self) -> &str {
        self.in_the_catalog(|names| &names.artist, &self.artist)
    }

    pub fn catalog_album(&self) -> &str {
        self.in_the_catalog(|names| &names.album, &self.album)
    }

    /// Whether Octo filed the song under names of its own language that are not the catalog's.
    pub fn is_renamed(&self) -> bool {
        self.catalog_names.as_ref().is_some_and(CatalogNames::changed_any)
    }

    /// The version this mapping is of, beside the song's other versions: the heard identity of a
    /// file kept as heard (the video that played, or the copy and when it was ready), else the
    /// recording the file was proven to be. None for a mapping with neither, which keeps the
    /// song's plain key.
    pub fn version(&self) -> Option<String> {
        if let Some(heard) = self
            .heart
            .as_ref()
            .filter(|heart| heart.as_heard)
            .and_then(|heart| heart.heard.as_ref())
        {
            return Some(heard_identity(&heard.source));
        }
        self.music_brainz_recording_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| format!("recording:{}", id.to_ascii_lowercase()))
    }

    /// The key this mapping is saved under: `provider:id`, with its version after a `#` when it
    /// has one, so two versions of one song are two mappings.
    pub fn key(&self) -> String {
        let plain = format!("{}:{}", self.external_provider, self.external_id);
        match self.version() {
            Some(version) => format!("{plain}#{version}"),
            None => plain,
        }
    }

    /// Whether the file is kept as heard, kept anyway, or otherwise carries no proven recording:
    /// never the same song as another file by its name alone.
    pub fn kept_unproven(&self) -> bool {
        self.heart.as_ref().is_some_and(|heart| heart.as_heard)
            || self.proof_mark.as_deref().is_some_and(|mark| {
                mark.starts_with("as heard") || mark.starts_with("kept by you") || marks_octo_plays(mark)
            })
    }

    /// Settles whether the kept heart's record is Octo's own: the heart's own field says so, or the
    /// mapping's mark does. The heart's heard record then says the same.
    pub fn read_provenance(&mut self) {
        let marked = self.proof_mark.as_deref().is_some_and(marks_octo_plays);
        if let Some(heart) = self.heart.as_mut() {
            heart.server_made |= marked;
            if let Some(heard) = heart.heard.as_mut() {
                heard.server_made = heart.server_made;
            }
        }
    }

    pub(super) fn is_song(&self, provider: &str, external_id: &str) -> bool {
        self.external_provider == provider && self.external_id == external_id
    }
}

/// The identity of one heard source, as a mapping keys a file kept as heard.
pub fn heard_identity(source: &HeardSource) -> String {
    match source {
        HeardSource::Video { id, .. } => format!("video:{id}"),
        HeardSource::Copy { key, ready_at, .. } => {
            format!("copy:{key}@{}", ready_at.map_or(0, |at| at.timestamp_millis()))
        }
        HeardSource::Library { path } | HeardSource::Acquired { path } => {
            format!("file:{}", full_path_or_self(path))
        }
    }
}

impl Default for LocalSongMapping {
    fn default() -> Self {
        LocalSongMapping {
            external_provider: String::new(),
            external_id: String::new(),
            local_path: String::new(),
            local_subsonic_id: None,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            // The earliest date, which the mappings file writes without a `Z`.
            downloaded_at: datetime::min_value(),
            source_peer: None,
            source_file: None,
            music_brainz_recording_id: None,
            transcoded_from: None,
            proof_mark: None,
            heart: None,
            layout: None,
            catalog_names: None,
        }
    }
}

/// The mappings, written in the dictionary's own order.
struct MappingsFile<'a>(&'a DotnetDictionary<LocalSongMapping>);

impl Serialize for MappingsFile<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0.iter() {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

/// Whether the `.mappings.json` file is still loading, loaded in memory, or failed to load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadState {
    Loading,
    Loaded,
    Failed,
}

/// In-memory state of the mappings file. The mutex guarding this enum is never held across I/O.
enum MappingState {
    /// Constructed without `start_initial_load` yet; standalone tests perform a lock-free load on
    /// first use, while wired app instances transition immediately to `Loading`.
    Unstarted,
    Loading,
    Loaded(Mapped),
    Failed,
}

/// Optional test seams for deterministic hold points, ordering assertions, and error injection.
#[cfg(test)]
pub(crate) type ReadHook = Arc<dyn Fn(&Path) -> Option<std::io::Result<Option<String>>> + Send + Sync>;

#[cfg(test)]
#[derive(Default, Clone)]
pub(crate) struct MappingsSeams {
    /// Replaces raw `std::fs::metadata` for unpassed stats (including `kept_version` and
    /// `KeptFile::of`).
    pub file_ops: Option<Arc<dyn FileOps>>,
    /// Invoked immediately after `save_lock` is acquired and before any snapshot is taken.
    pub on_save_lock: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Invoked under the data lock when a save serializes a snapshot of `generation`.
    pub on_snapshot: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// Invoked on the blocking thread immediately before writing `generation` to disk.
    pub before_save_io: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// Invoked on the blocking thread right before `restore_mappings` stats a newer mapping path.
    pub before_stat_restore: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    /// Intercepts `.mappings.json` reads before touching disk.
    pub read_hook: Option<ReadHook>,
    /// Invoked after a load or reload publishes its outcome and clears `reload_in_flight`.
    pub on_reload_done: Option<Arc<dyn Fn(LoadState) + Send + Sync>>,
}

/// Shared mappings state held behind an `Arc` so background loads, reloads, and blocking stats can
/// run from `&self` without ever holding the data mutex across I/O.
struct MappingsCore {
    mapping_file_path: PathBuf,
    id_registry: Arc<ExternalIdRegistry>,
    /// The mappings and their by-song index, never held across any filesystem I/O.
    mappings: Mutex<MappingState>,
    /// Serializes disk saves and stores the highest generation persisted to disk.
    save_lock: tokio::sync::Mutex<u64>,
    /// Cross-root load state channel; outer loops await non-`Loading` holding no gated guards.
    load_send: RootSend<LoadState>,
    load_signal: RootSignal<LoadState>,
    /// Single-flight guard so concurrent `Failed` awaits start at most one reload at a time.
    reload_in_flight: AtomicBool,
    /// Placement gate bundle wired by `start_initial_load`.
    gate_parts: OnceLock<GateParts>,
    /// Told with the local paths a mapping write touched, after the mappings lock is dropped.
    mapping_paths: OnceLock<Arc<dyn Fn(&[String]) + Send + Sync>>,
    /// Mapped files already found gone from disk, so each is stamped and told once; a mapping
    /// write that sets the path again forgets it. Taken with no other lock held.
    missing_seen: Mutex<HashSet<String>>,
    /// How many times the mappings file was written (tests count them).
    #[cfg(test)]
    saves: AtomicUsize,
    /// Test synchronization and injection seams.
    #[cfg(test)]
    seams: Mutex<MappingsSeams>,
}

/// Local library service implementation.
/// Uses a JSON file (`.mappings.json`) to store external-to-local song mappings.
pub struct LocalLibraryService {
    music_folder: MusicFolder,
    download_directory: String,
    http: reqwest::Client,
    // The live settings store, not a copy taken at startup: the admin UI writes settings.json
    // and the store reloads it, and this service lives as long as the app, so a captured copy
    // would serve startup values until a restart while the admin UI SHOWED the new value.
    settings: Arc<SettingsStore>,
    nav_identity: NavidromeIdentityService,
    core: Arc<MappingsCore>,
    /// Debounce to avoid triggering too many scans
    last_scan_trigger: Mutex<Option<DateTime<Utc>>>,
    /// Octo's own triggers, held back while the library tidy moves files.
    scan_hold: ScanHold,
    /// Scans of one library: Octo's admin calls, when each library was last scanned and
    /// whether one more scan is already waiting.
    admin: NavidromeAdmin,
    targeted: Arc<Mutex<HashMap<i64, TargetedScan>>>,
    scan_window: Duration,
    /// Told whenever Octo starts a scan: the library index (read again after it) and Octo's own
    /// library (which follows the scan to its end).
    #[allow(
        clippy::disallowed_types,
        reason = "a scan notice; listeners read Navidrome over HTTP or follow scans"
    )]
    scan_notices: Vec<Arc<tokio::sync::Notify>>,
    /// Octo's own library service, used directly for scans and status in `ServerMode::Octo`.
    own_library: OnceLock<Arc<OwnLibraryService>>,
}

/// The mappings, their by-song index, and a monotonically increasing mutation generation.
#[derive(Default)]
struct Mapped {
    all: DotnetDictionary<LocalSongMapping>,
    by_song: HashMap<String, Vec<String>>,
    /// The songs filed under names of their own language, by the match key of the catalog's.
    by_catalog_name: HashMap<String, Vec<String>>,
    generation: u64,
}

impl Mapped {
    fn of(all: DotnetDictionary<LocalSongMapping>) -> Self {
        let mut mapped = Mapped {
            all,
            by_song: HashMap::new(),
            by_catalog_name: HashMap::new(),
            generation: 0,
        };
        mapped.reindex();
        mapped
    }

    /// Builds the index again; answers the external ids whose mappings changed.
    fn reindex(&mut self) -> Vec<String> {
        let mut by_song: HashMap<String, Vec<String>> = HashMap::new();
        self.by_catalog_name.clear();
        for (key, mapping) in self.all.iter() {
            if mapping.is_renamed() {
                let name = SongIdentity::match_key(mapping.catalog_artist(), mapping.catalog_title());
                self.by_catalog_name.entry(name).or_default().push(key.clone());
            }
            by_song
                .entry(format!("{}:{}", mapping.external_provider, mapping.external_id))
                .or_default()
                .push(key.clone());
        }
        let mut changed: Vec<String> = Vec::new();
        for (song, keys) in by_song.iter() {
            if self.by_song.get(song) != Some(keys) {
                changed.push(song.clone());
            }
        }
        for song in self.by_song.keys() {
            if !by_song.contains_key(song) {
                changed.push(song.clone());
            }
        }
        self.by_song = by_song;
        changed
            .into_iter()
            .filter_map(|song| song.split_once(':').map(|(_, id)| id.to_string()))
            .collect()
    }
}

/// The kept file a play of an outside song would take for one listener, as the mappings know it:
/// its path, its length and size when known, its suffix, and its id in the library once scanned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeptFile {
    pub path: String,
    /// The length the file's own print covers, as its heart kept it.
    pub seconds: Option<i32>,
    /// The file's extension, lower case.
    pub suffix: String,
    /// Its size in bytes, read only when the disk is looked at.
    pub size: Option<u64>,
    pub library_id: Option<String>,
}

impl KeptFile {
    fn of_with(
        mapping: &LocalSongMapping,
        check_disk: bool,
        size_of: impl FnOnce(&str) -> Option<u64>,
    ) -> KeptFile {
        KeptFile {
            path: mapping.local_path.clone(),
            seconds: mapping
                .heart
                .as_ref()
                .and_then(|heart| heart.seconds)
                .filter(|s| *s > 0),
            suffix: Path::new(&mapping.local_path)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase(),
            size: check_disk.then(|| size_of(&mapping.local_path)).flatten(),
            library_id: mapping.local_subsonic_id.clone(),
        }
    }
}

/// Of one song's versions, newest first, the one a listener's play takes: their own (a heart kept
/// for them, or the very audio they heard), else one kept for nobody, else the newest.
fn pick_version<'a>(
    versions: &'a [LocalSongMapping],
    user: Option<&str>,
    heard: Option<&str>,
) -> Option<&'a LocalSongMapping> {
    let theirs = user.and_then(|user| {
        versions.iter().find(|mapping| {
            mapping.heart.as_ref().is_some_and(|heart| {
                heart.is_for(user)
                    || (heard.is_some()
                        && heart.heard.as_ref().map(|h| heard_identity(&h.source)).as_deref() == heard)
            })
        })
    });
    theirs
        .or_else(|| versions.iter().find(|mapping| mapping.heart.is_none()))
        .or_else(|| versions.first())
}

/// One library's scans.
#[derive(Debug, Default, Clone, Copy)]
struct TargetedScan {
    last: Option<tokio::time::Instant>,
    trailing: bool,
}

impl LocalLibraryService {
    const SCAN_DEBOUNCE_INTERVAL: TimeDelta = TimeDelta::seconds(30);

    /// `Library:DownloadPath` is read once through [`MusicFolder`]. Creating the directory is
    /// [`LocalLibraryService::create_download_directory`], which the app state calls, so that
    /// building a service does no I/O.
    pub fn new(
        settings: Arc<SettingsStore>,
        http: reqwest::Client,
        id_registry: Arc<ExternalIdRegistry>,
        nav_identity: NavidromeIdentityService,
    ) -> Self {
        let music_folder = MusicFolder::with_identity(&settings, nav_identity.clone());
        Self::with_music_folder(settings, http, id_registry, nav_identity, music_folder)
    }

    /// Builds the service over the shared [`MusicFolder`]. The mappings file sits in
    /// `music_folder.configured_at_start()` so it never moves while the process runs.
    pub fn with_music_folder(
        settings: Arc<SettingsStore>,
        http: reqwest::Client,
        id_registry: Arc<ExternalIdRegistry>,
        nav_identity: NavidromeIdentityService,
        music_folder: MusicFolder,
    ) -> Self {
        let download_directory = music_folder.configured_at_start_string();
        let mapping_file_path = music_folder.configured_at_start().join(".mappings.json");
        let admin = NavidromeAdmin::new(nav_identity.clone(), http.clone(), Arc::clone(&settings));
        let (load_send, load_signal) = root_channel(LoadState::Loading);
        let core = Arc::new(MappingsCore {
            mapping_file_path,
            id_registry,
            mappings: Mutex::new(MappingState::Unstarted),
            save_lock: tokio::sync::Mutex::new(0),
            load_send,
            load_signal,
            reload_in_flight: AtomicBool::new(false),
            gate_parts: OnceLock::new(),
            mapping_paths: OnceLock::new(),
            missing_seen: Mutex::new(HashSet::new()),
            #[cfg(test)]
            saves: AtomicUsize::new(0),
            #[cfg(test)]
            seams: Mutex::new(MappingsSeams::default()),
        });
        LocalLibraryService {
            music_folder,
            download_directory,
            http,
            settings,
            nav_identity,
            core,
            last_scan_trigger: Mutex::new(None),
            scan_hold: ScanHold::new(),
            admin,
            targeted: Arc::new(Mutex::new(HashMap::new())),
            scan_window: Self::SCAN_DEBOUNCE_INTERVAL
                .to_std()
                .unwrap_or(Duration::from_secs(30)),
            scan_notices: Vec::new(),
            own_library: OnceLock::new(),
        }
    }

    /// Attaches Octo's own library service so scan triggers and status queries run in-process
    /// when `Server:Mode` is `ServerMode::Octo`.
    pub fn use_own_library(&self, own_library: Arc<OwnLibraryService>) {
        let _ = self.own_library.set(own_library);
    }

    /// The shared music folder this library service was built against.
    pub fn music_folder(&self) -> &MusicFolder {
        &self.music_folder
    }

    /// Cross-root load state signal. Readers never wait on this signal; deciding and writing outer
    /// loops await `state != LoadState::Loading` holding no gated guards.
    pub fn loaded(&self) -> &RootSignal<LoadState> {
        &self.core.load_signal
    }

    /// Attaches the placement gate bundle and spawns the initial mappings load in its own outer
    /// loop. Safe to call more than once; only the first call starts the initial load.
    pub fn start_initial_load(&self, gate: GateParts) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        if self.core.gate_parts.set(gate.clone()).is_err() {
            return;
        }
        {
            let mut state = self.core.mappings.lock();
            if matches!(*state, MappingState::Unstarted) {
                *state = MappingState::Loading;
            }
        }
        self.core.load_send.send(LoadState::Loading);
        let core = Arc::clone(&self.core);
        gate.spawner.clone().spawn_top(move |unlocked| async move {
            run_load_task(core, Some((gate, unlocked)), true).await;
        });
    }

    /// Waits holding no gated guards until mappings are no longer `LoadState::Loading`.
    /// If the load is `LoadState::Failed`, triggers one single-flight background reload and
    /// returns `LoadState::Failed` immediately without waiting for that reload.
    pub async fn await_loaded(&self, unlocked: &mut Unlocked) -> LoadState {
        self.ensure_loaded_if_unstarted().await;
        let state = self
            .core
            .load_signal
            .wait_for(unlocked, |state| *state != LoadState::Loading)
            .await
            .unwrap_or_else(|_| self.core.load_signal.current());
        if state == LoadState::Failed {
            self.trigger_reload();
        }
        state
    }

    /// Starts one single-flight background reload when the mappings are in `LoadState::Failed`.
    pub fn trigger_reload(&self) {
        if !matches!(*self.core.mappings.lock(), MappingState::Failed) {
            return;
        }
        if self
            .core
            .reload_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let core = Arc::clone(&self.core);
        if let Some(gate) = self.core.gate_parts.get().cloned() {
            gate.spawner.clone().spawn_top(move |unlocked| async move {
                run_load_task(core, Some((gate, unlocked)), false).await;
            });
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                run_load_task(core, None, false).await;
            });
        } else {
            self.core.reload_in_flight.store(false, Ordering::Release);
        }
    }

    /// How many times the mappings file was written (tests count them).
    #[cfg(test)]
    pub(crate) fn saves(&self) -> usize {
        self.core.saves.load(Ordering::SeqCst)
    }

    /// Installs test seams on this service (replaces any previous seams).
    #[cfg(test)]
    pub(crate) fn set_seams(&self, seams: MappingsSeams) {
        *self.core.seams.lock() = seams;
    }

    /// Builder form of [`Self::set_seams`].
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn with_seams(self, seams: MappingsSeams) -> Self {
        self.set_seams(seams);
        self
    }

    /// Runs one blocking load directly against `.mappings.json` and updates the signal.
    #[cfg(test)]
    pub(crate) async fn load_now_for_test(&self) -> LoadState {
        let core = Arc::clone(&self.core);
        let result = tokio::task::spawn_blocking(move || read_and_parse_unrooted(&core)).await;
        match result {
            Ok(Ok(map)) => finish_load(&self.core, Ok(map), false),
            Ok(Err(err)) => finish_load(&self.core, Err(err), false),
            Err(join_err) => finish_load(&self.core, Err(join_err.into()), false),
        }
    }

    /// Writes the current in-memory mappings directly to disk through `save_lock` for tests.
    #[cfg(test)]
    pub(crate) async fn save_now_for_test(&self) -> anyhow::Result<()> {
        let target_gen = {
            let mut guard = self.core.mappings.lock();
            let MappingState::Loaded(mapped) = &mut *guard else {
                anyhow::bail!(
                    "The mappings file {} could not be written because mappings are not loaded",
                    self.core.mapping_file_path.display()
                );
            };
            mapped.generation += 1;
            mapped.generation
        };
        self.save_generation(target_gen, None).await
    }

    /// Inserts a raw mapping entry directly into memory (loading first if unstarted) for tests.
    #[cfg(test)]
    pub(crate) async fn insert_raw_for_test(&self, key: String, mapping: LocalSongMapping) {
        self.ensure_loaded_if_unstarted().await;
        let mut guard = self.core.mappings.lock();
        if let MappingState::Loaded(mapped) = &mut *guard {
            mapped.all.set(key, mapping);
            mapped.reindex();
            mapped.generation += 1;
        }
    }

    /// Returns the keys currently loaded in memory (or `None` when not `Loaded`) for tests.
    #[cfg(test)]
    pub(crate) fn mapping_keys_for_test(&self) -> Option<Vec<String>> {
        let guard = self.core.mappings.lock();
        match &*guard {
            MappingState::Loaded(mapped) => Some(mapped.all.keys().cloned().collect()),
            _ => None,
        }
    }

    /// Reports whether the in-memory mappings lock is currently uncontended (for hook tests).
    #[cfg(test)]
    pub(crate) fn is_mappings_lock_free(&self) -> bool {
        self.core.mappings.try_lock().is_some()
    }

    /// Notifies `notice` whenever this service starts a scan, besides the notices given before.
    #[allow(
        clippy::disallowed_types,
        reason = "a scan notice; listeners read Navidrome over HTTP or follow scans"
    )]
    pub fn with_scan_notice(mut self, notice: Arc<tokio::sync::Notify>) -> Self {
        self.scan_notices.push(notice);
        self
    }

    /// How long after a library's scan another call for it waits (tests shorten it).
    pub fn with_scan_window(mut self, window: Duration) -> Self {
        self.scan_window = window;
        self
    }

    /// Starts a scan of one library now, and tells the scan notices.
    #[allow(
        clippy::disallowed_types,
        reason = "a scan notice; listeners read Navidrome over HTTP or follow scans"
    )]
    async fn scan_one(admin: &NavidromeAdmin, notices: &[Arc<tokio::sync::Notify>], library_id: i64) -> bool {
        match admin.scan_library(library_id).await {
            Ok(()) => {
                info!("Started a scan of Navidrome library {library_id}");
                for notice in notices {
                    notice.notify_one();
                }
                true
            }
            Err(e) => {
                warn!("Could not start a scan of Navidrome library {library_id}: {e}");
                false
            }
        }
    }

    /// Creates the download directory when it does not exist, unless the server's own library is
    /// enabled (when gated, the root must never be created over an unmounted mount point).
    pub fn create_download_directory(&self) {
        let settings = self.settings.current();
        if settings.own_library.enabled || self.settings.startup_mode().is_octo() {
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&self.download_directory) {
            warn!(
                "Could not create the download directory {}: {e}",
                self.download_directory
            );
        }
    }

    pub fn get_download_directory(&self) -> &str {
        &self.download_directory
    }

    /// How many gone files are remembered; past it the marks start over.
    const MISSING_SEEN_MAX: usize = 4096;

    /// Tells the mapping-paths hook the local paths a mapping write touched, which are no longer
    /// marked gone. Called with no lock held.
    fn tell_mapping_paths(&self, paths: &[String]) {
        {
            let mut seen = self.core.missing_seen.lock();
            for path in paths {
                seen.remove(path);
            }
        }
        self.hook_paths(paths);
    }

    /// The song `external_id`'s mapped files `missing` were found gone: those not found gone
    /// before stamp the song and are told to the hook, once each. Called with no lock held.
    fn found_missing(&self, external_id: &str, missing: &[String]) {
        let new: Vec<String> = {
            let mut seen = self.core.missing_seen.lock();
            if seen.len() > Self::MISSING_SEEN_MAX {
                seen.clear();
            }
            missing
                .iter()
                .filter(|path| seen.insert((*path).clone()))
                .cloned()
                .collect()
        };
        if new.is_empty() {
            return;
        }
        // A mapped file is gone from the disk: what rows serve of the song changed.
        self.core.id_registry.stamp_ids(&[external_id.to_string()]);
        self.hook_paths(&new);
    }

    /// Tells the mapping-paths hook, when there is one, these paths.
    fn hook_paths(&self, paths: &[String]) {
        let paths: Vec<String> = paths.iter().filter(|path| !path.is_empty()).cloned().collect();
        if paths.is_empty() {
            return;
        }
        if let Some(hook) = self.core.mapping_paths.get() {
            hook(&paths);
        }
    }

    /// For standalone instances where `start_initial_load` was never called, performs one blocking
    /// load without holding the mappings mutex across I/O. Once `start_initial_load` has run,
    /// state is never `Unstarted` and this returns immediately with zero I/O.
    async fn ensure_loaded_if_unstarted(&self) {
        if !matches!(*self.core.mappings.lock(), MappingState::Unstarted) {
            return;
        }
        let core = Arc::clone(&self.core);
        let result = tokio::task::spawn_blocking(move || read_and_parse_unrooted(&core)).await;
        let outcome = match result {
            Ok(res) => res,
            Err(join_err) => Err(join_err.into()),
        };
        let mut guard = self.core.mappings.lock();
        if !matches!(*guard, MappingState::Unstarted) {
            return;
        }
        match outcome {
            Ok(map) => {
                *guard = MappingState::Loaded(Mapped::of(map));
                drop(guard);
                self.core.load_send.send(LoadState::Loaded);
            }
            Err(err) => {
                error!("Could not read {}: {err}", self.core.mapping_file_path.display());
                *guard = MappingState::Failed;
                drop(guard);
                self.core.load_send.send(LoadState::Failed);
            }
        }
    }

    /// Synchronous counterpart of [`Self::ensure_loaded_if_unstarted`] for standalone tests calling
    /// `kept_version` without `start_initial_load`. Never runs once `start_initial_load` has run.
    fn ensure_loaded_if_unstarted_sync(&self) {
        if !matches!(*self.core.mappings.lock(), MappingState::Unstarted) {
            return;
        }
        let outcome = read_and_parse_unrooted(&self.core);
        let mut guard = self.core.mappings.lock();
        if !matches!(*guard, MappingState::Unstarted) {
            return;
        }
        match outcome {
            Ok(map) => {
                *guard = MappingState::Loaded(Mapped::of(map));
                drop(guard);
                self.core.load_send.send(LoadState::Loaded);
            }
            Err(err) => {
                error!("Could not read {}: {err}", self.core.mapping_file_path.display());
                *guard = MappingState::Failed;
                drop(guard);
                self.core.load_send.send(LoadState::Failed);
            }
        }
    }

    /// Reads the loaded mappings in memory without waiting or performing I/O.
    /// Returns `None` while `Loading` or `Failed`.
    fn read_loaded<T>(&self, answer: impl FnOnce(&Mapped) -> T) -> Option<T> {
        let guard = self.core.mappings.lock();
        match &*guard {
            MappingState::Loaded(mapped) => Some(answer(mapped)),
            MappingState::Unstarted | MappingState::Loading | MappingState::Failed => None,
        }
    }

    /// Returns a standard write refusal error when mappings are not in `MappingState::Loaded`.
    fn not_loaded_write_error(&self, state: &MappingState) -> anyhow::Error {
        let reason = match state {
            MappingState::Loading | MappingState::Unstarted => "mappings are still loading",
            MappingState::Failed => "the mappings file failed to load",
            MappingState::Loaded(_) => "mappings state changed",
        };
        anyhow::anyhow!(
            "The mappings file {} could not be written because {reason}",
            self.core.mapping_file_path.display()
        )
    }

    /// Serializes disk writes behind `save_lock`. Snapshots the mappings only after acquiring
    /// `save_lock` so queued savers hold no JSON copy and one write covers every change landed
    /// before it; returns immediately if `target_gen` is already persisted.
    async fn save_generation(&self, target_gen: u64, passes: Option<&PassSet>) -> anyhow::Result<()> {
        let mut saved_gen = self.core.save_lock.lock().await;
        #[cfg(test)]
        if let Some(hook) = self.core.seams.lock().on_save_lock.clone() {
            hook();
        }
        if *saved_gen >= target_gen {
            return Ok(());
        }
        let (snapshot_gen, text) = {
            let guard = self.core.mappings.lock();
            let MappingState::Loaded(mapped) = &*guard else {
                return Err(self.not_loaded_write_error(&guard));
            };
            if *saved_gen >= mapped.generation {
                return Ok(());
            }
            #[cfg(test)]
            if let Some(hook) = self.core.seams.lock().on_snapshot.clone() {
                hook(mapped.generation);
            }
            (
                mapped.generation,
                json::to_string_indented(&MappingsFile(&mapped.all)),
            )
        };
        self.write_mappings_file(snapshot_gen, text, passes).await?;
        *saved_gen = snapshot_gen;
        Ok(())
    }

    /// Persists `text` to `.mappings.json` on a blocking thread through `passes` when provided
    /// (falling back to `gate::UNROOTED` when the path lies outside every gated root) or via
    /// `state_file::save_atomic` when called without a pass.
    async fn write_mappings_file(
        &self,
        snapshot_gen: u64,
        text: String,
        passes: Option<&PassSet>,
    ) -> anyhow::Result<()> {
        let path = self.core.mapping_file_path.clone();
        #[cfg(test)]
        let before_save_io = self.core.seams.lock().before_save_io.clone();
        #[cfg(test)]
        let saves_counter = Arc::clone(&self.core);
        let _ = snapshot_gen;

        if let Some(passes) = passes {
            let child = passes.for_child();
            let is_outside = matches!(child.roots().match_path(&path), RootMatch::Outside { .. });
            let _unrooted_guard = if is_outside {
                path.parent().map(|parent| UNROOTED.allow(parent))
            } else {
                None
            };
            gated_fs::run_blocking(move || {
                #[cfg(test)]
                if let Some(hook) = before_save_io {
                    hook(snapshot_gen);
                }
                #[cfg(test)]
                saves_counter.saves.fetch_add(1, Ordering::SeqCst);
                if is_outside
                    && let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    let _ = gated_fs::create_dir_all(&child, parent);
                }
                gated_fs::write_atomic(&child, &path, text.as_bytes())?;
                Ok(())
            })
            .await
            .map_err(GatedFsError::into_anyhow)
        } else {
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                #[cfg(test)]
                if let Some(hook) = before_save_io {
                    hook(snapshot_gen);
                }
                #[cfg(test)]
                saves_counter.saves.fetch_add(1, Ordering::SeqCst);
                state_file::save_atomic(&path, &text)?;
                Ok(())
            })
            .await
            .map_err(anyhow::Error::from)?
        }
    }

    /// The catalog's names of the copy a new file of the same names takes the place of, so a
    /// better copy of a song filed in its own language is still found by the catalog's names.
    fn kept_catalog_names(&self, song: &Song) -> Option<CatalogNames> {
        let key = SongIdentity::match_key(&song.artist, &song.title);
        let album = SongIdentity::key(&song.album);
        self.read_loaded(|mapped| {
            mapped
                .all
                .values()
                .filter(|old| old.is_renamed())
                .find(|old| {
                    SongIdentity::match_key(&old.artist, &old.title) == key
                        && SongIdentity::key(&old.album) == album
                })
                .and_then(|old| old.catalog_names.clone())
        })
        .flatten()
    }

    async fn register_downloaded_song_inner(
        &self,
        song: &Song,
        local_path: &str,
        heart: Option<KeptHeart>,
        passes: Option<&PassSet>,
    ) -> anyhow::Result<()> {
        let (Some(provider), Some(external_id)) = (&song.external_provider, &song.external_id) else {
            return Ok(());
        };
        self.ensure_loaded_if_unstarted().await;
        let mapping = LocalSongMapping {
            external_provider: provider.clone(),
            external_id: external_id.clone(),
            local_path: local_path.to_string(),
            title: song.title.clone(),
            artist: song.artist.clone(),
            album: song.album.clone(),
            downloaded_at: Utc::now(),
            source_peer: song.source_peer.clone(),
            source_file: song.source_file.clone(),
            transcoded_from: song.transcoded_from.clone(),
            music_brainz_recording_id: song.music_brainz_recording_id.clone(),
            local_subsonic_id: None,
            proof_mark: song
                .verification
                .as_deref()
                .and_then(|verification| verification.proof.row_mark())
                .map(str::to_string),
            heart,
            layout: song.layout_values.as_deref().cloned(),
            catalog_names: song
                .catalog_names
                .as_deref()
                .filter(|names| names.changed_any())
                .cloned()
                .or_else(|| self.kept_catalog_names(song)),
        };
        let key = mapping.key();
        let version = mapping.version();
        let at = full_path_or_self(local_path);
        let (changed, paths, target_gen) = {
            let mut guard = self.core.mappings.lock();
            let MappingState::Loaded(mapped) = &mut *guard else {
                return Err(self.not_loaded_write_error(&guard));
            };
            let mappings = &mut mapped.all;
            // This version of the song, under any key it was saved by before, and whatever mapping
            // of the song pointed at the very file this one replaced, give way to the new mapping.
            // Other versions of the song stay beside it.
            let stale: Vec<String> = mappings
                .iter()
                .filter(|(known, old)| {
                    **known != key
                        && old.is_song(provider, external_id)
                        && ((version.is_some() && old.version() == version)
                            || eq_ignore_case(&full_path_or_self(&old.local_path), &at))
                })
                .map(|(known, _)| known.clone())
                .collect();
            let mut paths: Vec<String> = stale
                .iter()
                .filter_map(|known| mappings.get(known).map(|old| old.local_path.clone()))
                .collect();
            paths.push(mapping.local_path.clone());
            for known in &stale {
                mappings.remove(known);
            }
            mappings.set(key, mapping);
            let changed = mapped.reindex();
            mapped.generation += 1;
            (changed, paths, mapped.generation)
        };
        // Stamped whether or not the file could be written: the mappings in memory changed.
        self.core.id_registry.stamp_ids(&changed);
        self.tell_mapping_paths(&paths);
        self.save_generation(target_gen, passes).await?;
        Ok(())
    }

    async fn forget_mapping_inner(
        &self,
        local_path: &str,
        passes: Option<&PassSet>,
    ) -> anyhow::Result<Vec<LocalSongMapping>> {
        if dotnet::is_blank(local_path) {
            return Ok(Vec::new());
        }
        self.ensure_loaded_if_unstarted().await;
        let wanted = full_path_or_self(local_path);
        let (stale, changed, target_gen) = {
            let mut guard = self.core.mappings.lock();
            let MappingState::Loaded(mapped) = &mut *guard else {
                return Err(self.not_loaded_write_error(&guard));
            };
            let mappings = &mut mapped.all;
            let stale: Vec<(String, LocalSongMapping)> = mappings
                .iter()
                .filter(|(_, mapping)| eq_ignore_case(&full_path_or_self(&mapping.local_path), &wanted))
                .map(|(key, mapping)| (key.clone(), mapping.clone()))
                .collect();
            if stale.is_empty() {
                return Ok(Vec::new());
            }
            for (key, _) in &stale {
                mappings.remove(key);
            }
            let changed = mapped.reindex();
            mapped.generation += 1;
            (stale, changed, mapped.generation)
        };
        // Stamped whether or not the file could be written: the mappings in memory changed.
        self.core.id_registry.stamp_ids(&changed);
        let paths: Vec<String> = stale
            .iter()
            .map(|(_, mapping)| mapping.local_path.clone())
            .collect();
        self.tell_mapping_paths(&paths);
        self.save_generation(target_gen, passes).await?;
        Ok(stale.into_iter().map(|(_, mapping)| mapping).collect())
    }

    async fn forget_mapping_keyed_inner(&self, key: &str, passes: Option<&PassSet>) -> anyhow::Result<bool> {
        if dotnet::is_blank(key) {
            return Ok(false);
        }
        self.ensure_loaded_if_unstarted().await;
        let (removed, changed, target_gen) = {
            let mut guard = self.core.mappings.lock();
            let MappingState::Loaded(mapped) = &mut *guard else {
                return Err(self.not_loaded_write_error(&guard));
            };
            let Some(removed) = mapped.all.remove(key) else {
                return Ok(false);
            };
            let changed = mapped.reindex();
            mapped.generation += 1;
            (removed, changed, mapped.generation)
        };
        // Stamped whether or not the file could be written: the mappings in memory changed.
        self.core.id_registry.stamp_ids(&changed);
        self.tell_mapping_paths(&[removed.local_path]);
        self.save_generation(target_gen, passes).await?;
        Ok(true)
    }

    async fn restore_mappings_inner(
        &self,
        mappings: &[LocalSongMapping],
        local_path: &str,
        passes: Option<&PassSet>,
    ) -> anyhow::Result<()> {
        if mappings.is_empty() || dotnet::is_blank(local_path) {
            return Ok(());
        }
        self.ensure_loaded_if_unstarted().await;

        let valid: Vec<(String, LocalSongMapping)> = mappings
            .iter()
            .filter(|mapping| !mapping.external_provider.is_empty() && !mapping.external_id.is_empty())
            .map(|mapping| (mapping.key(), mapping.clone()))
            .collect();
        if valid.is_empty() {
            return Ok(());
        }

        // First hold: snapshot the existing mapping (if any) for each key to restore, then drop
        // the data lock before any filesystem stat runs.
        let candidates: Vec<(String, LocalSongMapping, Option<LocalSongMapping>)> = {
            let guard = self.core.mappings.lock();
            let MappingState::Loaded(mapped) = &*guard else {
                return Err(self.not_loaded_write_error(&guard));
            };
            valid
                .into_iter()
                .map(|(key, mapping)| {
                    let existing = mapped.all.get(&key).cloned();
                    (key, mapping, existing)
                })
                .collect()
        };

        // Stat any existing newer copy on a blocking thread with the data lock free.
        let paths_to_stat: Vec<Option<String>> = candidates
            .iter()
            .map(|(_, _, existing)| existing.as_ref().map(|m| m.local_path.clone()))
            .collect();
        let has_any_stat = paths_to_stat.iter().any(Option::is_some);
        let newer_exists: Vec<bool> = if has_any_stat {
            stat_restore_candidates(&self.core, paths_to_stat, passes).await?
        } else {
            vec![false; candidates.len()]
        };

        // Second hold: restore each key whose mapping is now absent (even if a newer mapping
        // existed before and was removed during the stat) or whose observed newer mapping is still
        // the same entry and missing on disk; skip any key replaced by a different mapping.
        let applied: Option<(Vec<String>, u64)> = {
            let mut guard = self.core.mappings.lock();
            let MappingState::Loaded(mapped) = &mut *guard else {
                return Err(self.not_loaded_write_error(&guard));
            };
            let mut added = 0usize;
            for ((key, mut mapping, observed), existed) in candidates.into_iter().zip(newer_exists) {
                match mapped.all.get(&key) {
                    None => {
                        mapping.local_path = local_path.to_string();
                        mapped.all.set(key, mapping);
                        added += 1;
                    }
                    Some(live) => {
                        if observed.as_ref() == Some(live) && !existed {
                            mapping.local_path = local_path.to_string();
                            mapped.all.set(key, mapping);
                            added += 1;
                        }
                    }
                }
            }
            if added > 0 {
                let changed = mapped.reindex();
                mapped.generation += 1;
                Some((changed, mapped.generation))
            } else {
                None
            }
        };

        if let Some((changed, target_gen)) = applied {
            self.core.id_registry.stamp_ids(&changed);
            // Every restored mapping points at the one restored file.
            self.tell_mapping_paths(&[local_path.to_string()]);
            self.save_generation(target_gen, passes).await?;
        }
        Ok(())
    }

    async fn update_local_paths_inner(
        &self,
        moves: &[(String, String)],
        passes: Option<&PassSet>,
    ) -> anyhow::Result<usize> {
        let moves: Vec<(String, String)> = moves
            .iter()
            .filter(|(old_path, new_path)| !dotnet::is_blank(old_path) && !dotnet::is_blank(new_path))
            .cloned()
            .collect();
        if moves.is_empty() {
            return Ok(0);
        }
        self.ensure_loaded_if_unstarted().await;
        let outcome: Option<(usize, Vec<String>, Vec<String>, u64)> = {
            let mut guard = self.core.mappings.lock();
            let MappingState::Loaded(mapped) = &mut *guard else {
                return Err(self.not_loaded_write_error(&guard));
            };
            let mappings = &mut mapped.all;
            let mut moved = 0usize;
            let mut paths: Vec<String> = Vec::new();
            for (old_path, new_path) in &moves {
                for mapping in mappings.values_mut() {
                    if let Some(now) = PathHelper::moved_path(&mapping.local_path, old_path, new_path) {
                        paths.push(std::mem::replace(&mut mapping.local_path, now.clone()));
                        paths.push(now);
                        moved += 1;
                    }
                }
            }
            if moved > 0 {
                let songs: Vec<String> = mapped
                    .all
                    .values()
                    .filter(|mapping| {
                        moves
                            .iter()
                            .any(|(_, new_path)| mapping.local_path.starts_with(new_path.as_str()))
                    })
                    .map(|mapping| mapping.external_id.clone())
                    .collect();
                mapped.reindex();
                mapped.generation += 1;
                Some((moved, songs, paths, mapped.generation))
            } else {
                None
            }
        };
        if let Some((moved, songs, paths, target_gen)) = outcome {
            self.core.id_registry.stamp_ids(&songs);
            self.tell_mapping_paths(&paths);
            self.save_generation(target_gen, passes).await?;
            Ok(moved)
        } else {
            Ok(0)
        }
    }

    async fn get_local_path_for_external_song_inner(
        &self,
        user: Option<&str>,
        external_provider: &str,
        external_id: &str,
        passes: Option<&PassSet>,
    ) -> anyhow::Result<Option<String>> {
        self.ensure_loaded_if_unstarted().await;
        let user = user.map(str::trim).filter(|user| !user.is_empty());
        let heard = user
            .and_then(|user| self.core.id_registry.heard_by(external_id, user))
            .map(|record| heard_identity(&record.source));
        // Newest first, so each rule below takes the version that landed last.
        let Some(mut versions): Option<Vec<LocalSongMapping>> = self.read_loaded(|mapped| {
            mapped
                .all
                .values()
                .filter(|mapping| mapping.is_song(external_provider, external_id))
                .filter(|mapping| !mapping.local_path.is_empty())
                .cloned()
                .collect()
        }) else {
            return Ok(None);
        };
        if versions.is_empty() {
            return Ok(None);
        }
        versions.sort_by_key(|mapping| std::cmp::Reverse(mapping.downloaded_at));
        let paths: Vec<String> = versions
            .iter()
            .map(|mapping| mapping.local_path.clone())
            .collect();
        let existing = file_exists_batch_blocking(&self.core, paths, passes).await?;
        let mut missing = Vec::new();
        let mut present = Vec::new();
        for (mapping, ok) in versions.into_iter().zip(existing) {
            if ok {
                present.push(mapping);
            } else {
                missing.push(mapping.local_path);
            }
        }
        self.found_missing(external_id, &missing);
        let Some(user) = user else {
            return Ok(present.first().map(|mapping| mapping.local_path.clone()));
        };
        let theirs = present.iter().find(|mapping| {
            mapping.heart.as_ref().is_some_and(|heart| {
                heart.is_for(user)
                    || (heard.is_some() && heart.heard.as_ref().map(|h| heard_identity(&h.source)) == heard)
            })
        });
        let anyones = || present.iter().find(|mapping| mapping.heart.is_none());
        Ok(theirs.or_else(anyones).map(|mapping| mapping.local_path.clone()))
    }

    async fn find_mapping_by_tags_inner(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
        exclude_path: Option<&str>,
        passes: Option<&PassSet>,
    ) -> anyhow::Result<Option<LocalSongMapping>> {
        let Some(artist) = artist.filter(|a| !dotnet::is_blank(a)) else {
            return Ok(None);
        };
        let Some(title) = title.filter(|t| !dotnet::is_blank(t)) else {
            return Ok(None);
        };
        let album = album.filter(|a| !dotnet::is_blank(a));
        let excluded = exclude_path.filter(|p| !dotnet::is_blank(p));
        self.ensure_loaded_if_unstarted().await;

        // One song in one version, however its tags write the artist and title.
        let wanted = SongIdentity::match_key(artist, title);
        let album_key = album.map(SongIdentity::key);
        let Some(candidates): Option<Vec<LocalSongMapping>> = self.read_loaded(|mapped| {
            mapped
                .all
                .values()
                .filter(|mapping| {
                    SongIdentity::match_key(&mapping.artist, &mapping.title) == wanted
                        // Album only narrows when both sides have one; a mapping written before
                        // album enrichment should not be excluded for lacking it.
                        && (album_key.is_none()
                            || dotnet::is_blank(&mapping.album)
                            || album_key.as_deref() == Some(SongIdentity::key(&mapping.album).as_str()))
                        && !mapping.local_path.is_empty()
                        && excluded.is_none_or(|ex| {
                            !crate::services::lidarr::lidarr_heart_acquisition_service::same_path(
                                &mapping.local_path,
                                ex,
                            )
                        })
                })
                .cloned()
                .collect()
        }) else {
            return Ok(None);
        };
        if candidates.is_empty() {
            return Ok(None);
        }
        // The file checks run on a blocking thread, in the same order, stopping at the second hit.
        let matches = find_first_two_existing_blocking(&self.core, candidates, passes).await?;
        if matches.len() == 1 {
            Ok(matches.into_iter().next())
        } else {
            Ok(None)
        }
    }
}

/// Drop guard that always clears `reload_in_flight` even if a background load task panics or stops.
struct ReloadGuard {
    core: Arc<MappingsCore>,
    active: bool,
}

impl ReloadGuard {
    fn new(core: Arc<MappingsCore>, active: bool) -> Self {
        Self { core, active }
    }

    fn release(mut self) {
        if self.active {
            self.active = false;
            self.core.reload_in_flight.store(false, Ordering::Release);
        }
    }
}

impl Drop for ReloadGuard {
    fn drop(&mut self) {
        if self.active {
            self.core.reload_in_flight.store(false, Ordering::Release);
        }
    }
}

/// Runs either the initial load (parking on `GateClosed` while staying in `LoadState::Loading`) or
/// a single-flight background reload after `LoadState::Failed`.
async fn run_load_task(core: Arc<MappingsCore>, gated: Option<(GateParts, Unlocked)>, is_initial: bool) {
    let reload_guard = ReloadGuard::new(Arc::clone(&core), !is_initial);

    let result: Option<anyhow::Result<DotnetDictionary<LocalSongMapping>>> =
        if let Some((gate_parts, mut unlocked)) = gated {
            if let Some(target) = gate_parts.gate.root_of(&core.mapping_file_path) {
                loop {
                    let outcome = gate_parts
                        .gate
                        .outer_loop(
                            &mut unlocked,
                            TargetSet::single(target),
                            &GateCancel::none(),
                            &mut (),
                            |_, passes, _| {
                                let child = passes.for_child();
                                let core = Arc::clone(&core);
                                Box::pin(async move {
                                    let loaded = gated_fs::run_blocking(move || {
                                        read_and_parse_with_pass(&core, &child)
                                    })
                                    .await
                                    .map_err(Exit::from)?;
                                    Ok(loaded)
                                })
                            },
                        )
                        .await;

                    match outcome {
                        LoopOutcome::Done(map) => break Some(Ok(map)),
                        LoopOutcome::JudgedError(err) => break Some(Err(err)),
                        LoopOutcome::GateClosed(wait) => {
                            if !is_initial {
                                break None;
                            }
                            let park = Park::new(wait.target, wait.ticket);
                            let app_token = gate_parts.gate.app_token().clone();
                            tokio::select! {
                                biased;
                                () = app_token.cancelled() => break None,
                                () = park.wait() => {}
                            }
                        }
                        LoopOutcome::GateCancelled | LoopOutcome::TakenBack => break None,
                    }
                }
            } else {
                let path = core.mapping_file_path.clone();
                let _unrooted = path.parent().map(|parent| UNROOTED.allow(parent));
                let load_core = Arc::clone(&core);
                let joined = tokio::task::spawn_blocking(move || read_and_parse_unrooted(&load_core)).await;
                Some(match joined {
                    Ok(res) => res,
                    Err(join_err) => Err(join_err.into()),
                })
            }
        } else {
            let load_core = Arc::clone(&core);
            let joined = tokio::task::spawn_blocking(move || read_and_parse_unrooted(&load_core)).await;
            Some(match joined {
                Ok(res) => res,
                Err(join_err) => Err(join_err.into()),
            })
        };

    let published = result.map(|res| finish_load(&core, res, !is_initial));
    reload_guard.release();
    #[cfg(test)]
    if let Some(state) = published {
        let hook = core.seams.lock().on_reload_done.clone();
        if let Some(hook) = hook {
            hook(state);
        }
    }
    #[cfg(not(test))]
    let _ = published;
}

/// Applies a completed load result into `core.mappings` and publishes the matching `LoadState`.
fn finish_load(
    core: &MappingsCore,
    outcome: anyhow::Result<DotnetDictionary<LocalSongMapping>>,
    is_reload: bool,
) -> LoadState {
    match outcome {
        Ok(map) => {
            let mut guard = core.mappings.lock();
            // Do not overwrite mappings if another path already loaded them.
            if !is_reload || !matches!(*guard, MappingState::Loaded(_)) {
                *guard = MappingState::Loaded(Mapped::of(map));
            }
            drop(guard);
            core.load_send.send(LoadState::Loaded);
            LoadState::Loaded
        }
        Err(err) => {
            error!("Could not read {}: {err}", core.mapping_file_path.display());
            let mut guard = core.mappings.lock();
            if !matches!(*guard, MappingState::Loaded(_)) {
                *guard = MappingState::Failed;
            }
            let final_state = if matches!(*guard, MappingState::Loaded(_)) {
                LoadState::Loaded
            } else {
                LoadState::Failed
            };
            drop(guard);
            core.load_send.send(final_state);
            final_state
        }
    }
}

/// Reads and parses `.mappings.json` through `passes`, moving corrupt JSON aside via `gated_fs`.
fn read_and_parse_with_pass(
    core: &MappingsCore,
    passes: &PassSet,
) -> Result<DotnetDictionary<LocalSongMapping>, GatedFsError> {
    let text_opt = read_text_with_pass(core, passes)?;
    let Some(text) = text_opt else {
        return Ok(DotnetDictionary::new());
    };
    let mut map = DotnetDictionary::new();
    match serde_json::from_str::<Option<IndexMap<String, LocalSongMapping>>>(&text) {
        Ok(entries) => {
            for (key, mut mapping) in entries.unwrap_or_default() {
                mapping.read_provenance();
                map.set(key, mapping);
            }
            Ok(map)
        }
        Err(parse_err) => {
            let aside = corrupt_path(&core.mapping_file_path, Utc::now());
            match gated_fs::rename(passes, &core.mapping_file_path, &aside) {
                Ok(_made) => {
                    error!(
                        "{} is not valid JSON ({parse_err}); moved it to {} and starting with no mappings",
                        core.mapping_file_path.display(),
                        aside.display()
                    );
                    Ok(map)
                }
                Err(move_err) => {
                    error!(
                        "{} is not valid JSON ({parse_err}) and could not be moved aside: {move_err}",
                        core.mapping_file_path.display()
                    );
                    Err(move_err)
                }
            }
        }
    }
}

fn read_text_with_pass(core: &MappingsCore, passes: &PassSet) -> Result<Option<String>, GatedFsError> {
    #[cfg(test)]
    {
        let hook = core.seams.lock().read_hook.clone();
        if let Some(hook) = hook
            && let Some(injected) = hook(&core.mapping_file_path)
        {
            return match injected {
                Ok(opt) => Ok(opt),
                Err(io_err) => {
                    if let RootMatch::Under { target, .. } =
                        passes.roots().match_path(&core.mapping_file_path)
                    {
                        Err(GatedFsError::RootFile(RootFileError {
                            target,
                            errno: OsErrno::from_io_error(&io_err),
                            op: "read_mappings",
                            path: core.mapping_file_path.clone(),
                            source: io_err,
                        }))
                    } else {
                        Err(GatedFsError::UnrootedIo {
                            op: "read_mappings",
                            path: core.mapping_file_path.clone(),
                            source: io_err,
                        })
                    }
                }
            };
        }
    }

    match gated_fs::read_to_string(passes, &core.mapping_file_path) {
        Ok(text) => Ok(Some(match text.strip_prefix('\u{FEFF}') {
            Some(rest) => rest.to_string(),
            None => text,
        })),
        Err(err) if err.is_not_found() => Ok(None),
        Err(err) => Err(err),
    }
}

/// Reads and parses `.mappings.json` when it lies outside every gated root (or in standalone tests).
fn read_and_parse_unrooted(core: &MappingsCore) -> anyhow::Result<DotnetDictionary<LocalSongMapping>> {
    let text_opt = read_text_unrooted(core)?;
    let Some(text) = text_opt else {
        return Ok(DotnetDictionary::new());
    };
    let mut map = DotnetDictionary::new();
    match serde_json::from_str::<Option<IndexMap<String, LocalSongMapping>>>(&text) {
        Ok(entries) => {
            for (key, mut mapping) in entries.unwrap_or_default() {
                mapping.read_provenance();
                map.set(key, mapping);
            }
        }
        Err(parse_err) => {
            let aside = corrupt_path(&core.mapping_file_path, Utc::now());
            let _allow_from = UNROOTED.allow(&core.mapping_file_path);
            let _allow_aside = UNROOTED.allow(&aside);
            match gated_fs::unrooted_rename(&core.mapping_file_path, &aside) {
                Ok(()) => error!(
                    "{} is not valid JSON ({parse_err}); moved it to {} and starting with no mappings",
                    core.mapping_file_path.display(),
                    aside.display()
                ),
                Err(move_error) => {
                    error!(
                        "{} is not valid JSON ({parse_err}) and could not be moved aside: {move_error}",
                        core.mapping_file_path.display()
                    );
                    return Err(parse_err.into());
                }
            }
        }
    }
    Ok(map)
}

fn read_text_unrooted(core: &MappingsCore) -> std::io::Result<Option<String>> {
    #[cfg(test)]
    if let Some(hook) = core.seams.lock().read_hook.clone()
        && let Some(injected) = hook(&core.mapping_file_path)
    {
        return injected;
    }
    state_file::read_text(&core.mapping_file_path)
}

/// Stats candidate paths for `restore_mappings` on a blocking thread with the data lock free.
async fn stat_restore_candidates(
    core: &Arc<MappingsCore>,
    paths: Vec<Option<String>>,
    passes: Option<&PassSet>,
) -> anyhow::Result<Vec<bool>> {
    #[cfg(test)]
    let before_stat = core.seams.lock().before_stat_restore.clone();
    #[cfg(test)]
    let file_ops = core.seams.lock().file_ops.clone();
    let _ = core;

    if let Some(passes) = passes {
        let child = passes.for_child();
        gated_fs::run_blocking(move || {
            let mut results = Vec::with_capacity(paths.len());
            for path_opt in paths {
                let Some(path) = path_opt else {
                    results.push(false);
                    continue;
                };
                #[cfg(test)]
                if let Some(hook) = &before_stat {
                    hook(&path);
                }
                let exists = match child.roots().match_path(Path::new(&path)) {
                    RootMatch::Under { .. } => gated_fs::is_file(&child, &path)?,
                    RootMatch::Outside { .. } => {
                        #[cfg(test)]
                        {
                            stat_file_with_ops(&path, file_ops.as_deref())
                        }
                        #[cfg(not(test))]
                        {
                            file_exists(&path)
                        }
                    }
                    RootMatch::Escaped { .. } => false,
                };
                results.push(exists);
            }
            Ok(results)
        })
        .await
        .map_err(GatedFsError::into_anyhow)
    } else {
        tokio::task::spawn_blocking(move || {
            paths
                .into_iter()
                .map(|path_opt| {
                    let Some(path) = path_opt else {
                        return false;
                    };
                    #[cfg(test)]
                    if let Some(hook) = &before_stat {
                        hook(&path);
                    }
                    #[cfg(test)]
                    {
                        stat_file_with_ops(&path, file_ops.as_deref())
                    }
                    #[cfg(not(test))]
                    {
                        file_exists(&path)
                    }
                })
                .collect()
        })
        .await
        .map_err(anyhow::Error::from)
    }
}

/// Checks existence of a batch of paths on a blocking thread (through `passes` when rooted).
async fn file_exists_batch_blocking(
    core: &Arc<MappingsCore>,
    paths: Vec<String>,
    passes: Option<&PassSet>,
) -> anyhow::Result<Vec<bool>> {
    #[cfg(test)]
    let file_ops = core.seams.lock().file_ops.clone();
    let _ = core;

    if let Some(passes) = passes {
        let child = passes.for_child();
        gated_fs::run_blocking(move || {
            let mut results = Vec::with_capacity(paths.len());
            for path in paths {
                let exists = match child.roots().match_path(Path::new(&path)) {
                    RootMatch::Under { .. } => match gated_fs::is_file(&child, &path) {
                        Ok(exists) => exists,
                        Err(err) if err.is_not_found() => false,
                        Err(err) => return Err(err),
                    },
                    RootMatch::Outside { .. } => {
                        #[cfg(test)]
                        {
                            stat_file_with_ops(&path, file_ops.as_deref())
                        }
                        #[cfg(not(test))]
                        {
                            file_exists(&path)
                        }
                    }
                    RootMatch::Escaped { .. } => false,
                };
                results.push(exists);
            }
            Ok(results)
        })
        .await
        .map_err(GatedFsError::into_anyhow)
    } else {
        tokio::task::spawn_blocking(move || {
            paths
                .into_iter()
                .map(|path| {
                    #[cfg(test)]
                    {
                        stat_file_with_ops(&path, file_ops.as_deref())
                    }
                    #[cfg(not(test))]
                    {
                        file_exists(&path)
                    }
                })
                .collect()
        })
        .await
        .map_err(anyhow::Error::from)
    }
}

/// Stats tag-matched candidates on a blocking thread in order, stopping at the second hit.
async fn find_first_two_existing_blocking(
    core: &Arc<MappingsCore>,
    candidates: Vec<LocalSongMapping>,
    passes: Option<&PassSet>,
) -> anyhow::Result<Vec<LocalSongMapping>> {
    #[cfg(test)]
    let file_ops = core.seams.lock().file_ops.clone();
    let _ = core;

    if let Some(passes) = passes {
        let child = passes.for_child();
        gated_fs::run_blocking(move || {
            let mut matches = Vec::with_capacity(2);
            for mapping in candidates {
                let exists = match child.roots().match_path(Path::new(&mapping.local_path)) {
                    RootMatch::Under { .. } => match gated_fs::is_file(&child, &mapping.local_path) {
                        Ok(exists) => exists,
                        Err(err) if err.is_not_found() => false,
                        Err(err) => return Err(err),
                    },
                    RootMatch::Outside { .. } => {
                        #[cfg(test)]
                        {
                            stat_file_with_ops(&mapping.local_path, file_ops.as_deref())
                        }
                        #[cfg(not(test))]
                        {
                            file_exists(&mapping.local_path)
                        }
                    }
                    RootMatch::Escaped { .. } => false,
                };
                if exists {
                    matches.push(mapping);
                    if matches.len() == 2 {
                        break;
                    }
                }
            }
            Ok(matches)
        })
        .await
        .map_err(GatedFsError::into_anyhow)
    } else {
        tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .filter(|mapping| {
                    #[cfg(test)]
                    {
                        stat_file_with_ops(&mapping.local_path, file_ops.as_deref())
                    }
                    #[cfg(not(test))]
                    {
                        file_exists(&mapping.local_path)
                    }
                })
                .take(2)
                .collect()
        })
        .await
        .map_err(anyhow::Error::from)
    }
}

#[cfg(test)]
fn stat_file_with_ops(path: &str, ops: Option<&dyn FileOps>) -> bool {
    match ops {
        Some(ops) => ops
            .stat_at(OpPath::Unrooted(Path::new(path)))
            .is_ok_and(|stat| stat.is_file()),
        None => file_exists(path),
    }
}

#[cfg(test)]
fn stat_size_with_ops(path: &str, ops: Option<&dyn FileOps>) -> Option<u64> {
    match ops {
        Some(ops) => ops
            .stat_at(OpPath::Unrooted(Path::new(path)))
            .ok()
            .map(|stat| stat.size),
        None => std::fs::metadata(path).ok().map(|meta| meta.len()),
    }
}

impl LocalLibraryService {
    /// startScan, debounced unless forced. True only when Navidrome said the scan started: a
    /// 200 carrying a failed envelope (a sign-in Navidrome refused) is not a scan.
    async fn send_scan(&self, force: bool) -> bool {
        // Debounce: avoid triggering too many successive scans. A forced call skips it:
        // otherwise the last track of a batch can have its scan swallowed and stay
        // invisible until some unrelated trigger happens along.
        let now = Utc::now();
        {
            let mut last = self.last_scan_trigger.lock();
            if !force && let Some(previous) = *last {
                let elapsed = now - previous;
                if elapsed < Self::SCAN_DEBOUNCE_INTERVAL {
                    debug!(
                        "Scan debounced - last scan was {}s ago",
                        elapsed.num_milliseconds() as f64 / 1000.0
                    );
                    return true;
                }
            }
            *last = Some(now);
        }

        if self.settings.startup_mode().is_octo() {
            let Some(own) = self.own_library.get() else {
                warn!("Octo own library is not wired yet; cannot trigger scan");
                return false;
            };
            return match own.scan(false) {
                Ok(()) => {
                    for notice in &self.scan_notices {
                        notice.notify_one();
                    }
                    true
                }
                Err(other) => {
                    warn!("Octo own library scan refused: {}", other.words());
                    false
                }
            };
        }

        // Navidrome's startScan requires an admin identity. Octo, as a proxy,
        // gets one from the NavidromeIdentityService (captured from a client's
        // relayed login or configured admin creds). When available we send the
        // Subsonic u/t/s triplet; otherwise we fall back to the bare call, which
        // only works on servers that allow unauthenticated localhost scans.
        let auth = self.nav_identity.get_scan_auth();
        let base = self.settings.current().subsonic.url.clone().unwrap_or_default();
        let url = match &auth {
            Some((user, token, salt)) => format!(
                "{base}/rest/startScan?f=json&c=octo&v=1.16.1&u={}&t={token}&s={salt}",
                escape_data_string(user)
            ),
            None => format!("{base}/rest/startScan?f=json"),
        };

        info!(
            "Triggering Subsonic library scan ({})...",
            if auth.is_none() {
                "unauthenticated"
            } else {
                "authenticated"
            }
        );

        let result: anyhow::Result<bool> = async {
            let response = self.http.get(&url).send().await?;
            let status = response.status();
            if status.is_success() {
                let content = response.text().await?;
                if !scan_started(&content) {
                    warn!("Navidrome did not start a scan: {content}");
                    return Ok(false);
                }
                info!("Subsonic scan triggered successfully: {content}");
                for notice in &self.scan_notices {
                    notice.notify_one();
                }
                Ok(true)
            } else {
                warn!("Failed to trigger Subsonic scan: {status} - Server may require authentication");
                Ok(false)
            }
        }
        .await;
        result.unwrap_or_else(|e| {
            error!(error = %e, "Error triggering Subsonic library scan");
            false
        })
    }
}

/// `<file>.corrupt-<ticks>`, ticks being 100 ns intervals since 0001-01-01 UTC: the name the
/// other stores move a bad file to.
fn corrupt_path(path: &Path, now: DateTime<Utc>) -> PathBuf {
    const UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;
    let ticks =
        UNIX_EPOCH_TICKS + now.timestamp() * 10_000_000 + i64::from(now.timestamp_subsec_nanos() / 100);
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".corrupt-{ticks}"));
    PathBuf::from(name)
}

/// The full path of `path`, or the path itself when it is empty.
pub(crate) fn full_path_or_self(path: &str) -> String {
    if path.is_empty() {
        return path.to_string();
    }
    crate::services::library::navidrome_song_path_resolver::get_full_path(path)
}

fn file_exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

#[async_trait]
impl ILocalLibraryService for LocalLibraryService {
    fn own_store(&self) -> Option<octo_store::Store> {
        self.own_library.get().and_then(|own| own.live_store())
    }

    async fn get_local_path_for_external_song(
        &self,
        external_provider: &str,
        external_id: &str,
    ) -> Option<String> {
        self.get_local_path_for_external_song_as(None, external_provider, external_id)
            .await
    }

    async fn get_local_path_for_external_song_as(
        &self,
        user: Option<&str>,
        external_provider: &str,
        external_id: &str,
    ) -> Option<String> {
        self.get_local_path_for_external_song_inner(user, external_provider, external_id, None)
            .await
            .ok()
            .flatten()
    }

    async fn get_local_path_for_external_song_with_pass(
        &self,
        user: Option<&str>,
        external_provider: &str,
        external_id: &str,
        passes: &PassSet,
    ) -> anyhow::Result<Option<String>> {
        self.get_local_path_for_external_song_inner(user, external_provider, external_id, Some(passes))
            .await
    }

    async fn register_downloaded_song(&self, song: &Song, local_path: &str) -> anyhow::Result<()> {
        self.register_downloaded_song_as(song, local_path, None).await
    }

    async fn register_downloaded_song_as(
        &self,
        song: &Song,
        local_path: &str,
        heart: Option<KeptHeart>,
    ) -> anyhow::Result<()> {
        self.register_downloaded_song_inner(song, local_path, heart, None)
            .await
    }

    async fn register_downloaded_song_with_pass(
        &self,
        song: &Song,
        local_path: &str,
        heart: Option<KeptHeart>,
        passes: &PassSet,
    ) -> anyhow::Result<()> {
        self.register_downloaded_song_inner(song, local_path, heart, Some(passes))
            .await
    }

    async fn get_local_id_for_external_song(
        &self,
        _external_provider: &str,
        _external_id: &str,
    ) -> Option<String> {
        // For now, return None as we don't yet have integration with the Subsonic server to
        // retrieve local ID after scan
        None
    }

    fn parse_song_id(&self, song_id: &str) -> ParsedSongId {
        let (is_external, provider, _, external_id) = self.parse_external_id(song_id);
        (is_external, provider, external_id)
    }

    fn parse_external_id(&self, id: &str) -> ParsedExternalId {
        // First check the registry: IDs we generated for YouTube/Soulseek
        // entries are pure base62 (no prefix) so they look identical to local
        // Navidrome IDs to clients but we still know they're ours.
        if self.core.id_registry.knows(id) {
            return (
                true,
                Some("soulseek".into()),
                Some("song".into()),
                Some(id.to_string()),
            );
        }

        if let Some(song_id) = id.strip_suffix("-al")
            && self.core.id_registry.peek_song(song_id).is_some()
        {
            return (
                true,
                Some("soulseek".into()),
                Some("album".into()),
                Some(id.to_string()),
            );
        }

        if !id.starts_with("ext-") {
            return (false, None, None, None);
        }

        let parts: Vec<&str> = id.split('-').collect();

        // Known types for the new format
        const KNOWN_TYPES: [&str; 3] = ["song", "album", "artist"];

        // New format: ext-{provider}-{type}-{id} (e.g., ext-deezer-artist-259)
        // Only use new format if parts[2] is a known type
        if parts.len() >= 4 && KNOWN_TYPES.contains(&parts[2]) {
            // Handle IDs with dashes
            return (
                true,
                Some(parts[1].to_string()),
                Some(parts[2].to_string()),
                Some(parts[3..].join("-")),
            );
        }

        // Legacy format: ext-{provider}-{id} (assumes "song" type for backward compatibility)
        // This handles both 3-part IDs and 4+ part IDs where parts[2] is NOT a known type
        if parts.len() >= 3 {
            // Everything after provider is the ID
            return (
                true,
                Some(parts[1].to_string()),
                Some("song".into()),
                Some(parts[2..].join("-")),
            );
        }

        (false, None, None, None)
    }

    fn filed_in_its_own_language(&self, artist: &str, title: &str) -> Vec<LocalSongMapping> {
        self.ensure_loaded_if_unstarted_sync();
        self.read_loaded(|mapped| {
            if mapped.by_catalog_name.is_empty() {
                return Vec::new();
            }
            mapped
                .by_catalog_name
                .get(&SongIdentity::match_key(artist, title))
                .into_iter()
                .flatten()
                .filter_map(|key| mapped.all.get(key).cloned())
                .collect()
        })
        .unwrap_or_default()
    }

    fn mappings_in_their_own_language(&self) -> Vec<LocalSongMapping> {
        self.ensure_loaded_if_unstarted_sync();
        self.read_loaded(|mapped| {
            mapped
                .all
                .values()
                .filter(|mapping| mapping.is_renamed())
                .cloned()
                .collect()
        })
        .unwrap_or_default()
    }

    async fn get_mappings(&self) -> Vec<LocalSongMapping> {
        self.ensure_loaded_if_unstarted().await;
        self.read_loaded(|mapped| mapped.all.values().cloned().collect())
            .unwrap_or_default()
    }

    async fn get_local_path_for_external_song_excluding(
        &self,
        external_provider: &str,
        external_id: &str,
        exclude_path: Option<&str>,
    ) -> Option<String> {
        let Some(exclude_path) = exclude_path.filter(|p| !dotnet::is_blank(p)) else {
            return self
                .get_local_path_for_external_song(external_provider, external_id)
                .await;
        };
        self.ensure_loaded_if_unstarted().await;
        let mut candidates: Vec<LocalSongMapping> = self.read_loaded(|mapped| {
            mapped
                .all
                .values()
                .filter(|mapping| {
                    mapping.is_song(external_provider, external_id)
                        && !mapping.local_path.is_empty()
                        && !crate::services::lidarr::lidarr_heart_acquisition_service::same_path(
                            &mapping.local_path,
                            exclude_path,
                        )
                })
                .cloned()
                .collect()
        })?;
        if candidates.is_empty() {
            return None;
        }
        candidates.sort_by_key(|mapping| std::cmp::Reverse(mapping.downloaded_at));
        tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .find(|mapping| file_exists(&mapping.local_path))
                .map(|mapping| mapping.local_path)
        })
        .await
        .ok()
        .flatten()
    }

    async fn find_mapping_by_tags(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
    ) -> Option<LocalSongMapping> {
        self.find_mapping_by_tags_inner(artist, title, album, None, None)
            .await
            .ok()
            .flatten()
    }

    async fn find_mapping_by_tags_excluding(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
        exclude_path: Option<&str>,
    ) -> Option<LocalSongMapping> {
        self.find_mapping_by_tags_inner(artist, title, album, exclude_path, None)
            .await
            .ok()
            .flatten()
    }

    async fn find_mapping_by_tags_with_pass(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
        passes: &PassSet,
    ) -> anyhow::Result<Option<LocalSongMapping>> {
        self.find_mapping_by_tags_inner(artist, title, album, None, Some(passes))
            .await
    }

    /// Drop the mapping for a path Octo no longer owns.
    ///
    /// Without this, the download's existing-file short-circuit keeps pointing a re-acquire at
    /// the file that was just quarantined, and the replacement never happens. Answers the
    /// mappings it dropped, so a song put back can have them again.
    async fn forget_mapping(&self, local_path: &str) -> anyhow::Result<Vec<LocalSongMapping>> {
        self.forget_mapping_inner(local_path, None).await
    }

    async fn forget_mapping_with_pass(
        &self,
        local_path: &str,
        passes: &PassSet,
    ) -> anyhow::Result<Vec<LocalSongMapping>> {
        self.forget_mapping_inner(local_path, Some(passes)).await
    }

    async fn forget_mapping_keyed(&self, key: &str) -> anyhow::Result<bool> {
        self.forget_mapping_keyed_inner(key, None).await
    }

    async fn forget_mapping_keyed_with_pass(&self, key: &str, passes: &PassSet) -> anyhow::Result<bool> {
        self.forget_mapping_keyed_inner(key, Some(passes)).await
    }

    async fn restore_mappings(&self, mappings: &[LocalSongMapping], local_path: &str) -> anyhow::Result<()> {
        self.restore_mappings_inner(mappings, local_path, None).await
    }

    async fn restore_mappings_with_pass(
        &self,
        mappings: &[LocalSongMapping],
        local_path: &str,
        passes: &PassSet,
    ) -> anyhow::Result<()> {
        self.restore_mappings_inner(mappings, local_path, Some(passes))
            .await
    }

    async fn trigger_library_scan(&self, force: bool) -> bool {
        if self.scan_hold.defer() {
            debug!("Scan held back while the library tidy moves files; one is sent when it is done");
            return true;
        }
        self.send_scan(force).await
    }

    async fn update_local_path(&self, old_path: &str, new_path: &str) -> anyhow::Result<usize> {
        self.update_local_paths(&[(old_path.to_string(), new_path.to_string())])
            .await
    }

    async fn update_local_paths(&self, moves: &[(String, String)]) -> anyhow::Result<usize> {
        self.update_local_paths_inner(moves, None).await
    }

    async fn update_local_paths_with_pass(
        &self,
        moves: &[(String, String)],
        passes: &PassSet,
    ) -> anyhow::Result<usize> {
        self.update_local_paths_inner(moves, Some(passes)).await
    }

    async fn start_scan(&self) -> bool {
        self.send_scan(true).await
    }

    fn scan_hold(&self) -> Option<ScanHold> {
        Some(self.scan_hold.clone())
    }

    async fn trigger_library_scan_of(&self, library_id: i64) -> bool {
        // A held trigger is owed as one full scan when the hold ends, which covers this library.
        if self.scan_hold.defer() {
            debug!("Scan of library {library_id} held back while the library tidy moves files");
            return true;
        }
        if self.settings.startup_mode().is_octo() {
            return self.send_scan(false).await;
        }
        let now = tokio::time::Instant::now();
        let wait = {
            let mut scans = self.targeted.lock();
            let scan = scans.entry(library_id).or_default();
            match scan.last {
                Some(last) if now.duration_since(last) < self.scan_window => {
                    if scan.trailing {
                        // One more scan is already waiting; it starts after this call.
                        return true;
                    }
                    scan.trailing = true;
                    Some(self.scan_window - now.duration_since(last))
                }
                _ => {
                    scan.last = Some(now);
                    None
                }
            }
        };
        let Some(wait) = wait else {
            return Self::scan_one(&self.admin, &self.scan_notices, library_id).await;
        };
        let admin = self.admin.clone();
        let targeted = Arc::clone(&self.targeted);
        let notices = self.scan_notices.clone();
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            {
                let mut scans = targeted.lock();
                let scan = scans.entry(library_id).or_default();
                scan.trailing = false;
                scan.last = Some(tokio::time::Instant::now());
            }
            Self::scan_one(&admin, &notices, library_id).await;
        });
        true
    }

    async fn get_scan_status(&self) -> Option<ScanStatus> {
        if self.settings.startup_mode().is_octo() {
            let own = self.own_library.get()?;
            let state = own.state().get();
            let last_scan = state
                .last_pass
                .as_ref()
                .map(|p| crate::services::library_server::query::format_ms_utc(p.ended_ms));
            return Some(ScanStatus {
                scanning: state.pass.is_some(),
                count: i32::try_from(state.live_present_count()).ok(),
                last_scan,
                elapsed_time: None,
                folder_count: None,
            });
        }
        let result: anyhow::Result<Option<ScanStatus>> = async {
            // Navidrome answers getScanStatus only with a sign-in, so it gets the same admin
            // identity startScan uses.
            let base = self.settings.current().subsonic.url.clone().unwrap_or_default();
            let url = match self.nav_identity.get_scan_auth() {
                Some((user, token, salt)) => format!(
                    "{base}/rest/getScanStatus?f=json&c=octo&v=1.16.1&u={}&t={token}&s={salt}",
                    escape_data_string(&user)
                ),
                None => format!("{base}/rest/getScanStatus?f=json"),
            };
            let response = self.http.get(&url).send().await?;
            if !response.status().is_success() {
                return Ok(None);
            }
            let content = response.bytes().await?;
            let doc: Value = serde_json::from_slice(&content)?;
            read_scan_status(&doc)
        }
        .await;
        result.unwrap_or_else(|e| {
            debug!(error = %e, "Error getting Subsonic scan status");
            None
        })
    }

    async fn get_server_info(&self) -> Option<ServerInfo> {
        if self.settings.startup_mode().is_octo() {
            return Some(ServerInfo::new(Some("octo"), Some(env!("CARGO_PKG_VERSION"))));
        }
        let result: anyhow::Result<Option<ServerInfo>> = async {
            let base = self.settings.current().subsonic.url.clone().unwrap_or_default();
            let url = match self.nav_identity.get_scan_auth() {
                Some((user, token, salt)) => format!(
                    "{base}/rest/ping?f=json&c=octo&v=1.16.1&u={}&t={token}&s={salt}",
                    escape_data_string(&user)
                ),
                None => format!("{base}/rest/ping?f=json&c=octo&v=1.16.1"),
            };
            let content = self.http.get(&url).send().await?.bytes().await?;
            let doc: Value = serde_json::from_slice(&content)?;
            Ok(ServerInfo::read(&doc))
        }
        .await;
        result.unwrap_or_else(|e| {
            debug!(error = %e, "Could not ask the Subsonic server who it is");
            None
        })
    }

    fn kept_version(
        &self,
        user: Option<&str>,
        external_provider: &str,
        external_id: &str,
        check_disk: bool,
    ) -> Option<KeptFile> {
        self.ensure_loaded_if_unstarted_sync();
        let user = user.map(str::trim).filter(|user| !user.is_empty());
        // What the listener heard is read before the mappings lock is taken.
        let heard = user
            .and_then(|user| self.core.id_registry.heard_by(external_id, user))
            .map(|record| heard_identity(&record.source));
        let song = format!("{external_provider}:{external_id}");
        let mut versions: Vec<LocalSongMapping> = self
            .read_loaded(|mapped| {
                mapped
                    .by_song
                    .get(&song)
                    .map(|keys| {
                        keys.iter()
                            .filter_map(|key| mapped.all.get(key))
                            .filter(|mapping| !mapping.local_path.is_empty())
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        if versions.is_empty() {
            return None;
        }
        versions.sort_by_key(|mapping| std::cmp::Reverse(mapping.downloaded_at));
        #[cfg(test)]
        let file_ops = self.core.seams.lock().file_ops.clone();
        if check_disk {
            let missing: Vec<String> = versions
                .iter()
                .map(|mapping| mapping.local_path.clone())
                .filter(|path| {
                    #[cfg(test)]
                    {
                        !stat_file_with_ops(path, file_ops.as_deref())
                    }
                    #[cfg(not(test))]
                    {
                        !file_exists(path)
                    }
                })
                .collect();
            versions.retain(|mapping| !missing.contains(&mapping.local_path));
            self.found_missing(external_id, &missing);
        }
        pick_version(&versions, user, heard.as_deref()).map(|mapping| {
            KeptFile::of_with(mapping, check_disk, |path| {
                #[cfg(test)]
                {
                    stat_size_with_ops(path, file_ops.as_deref())
                }
                #[cfg(not(test))]
                {
                    std::fs::metadata(path).ok().map(|meta| meta.len())
                }
            })
        })
    }

    fn on_mapping_paths(&self, hook: Arc<dyn Fn(&[String]) + Send + Sync>) {
        let _ = self.core.mapping_paths.set(hook);
    }

    #[cfg(test)]
    fn has_mapping_paths(&self) -> bool {
        self.core.mapping_paths.get().is_some()
    }

    fn loaded_signal(&self) -> RootSignal<LoadState> {
        self.core.load_signal.clone()
    }

    async fn await_loaded(&self, unlocked: &mut Unlocked) -> LoadState {
        LocalLibraryService::await_loaded(self, unlocked).await
    }

    fn start_initial_load(&self, gate: GateParts) {
        LocalLibraryService::start_initial_load(self, gate);
    }

    fn trigger_reload(&self) {
        LocalLibraryService::trigger_reload(self);
    }
}

/// `subsonic-response.scanStatus`, read strictly: a property of the wrong kind (`scanning` not
/// a bool, `count` not a number, a node that is not an object) is an error; a `count` that is a
/// number but not an `i32` is None.
fn read_scan_status(doc: &Value) -> anyhow::Result<Option<ScanStatus>> {
    fn property<'a>(element: &'a Value, name: &str) -> anyhow::Result<Option<&'a Value>> {
        match element {
            Value::Object(map) => Ok(map.get(name)),
            _ => anyhow::bail!("the element is not an object"),
        }
    }
    let Some(response) = property(doc, "subsonic-response")? else {
        return Ok(None);
    };
    let Some(scan_status) = property(response, "scanStatus")? else {
        return Ok(None);
    };
    let scanning = match property(scan_status, "scanning")? {
        Some(Value::Bool(b)) => *b,
        Some(_) => anyhow::bail!("scanning is not a boolean"),
        None => false,
    };
    // A number that is not an `i32` reads as None; a count that is not a number at all is
    // still an error.
    let count = match property(scan_status, "count")? {
        Some(Value::Number(n)) => n.as_i64().and_then(|n| i32::try_from(n).ok()),
        Some(_) => anyhow::bail!("count is not a number"),
        None => None,
    };
    let text = |name: &str| scan_status.get(name).and_then(Value::as_str).map(str::to_string);
    let number = |name: &str| scan_status.get(name).and_then(Value::as_i64);
    Ok(Some(ScanStatus {
        scanning,
        count,
        last_scan: text("lastScan"),
        elapsed_time: number("elapsedTime"),
        folder_count: number("folderCount"),
    }))
}

/// Whether a startScan answer is an "ok" envelope.
fn scan_started(content: &str) -> bool {
    serde_json::from_str::<Value>(content).is_ok_and(|doc| {
        doc.get("subsonic-response")
            .and_then(|envelope| envelope.get("status"))
            .and_then(Value::as_str)
            == Some("ok")
    })
}

#[cfg(test)]
#[path = "local_library_service_tests.rs"]
mod tests;
