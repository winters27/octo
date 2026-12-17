use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use octo_action_driver::BusyKey;
use octo_core::common::dotnet;
use octo_core::family::abilities::{AddToLibrary, Role};
use octo_core::family::request::FixRequestSpec;
use octo_core::lyrics::{LyricsQuery, LyricsTiming, SongLyrics};
use octo_core::settings::{LibraryAction, SettingsStore};
use octo_media::audio::VocalVerdict;
use octo_subsonic::subsonic_response_builder::{
    MetadataPathsWire, PutBackInfoWire, SongFixOptionsWire, SongFixSnapshotWire,
};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::bad_copy_registry::{
    BadCopyEntry, BadCopyRegistry, BadCopyRole, BadCopyScope, FingerprintRule, truncate_to_100ns,
};
use super::library_action_journal::LibraryActionJournal;
use super::library_action_policy::{LibraryActionPolicy, RunCaller};
use super::library_api::LibraryApi;
use super::library_edit_service::{
    BUSY_TEXT, EditScope, LibraryEditService, OWNER_ONLY_SHARED, RestorableCopy,
};
use super::navidrome_song_path_resolver::ResolvedSongFile;
use super::replacement_handoff::{
    CandidateCheckDeps, FixIssue, FixProgressCallback, WrongVersionKind, sha256_file,
};
use super::upgrade_queue::{
    FixJobObserver, PersistedFixJob, UpgradeAsk, UpgradeJob, UpgradeQueue, UpgradeStates,
};
use super::upgrade_sources::UpgradeSources;
use crate::services::common::song_finder::SongFinder;
use crate::services::family::FamilyCaller;
use crate::services::family::personal_library::PersonalLibrary;
use crate::services::family::request_service::{RequestFacts, RequestService};
use crate::services::gate::{KeeperSlot, Unlocked};
use crate::services::local::ILocalLibraryService;
use crate::services::lyrics::{LyricsChoiceStore, LyricsService, song_lyrics};
use crate::services::soulseek::rejected_peer_registry::SongScope;
use crate::services::soulseek::{ExternalIdRegistry, RejectedPeerRegistry};
use crate::services::state_file;

const LYRICS_LOOKUP_BUDGET: Duration = Duration::from_millis(2500);
const MAX_FINISHED_RECORDS: usize = 512;

pub const ROLE_REASON_LIBRARY_ACTIONS_OFF: &str =
    "Turn on Library actions in server settings to let apps replace files.";
pub const ROLE_REASON_NOT_ALLOWED: &str =
    "Your account is not on the library actions allowlist in server settings.";
pub const ROLE_REASON_NO_SOURCES: &str =
    "Set up Soulseek or Lidarr in server settings to find replacement copies.";
pub const ROLE_REASON_ADMIN_ONLY: &str = "Only a server admin can change songs in the library.";
pub const ROLE_REASON_SHARED_REQUEST: &str =
    "Only the server owner can change songs in the shared library. You can ask the owner to fix this song.";
pub const ROLE_REASON_LISTENER_REQUEST: &str = "Ask the server owner to fix songs in the shared library.";
pub const ROLE_REASON_NO_FIXES: &str = "This account cannot change songs or ask for fixes.";
pub const ROLE_REASON_KID: &str = "This account cannot change songs in the library.";
pub const ROLE_REASON_STREAM_BLOCKED: &str = "This account cannot choose stream versions.";
pub const FFMPEG_MISSING_VOCAL_DETAIL: &str =
    "Automatic vocal checking needs ffmpeg on this server. You can still pick a copy yourself.";

#[derive(Debug, Clone)]
pub struct SongFixCaller {
    pub username: String,
    pub is_admin: bool,
    pub family: Option<FamilyCaller>,
    pub octo_manage_offered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SongFixAction {
    PutBack,
    Replace,
    RequestFix,
}

impl SongFixAction {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "putback" => Some(Self::PutBack),
            "replace" => Some(Self::Replace),
            "requestfix" => Some(Self::RequestFix),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StartFixRequest {
    pub song_id: String,
    pub action: SongFixAction,
    pub issue: Option<FixIssue>,
    pub mismatch: Option<WrongVersionKind>,
    pub manual_pick: bool,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SongFixError {
    pub code: i32,
    pub message: String,
}

impl SongFixError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub struct SongFixParts {
    pub settings: Arc<SettingsStore>,
    pub resolver: Arc<dyn LibraryApi>,
    pub local_library: Arc<dyn ILocalLibraryService>,
    pub library_edits: Arc<LibraryEditService>,
    pub personal_library: Arc<PersonalLibrary>,
    pub family_request_service: Arc<RequestService>,
    pub upgrade_queue: Arc<UpgradeQueue>,
    pub upgrade_sources: Arc<UpgradeSources>,
    pub action_journal: Arc<LibraryActionJournal>,
    pub bad_copies: Arc<BadCopyRegistry>,
    pub rejected_peers: Arc<RejectedPeerRegistry>,
    pub id_registry: Arc<ExternalIdRegistry>,
    pub song_finder: Arc<SongFinder>,
    pub lyrics_service: Arc<LyricsService>,
    pub lyrics_choices: Arc<LyricsChoiceStore>,
    pub candidate_deps: Arc<CandidateCheckDeps>,
    /// Says which songs something else keeps, which are not Octo's to fix.
    pub keeper: KeeperSlot,
}

#[derive(Debug, Clone)]
struct SongFixRecord {
    fix_id: String,
    song_id: String,
    snapshot: SongFixSnapshotWire,
    updated_utc: DateTime<Utc>,
}

#[derive(Default)]
struct SongFixInner {
    active_by_song: HashMap<String, SongFixRecord>,
    by_fix_id: HashMap<String, SongFixRecord>,
    put_backs: HashSet<String>,
}

#[derive(Default)]
struct SongFixState {
    inner: Mutex<SongFixInner>,
}

#[derive(Debug)]
enum ReserveError {
    Active(Box<SongFixRecord>),
    PutBackInFlight,
}

struct ActiveReservationGuard {
    state: Arc<SongFixState>,
    song_id: String,
    fix_id: String,
    committed: bool,
}

impl ActiveReservationGuard {
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for ActiveReservationGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.state.release_reservation(&self.song_id, &self.fix_id);
        }
    }
}

struct PutBackGuard {
    state: Arc<SongFixState>,
    song_id: String,
}

impl Drop for PutBackGuard {
    fn drop(&mut self) {
        self.state.release_put_back(&self.song_id);
    }
}

fn is_terminal_state(state: &str) -> bool {
    matches!(
        state,
        "done" | "failed" | "notFound" | "busy" | "requested" | "manualPick"
    )
}

impl SongFixState {
    fn try_reserve_active(
        self: &Arc<Self>,
        song_id: &str,
        record: SongFixRecord,
    ) -> Result<ActiveReservationGuard, ReserveError> {
        let mut inner = self.inner.lock();
        if inner.put_backs.contains(song_id) {
            return Err(ReserveError::PutBackInFlight);
        }
        if let Some(existing) = inner.active_by_song.get(song_id) {
            return Err(ReserveError::Active(Box::new(existing.clone())));
        }
        let fix_id = record.fix_id.clone();
        inner.active_by_song.insert(song_id.to_string(), record.clone());
        inner.by_fix_id.insert(fix_id.clone(), record);
        prune_finished_locked(&mut inner);
        Ok(ActiveReservationGuard {
            state: Arc::clone(self),
            song_id: song_id.to_string(),
            fix_id,
            committed: false,
        })
    }

    fn release_reservation(&self, song_id: &str, fix_id: &str) {
        let mut inner = self.inner.lock();
        let active_matches = inner
            .active_by_song
            .get(song_id)
            .is_some_and(|existing| existing.fix_id == fix_id);
        if active_matches {
            inner.active_by_song.remove(song_id);
        }
        let by_id_queued = inner
            .by_fix_id
            .get(fix_id)
            .is_some_and(|existing| existing.snapshot.state == "queued");
        if by_id_queued {
            inner.by_fix_id.remove(fix_id);
        }
    }

    fn try_reserve_put_back(self: &Arc<Self>, song_id: &str) -> Result<PutBackGuard, ()> {
        let mut inner = self.inner.lock();
        if inner.active_by_song.contains_key(song_id) || inner.put_backs.contains(song_id) {
            return Err(());
        }
        inner.put_backs.insert(song_id.to_string());
        Ok(PutBackGuard {
            state: Arc::clone(self),
            song_id: song_id.to_string(),
        })
    }

    fn release_put_back(&self, song_id: &str) {
        self.inner.lock().put_backs.remove(song_id);
    }

    fn put_active(&self, record: SongFixRecord) {
        let mut inner = self.inner.lock();
        if let Some(existing) = inner.by_fix_id.get(&record.fix_id) {
            if is_terminal_state(&existing.snapshot.state) {
                return;
            }
            if record.snapshot.state == "queued" && existing.snapshot.state != "queued" {
                return;
            }
        }
        inner
            .active_by_song
            .insert(record.song_id.clone(), record.clone());
        inner.by_fix_id.insert(record.fix_id.clone(), record);
        prune_finished_locked(&mut inner);
    }

    fn adopt_joined_active(&self, reserved_fix_id: &str, joined: SongFixRecord) {
        let mut inner = self.inner.lock();
        let active_matches = inner
            .active_by_song
            .get(&joined.song_id)
            .is_some_and(|existing| existing.fix_id == reserved_fix_id);
        if active_matches {
            inner.active_by_song.remove(&joined.song_id);
        }
        let by_id_queued = inner
            .by_fix_id
            .get(reserved_fix_id)
            .is_some_and(|existing| existing.snapshot.state == "queued");
        if by_id_queued {
            inner.by_fix_id.remove(reserved_fix_id);
        }
        if let Some(existing) = inner.by_fix_id.get(&joined.fix_id) {
            if is_terminal_state(&existing.snapshot.state) {
                return;
            }
            if joined.snapshot.state == "queued" && existing.snapshot.state != "queued" {
                return;
            }
        }
        inner
            .active_by_song
            .insert(joined.song_id.clone(), joined.clone());
        inner.by_fix_id.insert(joined.fix_id.clone(), joined);
        prune_finished_locked(&mut inner);
    }

    fn put_finished(&self, record: SongFixRecord) {
        let mut inner = self.inner.lock();
        let matches_active = inner
            .active_by_song
            .get(&record.song_id)
            .is_some_and(|existing| existing.fix_id == record.fix_id);
        if matches_active {
            inner.active_by_song.remove(&record.song_id);
        }
        inner.by_fix_id.insert(record.fix_id.clone(), record);
        prune_finished_locked(&mut inner);
    }

    fn active_for_song(&self, song_id: &str) -> Option<SongFixRecord> {
        self.inner.lock().active_by_song.get(song_id).cloned()
    }

    fn by_fix_id(&self, fix_id: &str) -> Option<SongFixRecord> {
        self.inner.lock().by_fix_id.get(fix_id).cloned()
    }

    fn latest_for_song(&self, song_id: &str) -> Option<SongFixRecord> {
        let inner = self.inner.lock();
        if let Some(active) = inner.active_by_song.get(song_id) {
            return Some(active.clone());
        }
        inner
            .by_fix_id
            .values()
            .filter(|record| record.song_id == song_id)
            .max_by_key(|record| record.updated_utc)
            .cloned()
    }

    fn update_progress(&self, song_id: &str, fix_id: &str, index: usize, total: usize, stage: &str) {
        let now = Utc::now();
        let mut inner = self.inner.lock();
        let stage_state = match stage {
            "checking" => "checking",
            _ => "searching",
        };
        let stage_text = progress_stage_text(stage_state, index, total);
        if let Some(record) = inner.active_by_song.get_mut(song_id)
            && record.fix_id == fix_id
            && !is_terminal_state(&record.snapshot.state)
        {
            record.snapshot.state = stage_state.to_string();
            record.snapshot.stage_text = Some(stage_text.clone());
            record.snapshot.candidate_index = (index > 0).then_some(index);
            record.snapshot.candidate_total = (total > 0).then_some(total);
            record.updated_utc = now;
        }
        if let Some(record) = inner.by_fix_id.get_mut(fix_id)
            && !is_terminal_state(&record.snapshot.state)
        {
            record.snapshot.state = stage_state.to_string();
            record.snapshot.stage_text = Some(stage_text);
            record.snapshot.candidate_index = (index > 0).then_some(index);
            record.snapshot.candidate_total = (total > 0).then_some(total);
            record.updated_utc = now;
        }
    }
}

fn prune_finished_locked(inner: &mut SongFixInner) {
    if inner.by_fix_id.len() <= MAX_FINISHED_RECORDS {
        return;
    }
    let active_ids: HashSet<&str> = inner
        .active_by_song
        .values()
        .map(|record| record.fix_id.as_str())
        .collect();
    let mut finished: Vec<(DateTime<Utc>, String)> = inner
        .by_fix_id
        .values()
        .filter(|record| !active_ids.contains(record.fix_id.as_str()))
        .map(|record| (record.updated_utc, record.fix_id.clone()))
        .collect();
    finished.sort_by_key(|(at, _)| *at);
    let excess = inner.by_fix_id.len().saturating_sub(MAX_FINISHED_RECORDS);
    for (_, id) in finished.into_iter().take(excess) {
        inner.by_fix_id.remove(&id);
    }
}

/// The policy a person's Song Fix request runs under: a music app's, over `settings` as they are.
fn app_policy(user: &str, settings: &octo_core::settings::AppSettings) -> LibraryActionPolicy {
    let user = (!dotnet::is_blank(user)).then(|| user.to_string());
    LibraryActionPolicy::for_run(&RunCaller::App { user }, &settings.library_actions)
}

enum ResolvedAccess {
    Direct {
        scope: EditScope,
        can_open_manage: bool,
        library_actions_enabled: bool,
        allowed: bool,
    },
    RequestOnly {
        role_reason: String,
        can_choose_lyrics: bool,
    },
    Denied {
        role_reason: String,
        can_choose_lyrics: bool,
    },
}

pub struct SongFixService {
    settings: Arc<SettingsStore>,
    resolver: Arc<dyn LibraryApi>,
    local_library: Arc<dyn ILocalLibraryService>,
    library_edits: Arc<LibraryEditService>,
    personal_library: Arc<PersonalLibrary>,
    family_request_service: Arc<RequestService>,
    upgrade_queue: Arc<UpgradeQueue>,
    upgrade_sources: Arc<UpgradeSources>,
    action_journal: Arc<LibraryActionJournal>,
    bad_copies: Arc<BadCopyRegistry>,
    rejected_peers: Arc<RejectedPeerRegistry>,
    id_registry: Arc<ExternalIdRegistry>,
    song_finder: Arc<SongFinder>,
    lyrics_service: Arc<LyricsService>,
    lyrics_choices: Arc<LyricsChoiceStore>,
    candidate_deps: Arc<CandidateCheckDeps>,
    keeper: KeeperSlot,
    state: Arc<SongFixState>,
}

impl SongFixService {
    pub fn new(parts: SongFixParts) -> Self {
        let service = Self {
            settings: parts.settings,
            resolver: parts.resolver,
            local_library: parts.local_library,
            library_edits: parts.library_edits,
            personal_library: parts.personal_library,
            family_request_service: parts.family_request_service,
            upgrade_queue: parts.upgrade_queue,
            upgrade_sources: parts.upgrade_sources,
            action_journal: parts.action_journal,
            bad_copies: parts.bad_copies,
            rejected_peers: parts.rejected_peers,
            id_registry: parts.id_registry,
            song_finder: parts.song_finder,
            lyrics_service: parts.lyrics_service,
            lyrics_choices: parts.lyrics_choices,
            candidate_deps: parts.candidate_deps,
            keeper: parts.keeper,
            state: Arc::new(SongFixState::default()),
        };
        service.hydrate_from_queue();
        service
    }

    /// Why the song is not Octo's to fix, when something else keeps its file.
    async fn kept_elsewhere(&self, song_id: &str) -> Option<&'static str> {
        if !self.keeper.watches() {
            return None;
        }
        let resolved = self.resolver.resolve(song_id).await?;
        self.keeper.keeps(Path::new(&resolved.absolute_path))
    }

    pub fn hydrate_from_queue(&self) {
        let jobs = self.upgrade_queue.snapshot();
        for job in jobs {
            let Some(fix) = &job.fix else {
                continue;
            };
            let snapshot = snapshot_from_job(&job, fix, self.current_revision_opt());
            let record = SongFixRecord {
                fix_id: fix.fix_id.clone(),
                song_id: job.navidrome_id.clone(),
                snapshot,
                updated_utc: job.updated_utc,
            };
            if UpgradeStates::open(&job.state) {
                self.state.put_active(record);
            } else {
                self.state.put_finished(record);
            }
        }
    }

    pub async fn get_options(
        &self,
        unlocked: &mut Unlocked,
        song_id: &str,
        caller: &SongFixCaller,
    ) -> SongFixOptionsWire {
        let song_id = song_id.trim();
        let settings = self.settings.current();
        let server_mode = if self.settings.startup_mode().is_octo() {
            "octo"
        } else {
            "navidrome"
        };
        let lyrics_on = settings.metadata.fetch_lyrics;
        let (is_external, _, _) = self.local_library.parse_song_id(song_id);

        if is_external {
            let may_pick = !caller
                .family
                .as_ref()
                .is_some_and(|c| c.managed && matches!(c.role, Role::Listener | Role::Kid));
            return SongFixOptionsWire {
                id: song_id.to_string(),
                origin: "stream".to_string(),
                can_replace: false,
                can_request_fix: false,
                can_edit_metadata: false,
                can_pick_manually: false,
                can_pick_stream_version: may_pick,
                can_open_manage: false,
                role_reason: (!may_pick).then(|| ROLE_REASON_STREAM_BLOCKED.to_string()),
                server_mode: server_mode.to_string(),
                put_back: None,
                active_fix: None,
                metadata_paths: MetadataPathsWire {
                    can_lookup_tags: false,
                    can_swap_cover: false,
                    can_choose_lyrics: may_pick && lyrics_on,
                    can_open_manage: false,
                },
            };
        }

        let upgrade_ready = self.upgrade_sources.ready();
        let has_cover_finder = self.library_edits.has_cover_finder();
        let access = self.resolve_access(song_id, caller, &settings);

        let (
            can_replace,
            can_request_fix,
            can_edit_metadata,
            can_pick_manually,
            can_open_manage,
            role_reason,
            metadata_paths,
            put_back,
        ) = match access {
            ResolvedAccess::Direct {
                scope,
                can_open_manage,
                library_actions_enabled,
                allowed,
            } => {
                if let Some(why) = self.kept_elsewhere(song_id).await {
                    (
                        false,
                        false,
                        false,
                        false,
                        false,
                        Some(why.to_string()),
                        MetadataPathsWire {
                            can_lookup_tags: false,
                            can_swap_cover: false,
                            can_choose_lyrics: lyrics_on,
                            can_open_manage: false,
                        },
                        None,
                    )
                } else if !library_actions_enabled {
                    (
                        false,
                        false,
                        false,
                        false,
                        can_open_manage,
                        Some(ROLE_REASON_LIBRARY_ACTIONS_OFF.to_string()),
                        MetadataPathsWire {
                            can_lookup_tags: false,
                            can_swap_cover: false,
                            can_choose_lyrics: lyrics_on,
                            can_open_manage,
                        },
                        None,
                    )
                } else if !allowed {
                    (
                        false,
                        false,
                        false,
                        false,
                        can_open_manage,
                        Some(ROLE_REASON_NOT_ALLOWED.to_string()),
                        MetadataPathsWire {
                            can_lookup_tags: false,
                            can_swap_cover: false,
                            can_choose_lyrics: lyrics_on,
                            can_open_manage,
                        },
                        None,
                    )
                } else {
                    let restorable = self
                        .library_edits
                        .find_restorable_for(song_id, &scope, unlocked)
                        .await;
                    let put_back = restorable.map(build_put_back_info);
                    let is_shared_admin = matches!(scope, EditScope::Any);
                    let reason = (!upgrade_ready)
                        .then_some(ROLE_REASON_NO_SOURCES)
                        .map(str::to_string);
                    (
                        upgrade_ready,
                        false,
                        is_shared_admin,
                        is_shared_admin && upgrade_ready,
                        can_open_manage,
                        reason,
                        MetadataPathsWire {
                            can_lookup_tags: is_shared_admin,
                            can_swap_cover: is_shared_admin && has_cover_finder,
                            can_choose_lyrics: lyrics_on,
                            can_open_manage,
                        },
                        put_back,
                    )
                }
            }
            ResolvedAccess::RequestOnly {
                role_reason,
                can_choose_lyrics,
            } => {
                let kept = self.kept_elsewhere(song_id).await;
                (
                    false,
                    kept.is_none(),
                    false,
                    false,
                    false,
                    Some(kept.map(str::to_string).unwrap_or(role_reason)),
                    MetadataPathsWire {
                        can_lookup_tags: false,
                        can_swap_cover: false,
                        can_choose_lyrics: can_choose_lyrics && lyrics_on,
                        can_open_manage: false,
                    },
                    None,
                )
            }
            ResolvedAccess::Denied {
                role_reason,
                can_choose_lyrics,
            } => (
                false,
                false,
                false,
                false,
                false,
                Some(role_reason),
                MetadataPathsWire {
                    can_lookup_tags: false,
                    can_swap_cover: false,
                    can_choose_lyrics: can_choose_lyrics && lyrics_on,
                    can_open_manage: false,
                },
                None,
            ),
        };

        let active_fix = self.active_snapshot_for_song(song_id);

        SongFixOptionsWire {
            id: song_id.to_string(),
            origin: "library".to_string(),
            can_replace,
            can_request_fix,
            can_edit_metadata,
            can_pick_manually,
            can_pick_stream_version: false,
            can_open_manage,
            role_reason,
            server_mode: server_mode.to_string(),
            put_back,
            active_fix,
            metadata_paths,
        }
    }

    pub async fn start_fix(
        &self,
        unlocked: &mut Unlocked,
        req: StartFixRequest,
        caller: &SongFixCaller,
    ) -> Result<SongFixSnapshotWire, SongFixError> {
        let song_id = req.song_id.trim();
        if song_id.is_empty() {
            return Err(SongFixError::new(10, "Required parameter is missing: id"));
        }

        match req.action {
            SongFixAction::PutBack => self.run_put_back(unlocked, song_id, caller).await,
            SongFixAction::RequestFix => {
                self.run_request_fix(song_id, req.issue, req.mismatch, req.note.as_deref(), caller)
                    .await
            }
            SongFixAction::Replace => {
                let Some(issue) = req.issue else {
                    return Err(SongFixError::new(10, "Required parameter is missing: issue"));
                };
                self.run_replace(song_id, issue, req.mismatch, req.manual_pick, caller)
                    .await
            }
        }
    }

    pub async fn start_approved_fix_request(
        &self,
        song_id: &str,
        spec: &FixRequestSpec,
        owner_username: &str,
    ) -> Result<SongFixSnapshotWire, SongFixError> {
        let song_id = song_id.trim();
        if song_id.is_empty() {
            return Err(SongFixError::new(10, "Required parameter is missing: id"));
        }
        let Some(issue) = FixIssue::parse(&spec.issue) else {
            return Err(SongFixError::new(
                10,
                "Unknown issue. Choose instrumental, wrongVersion, or qualityGlitch.",
            ));
        };
        let mismatch = match spec.mismatch.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match WrongVersionKind::parse(raw) {
                Some(kind) => Some(kind),
                None => {
                    return Err(SongFixError::new(
                        10,
                        "Unknown mismatch. Choose clean, liveOrAcoustic, remixOrSpeed, or differentSong.",
                    ));
                }
            },
            None => None,
        };
        let caller = SongFixCaller {
            username: owner_username.to_string(),
            is_admin: true,
            family: None,
            octo_manage_offered: false,
        };
        self.run_replace(song_id, issue, mismatch, false, &caller).await
    }

    pub fn status(&self, fix_id: Option<&str>, song_id: Option<&str>) -> Option<SongFixSnapshotWire> {
        if let Some(fix_id) = fix_id.map(str::trim).filter(|s| !s.is_empty()) {
            let found = self.state.by_fix_id(fix_id);
            if let Some(record) = found {
                return Some(record.snapshot);
            }
            if let Some(job) = self.upgrade_queue.job_by_fix_id(fix_id)
                && let Some(fix) = &job.fix
            {
                return Some(snapshot_from_job(&job, fix, self.current_revision_opt()));
            }
            return None;
        }
        if let Some(song_id) = song_id.map(str::trim).filter(|s| !s.is_empty()) {
            let found = self.state.latest_for_song(song_id);
            if let Some(record) = found {
                return Some(record.snapshot);
            }
            if let Some(job) = self.upgrade_queue.job_for_song(song_id)
                && let Some(fix) = &job.fix
            {
                return Some(snapshot_from_job(&job, fix, self.current_revision_opt()));
            }
        }
        None
    }

    fn active_snapshot_for_song(&self, song_id: &str) -> Option<SongFixSnapshotWire> {
        let active = self.state.active_for_song(song_id);
        if let Some(record) = active {
            return Some(record.snapshot);
        }
        if let Some(job) = self.upgrade_queue.job_for_song(song_id)
            && let Some(fix) = &job.fix
            && UpgradeStates::open(&job.state)
            && !self
                .state
                .by_fix_id(&fix.fix_id)
                .is_some_and(|record| is_terminal_state(&record.snapshot.state))
        {
            return Some(snapshot_from_job(&job, fix, self.current_revision_opt()));
        }
        None
    }

    fn resolve_access(
        &self,
        song_id: &str,
        caller: &SongFixCaller,
        settings: &octo_core::settings::AppSettings,
    ) -> ResolvedAccess {
        if let Some(member) = caller.family.as_ref().filter(|c| c.managed) {
            return match member.role {
                Role::Kid => ResolvedAccess::Denied {
                    role_reason: ROLE_REASON_KID.to_string(),
                    can_choose_lyrics: false,
                },
                Role::Listener => {
                    if member.abilities.add_to_library == AddToLibrary::SaveOnly {
                        ResolvedAccess::Denied {
                            role_reason: ROLE_REASON_NO_FIXES.to_string(),
                            can_choose_lyrics: false,
                        }
                    } else {
                        ResolvedAccess::RequestOnly {
                            role_reason: ROLE_REASON_LISTENER_REQUEST.to_string(),
                            can_choose_lyrics: false,
                        }
                    }
                }
                Role::Member | Role::CoAdmin => {
                    if let Some(scope) = self.personal_scope_for_song(&member.user, song_id) {
                        ResolvedAccess::Direct {
                            scope,
                            can_open_manage: false,
                            library_actions_enabled: app_policy(&member.user, settings).on(),
                            allowed: true,
                        }
                    } else if member.abilities.add_to_library == AddToLibrary::SaveOnly {
                        ResolvedAccess::Denied {
                            role_reason: OWNER_ONLY_SHARED.to_string(),
                            can_choose_lyrics: true,
                        }
                    } else {
                        ResolvedAccess::RequestOnly {
                            role_reason: ROLE_REASON_SHARED_REQUEST.to_string(),
                            can_choose_lyrics: true,
                        }
                    }
                }
                Role::Owner | Role::Unmanaged => self.unmanaged_access(caller, settings),
            };
        }
        self.unmanaged_access(caller, settings)
    }

    fn unmanaged_access(
        &self,
        caller: &SongFixCaller,
        settings: &octo_core::settings::AppSettings,
    ) -> ResolvedAccess {
        if !caller.is_admin {
            return ResolvedAccess::Denied {
                role_reason: ROLE_REASON_ADMIN_ONLY.to_string(),
                can_choose_lyrics: true,
            };
        }
        let policy = app_policy(&caller.username, settings);
        ResolvedAccess::Direct {
            scope: EditScope::Any,
            can_open_manage: caller.is_admin && caller.octo_manage_offered,
            library_actions_enabled: policy.on(),
            allowed: policy.listed(),
        }
    }

    fn personal_scope_for_song(&self, user: &str, song_id: &str) -> Option<EditScope> {
        let dest = self.personal_library.destination(user)?;
        let library_id = dest.library_id?;
        if !self.personal_library.owns_song(user, song_id) {
            return None;
        }
        Some(EditScope::PersonalOnly {
            user: dest.user,
            library_id,
            root: dest.root.to_string_lossy().into_owned(),
        })
    }

    async fn require_direct_scope(
        &self,
        song_id: &str,
        caller: &SongFixCaller,
    ) -> Result<EditScope, SongFixError> {
        if dotnet::is_blank(&caller.username) {
            return Err(SongFixError::new(
                50,
                "Sign in with a username to change songs in the library.",
            ));
        }
        let settings = self.settings.current();
        match self.resolve_access(song_id, caller, &settings) {
            ResolvedAccess::Direct {
                scope,
                library_actions_enabled,
                allowed,
                ..
            } => {
                if let Some(why) = self.kept_elsewhere(song_id).await {
                    return Err(SongFixError::new(50, why));
                }
                if !library_actions_enabled {
                    return Err(SongFixError::new(50, ROLE_REASON_LIBRARY_ACTIONS_OFF));
                }
                if !allowed {
                    return Err(SongFixError::new(50, ROLE_REASON_NOT_ALLOWED));
                }
                Ok(scope)
            }
            ResolvedAccess::RequestOnly { role_reason, .. } | ResolvedAccess::Denied { role_reason, .. } => {
                Err(SongFixError::new(50, role_reason))
            }
        }
    }

    async fn run_put_back(
        &self,
        unlocked: &mut Unlocked,
        song_id: &str,
        caller: &SongFixCaller,
    ) -> Result<SongFixSnapshotWire, SongFixError> {
        let scope = self.require_direct_scope(song_id, caller).await?;
        let busy_put_back = || SongFixSnapshotWire {
            fix_id: mint_fix_id(),
            id: song_id.to_string(),
            issue: None,
            mismatch: None,
            state: "busy".to_string(),
            stage_text: None,
            candidate_index: None,
            candidate_total: None,
            reload_mode: "none".to_string(),
            revision: None,
            detail: Some("A fix is already running for this song. Try again in a moment.".to_string()),
            put_back_available: false,
            search_id: None,
        };
        let Ok(_put_back_guard) = self.state.try_reserve_put_back(song_id) else {
            return Ok(busy_put_back());
        };
        let queue_open_fix = self
            .upgrade_queue
            .job_for_song(song_id)
            .is_some_and(|job| job.fix.is_some() && UpgradeStates::open(&job.state));
        if queue_open_fix {
            return Ok(busy_put_back());
        }

        let restorable = self
            .library_edits
            .find_restorable_for(song_id, &scope, unlocked)
            .await;
        let prior_action = restorable.as_ref().map(|r| r.action);
        let prior_fix_id = restorable.as_ref().and_then(|r| r.fix_id.clone());

        let policy = app_policy(&caller.username, &self.settings.current());
        let outcome = self
            .library_edits
            .restore_scoped_unlocked(unlocked, song_id, &caller.username, &policy, &scope)
            .await;
        let fix_id = mint_fix_id();

        let snapshot = if outcome.state.eq_ignore_ascii_case("applied") {
            let reload_mode = match prior_action {
                Some(LibraryAction::BetterQuality) => "keepPosition",
                _ => "restart",
            };
            let revision = self.current_or_recorded_revision(song_id);
            info!(
                song_id = %song_id,
                user = %caller.username,
                restored_from_action = ?prior_action,
                removed_original_blacklist = prior_fix_id.is_some(),
                "song_fix.put_back"
            );
            SongFixSnapshotWire {
                fix_id: fix_id.clone(),
                id: song_id.to_string(),
                issue: None,
                mismatch: None,
                state: "done".to_string(),
                stage_text: None,
                candidate_index: None,
                candidate_total: None,
                reload_mode: reload_mode.to_string(),
                revision: Some(revision),
                detail: Some("Previous copy put back.".to_string()),
                put_back_available: false,
                search_id: None,
            }
        } else if outcome.detail.as_deref() == Some(BUSY_TEXT) {
            SongFixSnapshotWire {
                fix_id: fix_id.clone(),
                id: song_id.to_string(),
                issue: None,
                mismatch: None,
                state: "busy".to_string(),
                stage_text: None,
                candidate_index: None,
                candidate_total: None,
                reload_mode: "none".to_string(),
                revision: None,
                detail: Some(BUSY_TEXT.to_string()),
                put_back_available: restorable.is_some(),
                search_id: None,
            }
        } else {
            let detail = if outcome.state.eq_ignore_ascii_case("rehearsed") {
                "Library actions are paused in test mode in server settings, so nothing was changed."
                    .to_string()
            } else if outcome.state.eq_ignore_ascii_case("folderunavailable") {
                "Your music folder is not available right now. Try again in a moment.".to_string()
            } else if outcome.detail.as_deref() == Some(OWNER_ONLY_SHARED) {
                OWNER_ONLY_SHARED.to_string()
            } else if outcome.detail.as_deref().is_some_and(|detail| {
                detail == crate::services::lidarr::lidarr_files::LIDARR_KEEPS
                    || detail == crate::services::lidarr::lidarr_files::LIDARR_SILENT
            }) {
                outcome.detail.unwrap_or_default()
            } else {
                "Could not put back the previous copy. Your current file was left untouched.".to_string()
            };
            SongFixSnapshotWire {
                fix_id: fix_id.clone(),
                id: song_id.to_string(),
                issue: None,
                mismatch: None,
                state: "failed".to_string(),
                stage_text: None,
                candidate_index: None,
                candidate_total: None,
                reload_mode: "none".to_string(),
                revision: None,
                detail: Some(detail),
                put_back_available: false,
                search_id: None,
            }
        };

        self.state.put_finished(SongFixRecord {
            fix_id,
            song_id: song_id.to_string(),
            snapshot: snapshot.clone(),
            updated_utc: Utc::now(),
        });
        Ok(snapshot)
    }

    async fn run_request_fix(
        &self,
        song_id: &str,
        issue: Option<FixIssue>,
        mismatch: Option<WrongVersionKind>,
        note: Option<&str>,
        caller: &SongFixCaller,
    ) -> Result<SongFixSnapshotWire, SongFixError> {
        let Some(member) = caller.family.as_ref().filter(|c| c.managed) else {
            return Err(SongFixError::new(50, "Fix requests are for family accounts."));
        };
        if member.role == Role::Kid || member.abilities.add_to_library == AddToLibrary::SaveOnly {
            return Err(SongFixError::new(50, ROLE_REASON_NO_FIXES));
        }
        if let Some(why) = self.kept_elsewhere(song_id).await {
            return Err(SongFixError::new(50, why));
        }
        let Some(issue) = issue else {
            return Err(SongFixError::new(10, "Required parameter is missing: issue"));
        };
        let facts = self.local_request_facts(song_id).await;
        let spec = FixRequestSpec {
            issue: issue.as_str().to_string(),
            mismatch: mismatch.map(|kind| kind.as_str().to_string()),
            song_id: Some(song_id.to_string()),
        };
        let made = self
            .family_request_service
            .create_fix_request(&member.user, song_id, spec, facts, note)
            .map_err(|err| SongFixError::new(err.code, err.to_string()))?;

        let snapshot = SongFixSnapshotWire {
            fix_id: made.id.clone(),
            id: song_id.to_string(),
            issue: Some(issue.as_str().to_string()),
            mismatch: mismatch.map(|kind| kind.as_str().to_string()),
            state: "requested".to_string(),
            stage_text: None,
            candidate_index: None,
            candidate_total: None,
            reload_mode: "none".to_string(),
            revision: None,
            detail: Some("Sent to family manager.".to_string()),
            put_back_available: false,
            search_id: None,
        };
        self.state.put_finished(SongFixRecord {
            fix_id: made.id,
            song_id: song_id.to_string(),
            snapshot: snapshot.clone(),
            updated_utc: Utc::now(),
        });
        Ok(snapshot)
    }

    async fn run_manual_pick(
        &self,
        song_id: &str,
        issue: FixIssue,
        mismatch: Option<WrongVersionKind>,
        scope: &EditScope,
        caller: &SongFixCaller,
    ) -> Result<SongFixSnapshotWire, SongFixError> {
        let Some(resolved) = self.resolver.resolve(song_id).await else {
            return Err(SongFixError::new(70, "Song not found in your library."));
        };
        if let Err(msg) = self.library_edits.check_scope_async(scope, &resolved).await {
            return Err(SongFixError::new(50, msg));
        }

        let fix_id = mint_fix_id();
        let bad_copy_scope = match scope {
            EditScope::PersonalOnly { user, .. } => BadCopyScope::personal(user),
            EditScope::Any => BadCopyScope::Shared,
        };
        let path = PathBuf::from(&resolved.absolute_path);
        let bad_sha256 = sha256_file(&path).await.unwrap_or_default();
        let fingerprint_rule = if issue.uses_exact_master_fingerprint(mismatch) {
            match self.candidate_deps.compressed_fingerprint(&path).await {
                Some(cp) if !cp.trim().is_empty() => FingerprintRule::ExactMasterOnly(cp),
                _ => FingerprintRule::HashOnly,
            }
        } else {
            FingerprintRule::HashOnly
        };
        self.record_bad_copy_and_peer(
            song_id,
            &fix_id,
            issue,
            &bad_copy_scope,
            &bad_sha256,
            fingerprint_rule,
            &resolved,
        )
        .await;

        let Some(found) = self
            .song_finder
            .start(
                song_id,
                &caller.username,
                &CancellationToken::new(),
                &app_policy(&caller.username, &self.settings.current()),
            )
            .await
        else {
            return Err(SongFixError::new(70, "No song with this id"));
        };
        let snapshot = SongFixSnapshotWire {
            fix_id: fix_id.clone(),
            id: song_id.to_string(),
            issue: Some(issue.as_str().to_string()),
            mismatch: mismatch.map(|kind| kind.as_str().to_string()),
            state: "manualPick".to_string(),
            stage_text: None,
            candidate_index: None,
            candidate_total: None,
            reload_mode: "none".to_string(),
            revision: None,
            detail: found
                .error
                .map(|_| "Could not start a manual search right now. Try again in a moment.".to_string()),
            put_back_available: false,
            search_id: Some(found.id),
        };
        self.state.put_finished(SongFixRecord {
            fix_id,
            song_id: song_id.to_string(),
            snapshot: snapshot.clone(),
            updated_utc: Utc::now(),
        });
        Ok(snapshot)
    }

    async fn run_replace(
        &self,
        song_id: &str,
        issue: FixIssue,
        mismatch: Option<WrongVersionKind>,
        manual_pick: bool,
        caller: &SongFixCaller,
    ) -> Result<SongFixSnapshotWire, SongFixError> {
        let scope = self.require_direct_scope(song_id, caller).await?;
        if manual_pick {
            if !matches!(scope, EditScope::Any) {
                return Err(SongFixError::new(
                    50,
                    "Only a server admin can pick a replacement copy manually.",
                ));
            }
            return self
                .run_manual_pick(song_id, issue, mismatch, &scope, caller)
                .await;
        }

        let fix_id = mint_fix_id();
        let initial_snapshot = SongFixSnapshotWire {
            fix_id: fix_id.clone(),
            id: song_id.to_string(),
            issue: Some(issue.as_str().to_string()),
            mismatch: mismatch.map(|kind| kind.as_str().to_string()),
            state: "queued".to_string(),
            stage_text: Some(initial_stage_text(issue, mismatch).to_string()),
            candidate_index: None,
            candidate_total: None,
            reload_mode: reload_mode_for(issue, mismatch).to_string(),
            revision: None,
            detail: None,
            put_back_available: false,
            search_id: None,
        };
        let initial_record = SongFixRecord {
            fix_id: fix_id.clone(),
            song_id: song_id.to_string(),
            snapshot: initial_snapshot.clone(),
            updated_utc: Utc::now(),
        };
        let reservation = match self.state.try_reserve_active(song_id, initial_record) {
            Ok(guard) => guard,
            Err(ReserveError::Active(existing)) => return Ok(existing.snapshot),
            Err(ReserveError::PutBackInFlight) => {
                return Ok(SongFixSnapshotWire {
                    fix_id: mint_fix_id(),
                    id: song_id.to_string(),
                    issue: Some(issue.as_str().to_string()),
                    mismatch: mismatch.map(|kind| kind.as_str().to_string()),
                    state: "busy".to_string(),
                    stage_text: None,
                    candidate_index: None,
                    candidate_total: None,
                    reload_mode: "none".to_string(),
                    revision: None,
                    detail: Some(BUSY_TEXT.to_string()),
                    put_back_available: false,
                    search_id: None,
                });
            }
        };

        if let Some(job) = self.upgrade_queue.job_for_song(song_id)
            && let Some(fix) = &job.fix
            && UpgradeStates::open(&job.state)
        {
            let existing_snap = snapshot_from_job(&job, fix, self.current_revision_opt());
            self.state.adopt_joined_active(
                &fix_id,
                SongFixRecord {
                    fix_id: fix.fix_id.clone(),
                    song_id: song_id.to_string(),
                    snapshot: existing_snap.clone(),
                    updated_utc: job.updated_utc,
                },
            );
            reservation.commit();
            return Ok(self
                .state
                .by_fix_id(&fix.fix_id)
                .map(|r| r.snapshot)
                .unwrap_or(existing_snap));
        }

        let Some(busy_guard) = self.action_journal.take(&[BusyKey::Song(song_id.to_string())]) else {
            return Ok(SongFixSnapshotWire {
                fix_id: mint_fix_id(),
                id: song_id.to_string(),
                issue: Some(issue.as_str().to_string()),
                mismatch: mismatch.map(|kind| kind.as_str().to_string()),
                state: "busy".to_string(),
                stage_text: None,
                candidate_index: None,
                candidate_total: None,
                reload_mode: "none".to_string(),
                revision: None,
                detail: Some(BUSY_TEXT.to_string()),
                put_back_available: false,
                search_id: None,
            });
        };

        if !self.upgrade_sources.ready() {
            return Ok(SongFixSnapshotWire {
                fix_id: mint_fix_id(),
                id: song_id.to_string(),
                issue: Some(issue.as_str().to_string()),
                mismatch: mismatch.map(|kind| kind.as_str().to_string()),
                state: "failed".to_string(),
                stage_text: None,
                candidate_index: None,
                candidate_total: None,
                reload_mode: "none".to_string(),
                revision: None,
                detail: Some(ROLE_REASON_NO_SOURCES.to_string()),
                put_back_available: false,
                search_id: None,
            });
        }

        let Some(resolved) = self.resolver.resolve(song_id).await else {
            return Err(SongFixError::new(70, "Song not found in your library."));
        };
        if let Err(msg) = self.library_edits.check_scope_async(&scope, &resolved).await {
            return Err(SongFixError::new(50, msg));
        }

        let bad_copy_scope = match &scope {
            EditScope::PersonalOnly { user, .. } => BadCopyScope::personal(user),
            EditScope::Any => BadCopyScope::Shared,
        };
        let path = PathBuf::from(&resolved.absolute_path);
        let bad_sha256 = sha256_file(&path).await.unwrap_or_default();

        let fingerprint_rule = if issue.uses_exact_master_fingerprint(mismatch) {
            match self.candidate_deps.compressed_fingerprint(&path).await {
                Some(cp) if !cp.trim().is_empty() => FingerprintRule::ExactMasterOnly(cp),
                _ => FingerprintRule::HashOnly,
            }
        } else {
            FingerprintRule::HashOnly
        };

        let (lrc_text, old_vocal_profile) = if issue == FixIssue::Instrumental {
            let lrc = self.resolve_synced_lyrics(song_id, &resolved).await;
            let duration_s = resolved
                .duration_seconds
                .map(f64::from)
                .filter(|d| *d > 0.0)
                .unwrap_or(180.0);
            let verdict = self
                .candidate_deps
                .analyze_vocals(&path, duration_s, lrc.as_deref())
                .await;
            match verdict {
                VocalVerdict::Present(profile) | VocalVerdict::Absent(profile) => (lrc, Some(profile)),
                VocalVerdict::Inconclusive(reason) if is_ffmpeg_missing_reason(&reason) => {
                    let snapshot = SongFixSnapshotWire {
                        fix_id: fix_id.clone(),
                        id: song_id.to_string(),
                        issue: Some(issue.as_str().to_string()),
                        mismatch: mismatch.map(|kind| kind.as_str().to_string()),
                        state: "failed".to_string(),
                        stage_text: None,
                        candidate_index: None,
                        candidate_total: None,
                        reload_mode: "none".to_string(),
                        revision: None,
                        detail: Some(FFMPEG_MISSING_VOCAL_DETAIL.to_string()),
                        put_back_available: false,
                        search_id: None,
                    };
                    self.state.put_finished(SongFixRecord {
                        fix_id,
                        song_id: song_id.to_string(),
                        snapshot: snapshot.clone(),
                        updated_utc: Utc::now(),
                    });
                    reservation.commit();
                    return Ok(snapshot);
                }
                VocalVerdict::Inconclusive(_) => (lrc, None),
            }
        } else {
            (None, None)
        };

        self.record_bad_copy_and_peer(
            song_id,
            &fix_id,
            issue,
            &bad_copy_scope,
            &bad_sha256,
            fingerprint_rule,
            &resolved,
        )
        .await;

        let (personal_library_id, personal_root) = match &scope {
            EditScope::PersonalOnly { library_id, root, .. } => (Some(*library_id), Some(root.clone())),
            EditScope::Any => (None, None),
        };
        let now = truncate_to_100ns(Utc::now());
        let persisted = PersistedFixJob {
            fix_id: fix_id.clone(),
            issue,
            mismatch,
            scope: bad_copy_scope.clone(),
            requested_by: caller.username.clone(),
            old_vocal_profile,
            bad_sha256,
            started_utc: now,
            lrc_text,
            expected_duration_s: resolved.duration_seconds.map(f64::from),
            personal_library_id,
            personal_root,
        };
        let ask = UpgradeAsk {
            navidrome_id: song_id.to_string(),
            title: (!resolved.title.is_empty()).then(|| resolved.title.clone()),
            artist: (!resolved.artist.is_empty()).then(|| resolved.artist.clone()),
            album: (!resolved.album.is_empty()).then(|| resolved.album.clone()),
            suffix: (!resolved.suffix.is_empty()).then(|| resolved.suffix.clone()),
            attempt_key: None,
            pick: None,
        };

        drop(busy_guard);
        let queued_job = match self.upgrade_queue.promote_or_enqueue_fix(ask, persisted) {
            Ok(job) => job,
            Err(err) => {
                let (state_name, detail_text) = if err.to_ascii_lowercase().contains("already running") {
                    (
                        "busy",
                        "Another change to this song is already running. Try again in a moment.",
                    )
                } else {
                    (
                        "failed",
                        "Could not start fixing this song right now. Your original file was left untouched.",
                    )
                };
                let snapshot = SongFixSnapshotWire {
                    fix_id: fix_id.clone(),
                    id: song_id.to_string(),
                    issue: Some(issue.as_str().to_string()),
                    mismatch: mismatch.map(|kind| kind.as_str().to_string()),
                    state: state_name.to_string(),
                    stage_text: None,
                    candidate_index: None,
                    candidate_total: None,
                    reload_mode: "none".to_string(),
                    revision: None,
                    detail: Some(detail_text.to_string()),
                    put_back_available: false,
                    search_id: None,
                };
                self.state.put_finished(SongFixRecord {
                    fix_id,
                    song_id: song_id.to_string(),
                    snapshot: snapshot.clone(),
                    updated_utc: Utc::now(),
                });
                reservation.commit();
                return Ok(snapshot);
            }
        };

        let effective_fix = queued_job.fix.as_ref();
        let effective_fix_id = effective_fix
            .map(|f| f.fix_id.clone())
            .unwrap_or_else(|| fix_id.clone());
        let fallback_snapshot = match effective_fix {
            Some(fix) => snapshot_from_job(&queued_job, fix, None),
            None => initial_snapshot,
        };
        if effective_fix_id == fix_id {
            self.state.put_active(SongFixRecord {
                fix_id: effective_fix_id.clone(),
                song_id: song_id.to_string(),
                snapshot: fallback_snapshot.clone(),
                updated_utc: Utc::now(),
            });
        } else {
            self.state.adopt_joined_active(
                &fix_id,
                SongFixRecord {
                    fix_id: effective_fix_id.clone(),
                    song_id: song_id.to_string(),
                    snapshot: fallback_snapshot.clone(),
                    updated_utc: Utc::now(),
                },
            );
        }
        reservation.commit();
        let snapshot = self
            .state
            .by_fix_id(&effective_fix_id)
            .map(|record| record.snapshot)
            .unwrap_or(fallback_snapshot);
        info!(
            fix_id = %effective_fix_id,
            song_id = %song_id,
            user = %caller.username,
            issue = %issue.as_str(),
            mismatch = ?mismatch,
            scope = ?bad_copy_scope,
            "song_fix.started"
        );
        Ok(snapshot)
    }

    async fn record_bad_copy_and_peer(
        &self,
        song_id: &str,
        fix_id: &str,
        issue: FixIssue,
        scope: &BadCopyScope,
        bad_sha256: &str,
        fingerprint_rule: FingerprintRule,
        resolved: &ResolvedSongFile,
    ) {
        let mapping = self
            .local_library
            .find_mapping_by_tags(
                Some(&resolved.artist),
                Some(&resolved.title),
                Some(&resolved.album),
            )
            .await;
        let peer = mapping
            .as_ref()
            .and_then(|m| m.source_peer.clone())
            .filter(|p| !p.trim().is_empty());
        let filename = mapping
            .as_ref()
            .and_then(|m| m.source_file.clone())
            .filter(|f| !f.trim().is_empty());

        if !bad_sha256.is_empty() {
            self.bad_copies.record(BadCopyEntry {
                sha256: bad_sha256.to_string(),
                song_id: song_id.to_string(),
                scope: scope.normalized(),
                role: BadCopyRole::FlaggedOriginal,
                fix_id: fix_id.to_string(),
                issue: issue.as_str().to_string(),
                fingerprint_rule,
                peer: peer.clone(),
                filename: filename.clone(),
                recorded_utc: truncate_to_100ns(Utc::now()),
            });
        }

        if let (Some(peer_name), Some(file_name)) = (peer.as_deref(), filename.as_deref()) {
            let song_scope = SongScope::named(
                &resolved.artist,
                &resolved.title,
                (!resolved.album.is_empty()).then_some(resolved.album.as_str()),
                resolved.duration_seconds,
            );
            let track = format!("{} - {}", resolved.artist, resolved.title);
            self.rejected_peers.deny_for_song(
                &song_scope,
                Some(peer_name),
                Some(file_name),
                &format!("Fix this song ({})", issue.as_str()),
                &track,
            );
        }
    }

    async fn resolve_synced_lyrics(&self, song_id: &str, resolved: &ResolvedSongFile) -> Option<String> {
        let audio_path = PathBuf::from(&resolved.absolute_path);
        let sidecar_and_tags = tokio::task::spawn_blocking(move || {
            let mut lrc_path: OsString = song_lyrics::stem(&audio_path).into_os_string();
            lrc_path.push(".lrc");
            let lrc_path = PathBuf::from(lrc_path);
            if let Ok(text) = state_file::read_all_text(&lrc_path)
                && is_synced_lrc(&text)
            {
                return Some(text);
            }
            if let Ok(Some(tag_text)) = song_lyrics::read_tag_lyrics(&audio_path)
                && is_synced_lrc(&tag_text)
            {
                return Some(tag_text);
            }
            None
        })
        .await
        .ok()
        .flatten();
        if sidecar_and_tags.is_some() {
            return sidecar_and_tags;
        }

        if let Some(pin) = self.lyrics_choices.get(song_id).or_else(|| {
            self.lyrics_choices
                .find_by_name(&resolved.artist, &resolved.title)
        }) && let Some(synced) = pin.synced
            && is_synced_lrc(&synced)
        {
            return Some(synced);
        }

        if dotnet::is_blank(&resolved.artist) || dotnet::is_blank(&resolved.title) {
            return None;
        }
        let query = LyricsQuery::new(
            resolved.artist.clone(),
            resolved.title.clone(),
            (!resolved.album.is_empty()).then(|| resolved.album.clone()),
            resolved.duration_seconds,
        );
        let lookup_ct = CancellationToken::new();
        let lookup = tokio::time::timeout(
            LYRICS_LOOKUP_BUDGET,
            self.lyrics_service.find(&query, &lookup_ct, LyricsTiming::None),
        )
        .await;
        match lookup {
            Ok(found) => found
                .result
                .and_then(|res| if res.instrumental { None } else { res.synced })
                .filter(|text| is_synced_lrc(text)),
            Err(_) => {
                lookup_ct.cancel();
                None
            }
        }
    }

    async fn local_request_facts(&self, song_id: &str) -> RequestFacts {
        if let Ok(Some(facts)) = self.resolver.song_facts(song_id).await {
            return RequestFacts {
                title: facts.title,
                artist: facts.artist,
                album: facts.album,
                cover_art: song_id.to_string(),
                title_facts: None,
            };
        }
        if let Some(resolved) = self.resolver.resolve(song_id).await {
            return RequestFacts {
                title: resolved.title,
                artist: resolved.artist,
                album: resolved.album,
                cover_art: song_id.to_string(),
                title_facts: None,
            };
        }
        RequestFacts {
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            cover_art: song_id.to_string(),
            title_facts: None,
        }
    }

    fn current_revision_opt(&self) -> Option<String> {
        let seq = self.id_registry.choice_seq();
        (seq > 0).then(|| seq.to_string())
    }

    fn current_or_recorded_revision(&self, song_id: &str) -> String {
        let seq = self.id_registry.choice_seq();
        if seq > 0 {
            seq.to_string()
        } else {
            self.id_registry.record_library_change(song_id).to_string()
        }
    }
}

impl FixJobObserver for SongFixService {
    fn on_fix_started(&self, song_id: &str, fix: &PersistedFixJob) -> Option<FixProgressCallback> {
        let snapshot = SongFixSnapshotWire {
            fix_id: fix.fix_id.clone(),
            id: song_id.to_string(),
            issue: Some(fix.issue.as_str().to_string()),
            mismatch: fix.mismatch.map(|kind| kind.as_str().to_string()),
            state: "searching".to_string(),
            stage_text: Some(initial_stage_text(fix.issue, fix.mismatch).to_string()),
            candidate_index: None,
            candidate_total: None,
            reload_mode: reload_mode_for(fix.issue, fix.mismatch).to_string(),
            revision: None,
            detail: None,
            put_back_available: false,
            search_id: None,
        };
        self.state.put_active(SongFixRecord {
            fix_id: fix.fix_id.clone(),
            song_id: song_id.to_string(),
            snapshot,
            updated_utc: Utc::now(),
        });

        let state = Arc::clone(&self.state);
        let song_owned = song_id.to_string();
        let fix_owned = fix.fix_id.clone();
        Some(Arc::new(move |index: usize, total: usize, stage: &str| {
            state.update_progress(&song_owned, &fix_owned, index, total, stage);
        }))
    }

    fn on_fix_finished(
        &self,
        song_id: &str,
        fix: &PersistedFixJob,
        upgrade_state: &str,
        _detail: Option<&str>,
    ) {
        let revision = if upgrade_state == UpgradeStates::UPGRADED {
            Some(self.current_or_recorded_revision(song_id))
        } else {
            None
        };
        let (state_wire, reload_mode, put_back_available, clean_detail) = match upgrade_state {
            UpgradeStates::UPGRADED => (
                "done",
                reload_mode_for(fix.issue, fix.mismatch),
                true,
                Some("Your catalog is updated with the new copy.".to_string()),
            ),
            UpgradeStates::NOT_FOUND => (
                "notFound",
                "none",
                false,
                Some("Your original file was left untouched. You can pick a copy yourself.".to_string()),
            ),
            UpgradeStates::WAITING => (
                "waiting",
                reload_mode_for(fix.issue, fix.mismatch),
                false,
                Some("Waiting for a download source to become available.".to_string()),
            ),
            _ => (
                "failed",
                "none",
                false,
                Some(
                    "Could not finish replacing this song. Your original file was left untouched."
                        .to_string(),
                ),
            ),
        };
        let snapshot = SongFixSnapshotWire {
            fix_id: fix.fix_id.clone(),
            id: song_id.to_string(),
            issue: Some(fix.issue.as_str().to_string()),
            mismatch: fix.mismatch.map(|kind| kind.as_str().to_string()),
            state: state_wire.to_string(),
            stage_text: None,
            candidate_index: None,
            candidate_total: None,
            reload_mode: reload_mode.to_string(),
            revision,
            detail: clean_detail,
            put_back_available,
            search_id: None,
        };
        let record = SongFixRecord {
            fix_id: fix.fix_id.clone(),
            song_id: song_id.to_string(),
            snapshot,
            updated_utc: Utc::now(),
        };
        if upgrade_state == UpgradeStates::WAITING {
            self.state.put_active(record);
        } else {
            self.state.put_finished(record);
        }
        info!(
            fix_id = %fix.fix_id,
            song_id = %song_id,
            outcome = %state_wire,
            reload_mode = %reload_mode,
            "song_fix.completed"
        );
    }
}

fn mint_fix_id() -> String {
    format!("fx-{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}

fn is_synced_lrc(text: &str) -> bool {
    matches!(
        SongLyrics::timing_of(Some(text)),
        LyricsTiming::Line | LyricsTiming::Word
    )
}

fn is_ffmpeg_missing_reason(reason: &str) -> bool {
    reason.to_ascii_lowercase().contains("not available")
}

pub fn reload_mode_for(issue: FixIssue, mismatch: Option<WrongVersionKind>) -> &'static str {
    match (issue, mismatch) {
        (FixIssue::QualityGlitch, _) => "keepPosition",
        (FixIssue::WrongVersion, Some(WrongVersionKind::Clean)) => "keepPosition",
        _ => "restart",
    }
}

fn initial_stage_text(issue: FixIssue, mismatch: Option<WrongVersionKind>) -> &'static str {
    match (issue, mismatch) {
        (FixIssue::Instrumental, _) => "Looking for a vocal copy...",
        (FixIssue::WrongVersion, Some(WrongVersionKind::Clean)) => "Looking for an explicit copy...",
        (FixIssue::WrongVersion, Some(WrongVersionKind::LiveOrAcoustic)) => {
            "Looking for the studio version..."
        }
        (FixIssue::WrongVersion, Some(WrongVersionKind::RemixOrSpeed)) => {
            "Looking for the original studio version..."
        }
        (FixIssue::WrongVersion, _) => "Looking for the right recording...",
        (FixIssue::QualityGlitch, _) => "Looking for a clean copy...",
    }
}

fn progress_stage_text(state: &str, index: usize, total: usize) -> String {
    match (state, index > 0, total > 0) {
        ("checking", true, true) => format!("Checking copy {index} of {total}"),
        ("checking", true, false) => format!("Checking copy {index}"),
        ("checking", false, _) => "Checking candidate copy...".to_string(),
        (_, true, true) => format!("Trying copy {index} of {total}"),
        (_, true, false) => format!("Trying copy {index}"),
        _ => "Looking for a better copy...".to_string(),
    }
}

fn snapshot_from_job(
    job: &UpgradeJob,
    fix: &PersistedFixJob,
    revision: Option<String>,
) -> SongFixSnapshotWire {
    let (state_wire, reload_mode, put_back_available, stage_text) = match job.state.as_str() {
        UpgradeStates::QUEUED => (
            "queued",
            reload_mode_for(fix.issue, fix.mismatch),
            false,
            Some("Waiting to start...".to_string()),
        ),
        UpgradeStates::WAITING => (
            "waiting",
            reload_mode_for(fix.issue, fix.mismatch),
            false,
            Some("Waiting for a download source...".to_string()),
        ),
        UpgradeStates::WORKING => (
            "searching",
            reload_mode_for(fix.issue, fix.mismatch),
            false,
            Some(initial_stage_text(fix.issue, fix.mismatch).to_string()),
        ),
        UpgradeStates::UPGRADED => ("done", reload_mode_for(fix.issue, fix.mismatch), true, None),
        UpgradeStates::NOT_FOUND => ("notFound", "none", false, None),
        _ => ("failed", "none", false, None),
    };
    let detail = match state_wire {
        "done" => Some("Your catalog is updated with the new copy.".to_string()),
        "notFound" => {
            Some("Your original file was left untouched. You can pick a copy yourself.".to_string())
        }
        "waiting" => Some("Waiting for a download source to become available.".to_string()),
        "failed" => {
            Some("Could not finish replacing this song. Your original file was left untouched.".to_string())
        }
        _ => None,
    };
    SongFixSnapshotWire {
        fix_id: fix.fix_id.clone(),
        id: job.navidrome_id.clone(),
        issue: Some(fix.issue.as_str().to_string()),
        mismatch: fix.mismatch.map(|kind| kind.as_str().to_string()),
        state: state_wire.to_string(),
        stage_text,
        candidate_index: None,
        candidate_total: None,
        reload_mode: reload_mode.to_string(),
        revision: if state_wire == "done" { revision } else { None },
        detail,
        put_back_available,
        search_id: None,
    }
}

fn action_wire_and_summary(action: LibraryAction) -> (&'static str, &'static str) {
    match action {
        LibraryAction::BetterQuality => ("upgrade", "Swapped during Better quality upgrade"),
        LibraryAction::WrongVersion => ("wrongVersion", "Swapped during a version fix"),
        LibraryAction::WrongSong => ("wrongSong", "Swapped during a song fix"),
        LibraryAction::Delete => ("remove", "Removed from your library"),
        _ => ("replace", "Restore the copy from before the last swap."),
    }
}

fn build_put_back_info(copy: RestorableCopy) -> PutBackInfoWire {
    let (action_wire, default_summary) = action_wire_and_summary(copy.action);
    let swapped_at = copy.at_utc.to_rfc3339_opts(SecondsFormat::Secs, true);
    let was_summary = copy.was_summary;
    let now_summary = copy.now_summary;
    let summary = match (was_summary.as_deref(), now_summary.as_deref()) {
        (Some(was), Some(now)) => format!("Restore {was} (replaces {now})"),
        (Some(was), None) => format!("Restore {was}"),
        _ => default_summary.to_string(),
    };
    PutBackInfoWire {
        available: true,
        action: Some(action_wire.to_string()),
        swapped_at: Some(swapped_at),
        was_summary,
        now_summary,
        summary: Some(summary),
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    fn record(fix_id: &str, song_id: &str, state: &str) -> SongFixRecord {
        SongFixRecord {
            fix_id: fix_id.to_string(),
            song_id: song_id.to_string(),
            snapshot: SongFixSnapshotWire {
                fix_id: fix_id.to_string(),
                id: song_id.to_string(),
                issue: Some("instrumental".to_string()),
                mismatch: None,
                state: state.to_string(),
                stage_text: None,
                candidate_index: None,
                candidate_total: None,
                reload_mode: "restart".to_string(),
                revision: None,
                detail: None,
                put_back_available: false,
                search_id: None,
            },
            updated_utc: Utc::now(),
        }
    }

    #[test]
    fn put_active_never_reverts_terminal_or_advanced_state_back_to_queued() {
        let state = Arc::new(SongFixState::default());
        let reservation = state
            .try_reserve_active("song-1", record("fx-fast", "song-1", "queued"))
            .expect("reserved");

        state.put_active(record("fx-fast", "song-1", "searching"));
        state.put_active(record("fx-fast", "song-1", "queued"));
        assert_eq!(
            state.by_fix_id("fx-fast").expect("exists").snapshot.state,
            "searching"
        );
        assert_eq!(
            state.active_for_song("song-1").expect("active").snapshot.state,
            "searching"
        );

        state.put_finished(record("fx-fast", "song-1", "done"));
        state.put_active(record("fx-fast", "song-1", "queued"));
        state.put_active(record("fx-fast", "song-1", "searching"));
        reservation.commit();

        assert!(state.active_for_song("song-1").is_none());
        assert_eq!(state.by_fix_id("fx-fast").expect("done").snapshot.state, "done");
    }

    #[test]
    fn reservation_drop_releases_song_on_early_exit_and_blocks_put_back_while_held() {
        let state = Arc::new(SongFixState::default());
        {
            let _guard = state
                .try_reserve_active("song-2", record("fx-prep", "song-2", "queued"))
                .expect("reserved");
            assert!(state.try_reserve_put_back("song-2").is_err());
            assert!(matches!(
                state.try_reserve_active("song-2", record("fx-dup", "song-2", "queued")),
                Err(ReserveError::Active(existing)) if existing.fix_id == "fx-prep"
            ));
        }
        assert!(state.active_for_song("song-2").is_none());
        assert!(state.by_fix_id("fx-prep").is_none());
        let _put_back = state
            .try_reserve_put_back("song-2")
            .expect("put back allowed once reservation dropped");
        assert!(matches!(
            state.try_reserve_active("song-2", record("fx-after", "song-2", "queued")),
            Err(ReserveError::PutBackInFlight)
        ));
    }
}
