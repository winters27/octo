//! Where a download goes: the configured layout, the name it is filed under, a path already
//! taken, a library action's replacement, the files beside it, and the clean-up behind it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use octo_core::common::layout::{Field, Template, album_type_word, song_year};
use octo_core::common::path_helper::{PATH_BUDGET, POOL_BUDGET};
use octo_core::common::{
    AlbumHook, Layout, LayoutKind, LayoutValues, PathHelper, SettleHooks, Settled, SongIdentity,
    artist_credit, dotnet,
};
use octo_core::fingerprint::VerificationVerdict;
use octo_core::fingerprint::verification::RecordingProof;
use octo_core::lyrics::lyrics_text::LyricsText;
use octo_core::models::domain::Song;
use octo_core::settings::DownloadSource;
use octo_core::tagging::candidate_sources::is_various_artists;
use octo_media::cover::{cover_files, cover_image};
use octo_media::tags::{KeptIdentityTags, TagCommitter, release_fact_tags};
use tracing::{debug, error, info, warn};

use super::tagging::AlbumSiblingFile;
use super::{BaseDownloadService, FileNotFoundException, RequestedIdentity, file_exists, get_extension};
use crate::services::common::acquisition_tracker::{acquisition_event_kinds, key_of};
use crate::services::common::album_identity::{
    AlbumIdentity, LayoutTags, Shown, Verdict, album_files, artist_key, audio_files_in, disc_folders,
    find_album_folder, read_layout_tags,
};
use crate::services::common::gate_parked_store::SettleOrigin;
use crate::services::common::recent_placements::PlacedScope;
use crate::services::common::soulseek_hold_store::held_root;
use crate::services::common::track_acquisition_queue::{QueueGateClosed, SettleMember};
use crate::services::gate::check::{GateCancel, PlacementGate, PointOneOutcome, TargetSet};
use crate::services::gate::gated_fs::{
    self, CommittedPass, GateAccess, GatedFsError, Made, OsErrno, PassSet, RootFileError, RootMatch, Target,
};
use crate::services::gate::library_read::{open_tags_handle, read_identity_tags};
use crate::services::gate::locks::{LocksRef, Unlocked};
use crate::services::gate::outer_loop::{Exit, LoopOutcome};
use crate::services::gate::tag_commit::{GatedTagCommitter, StagedCommitter};
use crate::services::i_download_service::HeldEnd;
use crate::services::library::library_edit_service::{EditScope, check_canonical_personal_scope};
use crate::services::library::navidrome_song_path_resolver::{get_full_path, is_inside};
use crate::services::library::replacement_handoff::{ArrivedTags, PendingIngestReplace};
use crate::services::library::tidy::layout_pass::tag_values;
use crate::services::library::{ReplacementHandoff, ReplacementRejectedException};
use crate::services::lidarr::{FollowEnd, HELD_FOR_LIDARR, HeldPlacement};
use crate::services::local::{LoadState, LocalSongMapping};
use crate::services::lyrics::lyrics_sidecar_writer::LyricsJob;
use crate::services::own_library::report::fs_stat;
use crate::services::own_library::seam_types::FsStat;
use crate::services::own_library::service::OwnLibraryService;
use crate::services::soulseek::soulseek_download_service::INCOMING_FOLDER_NAME;

/// What a download's path is built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutChoice {
    pub folder_artist: String,
    pub file_artist: String,
    pub title: String,
    pub album: String,
    pub track: Option<i32>,
}

pub(crate) const STORAGE_FULL_MESSAGE: &str = "Your music folder is full";
pub(crate) const STORAGE_PERMISSION_MESSAGE: &str =
    "Octo does not have permission to write to your music folder";
pub(crate) const STORAGE_UNREACHABLE_MESSAGE: &str = "Your music folder is not reachable right now";
pub(crate) const STORAGE_WRITE_FAILED_MESSAGE: &str = "Octo could not save this song to your music folder";

/// A local storage or filesystem failure while saving a song into the music folder.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{user_message}")]
pub struct StorageWriteError {
    pub user_message: &'static str,
    pub errno: Option<OsErrno>,
    pub detail: String,
}

impl StorageWriteError {
    pub(crate) fn unreachable(detail: String) -> Self {
        Self {
            user_message: STORAGE_UNREACHABLE_MESSAGE,
            errno: None,
            detail,
        }
    }

    pub(crate) fn from_placement_error(err: &anyhow::Error) -> Option<Self> {
        for cause in err.chain() {
            if let Some(storage) = cause.downcast_ref::<Self>() {
                return Some(storage.clone());
            }
            if cause.downcast_ref::<QueueGateClosed>().is_some() {
                return Some(Self::unreachable(err.to_string()));
            }
            if let Some(rf) = cause.downcast_ref::<RootFileError>() {
                if rf.is_not_found() {
                    return None;
                }
                return Some(Self {
                    user_message: storage_message_for_errno(rf.errno, Some(&rf.source)),
                    errno: Some(rf.errno),
                    detail: err.to_string(),
                });
            }
            if let Some(gated) = cause.downcast_ref::<GatedFsError>() {
                return match gated {
                    GatedFsError::RootFile(rf) if !rf.is_not_found() => Some(Self {
                        user_message: storage_message_for_errno(rf.errno, Some(&rf.source)),
                        errno: Some(rf.errno),
                        detail: err.to_string(),
                    }),
                    GatedFsError::UnrootedIo { source, .. }
                        if source.kind() != std::io::ErrorKind::NotFound =>
                    {
                        let errno = OsErrno::from_io_error(source);
                        Some(Self {
                            user_message: storage_message_for_errno(errno, Some(source)),
                            errno: Some(errno),
                            detail: err.to_string(),
                        })
                    }
                    _ => None,
                };
            }
            if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
                if io_err.kind() == std::io::ErrorKind::NotFound {
                    return None;
                }
                let errno = OsErrno::from_io_error(io_err);
                return Some(Self {
                    user_message: storage_message_for_errno(errno, Some(io_err)),
                    errno: Some(errno),
                    detail: err.to_string(),
                });
            }
        }
        None
    }
}

pub(crate) fn storage_message_for_errno(errno: OsErrno, source: Option<&std::io::Error>) -> &'static str {
    if errno == OsErrno::NoSpc || source.is_some_and(|e| e.kind() == std::io::ErrorKind::StorageFull) {
        return STORAGE_FULL_MESSAGE;
    }
    if matches!(errno, OsErrno::Acces | OsErrno::Perm)
        || source.is_some_and(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            )
        })
    {
        return STORAGE_PERMISSION_MESSAGE;
    }
    STORAGE_WRITE_FAILED_MESSAGE
}

/// Returns a plain everyday error message when `err` represents a fatal local storage failure,
/// never matching `NoEnt` from missing temporary or incoming files.
pub(crate) fn fatal_storage_message(err: &anyhow::Error) -> Option<String> {
    for cause in err.chain() {
        if let Some(storage) = cause.downcast_ref::<StorageWriteError>() {
            return Some(storage.user_message.to_string());
        }
        if cause.downcast_ref::<QueueGateClosed>().is_some() {
            return Some(STORAGE_UNREACHABLE_MESSAGE.to_string());
        }
        if let Some(rf) = cause.downcast_ref::<RootFileError>()
            && !rf.is_not_found()
        {
            return Some(storage_message_for_errno(rf.errno, Some(&rf.source)).to_string());
        }
        if let Some(GatedFsError::RootFile(rf)) = cause.downcast_ref::<GatedFsError>()
            && !rf.is_not_found()
        {
            return Some(storage_message_for_errno(rf.errno, Some(&rf.source)).to_string());
        }
    }
    None
}

/// Where a download was placed; whether its album's folder (or its own, in a layout with none)
/// is new, which is the only place a cover.jpg may go without changing an album that was already
/// there; and the folder the layout gives its album alone, the only kind of folder a cover.jpg
/// may go in at all.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub path: String,
    pub created_folder: bool,
    pub album_folder: Option<String>,
    /// What the layout's names were filled from, for a file the layout placed.
    pub values: Option<LayoutValues>,
    /// Why the file could not be placed (a folder that could not be read, a move that failed):
    /// the download fails, rather than a file being kept where no scan sees it.
    pub failed: Option<String>,
    /// Structured storage write failure when placement failed due to local storage or permissions.
    pub storage_error: Option<StorageWriteError>,
    /// A file of the album folder the song joined, read while the folder was settled, whose
    /// album-level facts the song takes before its tags are written. `values` already carry
    /// them.
    pub pinned: Option<AlbumSiblingFile>,
}

impl Placement {
    pub fn new(path: impl Into<String>, created_folder: bool) -> Self {
        Self {
            path: path.into(),
            created_folder,
            album_folder: None,
            values: None,
            failed: None,
            storage_error: None,
            pinned: None,
        }
    }

    /// The placement with the folder the layout gives the song's album alone, if any.
    pub fn in_album_folder(mut self, album_folder: Option<String>) -> Self {
        self.album_folder = album_folder;
        self
    }
}

/// Held by every route that settles a name and moves a file into the library, so two of them
/// never make two folders of one name at once. Taken after `download`, a family pool claim
/// and the write gate's share, never before them, and no other lock is awaited under it.
pub(crate) static PLACEMENT: PlacementLock = PlacementLock;

/// The placement lock facade ([`PLACEMENT`]); all locking routes through `LocksRef`.
pub(crate) struct PlacementLock;

impl PlacementLock {
    /// Takes the placement lock through `locks` without running recovery; callers run
    /// [`recover_replacements`] explicitly under their own [`PassSet`].
    pub(crate) async fn placing<'l>(
        &self,
        locks: LocksRef<'l>,
    ) -> octo_gate_ticket::GatedMutexGuard<'l, 'l, ()> {
        locks.placement_lock().await
    }

    /// Non-blocking take of the placement lock through `locks`.
    #[allow(dead_code)]
    pub(crate) fn try_placing<'l>(
        &self,
        locks: LocksRef<'l>,
    ) -> Option<octo_gate_ticket::GatedMutexGuard<'l, 'l, ()>> {
        locks.try_placement_lock()
    }

    /// Makes the disk refuse to remove each of `paths` on this thread, until
    /// [`Self::allow_all`].
    #[cfg(test)]
    pub(crate) fn refuse_removals(&self, paths: &[&Path]) {
        REFUSED_REMOVALS.with(|refused| {
            refused
                .borrow_mut()
                .extend(paths.iter().map(|path| path.to_path_buf()))
        });
    }

    /// Makes the disk refuse to flush the folder of each of `paths` on this thread, until
    /// [`Self::allow_all`].
    #[cfg(test)]
    pub(crate) fn refuse_flushes(&self, paths: &[&Path]) {
        REFUSED_FLUSHES.with(|refused| {
            refused.borrow_mut().extend(
                paths
                    .iter()
                    .filter_map(|path| path.parent().map(Path::to_path_buf)),
            )
        });
    }

    /// Lets the disk remove every file, flush every folder and write every record again on this
    /// thread.
    #[cfg(test)]
    pub(crate) fn allow_all(&self) {
        REFUSED_REMOVALS.with(|refused| refused.borrow_mut().clear());
        REFUSED_FLUSHES.with(|refused| refused.borrow_mut().clear());
        REFUSED_MOVED_MARKS.with(|refused| refused.set(false));
    }

    /// Makes the disk refuse to write a record marked moved on this thread, until
    /// [`Self::allow_all`].
    #[cfg(test)]
    pub(crate) fn refuse_moved_marks(&self) {
        REFUSED_MOVED_MARKS.with(|refused| refused.set(true));
    }

    /// What the moves and recoveries on this thread did since the last call to make a rename
    /// last before a file goes ([`SETTLING`]).
    #[cfg(test)]
    pub(crate) fn take_settling(&self) -> Vec<String> {
        SETTLING.with(|log| log.borrow_mut().drain(..).collect())
    }
}

/// Pass-gated staging record for a family pool copy written beside `to` until it is whole.
///
/// The record is created through `gated_fs` under `passes` and removed on `UnderWay::drop` through
/// its file receipt unless kept for recovery.
#[allow(dead_code)]
pub(crate) fn copy_under_way_with_pass(
    passes: &PassSet,
    staging: &Path,
    to: &Path,
    moving: Option<&Path>,
    undo: bool,
) -> Result<(PathBuf, UnderWay), GatedFsError> {
    let mut name = to.as_os_str().to_owned();
    name.push(COPY_SUFFIX);
    let staged = PathBuf::from(name);
    let id = uuid::Uuid::new_v4().simple().to_string();
    let size = match moving {
        Some(from) => size_of_gated(passes, from)?,
        None => 0,
    };
    let record = UnderWay::record_with_pass(
        passes,
        staging,
        &id,
        &ReplaceRecord {
            original: to.to_string_lossy().into_owned(),
            staged: staged.to_string_lossy().into_owned(),
            source: moving
                .map(|from| from.to_string_lossy().into_owned())
                .unwrap_or_default(),
            size,
            undo: moving.is_some() && undo,
            moved: moving.is_some() && !undo,
            ..ReplaceRecord::default()
        },
    )?;
    Ok((staged, record))
}

/// The staging folder of the music folder at `download_path`, where no scan looks: replacements
/// wait there, and a move into the library keeps its record there while it is under way.
fn staging_of(download_path: &str) -> PathBuf {
    Path::new(download_path).join(INCOMING_FOLDER_NAME)
}

/// One download's layout and root, read once, so the album sibling identify looks for and the
/// place the file goes come from the same settings, even when a save lands between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placing {
    pub layout: Layout,
    pub root: String,
    /// The download is a track of an album walk, which settles the album's facts itself: its
    /// placement takes none from the album's folder.
    pub walk: bool,
    /// Who sees the file once it is placed: the shared library, or the members whose pool copy
    /// it is.
    pub scope: PlacedScope,
    /// Whether the download may take its album from a library song or a file placed lately when
    /// no album folder holds it: a download for the library, not a fetch ahead, a cache fill or a
    /// replacement.
    pub library_route: bool,
}

/// Where the layout files a song once the folders already there are looked at.
#[derive(Debug, Clone)]
pub(crate) struct Filed {
    pub(crate) settled: Settled,
    /// The album's folder, when the template gives one.
    pub(crate) album_dir: Option<String>,
    /// Whether the album's folder is already there.
    pub(crate) album_existed: bool,
    /// What the names were filled from, with the kind whose template filed the song.
    pub(crate) values: LayoutValues,
    /// Whether that kind is not the song's own, so its album folder joined on a positive sign.
    pub(crate) other_kind: bool,
    /// The album folder's loose audio of this album, when the song would make the album's first
    /// disc folder beside them.
    pub(crate) loose: Vec<String>,
}

impl BaseDownloadService {
    /// Fail a download whose file is not on disk. Everything after the transfer carries on past
    /// a missing file (placement keeps the path, tagging logs and moves on), which is how a song
    /// was recorded as downloaded with 0 bytes and never placed (#69). Failing marks the request
    /// Failed, writes no history, and lets the failure notice and any fallback source run.
    pub fn ensure_on_disk(path: Option<&str>) -> Result<(), FileNotFoundException> {
        let path = path.filter(|p| !p.is_empty());
        // A file that cannot be read is no more use than a missing one.
        let length = path
            .filter(|p| file_exists(p))
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len());
        if length > 0 {
            return Ok(());
        }
        Err(FileNotFoundException {
            message: match path {
                None => "The download returned no file".to_string(),
                Some(path) => format!("The download returned {path}, but there is no audio there"),
            },
            path: path.map(str::to_string),
        })
    }

    /// Move a finished download into the configured layout, named by [`Self::choose_layout`].
    ///
    /// Never overwrites a different file. A path that is already taken is replaced only when it
    /// provably holds this same song (see `is_same_song`); anything else keeps both.
    pub async fn place_in_library(
        &self,
        song: &Song,
        requested: &RequestedIdentity,
        current_path: &str,
    ) -> Placement {
        self.place_under(song, requested, current_path, None).await
    }

    /// [`Self::place_in_library`] under another root with the same layout: the family pool,
    /// where members' downloads are filed.
    pub async fn place_in_root(
        &self,
        song: &Song,
        requested: &RequestedIdentity,
        current_path: &str,
        root: &str,
    ) -> Placement {
        self.place_under(song, requested, current_path, Some(root)).await
    }

    /// Places a download under `passes`, or moves it into the Lidarr hold folder while an open
    /// Lidarr follow covers its artist and layout target. Returns `Err(Exit::Stale(_))` or
    /// `Err(Exit::NeedsGate(_))` so the caller's outer loop drops locks and re-checks.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn place_or_hold_with_pass<'l>(
        &self,
        locks: LocksRef<'l>,
        passes: &PassSet,
        song: &Song,
        requested: &RequestedIdentity,
        current_path: &str,
        root: Option<&str>,
        source: Option<DownloadSource>,
        users: &[String],
    ) -> Result<Placement, Exit> {
        if let Some(held) = self
            .hold_for_lidarr_with_pass(locks, passes, song, requested, current_path, root, source, users)
            .await?
        {
            return Ok(held);
        }
        self.place_under_with_pass(locks, passes, song, requested, current_path, root)
            .await
    }

    /// The file moved into the one hold path for the open follows it waits for, or `Ok(None)` when
    /// no follow holds it (or a disk-answered move error falls back to normal placement).
    #[allow(clippy::too_many_arguments)]
    async fn hold_for_lidarr_with_pass<'l>(
        &self,
        locks: LocksRef<'l>,
        passes: &PassSet,
        song: &Song,
        requested: &RequestedIdentity,
        current_path: &str,
        root: Option<&str>,
        source: Option<DownloadSource>,
        users: &[String],
    ) -> Result<Option<Placement>, Exit> {
        let Some(pending) = self.services.lidarr_pending.as_ref() else {
            return Ok(None);
        };
        let download_path = self.download_path();
        let layout_root = root.map_or_else(|| download_path.clone(), str::to_string);
        if download_path.is_empty() || layout_root.is_empty() {
            return Ok(None);
        }
        match gated_fs::is_file(passes, Path::new(current_path)) {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(err) => return Err(Exit::from(err)),
        }
        let target = self.layout_target_in(&layout_root, song, requested, get_extension(current_path));
        let choice = Self::choose_layout(song, requested, self.settings.current().soulseek.name_from_match);
        let artists = vec![
            song.artist.clone(),
            song.primary_artist.clone().unwrap_or_default(),
            choice.folder_artist,
            choice.file_artist,
            requested.artist.clone(),
        ];
        let follows = pending.covering(&artists, &choice.album, &target);
        if follows.is_empty() {
            return Ok(None);
        }
        let proof = song
            .verification
            .as_deref()
            .map(|verification| verification.proof.clone())
            .unwrap_or_default();
        let proven = proof == RecordingProof::Proven && source != Some(DownloadSource::Lidarr);
        if proven && !follows.iter().any(|follow| pending.is_running(follow)) {
            // Nothing follows Lidarr right now, so no import of Octo's can race it.
            for follow in &follows {
                pending.request_end(follow, FollowEnd::ProvenElsewhere);
            }
            return Ok(None);
        }
        let (provider, external_id) = (
            song.external_provider.as_deref().filter(|p| !dotnet::is_blank(p)),
            song.external_id.as_deref().filter(|i| !dotnet::is_blank(i)),
        );
        let song_key = match (provider, external_id) {
            (Some(provider), Some(id)) => format!("{provider}:{id}"),
            _ => String::new(),
        };
        let name = if song_key.is_empty() {
            uuid::Uuid::new_v4().simple().to_string()
        } else {
            song_key.clone()
        };
        let folder_name: String = format!("lidarr-follow-{name}")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let folder = held_root(Path::new(&download_path)).join(folder_name);
        let _share = locks.write_share().await;
        if let Some(stale) = first_stale_in(passes) {
            return Err(Exit::Stale(stale));
        }
        let made_folders = match gated_fs::create_dir_all(passes, &folder) {
            Ok(made) => made,
            Err(err) if is_gate_or_lost_disk(&err) => return Err(Exit::from(err)),
            Err(err) => {
                warn!("Could not make the hold folder {}: {err}", folder.display());
                return Ok(None);
            }
        };
        // A fresh id in front, so no other folder can hold the same path by chance.
        let held_path = folder
            .join(crate::services::common::folder_token::unique_name(get_file_name(
                &target,
            )))
            .to_string_lossy()
            .into_owned();
        let committed =
            match commit_move_file_off_thread(passes, &self.staging_folder(), current_path, &held_path).await
            {
                Ok(committed) => committed,
                Err(err) if is_gate_or_lost_disk(&err) => {
                    queue_leftover_folders(&self.gate_parts.gate, &made_folders);
                    return Err(Exit::from(err));
                }
                Err(err) => {
                    remove_made_or_queue(&self.gate_parts.gate, &made_folders);
                    warn!("Could not hold {current_path} back from the library: {err}");
                    return Ok(None);
                }
            };
        try_remove_empty_parents_post_commit(
            passes,
            committed.as_ref(),
            get_directory_name(current_path).as_deref(),
            &download_path,
        );
        let token = pending.stamp(&held_path).await;
        pending.hold_placement(HeldPlacement {
            song: song_key,
            held_path: held_path.clone(),
            target,
            kept: matches!(
                proof,
                RecordingProof::AsHeard { .. }
                    | RecordingProof::KeptByYou
                    | RecordingProof::KeptByYouAsOctoPlays
            ),
            follows: follows.clone(),
            users: users.to_vec(),
            proven_for: Vec::new(),
            // Filed again from these when the follow ends, against the folders there then.
            values: Some(Self::layout_values(song, requested, self.name_from_match())),
            root: layout_root,
            token,
        });
        if proven {
            info!("{held_path} is proven: Octo stops following Lidarr for its artist and places it");
            for follow in &follows {
                pending.request_end(follow, FollowEnd::ProvenElsewhere);
            }
        } else {
            info!("Holding {held_path} back from the library while Lidarr's download for its artist runs");
            if let (Some(provider), Some(id)) = (provider, external_id) {
                self.track(|tracker| tracker.wait_aside(provider, id, users, HELD_FOR_LIDARR));
            }
        }
        Ok(Some(Placement::new(held_path, false)))
    }

    /// Places a file a Lidarr follow held back, now that no follow that may still import holds it.
    ///
    /// Runs through [`Self::place_held_file_unlocked`] via the placement gate's root entry.
    pub async fn place_held_file(&self, held: &HeldPlacement) -> HeldEnd {
        self.gate_parts
            .gate
            .run_root(|mut unlocked| async move { self.place_held_file_unlocked(&mut unlocked, held).await })
            .await
    }

    /// Gated implementation of [`Self::place_held_file`], holding no lock on entry.
    ///
    /// Awaits library load holding nothing, runs the move and path update inside an outer loop
    /// under `download_permit -> write_share -> PLACEMENT.placing`, drops all locks, and only then
    /// settles family pool member links in a separate outer loop.
    pub async fn place_held_file_unlocked(&self, unlocked: &mut Unlocked, held: &HeldPlacement) -> HeldEnd {
        if !self.settings.current().subsonic.outside_music.saves_outside() {
            return HeldEnd::Later;
        }
        if self.local_library.await_loaded(unlocked).await != LoadState::Loaded {
            return HeldEnd::Later;
        }
        let is_pool = self
            .services
            .family
            .as_ref()
            .is_some_and(|family| family.is_pool_path(&held.target));
        let targets = if is_pool {
            TargetSet::both()
        } else {
            TargetSet::music_root()
        };

        enum HeldStep {
            Later,
            GaveWay,
            Placed {
                target: String,
                size: u64,
                mtime_ns: i64,
                record: Option<LocalSongMapping>,
                still_for: Vec<String>,
                album_id: Option<String>,
            },
        }

        let mut state = (self, held);
        let outcome = self
            .gate_parts
            .gate
            .outer_loop(
                unlocked,
                targets,
                &GateCancel::none(),
                &mut state,
                |locks, passes, (this, held)| {
                    let this = *this;
                    let held = *held;
                    Box::pin(async move {
                        let Ok(_permit) = locks.download_permit().await else {
                            return Ok(HeldStep::Later);
                        };
                        let _share = locks.write_share().await;
                        if let Some(stale) = first_stale_in(passes) {
                            return Err(Exit::Stale(stale));
                        }
                        if !gated_fs::is_file(passes, Path::new(&held.held_path))? {
                            return Ok(HeldStep::Later);
                        }
                        let pool = this
                            .services
                            .family
                            .as_ref()
                            .filter(|family| family.is_pool_path(&held.target));
                        let record = this
                            .local_library
                            .get_mappings()
                            .await
                            .into_iter()
                            .find(|mapping| mapping.local_path == held.held_path);
                        let kept_for = kept_for(held, record.as_ref());
                        let mut proven_for: Vec<String> = Vec::new();
                        if held.kept {
                            let in_library = this.proven_in_library(held, &kept_for).await;
                            for user in held.proven_for.iter().chain(in_library.iter()) {
                                if one_of(&kept_for, user) && !one_of(&proven_for, user) {
                                    proven_for.push(user.clone());
                                }
                            }
                        }
                        let still_for: Vec<String> = kept_for
                            .iter()
                            .filter(|user| !one_of(&proven_for, user))
                            .cloned()
                            .collect();
                        if !proven_for.is_empty() && (pool.is_none() || still_for.is_empty()) {
                            return if this.drop_held_locked_with_pass(passes, held, &proven_for).await? {
                                info!(
                                    "The kept {} gives way to the song's proven Lidarr file instead of being placed: {}",
                                    held.song, held.held_path
                                );
                                Ok(HeldStep::GaveWay)
                            } else {
                                Ok(HeldStep::Later)
                            };
                        }

                        let staging = this.staging_folder();
                        let (target, committed, album_id) = {
                            let _placing = PLACEMENT.placing(locks).await;
                            if let Some(stale) = first_stale_in(passes) {
                                return Err(Exit::Stale(stale));
                            }
                            let _ = recover_replacements(&staging, passes)?;
                            if !gated_fs::is_file(passes, Path::new(&held.held_path))? {
                                return Ok(HeldStep::Later);
                            }
                            let extension = get_extension(&held.held_path);
                            let (target, made, joins) = match &held.values {
                                Some(values) => {
                                    let root = if held.root.trim().is_empty() {
                                        this.download_path()
                                    } else {
                                        held.root.clone()
                                    };
                                    let filed = match this.file_settled(
                                        &this.layout(),
                                        &root,
                                        values.clone(),
                                        extension,
                                    ) {
                                        Ok(filed) => filed,
                                        Err(e) => {
                                            warn!(
                                                "Could not read the library to place the held {}: {e}",
                                                held.held_path
                                            );
                                            return Ok(HeldStep::Later);
                                        }
                                    };
                                    let made = match make_folders_with_pass(
                                        passes,
                                        &this.gate_parts.gate,
                                        &root,
                                        &filed.settled,
                                    ) {
                                        Ok(made) => made,
                                        Err(err) if is_gate_or_lost_disk(&err) => {
                                            return Err(Exit::from(err));
                                        }
                                        Err(e) => {
                                            warn!(
                                                "Could not make the folders for the held {}: {e}",
                                                held.held_path
                                            );
                                            return Ok(HeldStep::Later);
                                        }
                                    };
                                    // The album folder it goes into, when its album's files are there already.
                                    let joins = filed
                                        .album_dir
                                        .clone()
                                        .filter(|_| filed.album_existed)
                                        .map(|dir| (dir, filed.values.clone()));
                                    let target = if filed.settled.taken.is_some() {
                                        PathHelper::resolve_unique_path(&filed.settled.path)
                                    } else {
                                        filed.settled.path
                                    };
                                    (target, made, joins)
                                }
                                None => {
                                    let mut target = held.target.clone();
                                    if gated_fs::exists(passes, Path::new(&target))? {
                                        target = PathHelper::resolve_unique_path(&target);
                                    }
                                    let made = if let Some(dir) =
                                        get_directory_name(&target).filter(|d| !d.is_empty())
                                    {
                                        match gated_fs::create_dir_all(passes, &dir) {
                                            Ok(made) => made,
                                            Err(err) if is_gate_or_lost_disk(&err) => {
                                                return Err(Exit::from(err));
                                            }
                                            Err(e) => {
                                                warn!("Could not make {dir} for a held file: {e}");
                                                return Ok(HeldStep::Later);
                                            }
                                        }
                                    } else {
                                        Vec::new()
                                    };
                                    (target, made, None)
                                }
                            };
                            let committed = match commit_move_file_off_thread(
                                passes,
                                &staging,
                                &held.held_path,
                                &target,
                            )
                            .await
                            {
                                Ok(committed) => committed,
                                Err(err) if is_gate_or_lost_disk(&err) => {
                                    queue_leftover_folders(&this.gate_parts.gate, &made);
                                    return Err(Exit::from(err));
                                }
                                Err(e) => {
                                    remove_made_or_queue(&this.gate_parts.gate, &made);
                                    warn!("Could not place the held {}: {e}", held.held_path);
                                    return Ok(HeldStep::Later);
                                }
                            };
                            move_beside_post_commit(passes, committed.as_ref(), &held.held_path, &target);
                            if let Some(folder) = Path::new(&held.held_path).parent() {
                                let _ = remove_dir_post_commit(passes, committed.as_ref(), folder);
                            }
                            let album_id = {
                                let child = passes.for_child();
                                let placed = target.clone();
                                gated_fs::run_blocking(move || {
                                    Ok(match &joins {
                                        Some((dir, values)) => join_folder_grouping(&child, dir, values, &placed),
                                        None => AlbumSiblingFile::read(&placed).album_id().map(str::to_string),
                                    })
                                })
                                .await
                                .unwrap_or_else(|e| {
                                    warn!("Could not read the album grouping of the held {target}: {e}");
                                    None
                                })
                            };
                            (target, committed, album_id)
                        };
                        let _ = committed;
                        if let Err(e) = this
                            .local_library
                            .update_local_path_with_pass(&held.held_path, &target, passes)
                            .await
                        {
                            warn!(
                                "Could not move the library's record of {} to {target}: {e}",
                                held.held_path
                            );
                        }
                        let (size, mtime_ns) = match gated_fs::stat(passes, Path::new(&target)) {
                            Ok(meta) => (meta.size, meta.mtime_ns),
                            Err(_) => (0, 0),
                        };
                        Ok(HeldStep::Placed {
                            target,
                            size,
                            mtime_ns,
                            record,
                            still_for,
                            album_id,
                        })
                    })
                },
            )
            .await;

        let (target, size, mtime_ns, record, still_for, album_id) = match outcome {
            LoopOutcome::Done(HeldStep::Placed {
                target,
                size,
                mtime_ns,
                record,
                still_for,
                album_id,
            }) => (target, size, mtime_ns, record, still_for, album_id),
            LoopOutcome::Done(HeldStep::GaveWay) => return HeldEnd::GaveWay,
            LoopOutcome::Done(HeldStep::Later)
            | LoopOutcome::JudgedError(_)
            | LoopOutcome::GateCancelled
            | LoopOutcome::TakenBack => return HeldEnd::Later,
            LoopOutcome::GateClosed(wait) => {
                return HeldEnd::GateClosed { target: wait.target };
            }
        };

        // Locks are all dropped here before settling family pool member links.
        if let Some(family) = self
            .services
            .family
            .as_ref()
            .filter(|family| family.is_pool_path(&held.target))
        {
            self.place_for_members_outer(
                unlocked,
                family.as_ref(),
                held,
                &target,
                size,
                mtime_ns,
                record,
                &still_for,
            )
            .await;
        }
        self.local_library.trigger_library_scan(false).await;
        if let Some(values) = &held.values {
            // In the pool it is for the members it still waits for; elsewhere, for everyone.
            let scope = PlacedScope::of(is_pool.then_some(still_for.as_slice()));
            self.note_placed(values, &target, scope, album_id.as_deref());
        }
        info!(
            "Placed the held {} where the layout files it: {target}",
            held.song
        );
        HeldEnd::Placed(target)
    }

    /// Those of `people` the library records another, proven file of the held copy's song for:
    /// that file passed their own gate.
    async fn proven_in_library(&self, held: &HeldPlacement, people: &[String]) -> Vec<String> {
        let Some((provider, external_id)) = held.song.split_once(':') else {
            return Vec::new();
        };
        let held_path = get_full_path(&held.held_path);
        let mappings = self.local_library.get_mappings().await;
        people
            .iter()
            .filter(|user| {
                mappings.iter().any(|mapping| {
                    mapping.external_provider == provider
                        && mapping.external_id == external_id
                        && !mapping.kept_unproven()
                        && !dotnet::eq_ignore_case(&get_full_path(&mapping.local_path), &held_path)
                        && mapping.heart.as_ref().is_some_and(|heart| heart.is_for(user))
                })
            })
            .cloned()
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    async fn place_for_members_once(
        &self,
        unlocked: &mut Unlocked,
        family: &dyn crate::services::family::FamilyPlacement,
        held: &HeldPlacement,
        target: &str,
        record: Option<&LocalSongMapping>,
        members: &[String],
    ) -> LoopOutcome<()> {
        let (provider, external_id) = held.song.split_once(':').unwrap_or(("", held.song.as_str()));
        let song = Song {
            title: record.map(|r| r.title.clone()).unwrap_or_default(),
            artist: record.map(|r| r.artist.clone()).unwrap_or_default(),
            album: record.map(|r| r.album.clone()).unwrap_or_default(),
            external_provider: Some(provider.to_string()),
            external_id: Some(external_id.to_string()),
            transcoded_from: record.and_then(|r| r.transcoded_from.clone()),
            ..Default::default()
        };
        let mut state = (
            self,
            family,
            target,
            provider,
            external_id,
            members,
            song,
            record.cloned(),
        );
        self.gate_parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                &GateCancel::none(),
                &mut state,
                |locks,
                 passes,
                 (this, family, target, provider, external_id, members, song, saved_record)| {
                    let this = *this;
                    let family = *family;
                    let target = *target;
                    let provider = *provider;
                    let external_id = *external_id;
                    let members = *members;
                    let song = song.clone();
                    let saved_record = saved_record.clone();
                    Box::pin(async move {
                        if let Some(stale) = first_stale_in(passes) {
                            return Err(Exit::Stale(stale));
                        }
                        let _ = family
                            .placed_with_pass(
                                locks,
                                passes,
                                target,
                                &song,
                                provider,
                                external_id,
                                members,
                                true,
                            )
                            .await?;
                        let Some(mut updated) = saved_record.filter(|record| {
                            record.heart.as_ref().is_some_and(|heart| {
                                heart.users.len() != members.len()
                                    || heart.users.iter().any(|user| !one_of(members, user))
                            })
                        }) else {
                            return Ok(());
                        };
                        if let Some(heart) = updated.heart.as_mut() {
                            heart.users.retain(|user| one_of(members, user));
                        }
                        updated.local_path = target.to_string();
                        let rewritten = match this
                            .local_library
                            .forget_mapping_keyed_with_pass(&updated.key(), passes)
                            .await
                        {
                            Ok(_) => {
                                this.local_library
                                    .restore_mappings_with_pass(
                                        std::slice::from_ref(&updated),
                                        target,
                                        passes,
                                    )
                                    .await
                            }
                            Err(e) => Err(e),
                        };
                        if let Err(e) = rewritten {
                            warn!("Could not write the library's record of {target} for its members: {e}");
                        }
                        Ok(())
                    })
                },
            )
            .await
    }

    /// Settles family pool links and member-scoped library records for a held file already moved to
    /// `target`, running in its own outer loop holding no locks on entry. If the gate closes
    /// before member settlement finishes, parks the member settle on the acquisition queue (or
    /// retries on a held task when no queue is wired).
    #[allow(clippy::too_many_arguments)]
    async fn place_for_members_outer(
        &self,
        unlocked: &mut Unlocked,
        family: &dyn crate::services::family::FamilyPlacement,
        held: &HeldPlacement,
        target: &str,
        size: u64,
        mtime_ns: i64,
        record: Option<LocalSongMapping>,
        members: &[String],
    ) {
        let (provider, external_id) = held.song.split_once(':').unwrap_or(("", held.song.as_str()));
        let outcome = self
            .place_for_members_once(unlocked, family, held, target, record.as_ref(), members)
            .await;

        if let LoopOutcome::GateClosed(wait) = outcome {
            if let Some(queue) = self.held_settle_queue.get() {
                let settle_members: Vec<SettleMember> = members
                    .iter()
                    .map(|person| SettleMember {
                        person: person.clone(),
                        origin: SettleOrigin::Heart,
                        pool_path: target.to_string(),
                    })
                    .collect();
                let _ = queue
                    .park_settle(
                        provider.to_string(),
                        external_id.to_string(),
                        target.to_string(),
                        size,
                        mtime_ns,
                        TargetSet::both(),
                        wait.target,
                        settle_members,
                        Vec::new(),
                        wait.ticket,
                    )
                    .await;
            } else {
                let service = self.arc();
                let held_owned = held.clone();
                let target_owned = target.to_string();
                let members_owned = members.to_vec();
                let mut ticket = wait.ticket;
                self.gate_parts
                    .gate
                    .held_tasks()
                    .spawn(move |mut u, app_token| async move {
                        loop {
                            let park = octo_gate_ticket::Park::new((), ticket);
                            tokio::select! {
                                biased;
                                () = app_token.cancelled() => return,
                                () = park.wait() => {}
                            }
                            let Some(family) = service
                                .services
                                .family
                                .as_ref()
                                .filter(|family| family.is_pool_path(&held_owned.target))
                            else {
                                return;
                            };
                            match service
                                .place_for_members_once(
                                    &mut u,
                                    family.as_ref(),
                                    &held_owned,
                                    &target_owned,
                                    record.as_ref(),
                                    &members_owned,
                                )
                                .await
                            {
                                LoopOutcome::GateClosed(next_wait) => ticket = next_wait.ticket,
                                _ => return,
                            }
                        }
                    });
            }
        }
    }

    /// Drops a kept copy a Lidarr follow held back, once Lidarr's file for its song passed the gate
    /// of `users`.
    pub async fn drop_held_copy(&self, held: &HeldPlacement, users: &[String]) -> bool {
        self.gate_parts
            .gate
            .run_root(
                |mut unlocked| async move { self.drop_held_copy_unlocked(&mut unlocked, held, users).await },
            )
            .await
    }

    /// Gated implementation of [`Self::drop_held_copy`], holding no lock on entry.
    pub async fn drop_held_copy_unlocked(
        &self,
        unlocked: &mut Unlocked,
        held: &HeldPlacement,
        users: &[String],
    ) -> bool {
        if self.local_library.await_loaded(unlocked).await != LoadState::Loaded {
            return false;
        }
        let mut state = (self, held, users);
        let outcome = self
            .gate_parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::music_root(),
                &GateCancel::none(),
                &mut state,
                |locks, passes, (this, held, users)| {
                    let this = *this;
                    let held = *held;
                    let users = *users;
                    Box::pin(async move {
                        let Ok(_permit) = locks.download_permit().await else {
                            return Ok(false);
                        };
                        let _share = locks.write_share().await;
                        if let Some(stale) = first_stale_in(passes) {
                            return Err(Exit::Stale(stale));
                        }
                        this.drop_held_locked_with_pass(passes, held, users).await
                    })
                },
            )
            .await;
        matches!(outcome, LoopOutcome::Done(true))
    }

    /// [`Self::drop_held_copy_unlocked`], with the download lock and write gate held by the caller.
    async fn drop_held_locked_with_pass(
        &self,
        passes: &PassSet,
        held: &HeldPlacement,
        users: &[String],
    ) -> Result<bool, Exit> {
        let mapping = self
            .local_library
            .get_mappings()
            .await
            .into_iter()
            .find(|mapping| mapping.local_path == held.held_path);
        let kept_for = kept_for(held, mapping.as_ref());
        let in_pool = self
            .services
            .family
            .as_ref()
            .is_some_and(|family| family.is_pool_path(&held.target));
        let gives_way = !kept_for.is_empty()
            && if in_pool {
                kept_for.iter().all(|kept| one_of(users, kept))
            } else {
                kept_for.iter().any(|kept| one_of(users, kept))
            };
        if !gives_way {
            return Ok(false);
        }
        if mapping.is_some()
            && let Err(e) = self
                .local_library
                .forget_mapping_with_pass(&held.held_path, passes)
                .await
        {
            if let Some(gated) = e.downcast_ref::<GatedFsError>()
                && matches!(gated, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
            {
                return match gated {
                    GatedFsError::Stale(t) => Err(Exit::Stale(*t)),
                    GatedFsError::NeedsGate(t) => Err(Exit::NeedsGate(*t)),
                    _ => unreachable!(),
                };
            }
            warn!("Could not forget the library's record of {}: {e}", held.held_path);
            return Ok(false);
        }
        let held_file = Path::new(&held.held_path);
        if gated_fs::is_file(passes, held_file)?
            && let Err(e) = gated_fs::remove_file(passes, held_file)
        {
            if is_gate_or_lost_disk(&e) {
                return Err(Exit::from(e));
            }
            warn!("Could not delete the kept copy {}: {e}", held.held_path);
        }
        if let Some(folder) = held_file.parent() {
            let stem = held_file
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            match gated_fs::read_dir(passes, folder) {
                Ok(entries) => {
                    for entry in entries {
                        let name = entry.name.to_string_lossy();
                        if !stem.is_empty() && name.starts_with(&format!("{stem}.")) {
                            let path = folder.join(&entry.name);
                            if let Err(err) = gated_fs::remove_file(passes, &path)
                                && is_gate_or_lost_disk(&err)
                            {
                                return Err(Exit::from(err));
                            }
                        }
                    }
                }
                Err(err) if err.is_not_found() => {}
                Err(err) if is_gate_or_lost_disk(&err) => return Err(Exit::from(err)),
                Err(_) => {}
            }
            let _ = gated_fs::remove_dir(passes, folder);
        }
        info!(
            "Dropped the kept copy of {} for the proven copy: {}",
            held.song, held.held_path
        );
        Ok(true)
    }

    /// A song fetched ahead, moved to `<folder>/<provider>_<id>.<ext>`, where no library scan
    /// looks. A copy of the song already there (and its facts) is replaced. Refused for a folder
    /// with other files in it that Octo did not make.
    pub(super) fn place_ahead_with_pass(
        &self,
        passes: &PassSet,
        current_path: &str,
        folder: &Path,
        provider: &str,
        external_id: &str,
    ) -> Result<String, Exit> {
        if let Some(stale) = first_stale_in(passes) {
            return Err(Exit::Stale(stale));
        }
        let local_passes = match passes.roots().match_path(folder) {
            RootMatch::Outside { .. } => Some(passes.for_child().with_unrooted_paths([folder.to_path_buf()])),
            _ => None,
        };
        let active = local_passes.as_ref().unwrap_or(passes);
        let ready =
            crate::services::prefetch::prepare_folder_with_pass(folder, active).map_err(Exit::from)?;
        if !ready {
            return Err(Exit::Judge(anyhow::anyhow!(
                "{} has other files in it, so songs are not downloaded ahead there",
                folder.display()
            )));
        }
        let name = crate::services::prefetch::file_name(provider, external_id, get_extension(current_path));
        let target = folder.join(name);
        if gated_fs::exists(active, &target)? {
            gated_fs::remove_file(active, &target)?;
            let _ = gated_fs::remove_file(active, crate::services::prefetch::sidecar_path(&target));
        }
        let target_str = target.to_string_lossy().into_owned();
        stage_move_file(active, &self.staging_folder(), current_path, &target_str)?;
        Self::try_remove_empty_parents_with_access(
            active,
            get_directory_name(current_path).as_deref(),
            &self.download_path(),
        );
        Ok(target_str)
    }

    async fn place_under(
        &self,
        song: &Song,
        requested: &RequestedIdentity,
        current_path: &str,
        root: Option<&str>,
    ) -> Placement {
        let targets = if root.is_some_and(|r| self.is_pool_root(r)) {
            TargetSet::both()
        } else {
            TargetSet::music_root()
        };
        let outcome = self
            .gate_parts
            .gate
            .run_root(|mut unlocked| async move {
                let mut state = (self, song, requested, current_path, root);
                self.gate_parts
                    .gate
                    .outer_loop(
                        &mut unlocked,
                        targets,
                        &GateCancel::none(),
                        &mut state,
                        |locks, passes, (this, song, requested, current_path, root)| {
                            let this = *this;
                            let song = *song;
                            let requested = *requested;
                            let current_path = *current_path;
                            let root = *root;
                            Box::pin(async move {
                                let extra = unrooted_extras_for_compat(passes, current_path, root);
                                if extra.is_empty() {
                                    this.place_under_with_pass(
                                        locks,
                                        passes,
                                        song,
                                        requested,
                                        current_path,
                                        root,
                                    )
                                    .await
                                } else {
                                    let scoped = passes.for_child().with_unrooted_paths(extra);
                                    this.place_under_with_pass(
                                        locks,
                                        &scoped,
                                        song,
                                        requested,
                                        current_path,
                                        root,
                                    )
                                    .await
                                }
                            })
                        },
                    )
                    .await
            })
            .await;

        match outcome {
            LoopOutcome::Done(placement) => placement,
            LoopOutcome::JudgedError(e) => {
                warn!("Could not place {current_path} in the configured layout: {e}");
                // The folder may have stopped taking files: the next status read asks it again.
                if let Some(check) = &self.services.folder_check {
                    check.forget();
                }
                let mut failed = Placement::new(current_path, false);
                if let Some(storage) = StorageWriteError::from_placement_error(&e) {
                    failed.failed = Some(storage.user_message.to_string());
                    failed.storage_error = Some(storage);
                } else {
                    failed.failed = Some(e.to_string());
                }
                failed
            }
            LoopOutcome::GateClosed(wait) => {
                warn!(
                    "Could not place {current_path}: placement gate closed ({})",
                    wait.line
                );
                let mut failed = Placement::new(current_path, false);
                failed.storage_error = Some(StorageWriteError::unreachable(wait.line.clone()));
                failed.failed = Some(wait.line);
                failed
            }
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                let mut failed = Placement::new(current_path, false);
                failed.failed = Some("placement canceled".to_string());
                failed
            }
        }
    }

    async fn place_under_with_pass<'l>(
        &self,
        locks: LocksRef<'l>,
        passes: &PassSet,
        song: &Song,
        requested: &RequestedIdentity,
        current_path: &str,
        root: Option<&str>,
    ) -> Result<Placement, Exit> {
        let share = locks.write_share().await;
        if let Some(stale) = first_stale_in(passes) {
            return Err(Exit::Stale(stale));
        }
        let placed = self
            .try_place_with_pass(locks, passes, song, requested, current_path, root)
            .await;
        drop(share);
        match placed {
            Ok(placement) => Ok(placement),
            Err(exit @ (Exit::Stale(_) | Exit::NeedsGate(_))) => Err(exit),
            Err(Exit::Judge(e)) => {
                if e.downcast_ref::<RootFileError>()
                    .or_else(|| {
                        e.downcast_ref::<GatedFsError>()
                            .and_then(GatedFsError::as_root_file)
                    })
                    .is_some_and(RootFileError::is_lost_disk)
                {
                    return Err(Exit::Judge(e));
                }
                warn!("Could not place {current_path} in the configured layout: {e}");
                if let Some(check) = &self.services.folder_check {
                    check.forget();
                }
                let mut failed = Placement::new(current_path, false);
                if let Some(storage) = StorageWriteError::from_placement_error(&e) {
                    failed.failed = Some(storage.user_message.to_string());
                    failed.storage_error = Some(storage);
                } else {
                    failed.failed = Some(e.to_string());
                }
                Ok(failed)
            }
        }
    }

    /// The staging folder, where no scan looks: replacements wait there, and a move into the
    /// library keeps its record there while it is under way.
    pub(super) fn staging_folder(&self) -> PathBuf {
        staging_of(&self.download_path())
    }

    /// Files the download under `root` and moves it there, under the placement lock and `passes`.
    async fn try_place_with_pass<'l>(
        &self,
        locks: LocksRef<'l>,
        passes: &PassSet,
        song: &Song,
        requested: &RequestedIdentity,
        current_path: &str,
        root: Option<&str>,
    ) -> Result<Placement, Exit> {
        let download_path = self.download_path();
        let layout_root = root.map_or_else(|| download_path.clone(), str::to_string);
        if layout_root.is_empty() {
            return Ok(Placement::new(current_path, false));
        }
        if !gated_fs::is_file(passes, Path::new(current_path))? {
            return Ok(Placement::new(current_path, false));
        }

        let structure = self.settings.current().subsonic.folder_structure;
        let extension = get_extension(current_path);
        let staging = self.staging_folder();
        let _placing = PLACEMENT.placing(locks).await;
        if let Some(stale) = first_stale_in(passes) {
            return Err(Exit::Stale(stale));
        }
        let _ = recover_replacements(&staging, passes)?;
        let layout = self.layout_of(requested);
        let values = Self::layout_values(song, requested, self.name_from_match());
        let filed = self
            .file_settled(&layout, &layout_root, values, extension)
            .map_err(|e| Exit::Judge(anyhow::Error::from(e)))?;
        #[cfg(test)]
        self.after_settle(&filed.settled.path).await;
        let (filed, pinned) = self
            .pin_album_facts(
                song,
                requested,
                (&layout, &layout_root, extension),
                current_path,
                filed,
            )
            .map_err(|e| Exit::Judge(anyhow::Error::from(e)))?;
        let mut target = filed.settled.path.clone();

        if dotnet::eq_ignore_case(&get_full_path(&target), &get_full_path(current_path)) {
            return Ok(Placement::new(current_path, false));
        }

        let target_dir = get_directory_name(&target).unwrap_or_default();
        let watched = filed.album_dir.clone().unwrap_or_else(|| target_dir.clone());
        let folder_had_audio =
            !watched.is_empty() && holds_audio(&watched).map_err(|e| Exit::Judge(anyhow::Error::from(e)))?;

        let mut replacing = None;
        if let Some(taken) = &filed.settled.taken {
            if dotnet::eq_ignore_case(&get_full_path(taken), &get_full_path(current_path))
                || same_file_gated(passes, taken, current_path)?
            {
                return Ok(Placement::new(current_path, false));
            }
            if !self.is_pool_root(&layout_root) && self.is_same_song(taken, song).await {
                info!("{taken} already holds this song; replacing it with the new download");
                replacing = Some(taken.clone());
                target = taken.clone();
            } else {
                let unique = PathHelper::resolve_unique_path(&target);
                info!("{taken} already holds a different file; keeping both as {unique}");
                target = unique;
            }
        }

        if let Some(stale) = first_stale_in(passes) {
            return Err(Exit::Stale(stale));
        }
        let made = make_folders_with_pass(passes, &self.gate_parts.gate, &layout_root, &filed.settled)?;
        let committed = match &replacing {
            Some(taken) => replace_same_song_commit(passes, &staging, taken, current_path),
            None => commit_move_file(passes, &staging, current_path, &target),
        };
        let committed = match committed {
            Ok(committed) => committed,
            Err(err) if is_gate_or_lost_disk(&err) => {
                queue_leftover_folders(&self.gate_parts.gate, &made);
                return Err(Exit::from(err));
            }
            Err(err) => {
                remove_made_or_queue(&self.gate_parts.gate, &made);
                return Err(Exit::from(err));
            }
        };
        info!("Placed download in {structure:?}: {current_path} -> {target}");

        try_remove_empty_parents_post_commit(
            passes,
            committed.as_ref(),
            get_directory_name(current_path).as_deref(),
            &download_path,
        );
        let mut placement = Placement::new(target, !folder_had_audio).in_album_folder(filed.album_dir);
        placement.values = Some(filed.values);
        placement.pinned = pinned;
        Ok(placement)
    }

    /// `filed` with the album-level facts the song takes from one file of the album folder it
    /// joins ([`folder_fact_file`], the file identify's album sibling is), and that file read
    /// once. A tidy rename or a family pool promotion can have made that folder since the song
    /// was identified. When the facts change what the names are filled from, the song is settled
    /// again with them, so its file name and any folder below the album's show what its tags
    /// will say; facts that would file it outside that album folder are not taken, and it is
    /// filed by its own. A walk's track keeps the facts the walk settled on.
    fn pin_album_facts(
        &self,
        song: &Song,
        requested: &RequestedIdentity,
        (layout, root, extension): (&Layout, &str, &str),
        landed: &str,
        filed: Filed,
    ) -> std::io::Result<(Filed, Option<AlbumSiblingFile>)> {
        let walk = requested.placing.get().is_some_and(|placing| placing.walk);
        let Some(dir) = filed.album_dir.clone().filter(|_| filed.album_existed && !walk) else {
            return Ok((filed, None));
        };
        let Some(file) = folder_fact_file(&dir, &filed.values, landed) else {
            return Ok((filed, None));
        };
        let sibling = AlbumSiblingFile::read(&file);
        let mut pinned = song.clone();
        self.pin_to_folder(&mut pinned, &sibling);
        let mut values = filed.values.clone();
        take_album_facts(&mut values, &pinned);
        if values.disc_count != filed.values.disc_count {
            values.multi_disc = values.multi_disc || values.says_multi_disc();
        }
        if values == filed.values {
            return Ok((filed, Some(sibling)));
        }
        let budget = self.budget_for(root);
        let again = settle_by(
            layout.template(values.kind),
            root,
            values,
            extension,
            budget,
            filed.other_kind,
        )?;
        let again = choose_loose(layout, root, again, extension, budget)?;
        let same_folder = again
            .album_dir
            .as_deref()
            .is_some_and(|again| dotnet::eq_ignore_case(&get_full_path(again), &get_full_path(&dir)));
        if !same_folder {
            info!(
                "The album facts of {file} would file {} outside {dir}, so it keeps its own",
                song.title
            );
            return Ok((filed, None));
        }
        Ok((again, Some(sibling)))
    }

    /// Whether NameFromMatch is on now.
    pub(super) fn name_from_match(&self) -> bool {
        self.settings.current().soulseek.name_from_match
    }

    /// The path budget under `root`: the family pool's leaves room for a member's folder.
    fn budget_for(&self, root: &str) -> usize {
        if self.is_pool_root(root) {
            POOL_BUDGET
        } else {
            PATH_BUDGET
        }
    }

    /// [`file_values`] under `root`, with a multi-disc song whose album folder holds loose audio
    /// of its album and no disc folder landing loose beside them ([`choose_loose`]).
    pub(super) fn file_settled(
        &self,
        layout: &Layout,
        root: &str,
        values: LayoutValues,
        extension: &str,
    ) -> std::io::Result<Filed> {
        let budget = self.budget_for(root);
        let filed = file_values(layout, root, values, extension, budget)?;
        choose_loose(layout, root, filed, extension, budget)
    }

    /// One download's layout and root, read once from the settings.
    pub(super) fn placing_for(&self, root: Option<&str>) -> Placing {
        Placing {
            layout: self.layout(),
            root: root.map_or_else(|| self.download_path(), str::to_string),
            walk: false,
            scope: PlacedScope::Shared,
            library_route: false,
        }
    }

    /// The layout the settings name now. A custom template that does not parse is logged, and
    /// its stand-in used, so a download is always placed.
    pub(super) fn layout(&self) -> Layout {
        let layout = Layout::from_settings(&self.settings.current().subsonic);
        for problem in layout.problems() {
            warn!(
                "The custom file layout's {} is not used ({}); songs are filed as the dashboard's File layout card says",
                problem.setting, problem.message
            );
        }
        layout
    }

    /// What the layout's names are filled from for this song: the names [`Self::choose_layout`]
    /// picks, and the release's facts (year, disc, type, album artist) only when the release is
    /// the album the folder is named after.
    pub fn layout_values(song: &Song, requested: &RequestedIdentity, name_from_match: bool) -> LayoutValues {
        let choice = Self::choose_layout(song, requested, name_from_match);
        let no_album = dotnet::is_blank(&choice.album);
        let facts = !no_album && SongIdentity::key(&song.album) == SongIdentity::key(&choice.album);
        let named = |name: &str| {
            if dotnet::is_blank(name) {
                "Unknown Artist".to_string()
            } else {
                name.to_string()
            }
        };
        // A Various Artists album artist makes a compilation as the flag does; featured or guest
        // artists never do.
        let compilation = song.is_compilation
            || octo_core::tagging::candidate_sources::is_various_artists(song.album_artist.as_deref());
        let (kind, album_type) = if facts {
            (
                LayoutKind::of(song.release_type.as_deref(), compilation, false),
                album_type_word(song.release_type.as_deref(), compilation),
            )
        } else if no_album {
            (LayoutKind::Single, Some("Single".to_string()))
        } else {
            (LayoutKind::Album, None)
        };
        let year = song_year(song).filter(|_| facts);
        // `{Album}` falls back to the title in a folder name; the template does that itself.
        let mut values = LayoutValues {
            artist: named(&choice.folder_artist),
            track_artist: named(&choice.file_artist),
            album_artist: song.album_artist.clone().filter(|_| facts),
            title: PathHelper::file_title(&choice.title, &choice.file_artist),
            album: choice.album,
            track: choice.track,
            disc: song.disc_number.filter(|_| facts),
            disc_count: song.total_discs.filter(|_| facts),
            multi_disc: false,
            year,
            album_type,
            kind,
            release_group: song
                .music_brainz_release_group_id
                .clone()
                .filter(|id| facts && !id.trim().is_empty()),
            tags: None,
        };
        values.multi_disc = values.says_multi_disc();
        values
    }

    /// The download's layout: the one read for it before identify when there is one, else the
    /// settings' now.
    pub(super) fn layout_of(&self, requested: &RequestedIdentity) -> Layout {
        requested
            .placing
            .get()
            .map_or_else(|| self.layout(), |placing| placing.layout.clone())
    }

    /// Where the configured layout files this song under `root` once the folders and files
    /// already there are looked at ([`file_values`]), before the loose-album choice
    /// [`Self::file_settled`] makes.
    fn layout_filed_in(
        &self,
        root: &str,
        song: &Song,
        requested: &RequestedIdentity,
        extension: &str,
    ) -> std::io::Result<Filed> {
        let values = Self::layout_values(song, requested, self.name_from_match());
        file_values(
            &self.layout_of(requested),
            root,
            values,
            extension,
            self.budget_for(root),
        )
    }

    /// Whether `root` is the family pool's, where each member's link adds their folder's name.
    fn is_pool_root(&self, root: &str) -> bool {
        self.services
            .family
            .as_ref()
            .and_then(|family| family.pool_root())
            .is_some_and(|pool| get_full_path(&pool) == get_full_path(root))
    }

    /// Where the configured layout files this song under `root`, before any clash is looked at.
    /// A folder that cannot be read gives the rendered path, which a later settle reads again.
    fn layout_target_in(
        &self,
        root: &str,
        song: &Song,
        requested: &RequestedIdentity,
        extension: &str,
    ) -> String {
        match self.layout_filed_in(root, song, requested, extension) {
            Ok(filed) => filed.settled.path,
            Err(e) => {
                warn!("Could not read the library to place {}: {e}", song.title);
                let values = Self::layout_values(song, requested, self.name_from_match());
                PathHelper::join_names(
                    root,
                    &self.layout_of(requested).render_names(&values, extension),
                    extension,
                )
            }
        }
    }

    /// The album folder the configured layout files the song in, when it gives the album a folder
    /// of its own and that folder is already there (found by name or by the album it holds), for
    /// the album a single may join, under the download's own root (the family pool's for a
    /// member), with the values the song is filed from. None when the layout gives none, or the
    /// library cannot be read.
    pub(super) fn album_folder_target(
        &self,
        song: &Song,
        requested: &RequestedIdentity,
        extension: &str,
    ) -> Option<(String, LayoutValues)> {
        let root = requested
            .placing
            .get()
            .map_or_else(|| self.download_path(), |placing| placing.root.clone());
        match self.layout_filed_in(&root, song, requested, extension) {
            Ok(filed) => filed
                .album_dir
                .filter(|_| filed.album_existed)
                .map(|dir| (dir, filed.values)),
            Err(e) => {
                debug!(
                    "could not read the library for {}'s album folder: {e}",
                    song.title
                );
                None
            }
        }
    }

    /// The album folder a replacement at `target` sits in, when the layout gives one and its
    /// album folder is the file's own folder (a disc folder layout keeps the cover it has).
    fn album_folder_of(&self, song: &Song, requested: &RequestedIdentity, target: &str) -> Option<String> {
        let values = Self::layout_values(song, requested, self.name_from_match());
        let layout = self.layout_of(requested);
        let template = layout.template(values.kind);
        let last_folder = template.folder_count().checked_sub(1);
        (template.album_folder_segment().is_some() && template.album_folder_segment() == last_folder)
            .then(|| get_directory_name(target))
            .flatten()
    }

    /// Move a replacement into the incoming dot folder through `gated_fs` under `passes`, without
    /// minting a `CommittedPass` so the final reveal remains gated.
    pub(super) fn stage_replacement_with_pass(
        &self,
        passes: &PassSet,
        landed_path: &str,
    ) -> Result<Placement, Exit> {
        if let Some(stale) = first_stale_in(passes) {
            return Err(Exit::Stale(stale));
        }
        let download_path = self.download_path();
        let incoming = Path::new(&download_path).join(INCOMING_FOLDER_NAME);
        let made = gated_fs::create_dir_all(passes, &incoming)?;
        let staged = incoming
            .join(format!(
                "replacement-{}{}",
                uuid::Uuid::new_v4().simple(),
                get_extension(landed_path)
            ))
            .to_string_lossy()
            .into_owned();
        if let Err(err) = stage_move_file(passes, &self.staging_folder(), landed_path, &staged) {
            if is_gate_or_lost_disk(&err) {
                queue_leftover_folders(&self.gate_parts.gate, &made);
            } else {
                remove_made_or_queue(&self.gate_parts.gate, &made);
            }
            return Err(Exit::from(err));
        }
        Self::try_remove_empty_parents_with_access(
            passes,
            get_directory_name(landed_path).as_deref(),
            &download_path,
        );
        Ok(Placement::new(staged, false))
    }

    /// Move a replacement into the incoming dot folder, which Navidrome never scans.
    ///
    /// Synchronous wrapper for direct callers and unit tests; acquires a fresh gate pass on a
    /// scoped single-thread runtime so it never panics inside a `current_thread` Tokio test.
    pub fn stage_replacement(&self, landed_path: &str) -> anyhow::Result<Placement> {
        let gate = Arc::clone(&self.gate_parts.gate);
        let passes = std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    let gate_in = Arc::clone(&gate);
                    rt.block_on(gate.run_root(|mut unlocked| async move {
                        match gate_in
                            .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
                            .await
                        {
                            PointOneOutcome::Pass(pass) => Ok(pass.into_passes()),
                            PointOneOutcome::Closed(wait) => anyhow::bail!("{}", wait.line),
                            PointOneOutcome::Cancelled | PointOneOutcome::TakenBack => {
                                anyhow::bail!("stage replacement canceled")
                            }
                        }
                    }))
                })
                .join()
                .map_err(|_| anyhow::anyhow!("stage replacement pass thread panicked"))?
        })?;
        let extras = unrooted_extras_for_compat(&passes, landed_path, None);
        let res = if extras.is_empty() {
            self.stage_replacement_with_pass(&passes, landed_path)
        } else {
            let scoped = passes.for_child().with_unrooted_paths(extras);
            self.stage_replacement_with_pass(&scoped, landed_path)
        };
        res.map_err(|exit| anyhow::anyhow!("{exit}"))
    }

    /// Give the staged replacement the original's identity, let the library action judge it,
    /// then move it to the original's folder and name under `passes` and `locks`.
    ///
    /// A stale pass, missing target pass, or lost-disk error returns `Err(Exit::...)` without
    /// deleting `staged` so the outer loop can retry once the root recovers.
    pub(super) async fn reveal_replacement_with_pass<'l>(
        &self,
        locks: LocksRef<'l>,
        passes: &PassSet,
        song: &Song,
        requested: &RequestedIdentity,
        staged: &str,
        handoff: &ReplacementHandoff,
    ) -> Result<Placement, Exit> {
        let mut pending = handoff.take_pending_replace();
        let outcome = self
            .reveal_replacement_inner(locks, passes, song, requested, staged, handoff, &mut pending)
            .await;
        if let Some(remaining) = pending {
            handoff.store_pending_replace(remaining);
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    async fn reveal_replacement_inner<'l>(
        &self,
        locks: LocksRef<'l>,
        passes: &PassSet,
        song: &Song,
        requested: &RequestedIdentity,
        staged: &str,
        handoff: &ReplacementHandoff,
        pending_slot: &mut Option<PendingIngestReplace>,
    ) -> Result<Placement, Exit> {
        if let Some(stale) = first_stale_in(passes) {
            return Err(Exit::Stale(stale));
        }

        let revealed: Result<Placement, Exit> = async {
            if handoff.before_stat().is_none() {
                let child = passes.for_child();
                let original_path = PathBuf::from(&handoff.original_path);
                let stat = gated_fs::run_blocking(move || match gated_fs::stat(&child, &original_path) {
                    Ok(st) => Ok(Some(fs_stat(&st))),
                    Err(err) if err.is_not_found() => Ok(None),
                    Err(err) => Err(err),
                })
                .await
                .map_err(Exit::from)?;
                if let Some(before) = stat {
                    handoff.set_before_stat(before);
                }
            }

            if !handoff.is_admitted() {
                let arrived = {
                    let child = passes.for_child();
                    let staged_path = std::path::PathBuf::from(staged);
                    let identity = handoff.identity.clone();
                    let (arrived, applied) = gated_fs::run_blocking(move || {
                        let arrived = match gated_fs::open_read(&child, &staged_path) {
                            Ok(mut reader) => {
                                open_tags_handle(&staged_path, &mut reader)
                                    .ok()
                                    .map(|file| ArrivedTags {
                                        title: file.title(),
                                        album: file.album(),
                                    })
                            }
                            Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
                            Err(_) => None,
                        };
                        let applied =
                            KeptIdentityTags::apply(&StagedCommitter(&child), &staged_path, &identity);
                        Ok((arrived, applied))
                    })
                    .await
                    .map_err(Exit::from)?;
                    applied.map_err(|e| Exit::Judge(anyhow::Error::from(e)))?;
                    arrived
                };
                if let Some(arrived) = arrived {
                    handoff.set_arrived(arrived);
                }
                if let Some(problem) = handoff.admit_with_locks(locks, passes, staged).await? {
                    return Err(Exit::Judge(ReplacementRejectedException::new(problem).into()));
                }
                handoff.mark_admitted();
            }

            let share = locks.write_share().await;
            if let Some(stale) = first_stale_in(passes) {
                return Err(Exit::Stale(stale));
            }
            let extension = get_extension(staged);
            let staging = self.staging_folder();
            let target = {
                let _placing = PLACEMENT.placing(locks).await;
                if let Some(stale) = first_stale_in(passes) {
                    return Err(Exit::Stale(stale));
                }
                let _ = recover_replacements(&staging, passes)?;
                let preferred = handoff
                    .target_for_with_pass_async(passes, extension)
                    .await
                    .map_err(Exit::from)?;
                let preferred_unique = match preferred {
                    Some(target) => {
                        let child = passes.for_child();
                        let probe = target.clone();
                        let unique =
                            gated_fs::run_blocking(move || resolve_unique_path_with_pass(&child, &probe))
                                .await
                                .map_err(Exit::from)?;
                        (unique == target).then_some(target)
                    }
                    None => None,
                };
                let (target, made) = match preferred_unique {
                    Some(target) => {
                        let made = if let Some(dir) = get_directory_name(&target).filter(|d| !d.is_empty()) {
                            let child = passes.for_child();
                            let dir = dir.to_string();
                            gated_fs::run_blocking(move || gated_fs::create_dir_all(&child, &dir)).await?
                        } else {
                            Vec::new()
                        };
                        (target, made)
                    }
                    None => match handoff.edit_scope() {
                        Some(EditScope::PersonalOnly { root, .. }) => {
                            let candidate = handoff.candidate_target_path(extension);
                            if !candidate.is_empty() && is_inside(&get_full_path(&candidate), root) {
                                let child = passes.for_child();
                                let probe = candidate.clone();
                                let target = gated_fs::run_blocking(move || {
                                    resolve_unique_path_with_pass(&child, &probe)
                                })
                                .await
                                .map_err(Exit::from)?;
                                let made = if let Some(dir) =
                                    get_directory_name(&target).filter(|d| !d.is_empty())
                                {
                                    let child = passes.for_child();
                                    let dir = dir.to_string();
                                    gated_fs::run_blocking(move || gated_fs::create_dir_all(&child, &dir))
                                        .await?
                                } else {
                                    Vec::new()
                                };
                                (target, made)
                            } else {
                                let values = Self::layout_values(song, requested, self.name_from_match());
                                let filed = self
                                    .file_settled(&self.layout_of(requested), root, values, extension)
                                    .map_err(|e| Exit::Judge(anyhow::Error::from(e)))?;
                                let made = make_folders_with_pass(
                                    passes,
                                    &self.gate_parts.gate,
                                    root,
                                    &filed.settled,
                                )?;
                                let target = if filed.settled.taken.is_some() {
                                    let child = passes.for_child();
                                    let probe = filed.settled.path.clone();
                                    gated_fs::run_blocking(move || {
                                        resolve_unique_path_with_pass(&child, &probe)
                                    })
                                    .await
                                    .map_err(Exit::from)?
                                } else {
                                    filed.settled.path
                                };
                                (target, made)
                            }
                        }
                        _ => {
                            let root = self.download_path();
                            let values = Self::layout_values(song, requested, self.name_from_match());
                            let filed = self
                                .file_settled(&self.layout_of(requested), &root, values, extension)
                                .map_err(|e| Exit::Judge(anyhow::Error::from(e)))?;
                            let made =
                                make_folders_with_pass(passes, &self.gate_parts.gate, &root, &filed.settled)?;
                            let target = if filed.settled.taken.is_some() {
                                let child = passes.for_child();
                                let probe = filed.settled.path.clone();
                                gated_fs::run_blocking(move || resolve_unique_path_with_pass(&child, &probe))
                                    .await
                                    .map_err(Exit::from)?
                            } else {
                                filed.settled.path
                            };
                            (target, made)
                        }
                    },
                };
                if let Some(EditScope::PersonalOnly { user, root, .. }) = handoff.edit_scope() {
                    let full = get_full_path(&target);
                    if !is_inside(&full, root) {
                        remove_made_or_queue(&self.gate_parts.gate, &made);
                        return Err(Exit::Judge(anyhow::anyhow!(
                            "Personal replacement target escaped member library root"
                        )));
                    }
                    let user_owned = user.clone();
                    let root_owned = root.clone();
                    let contained = tokio::task::spawn_blocking(move || {
                        check_canonical_personal_scope(&full, &user_owned, &root_owned, None)
                    })
                    .await
                    .map_err(|err| Exit::Judge(anyhow::Error::from(err)))?;
                    if let Err(msg) = contained {
                        remove_made_or_queue(&self.gate_parts.gate, &made);
                        return Err(Exit::Judge(anyhow::anyhow!("{msg}")));
                    }
                }
                if let Some(own_library) = handoff.own_library() {
                    prepare_pending_replace(own_library, &handoff.original_path, &target, pending_slot).await;
                }
                if let Some(qpath) = handoff.quarantine_path() {
                    handoff
                        .mark_revealing_with_pass_async(passes, &qpath, &target)
                        .await
                        .map_err(Exit::from)?;
                }
                if let Err(err) = commit_move_file(passes, &staging, staged, &target) {
                    if is_gate_or_lost_disk(&err) {
                        queue_leftover_folders(&self.gate_parts.gate, &made);
                    } else {
                        remove_made_or_queue(&self.gate_parts.gate, &made);
                        abandon_pending_replace(pending_slot).await;
                    }
                    return Err(Exit::from(err));
                }
                handoff.set_revealed_path(&target);
                if let Some(on_revealed) = &handoff.on_revealed {
                    on_revealed(&target);
                }
                target
            };
            drop(share);
            if let Some(own_library) = handoff.own_library() {
                commit_own_library_replace(
                    own_library,
                    &handoff.original_path,
                    &target,
                    handoff.before_stat(),
                    pending_slot,
                )
                .await;
            }
            if let Some(after_commit) = handoff.after_commit() {
                let target_owned = target.clone();
                let cb = Arc::clone(after_commit);
                let _ = tokio::task::spawn_blocking(move || cb(&target_owned)).await;
            }
            info!("Placed the replacement where the original was: {target}");
            let in_pool = self
                .services
                .family
                .as_ref()
                .is_some_and(|family| family.is_pool_path(&target));
            let in_member_root = self
                .services
                .family
                .as_ref()
                .is_some_and(|family| family.is_member_root_path(&target));
            if !in_pool {
                match handoff.edit_scope() {
                    Some(EditScope::PersonalOnly { user, .. }) => {
                        let values = Self::layout_values(song, requested, self.name_from_match());
                        let members = [user.clone()];
                        self.note_placed(&values, &target, PlacedScope::of(Some(&members)), None);
                    }
                    _ if !in_member_root => {
                        let values = Self::layout_values(song, requested, self.name_from_match());
                        self.note_placed(&values, &target, PlacedScope::Shared, None);
                    }
                    _ => {}
                }
            }
            let album_dir = self.album_folder_of(song, requested, &target);
            Ok(Placement::new(target, false).in_album_folder(album_dir))
        }
        .await;

        let should_delete_staged = match &revealed {
            Ok(_) => false,
            Err(Exit::Stale(_) | Exit::NeedsGate(_)) => false,
            Err(Exit::Judge(err)) => !err
                .downcast_ref::<RootFileError>()
                .or_else(|| {
                    err.downcast_ref::<GatedFsError>()
                        .and_then(GatedFsError::as_root_file)
                })
                .is_some_and(RootFileError::is_lost_disk),
        };
        if should_delete_staged {
            abandon_pending_replace(pending_slot).await;
            if handoff.revealed_path().is_none()
                && gated_fs::is_file(passes, Path::new(staged)).unwrap_or(false)
            {
                let _ = gated_fs::remove_file(passes, Path::new(staged));
            }
        }
        revealed
    }

    /// Give the staged replacement the original's identity, let the library action judge it,
    /// then move it to the original's folder and name in one rename.
    pub async fn reveal_replacement(
        &self,
        song: &Song,
        requested: &RequestedIdentity,
        staged: &str,
        handoff: &ReplacementHandoff,
    ) -> anyhow::Result<Placement> {
        let targets = if self.services.family.as_ref().is_some_and(|family| {
            family.is_pool_path(&handoff.original_path)
                || (family.pool_root().is_some() && handoff.is_personal())
        }) || (handoff.is_personal()
            && self.gate_parts.gate.root_of(&handoff.original_path) == Some(Target::Pool))
        {
            TargetSet::both()
        } else {
            TargetSet::music_root()
        };
        let outcome = self
            .gate_parts
            .gate
            .run_root(|mut unlocked| async move {
                let mut state = (
                    self,
                    song,
                    requested,
                    staged,
                    handoff,
                    None::<PendingIngestReplace>,
                );
                let result = self
                    .gate_parts
                    .gate
                    .outer_loop(
                        &mut unlocked,
                        targets,
                        &GateCancel::none(),
                        &mut state,
                        |locks, passes, (this, song, requested, staged, handoff, pending)| {
                            let this = *this;
                            let song = *song;
                            let requested = *requested;
                            let staged = *staged;
                            let handoff = *handoff;
                            Box::pin(async move {
                                let extras =
                                    unrooted_extras_for_compat(passes, staged, Some(&handoff.original_path));
                                if extras.is_empty() {
                                    this.reveal_replacement_inner(
                                        locks, passes, song, requested, staged, handoff, pending,
                                    )
                                    .await
                                } else {
                                    let scoped = passes.for_child().with_unrooted_paths(extras);
                                    this.reveal_replacement_inner(
                                        locks, &scoped, song, requested, staged, handoff, pending,
                                    )
                                    .await
                                }
                            })
                        },
                    )
                    .await;
                if !matches!(result, LoopOutcome::Done(_)) {
                    abandon_pending_replace(&mut state.5).await;
                }
                result
            })
            .await;

        match outcome {
            LoopOutcome::Done(placement) => Ok(placement),
            LoopOutcome::JudgedError(err) => Err(err),
            LoopOutcome::GateClosed(wait) => anyhow::bail!("{}", wait.line),
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                anyhow::bail!("reveal replacement canceled")
            }
        }
    }

    /// Whether an occupied path holds this same song: both carry the same MusicBrainz recording,
    /// or, for a file whose sound was not proven to be a recording (an import the shipped checks
    /// kept), it is a file Octo itself downloaded for the same artist and title. A file kept as
    /// heard or kept anyway is never the same song by name, on either side, and a file the sound
    /// proved replaces only that same recording: a second version is placed beside the first.
    /// A file of another disc of the album is another song (disc 2's "Intro" landing loose beside
    /// disc 1's): its disc is its tag's, else the one Octo saved for it, and a missing disc on
    /// either side is disc 1. Anything short of that is somebody's other file and is never
    /// replaced.
    async fn is_same_song(&self, target: &str, song: &Song) -> bool {
        let proof = song
            .verification
            .as_deref()
            .map(|verification| verification.proof.clone())
            .unwrap_or_default();
        if matches!(
            proof,
            RecordingProof::AsHeard { .. } | RecordingProof::KeptByYou | RecordingProof::KeptByYouAsOctoPlays
        ) {
            return false;
        }
        let full = get_full_path(target);
        let existing = self
            .local_library
            .get_mappings()
            .await
            .into_iter()
            .filter(|mapping| {
                !mapping.local_path.is_empty()
                    && dotnet::eq_ignore_case(&get_full_path(&mapping.local_path), &full)
            })
            .collect::<Vec<_>>();
        if existing.iter().any(|mapping| mapping.kept_unproven()) {
            return false;
        }
        // A missing disc is disc 1 on both sides, as the file names take it. The taken file's
        // disc is its tag's, else the one Octo saved for it.
        let wanted = song.disc_number.filter(|disc| *disc > 0).unwrap_or(1);
        let taken = read_layout_tags(Path::new(target))
            .and_then(|tags| tags.disc)
            .or_else(|| {
                existing
                    .iter()
                    .find_map(|mapping| mapping.layout.as_ref().and_then(|layout| layout.disc))
                    .filter(|disc| *disc > 0)
            })
            .unwrap_or(1);
        if wanted != taken {
            return false;
        }
        let (tagged, _) = read_identity_tags(Path::new(target));
        let existing_id = tagged.filter(|id| !id.is_empty()).or_else(|| {
            existing
                .iter()
                .find_map(|mapping| mapping.music_brainz_recording_id.clone())
                .filter(|id| !id.is_empty())
        });
        let wanted = song
            .music_brainz_recording_id
            .as_deref()
            .filter(|id| !id.is_empty());
        if let (Some(existing), Some(wanted)) = (&existing_id, wanted) {
            return dotnet::eq_ignore_case(existing, wanted);
        }
        if proof == RecordingProof::Proven {
            return false;
        }

        let key = SongIdentity::match_key(&song.artist, &song.title);
        existing
            .iter()
            .any(|mapping| SongIdentity::match_key(&mapping.artist, &mapping.title) == key)
    }

    /// Which name a download is filed under. With NameFromMatch on and a confirmed match, the
    /// recording's, already applied to the Song. Otherwise the request's, except that a list of
    /// credits never names a folder and a request with no album takes the album it was tagged
    /// with, together with that album's track number.
    pub fn choose_layout(song: &Song, requested: &RequestedIdentity, name_from_match: bool) -> LayoutChoice {
        let matched = song
            .verification
            .as_deref()
            .filter(|v| v.verdict == VerificationVerdict::Confirmed)
            .and_then(|v| v.r#match.as_ref());

        let was = song.catalog_names.as_deref().cloned().unwrap_or_default();
        let renamed_artist = !was.artist.is_empty();
        if name_from_match && let Some(matched) = matched {
            return LayoutChoice {
                folder_artist: if renamed_artist {
                    Self::primary_credit(&song.artist, &[song.primary_artist.as_deref()])
                } else {
                    matched
                        .primary_artist()
                        .map(str::to_string)
                        .or_else(|| song.primary_artist.clone())
                        .unwrap_or_else(|| song.artist.clone())
                },
                file_artist: song.artist.clone(),
                title: song.title.clone(),
                album: song.album.clone(),
                track: song.track,
            };
        }

        let from_request = !requested.album.is_empty();
        let album_renamed = !was.album.is_empty();
        LayoutChoice {
            folder_artist: if renamed_artist {
                Self::primary_credit(&song.artist, &[song.primary_artist.as_deref()])
            } else {
                Self::primary_credit(
                    &requested.artist,
                    &[
                        matched.and_then(|m| m.primary_artist()),
                        song.primary_artist.as_deref(),
                    ],
                )
            },
            file_artist: if renamed_artist {
                song.artist.clone()
            } else {
                requested.artist.clone()
            },
            title: if was.title.is_empty() {
                requested.title.clone()
            } else {
                song.title.clone()
            },
            album: if from_request && album_renamed {
                song.album.clone()
            } else if from_request {
                requested.album.clone()
            } else {
                song.album.clone()
            },
            track: if from_request { requested.track } else { song.track },
        }
    }

    /// The artist a folder is named after: the rule the library tidy follows too.
    pub fn primary_credit(requested: &str, structured: &[Option<&str>]) -> String {
        artist_credit::primary_credit(requested, structured)
    }

    /// Walk up from `start_dir` removing empty folders through `gated_fs`, never past `stop_at`.
    pub fn try_remove_empty_parents_with_access<A: GateAccess + ?Sized>(
        access: &A,
        start_dir: Option<&str>,
        stop_at: &str,
    ) {
        let Some(start_dir) = start_dir.filter(|d| !d.is_empty()) else {
            return;
        };
        if stop_at.is_empty() {
            return;
        }
        let stop = get_full_path(stop_at).trim_end_matches('/').to_string();
        let mut current = get_full_path(start_dir).trim_end_matches('/').to_string();
        while !current.is_empty()
            && dotnet::utf16_len(&current) > dotnet::utf16_len(&stop)
            && dotnet::starts_with_ignore_case(&current, &stop)
            && gated_fs::is_dir(access, Path::new(&current)).unwrap_or(false)
        {
            let empty = match gated_fs::read_dir(access, Path::new(&current)) {
                Ok(entries) => entries.is_empty(),
                Err(_) => break,
            };
            if !empty || gated_fs::remove_dir(access, Path::new(&current)).is_err() {
                break;
            }
            current = get_directory_name(&current).unwrap_or_default();
        }
    }

    /// Walk up from `start_dir` removing empty folders, never past `stop_at`.
    pub fn try_remove_empty_parents(start_dir: Option<&str>, stop_at: &str) {
        let Some(start_dir) = start_dir.filter(|d| !d.is_empty()) else {
            return;
        };
        if stop_at.is_empty() {
            return;
        }
        let stop = get_full_path(stop_at).trim_end_matches('/').to_string();
        let mut current = get_full_path(start_dir).trim_end_matches('/').to_string();
        // Walk up while we're inside the download path and the directory is empty.
        while !current.is_empty()
            && dotnet::utf16_len(&current) > dotnet::utf16_len(&stop)
            && dotnet::starts_with_ignore_case(&current, &stop)
            && Path::new(&current).is_dir()
        {
            let empty = match std::fs::read_dir(&current) {
                Ok(mut entries) => entries.next().is_none(),
                Err(_) => break,
            };
            let _allow = crate::services::gate::UNROOTED.allow(Path::new(&current));
            if !empty || gated_fs::unrooted_remove_dir(Path::new(&current)).is_err() {
                break;
            }
            current = get_directory_name(&current).unwrap_or_default();
        }
    }

    /// The cached file for a provider and external id (`{provider}_{externalId}.*` anywhere under
    /// the cache folder), or `None` when there is none.
    pub fn get_cached_file_path(&self, provider: &str, external_id: &str) -> Option<String> {
        let prefix = format!("{provider}_{external_id}.");
        match find_file(Path::new(&self.cache_path), &prefix) {
            Ok(found) => found,
            Err(e) => {
                warn!("Failed to search for cached file: {provider}_{external_id}: {e}");
                None
            }
        }
    }

    /// Files beside the audio file through `passes`. Best-effort; never fails a download.
    pub fn write_sidecars_with_pass(
        &self,
        passes: &PassSet,
        song: &Song,
        placement: &Placement,
        cover: Option<&[u8]>,
    ) {
        self.write_cover_sidecar_with_pass(passes, song, placement, cover);
        self.enqueue_lyrics_sidecar(song, placement);
    }

    /// Files beside the audio file. Best-effort; never fails a download.
    ///
    /// cover.jpg only in a folder the layout gives the album alone (Organized, or a custom layout
    /// with an album folder) and only in a folder this download created. Navidrome ranks cover.*
    /// above embedded art, so in Flat every download shares one folder, in ByArtist one folder
    /// holds all of an artist's albums, and in an album folder that was already there one new
    /// track would change the whole album's cover. The one exception is a cover.jpg Octo wrote
    /// itself, in an album folder: a later track of the same album that found a larger cover
    /// replaces it, so a soft first track does not set the album's cover for good.
    pub async fn write_sidecars(&self, song: &Song, placement: &Placement, cover: Option<&[u8]>) {
        let current = self.settings.current();
        if current.metadata.write_cover_file
            && let Some(cover) = cover.filter(|c| !c.is_empty())
            && let Some(dir) = placement.album_folder.as_deref().filter(|d| !d.is_empty())
        {
            let target = self
                .gate_parts
                .gate
                .root_of(Path::new(dir))
                .unwrap_or(Target::MusicRoot);
            let targets = TargetSet::single(target);
            let outcome = self
                .gate_parts
                .gate
                .run_root(|mut unlocked| async move {
                    let mut state = (self, song, placement, cover);
                    self.gate_parts
                        .gate
                        .outer_loop(
                            &mut unlocked,
                            targets,
                            &GateCancel::none(),
                            &mut state,
                            |_locks, passes, (this, song, placement, cover)| {
                                let this = *this;
                                let song = *song;
                                let placement = *placement;
                                let cover = *cover;
                                Box::pin(async move {
                                    this.write_cover_sidecar_with_pass(passes, song, placement, Some(cover));
                                    Ok(())
                                })
                            },
                        )
                        .await
                })
                .await;
            match outcome {
                LoopOutcome::Done(()) => {}
                LoopOutcome::GateClosed(wait) => {
                    warn!(
                        "Could not write cover.jpg beside {}: {}",
                        placement.path, wait.line
                    );
                }
                LoopOutcome::JudgedError(e) => {
                    warn!("Could not write cover.jpg beside {}: {e}", placement.path);
                }
                LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {}
            }
        }
        self.enqueue_lyrics_sidecar(song, placement);
    }

    fn write_cover_sidecar_with_pass(
        &self,
        passes: &PassSet,
        song: &Song,
        placement: &Placement,
        cover: Option<&[u8]>,
    ) {
        let current = self.settings.current();
        if current.metadata.write_cover_file
            && let Some(cover) = cover.filter(|c| !c.is_empty())
            && let Some(dir) = placement.album_folder.as_deref().filter(|d| !d.is_empty())
            && should_write_cover_with_pass(passes, Path::new(dir), cover, placement.created_folder)
        {
            let marked = cover_files::encode_marked_cover(cover);
            let cover_path = Path::new(dir).join(cover_files::FILE_NAME);
            match gated_fs::write_atomic(passes, &cover_path, &marked) {
                Ok(_) => {
                    info!("Wrote cover.jpg beside {}", placement.path);
                    self.log_song_step(
                        song,
                        acquisition_event_kinds::COVER,
                        "Saved cover.jpg in the album folder",
                        None,
                    );
                }
                Err(e) => warn!("Could not write cover.jpg beside {}: {e}", placement.path),
            }
        }
    }

    fn enqueue_lyrics_sidecar(&self, song: &Song, placement: &Placement) {
        let current = self.settings.current();
        // Lyrics are fetched in the background: this runs under the download lock, and a lyrics
        // service that is slow or shedding load must not hold up the next download (#52).
        if current.metadata.writes_lyrics_beside_downloads()
            && let Some(lyrics) = &self.services.lyrics
        {
            let row = match (
                song.external_provider.as_deref().filter(|p| !p.is_empty()),
                song.external_id.as_deref().filter(|i| !i.is_empty()),
            ) {
                (Some(provider), Some(id)) => Some(key_of(provider, id)),
                _ => None,
            };
            let listed = song.as_the_catalog_names_it();
            let job = LyricsJob::new(
                &placement.path,
                listed
                    .primary_artist
                    .clone()
                    .unwrap_or_else(|| listed.artist.clone()),
                LyricsText::query_title(&listed.title, &listed.artist),
                Some(listed.album.clone()),
                song.duration,
            )
            .with_acquisition(row);
            if lyrics.try_enqueue(job) {
                self.log_song_step(
                    song,
                    acquisition_event_kinds::LYRICS,
                    "Looking for lyrics",
                    Some("In the background, so the next download need not wait"),
                );
            }
        }
    }
}

fn should_write_cover_with_pass(passes: &PassSet, dir: &Path, cover: &[u8], folder_is_new: bool) -> bool {
    let Ok(entries) = gated_fs::read_dir(passes, dir) else {
        return false;
    };
    let mut existing_covers = Vec::new();
    for entry in entries {
        let is_file = match entry.kind {
            Some(kind) => kind == gated_fs::EntryKind::File,
            None => gated_fs::is_file(passes, dir.join(&entry.name)).unwrap_or(false),
        };
        if !is_file {
            continue;
        }
        let name = entry.name.to_string_lossy();
        if name.starts_with("folder.") {
            return false;
        }
        if name.starts_with("cover.") {
            existing_covers.push(entry.name);
        }
    }
    if existing_covers.is_empty() {
        return folder_is_new;
    }
    let name = existing_covers[0].to_string_lossy();
    if existing_covers.len() != 1 || !name.eq_ignore_ascii_case(cover_files::FILE_NAME) {
        return false;
    }
    let Ok(current) = gated_fs::read(passes, dir.join(&existing_covers[0])) else {
        return false;
    };
    cover_image::is_octo_cover(&current) && cover_files::is_larger(cover, Some(&current))
}

/// [`commit_move_file`] on a blocking thread with a forked [`PassSet`]: a move across disks copies
/// the whole file without blocking the async executor.
async fn commit_move_file_off_thread(
    passes: &PassSet,
    staging: &Path,
    from: &str,
    to: &str,
) -> Result<Option<CommittedPass>, GatedFsError> {
    let child_passes = passes.for_child();
    let to_err = PathBuf::from(to);
    let (staging, from, to) = (staging.to_path_buf(), from.to_string(), to.to_string());
    tokio::task::spawn_blocking(move || commit_move_file(&child_passes, &staging, &from, &to))
        .await
        .unwrap_or_else(|e| {
            Err(GatedFsError::UnrootedIo {
                op: "commit_move_file_off_thread",
                path: to_err,
                source: std::io::Error::other(e),
            })
        })
}

fn already_there_gated(to: &str) -> GatedFsError {
    GatedFsError::UnrootedIo {
        op: "place_new",
        path: PathBuf::from(to),
        source: already_there(to),
    }
}

fn already_there(to: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("The file '{to}' already exists."),
    )
}

/// Copies a file to a path nothing lies at through `gated_fs`, never overwriting an existing file.
pub(crate) fn copy_new_with_pass<A: GateAccess + ?Sized>(
    access: &A,
    from: &Path,
    to: &Path,
) -> Result<(), GatedFsError> {
    let folder = to.parent().unwrap_or_else(|| Path::new("."));
    let name = to
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = folder.join(format!(".{name}.{}.part", uuid::Uuid::new_v4().simple()));
    let (_, temp_made) = gated_fs::copy(access, from, &temporary)?;
    let placed = match gated_fs::hard_link(access, &temporary, to) {
        Ok(_) => Ok(()),
        Err(err) if err.is_already_exists() || is_gate_or_lost_disk(&err) => Err(err),
        Err(_) => match gated_fs::create_new(access, to) {
            Ok((claimed, claim_made)) => {
                drop(claimed);
                match gated_fs::rename(access, &temporary, to) {
                    Ok(_) => Ok(()),
                    Err(err) => {
                        if !is_gate_or_lost_disk(&err) {
                            let _ = gated_fs::undo_create(&claim_made);
                        }
                        Err(err)
                    }
                }
            }
            Err(err) => Err(err),
        },
    };
    if !placed.as_ref().is_err_and(is_gate_or_lost_disk) {
        let _ = gated_fs::undo_create(&temp_made);
    }
    placed
}

/// Moves a file to a path nothing lies at through `gated_fs` without a recovery record, never
/// overwriting an existing file.
fn move_unrecorded_with_access<A: GateAccess + ?Sized>(
    access: &A,
    from: &Path,
    to: &Path,
) -> Result<(), GatedFsError> {
    match gated_fs::hard_link(access, from, to) {
        Ok(link_made) => match gated_fs::remove_file(access, from) {
            Ok(()) => Ok(()),
            Err(err) => {
                if !is_gate_or_lost_disk(&err) {
                    let _ = gated_fs::undo_create(&link_made);
                }
                Err(err)
            }
        },
        Err(err) if err.is_already_exists() || is_gate_or_lost_disk(&err) => Err(err),
        Err(err) => {
            if !err.is_cross_device() {
                let (claimed, claim_made) = gated_fs::create_new(access, to)?;
                drop(claimed);
                match gated_fs::rename(access, from, to) {
                    Ok(_) => return Ok(()),
                    Err(rename_err) => {
                        if !is_gate_or_lost_disk(&rename_err) {
                            let _ = gated_fs::undo_create(&claim_made);
                        }
                        if !rename_err.is_cross_device() {
                            return Err(rename_err);
                        }
                    }
                }
            }
            copy_new_with_pass(access, from, to)?;
            match gated_fs::remove_file(access, from) {
                Ok(()) => Ok(()),
                Err(err) => {
                    if !is_gate_or_lost_disk(&err) {
                        let _ = gated_fs::remove_file(access, to);
                    }
                    Err(err)
                }
            }
        }
    }
}

/// Copies a file to a path nothing lies at, never over a file that lands there meanwhile.
#[cfg(test)]
pub(crate) fn copy_new(from: &Path, to: &Path) -> std::io::Result<()> {
    let folder = to.parent().unwrap_or_else(|| Path::new("."));
    let name = to
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = folder.join(format!(".{name}.{}.part", uuid::Uuid::new_v4().simple()));
    if let Err(e) = std::fs::copy(from, &temporary) {
        let _ = std::fs::remove_file(&temporary);
        return Err(e);
    }
    let placed = match std::fs::hard_link(&temporary, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to)
            .and_then(|claimed| {
                drop(claimed);
                std::fs::rename(&temporary, to).inspect_err(|_| {
                    let _ = std::fs::remove_file(to);
                })
            }),
    };
    let _ = std::fs::remove_file(&temporary);
    placed
}

impl BaseDownloadService {
    /// Pass-gated move to an unoccupied path without overwriting.
    pub fn move_new_with_pass<A: GateAccess + ?Sized>(
        access: &A,
        from: &Path,
        to: &Path,
    ) -> Result<(), GatedFsError> {
        move_unrecorded_with_access(access, from, to)
    }
}

/// Whom a held file was kept for: as the library records it, else as it was held.
fn kept_for(held: &HeldPlacement, record: Option<&crate::services::local::LocalSongMapping>) -> Vec<String> {
    record
        .and_then(|record| record.heart.as_ref())
        .map(|heart| heart.users.clone())
        .filter(|kept_for| !kept_for.is_empty())
        .unwrap_or_else(|| held.users.clone())
}

/// Whether `user` is one of `people`, ignoring case and spaces around.
fn one_of(people: &[String], user: &str) -> bool {
    people
        .iter()
        .any(|known| dotnet::eq_ignore_case(known.trim(), user.trim()))
}

/// `dir` with `name` under it, joined by one `/`.
fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Files `values` under `root` by `layout`: by the song's own kind's template, and when that
/// finds no folder of its album already there, by each other kind's template that differs from
/// it, where an album folder counts only on a positive sign ([`AlbumIdentity::positive_match`]),
/// so a single and its album's track share one folder and an album never joins another's folder
/// of the same title. Found there, the song is filed by that kind's whole template, and its
/// values say which kind it was. Nothing is made or moved.
pub(crate) fn file_values(
    layout: &Layout,
    root: &str,
    values: LayoutValues,
    extension: &str,
    budget: usize,
) -> std::io::Result<Filed> {
    let own = layout.template(values.kind);
    let filed = settle_by(own, root, values.clone(), extension, budget, false)?;
    if filed.album_existed {
        return Ok(filed);
    }
    let mut tried: Vec<&Template> = vec![own];
    for kind in [LayoutKind::Album, LayoutKind::Single, LayoutKind::Compilation] {
        let template = layout.template(kind);
        if tried.contains(&template) || !template.has_album_folder() {
            continue;
        }
        tried.push(template);
        let mut theirs = values.clone();
        theirs.kind = kind;
        let found = settle_by(template, root, theirs, extension, budget, true)?;
        if found.album_existed
            && found
                .album_dir
                .as_deref()
                .is_some_and(|dir| joins_positively(dir, &found.values))
        {
            return Ok(found);
        }
    }
    Ok(filed)
}

/// The one choice [`file_values`] leaves: a multi-disc song whose album folder holds loose audio
/// of its album and no disc folder. Placement never moves another song, so the song is settled
/// again without its disc and lands loose beside them, whoever's they are: the album keeps one
/// folder and one shape, and the File layout task offers its disc folders.
pub(crate) fn choose_loose(
    layout: &Layout,
    root: &str,
    filed: Filed,
    extension: &str,
    budget: usize,
) -> std::io::Result<Filed> {
    if filed.loose.is_empty() {
        return Ok(filed);
    }
    let mut values = filed.values.clone();
    values.multi_disc = false;
    let template = layout.template(values.kind);
    settle_by(template, root, values, extension, budget, filed.other_kind)
}

/// The mapping of the file at `path`, by its full path, ignoring case.
pub(crate) fn mapping_at<'a>(mappings: &'a [LocalSongMapping], path: &str) -> Option<&'a LocalSongMapping> {
    let full = get_full_path(path);
    mappings.iter().find(|mapping| {
        !mapping.local_path.is_empty() && dotnet::eq_ignore_case(&get_full_path(&mapping.local_path), &full)
    })
}

/// What a song's names are filled from when only its file can say: its own tags, read as the
/// File layout task reads them, with a Various Artists album artist making it a compilation as
/// placement decides one. None when the tags cannot name the song (no title, or no artist).
pub(crate) fn values_from_tags(tags: &LayoutTags) -> Option<LayoutValues> {
    if tags.title.is_none() || tags.performers.is_empty() {
        return None;
    }
    let mut values = tag_values(tags);
    let has_album = tags
        .album
        .as_deref()
        .is_some_and(|album| !dotnet::is_blank(album));
    if has_album && !tags.compilation && is_various_artists(tags.album_artist.as_deref()) {
        values.kind = LayoutKind::of(tags.release_type.as_deref(), true, false);
        values.album_type = album_type_word(tags.release_type.as_deref(), true);
    }
    Some(values)
}

/// One template's answer for `values`: settled once; again with `{Disc}` shown when the album's
/// folder already holds disc folders, though the song's own release did not say it has several
/// discs; and, for a song that would make the album's first disc folder, the loose tracks of the
/// album it would sit beside. `other_kind` asks a positive sign of any album folder the search
/// finds.
fn settle_by(
    template: &Template,
    root: &str,
    mut values: LayoutValues,
    extension: &str,
    budget: usize,
    other_kind: bool,
) -> std::io::Result<Filed> {
    let mut filed = settle_once(template, root, &values, extension, budget, other_kind)?;
    let album_dir = filed.album_dir.clone().filter(|_| filed.album_existed);
    if let Some(dir) = album_dir.as_deref()
        && template.uses(Field::Disc)
    {
        let discs = disc_folders(Path::new(dir));
        if !values.multi_disc && !discs.is_empty() {
            values.multi_disc = true;
            filed = settle_once(template, root, &values, extension, budget, other_kind)?;
        } else if values.multi_disc && discs.is_empty() && template.disc_folder_segment().is_some() {
            filed.loose = loose_tracks_of(dir, &values);
        }
    }
    filed.values = values;
    Ok(filed)
}

/// [`PathHelper::settle`] with the template's names for `values` and every hook: the album's
/// folder by any name ([`find_album_folder`], with a positive sign asked under another kind's
/// template or where no folder above the album's names an artist), the disc folder holding the
/// song's disc whatever it is called (a missing disc is disc 1), and a file name that shrinks
/// its values to fit.
fn settle_once(
    template: &Template,
    root: &str,
    values: &LayoutValues,
    extension: &str,
    budget: usize,
    other_kind: bool,
) -> std::io::Result<Filed> {
    let names = template.render(values, extension, budget);
    let place_of = |segment: Option<usize>| {
        segment.and_then(|segment| names.iter().position(|name| name.segment == segment))
    };
    let album_at = place_of(template.album_folder_segment());
    let disc_at = place_of(template.disc_folder_segment());
    let song = AlbumIdentity::of_song(values);
    let (year, album_type) = template.album_folder_shows();
    let shown = Shown { year, album_type };
    let positive = (other_kind || !template.artist_above_album_folder()).then_some(values.artist.as_str());
    let find_album = |parent: &str| find_album_folder(Path::new(parent), &song, shown, positive);
    let disc = values.disc.filter(|disc| *disc > 0).unwrap_or(1);
    let find_disc = |album_dir: &str| {
        disc_folders(Path::new(album_dir))
            .into_iter()
            .find(|(_, theirs)| *theirs == disc)
            .map(|(name, _)| name)
    };
    let fit = |room: usize| template.render_file_within(values, extension, room);
    let settled = PathHelper::settle(
        root,
        &names,
        extension,
        budget,
        SettleHooks {
            album: album_at.map(|at| AlbumHook {
                at,
                find: &find_album,
            }),
            disc: disc_at.map(|at| AlbumHook { at, find: &find_disc }),
            fit: Some(&fit),
        },
    )?;
    let album_dir = album_at.map(|at| {
        settled.folders[..=at]
            .iter()
            .fold(root.to_string(), |dir, name| join(&dir, name))
    });
    let album_existed = album_at.is_some_and(|at| settled.existing > at);
    Ok(Filed {
        settled,
        album_dir,
        album_existed,
        values: values.clone(),
        other_kind,
        loose: Vec::new(),
    })
}

/// The identity of the album folder at `dir` with its disc folders, None when it holds no audio,
/// a file cannot be read, or its files are of more than one album.
fn folder_identity(dir: &Path) -> Option<AlbumIdentity> {
    let files = album_files(dir);
    let tags: Vec<LayoutTags> = files.iter().filter_map(|file| read_layout_tags(file)).collect();
    if tags.is_empty() || tags.len() != files.len() {
        return None;
    }
    AlbumIdentity::of_files(&tags)
}

/// Whether the album folder at `dir` holds the song's album on a positive sign: its files are of
/// the song's album, and of the same release group or every one credited to its `{Artist}`.
fn joins_positively(dir: &str, values: &LayoutValues) -> bool {
    let Some(folder) = folder_identity(Path::new(dir)) else {
        return false;
    };
    let song = AlbumIdentity::of_song(values);
    song.verdict(&folder) != Verdict::Different && song.positive_match(&folder, &values.artist)
}

/// The audio files directly in the album folder at `dir` that are not of another album (one whose
/// tags cannot be read counts as the album's).
fn loose_tracks_of(dir: &str, values: &LayoutValues) -> Vec<String> {
    let album = SongIdentity::key(&values.album);
    audio_files_in(Path::new(dir))
        .into_iter()
        .filter(|file| {
            read_layout_tags(file)
                .is_none_or(|tags| SongIdentity::key(tags.album.as_deref().unwrap_or("")) == album)
        })
        .map(|file| file.to_string_lossy().into_owned())
        .collect()
}

/// The values the library server groups an album by (its release id, release date and version)
/// of the album folder at `dir`, written onto the held file just `placed` in it, as a download
/// that joins an album folder takes them. A held file was tagged before the files placed beside
/// it were there: it may carry a release id they lack, or lack the one they carry, and one file
/// grouped apart from the rest splits the album in the library server. The folder's file is the
/// one placement takes an album's facts from. Returns the release id the file carries after.
fn join_folder_grouping(passes: &PassSet, dir: &str, values: &LayoutValues, placed: &str) -> Option<String> {
    let own = AlbumSiblingFile::read(placed);
    let Some(file) = folder_fact_file(dir, values, placed) else {
        return own.album_id().map(str::to_string);
    };
    let folder = AlbumSiblingFile::read(&file);
    if folder.grouping() == own.grouping() {
        return own.album_id().map(str::to_string);
    }
    let written = GatedTagCommitter::new(passes).commit(Path::new(placed), &mut |tags| {
        release_fact_tags::tidy(tags, false, folder.grouping());
        Ok(())
    });
    match written {
        Ok(()) => {
            info!("{placed} takes the album grouping of {file}, the album folder it joined");
            folder.album_id().map(str::to_string)
        }
        Err(e) => {
            warn!("Could not write the album grouping of {file} onto the held {placed}: {e}");
            own.album_id().map(str::to_string)
        }
    }
}

/// One audio file of the album folder at `dir`, never the song's own `landed` file, to read the
/// album's facts from: the album's identify sibling and placement's pin both take this one. It
/// carries the year most of the folder's files carry and the folder's own album artist (or
/// none), so the facts it gives keep the song in that folder's album; else the first of the
/// majority year; else the first. None when the folder holds no other file, or holds another
/// album than the song's.
pub(super) fn folder_fact_file(dir: &str, values: &LayoutValues, landed: &str) -> Option<String> {
    let landed = get_full_path(landed);
    let read: Vec<(PathBuf, LayoutTags)> = album_files(Path::new(dir))
        .into_iter()
        .filter(|file| !dotnet::eq_ignore_case(&get_full_path(&file.to_string_lossy()), &landed))
        .filter_map(|file| read_layout_tags(&file).map(|tags| (file, tags)))
        .collect();
    let tags: Vec<LayoutTags> = read.iter().map(|(_, tags)| tags.clone()).collect();
    let folder = AlbumIdentity::of_files(&tags)?;
    if AlbumIdentity::of_song(values).verdict(&folder) == Verdict::Different {
        return None;
    }
    fact_file_of(&read, &folder)
}

/// The file of `read` (an album's files, each with its tags) to read the album's facts from: the
/// first that carries the year most of them carry and the album's own album artist (or none),
/// else the first of the majority year, else the first. `folder` is the album's identity.
pub(super) fn fact_file_of(read: &[(PathBuf, LayoutTags)], folder: &AlbumIdentity) -> Option<String> {
    let of_year = |tags: &LayoutTags| folder.year.is_none() || tags.year == folder.year;
    let of_artist = |tags: &LayoutTags| {
        tags.album_artist
            .as_deref()
            .is_none_or(|artist| artist_key(artist) == folder.album_artist)
    };
    read.iter()
        .find(|(_, tags)| of_year(tags) && of_artist(tags))
        .or_else(|| read.iter().find(|(_, tags)| of_year(tags)))
        .or_else(|| read.first())
        .map(|(file, _)| file.to_string_lossy().into_owned())
}

/// The album-level values a song took from its album's folder (its year, disc count, album
/// artist and release group), when the song's album is the one the values name.
fn take_album_facts(values: &mut LayoutValues, song: &Song) {
    if dotnet::is_blank(&values.album) || SongIdentity::key(&song.album) != SongIdentity::key(&values.album) {
        return;
    }
    if let Some(year) = song_year(song) {
        values.year = Some(year);
    }
    if let Some(count) = song.total_discs.filter(|count| *count > 0) {
        values.disc_count = Some(count);
    }
    if let Some(album_artist) = song.album_artist.clone().filter(|name| !dotnet::is_blank(name)) {
        values.album_artist = Some(album_artist);
    }
    if let Some(group) = song
        .music_brainz_release_group_id
        .clone()
        .filter(|id| !dotnet::is_blank(id))
    {
        values.release_group = Some(group);
    }
}

/// Returns the first target in `passes` whose lease epoch has advanced (zero syscalls).
fn first_stale_in(passes: &PassSet) -> Option<Target> {
    for target in [Target::MusicRoot, Target::Pool] {
        if let Some(pass) = passes.get(target)
            && pass.is_stale()
        {
            return Some(target);
        }
    }
    None
}

/// True when `err` came from a stale/missing gate pass or a lost-disk filesystem error, meaning
/// no further disk I/O should run on that root in this attempt.
fn is_gate_or_lost_disk(err: &GatedFsError) -> bool {
    matches!(err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
        || err.as_root_file().is_some_and(RootFileError::is_lost_disk)
}

fn resolve_unique_path_with_pass(passes: &PassSet, base_path: &str) -> Result<String, GatedFsError> {
    let dir = get_directory_name(base_path).unwrap_or_default();
    let taken: Vec<String> = if dir.is_empty() {
        Vec::new()
    } else {
        match gated_fs::read_dir(passes, &dir) {
            Ok(entries) => entries
                .into_iter()
                .map(|entry| entry.name.to_string_lossy().into_owned())
                .collect(),
            Err(err) if err.is_not_found() => Vec::new(),
            Err(err) => return Err(err),
        }
    };
    let name_free = |name: &str| {
        !taken
            .iter()
            .any(|there| there == name || PathHelper::same_name(there, name, true))
    };
    let base_name = Path::new(base_path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name_free(&base_name) && !gated_fs::exists(passes, base_path)? {
        return Ok(base_path.to_string());
    }
    let ext = get_extension(base_path);
    let stem = Path::new(base_path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut counter: u32 = 1;
    loop {
        let candidate_name = format!("{stem} ({counter}){ext}");
        counter += 1;
        let candidate_path = if dir.is_empty() {
            candidate_name.clone()
        } else {
            Path::new(&dir)
                .join(&candidate_name)
                .to_string_lossy()
                .into_owned()
        };
        if name_free(&candidate_name) && !gated_fs::exists(passes, &candidate_path)? {
            return Ok(candidate_path);
        }
    }
}

/// Collects unrooted parent prefixes for standalone compatibility wrappers when a unit test passes
/// a file or root outside the gate's registered music and pool roots.
fn unrooted_extras_for_compat(passes: &PassSet, file_path: &str, extra_root: Option<&str>) -> Vec<PathBuf> {
    let mut extras = Vec::new();
    if let RootMatch::Outside { .. } = passes.roots().match_path(Path::new(file_path))
        && let Some(parent) = Path::new(file_path).parent()
    {
        extras.push(parent.to_path_buf());
    }
    if let Some(root) = extra_root
        && !root.is_empty()
        && let RootMatch::Outside { .. } = passes.roots().match_path(Path::new(root))
    {
        let p = Path::new(root);
        let dir = if p.extension().is_some() {
            p.parent().unwrap_or(p)
        } else {
            p
        };
        extras.push(dir.to_path_buf());
    }
    extras
}

/// Records every folder receipt in `made` onto `gate`'s per-target leftover queue, making zero
/// gate checks and zero file calls.
fn queue_leftover_folders(gate: &Arc<PlacementGate>, made: &[Made]) {
    let mut by_target: BTreeMap<Target, Vec<PathBuf>> = BTreeMap::new();
    for item in made {
        if let Some(target) = item.target {
            by_target.entry(target).or_default().push(item.full_path());
        }
    }
    for (target, folders) in by_target {
        gate.leftover(target, folders);
    }
}

/// Undoes created folders deepest first via their receipts; if any undo hits a lost-disk error,
/// stops touching disk immediately and hands all remaining receipts to `gate.leftover`.
fn remove_made_or_queue(gate: &Arc<PlacementGate>, made: &[Made]) {
    for (idx, item) in made.iter().enumerate().rev() {
        if let Err(err) = gated_fs::undo_create(item)
            && is_gate_or_lost_disk(&err)
        {
            queue_leftover_folders(gate, &made[..=idx]);
            return;
        }
    }
}

/// Creates the missing folder levels of `settled` under `root` through `gated_fs` under `passes`,
/// returning one [`Made`] receipt per level created. On a stale pass or lost-disk error, queues
/// already-created folders to `gate.leftover` with zero file calls; on a healthy-disk error,
/// removes them via `undo_create`.
fn make_folders_with_pass(
    passes: &PassSet,
    gate: &Arc<PlacementGate>,
    root: &str,
    settled: &Settled,
) -> Result<Vec<Made>, GatedFsError> {
    let mut made = Vec::new();
    let mut dir = root.to_string();
    for name in &settled.folders {
        dir = join(&dir, name);
        match gated_fs::is_dir(passes, Path::new(&dir)) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(err) => {
                if is_gate_or_lost_disk(&err) {
                    queue_leftover_folders(gate, &made);
                } else {
                    remove_made_or_queue(gate, &made);
                }
                return Err(err);
            }
        }
        match gated_fs::create_dir(passes, Path::new(&dir)) {
            Ok(receipt) => made.push(receipt),
            Err(err) if err.is_already_exists() => continue,
            Err(err) => {
                if is_gate_or_lost_disk(&err) {
                    queue_leftover_folders(gate, &made);
                } else {
                    remove_made_or_queue(gate, &made);
                }
                return Err(err);
            }
        }
    }
    Ok(made)
}

/// Whether `dir` holds an audio file, directly or in one of its folders.
fn holds_audio(dir: &str) -> std::io::Result<bool> {
    if !Path::new(dir).is_dir() {
        return Ok(false);
    }
    Ok(!album_files(Path::new(dir)).is_empty())
}

/// Whether two paths are one file on disk, queried through `gated_fs`.
fn same_file_gated(passes: &PassSet, a: &str, b: &str) -> Result<bool, GatedFsError> {
    let stat_a = match gated_fs::stat(passes, Path::new(a)) {
        Ok(st) => st,
        Err(err) if err.is_not_found() => return Ok(false),
        Err(err) => return Err(err),
    };
    let stat_b = match gated_fs::stat(passes, Path::new(b)) {
        Ok(st) => st,
        Err(err) if err.is_not_found() => return Ok(false),
        Err(err) => return Err(err),
    };
    Ok(stat_a.id.is_some() && stat_a.id == stat_b.id)
}

/// Whether two paths are one file on disk (a link, or one name in other capitals).
#[allow(dead_code)]
pub(super) fn same_file(a: &str, b: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

/// True when `path` lies under `committed`'s target root, so post-commit ops on `path` may use
/// `committed` and skip epoch checks.
fn matches_committed(passes: &PassSet, committed: Option<&CommittedPass>, path: &Path) -> bool {
    let Some(committed) = committed else {
        return false;
    };
    matches!(
        passes.roots().match_path(path),
        RootMatch::Under { target, .. } if target == committed.target()
    )
}

fn try_remove_empty_parents_post_commit(
    passes: &PassSet,
    committed: Option<&CommittedPass>,
    start_dir: Option<&str>,
    stop_at: &str,
) {
    let Some(start) = start_dir.filter(|d| !d.is_empty()) else {
        return;
    };
    if let Some(committed) = committed
        && matches_committed(passes, Some(committed), Path::new(start))
    {
        BaseDownloadService::try_remove_empty_parents_with_access(committed, Some(start), stop_at);
    } else {
        BaseDownloadService::try_remove_empty_parents_with_access(passes, Some(start), stop_at);
    }
}

fn remove_dir_post_commit(
    passes: &PassSet,
    committed: Option<&CommittedPass>,
    path: &Path,
) -> Result<(), GatedFsError> {
    if let Some(committed) = committed
        && matches_committed(passes, Some(committed), path)
    {
        gated_fs::remove_dir(committed, path)
    } else {
        gated_fs::remove_dir(passes, path)
    }
}

fn remove_file_post_commit(
    passes: &PassSet,
    committed: Option<&CommittedPass>,
    path: &Path,
) -> Result<(), GatedFsError> {
    if let Some(committed) = committed
        && matches_committed(passes, Some(committed), path)
    {
        remove_file_gated(committed, path)
    } else {
        remove_file_gated(passes, path)
    }
}

fn flush_folder_post_commit(
    passes: &PassSet,
    committed: Option<&CommittedPass>,
    path: &Path,
) -> Result<(), GatedFsError> {
    if let Some(committed) = committed
        && matches_committed(passes, Some(committed), path)
    {
        flush_folder_of_gated(committed, path)
    } else {
        flush_folder_of_gated(passes, path)
    }
}

/// Moves `from` into its final library or pool destination `to` through `gated_fs`, never
/// overwriting an existing file. Returns `Some(CommittedPass)` when `to` lies under a gated root
/// so post-commit cleanup runs without epoch checks.
pub(super) fn commit_move_file(
    passes: &PassSet,
    staging: &Path,
    from: &str,
    to: &str,
) -> Result<Option<CommittedPass>, GatedFsError> {
    move_file_impl(passes, staging, from, to, true)
}

/// Moves `from` into a staging or prefetch destination `to` through `gated_fs` without minting a
/// [`CommittedPass`].
fn stage_move_file(passes: &PassSet, staging: &Path, from: &str, to: &str) -> Result<(), GatedFsError> {
    let _ = move_file_impl(passes, staging, from, to, false)?;
    Ok(())
}

fn move_file_impl(
    passes: &PassSet,
    staging: &Path,
    from: &str,
    to: &str,
    commit: bool,
) -> Result<Option<CommittedPass>, GatedFsError> {
    let want_commit = commit && matches!(passes.roots().match_path(Path::new(to)), RootMatch::Under { .. });
    match link_gated(passes, from, to, want_commit) {
        Ok((link_made, committed)) => {
            if let Err(err) = remove_file_post_commit(passes, committed.as_ref(), Path::new(from)) {
                if is_gate_or_lost_disk(&err) {
                    warn!(
                        "Placed {to} via hard link, but could not remove source {from} ({err}); keeping committed placement"
                    );
                    return Ok(committed);
                }
                let _ = gated_fs::undo_create(&link_made);
                return Err(err);
            }
            Ok(committed)
        }
        Err(err) if err.is_already_exists() => Err(already_there_gated(to)),
        Err(err) if is_gate_or_lost_disk(&err) => Err(err),
        Err(err) => {
            if !err.is_cross_device() {
                match claim_and_rename_gated(passes, Path::new(from), Path::new(to), want_commit) {
                    Ok(committed) => return Ok(committed),
                    Err(rename_err) if rename_err.is_cross_device() => {}
                    Err(rename_err) if rename_err.is_already_exists() => {
                        return Err(already_there_gated(to));
                    }
                    Err(rename_err) => return Err(rename_err),
                }
            }
            let id = uuid::Uuid::new_v4().simple().to_string();
            let staged = beside(to, &format!("{MOVING_PREFIX}{id}"));
            let size = size_of_gated(passes, Path::new(from))?;
            let mut record = UnderWay::record_with_pass(
                passes,
                staging,
                &id,
                &ReplaceRecord {
                    original: to.to_string(),
                    staged: staged.to_string_lossy().into_owned(),
                    source: from.to_string(),
                    size,
                    ..ReplaceRecord::default()
                },
            )?;
            let committed = copy_into_place_gated(passes, from, &staged, to, &mut record, want_commit)?;
            if record
                .settle_post_commit(passes, committed.as_ref(), Some(Path::new(from)), Path::new(to))
                .is_err()
            {
                let _ = record.keep_moved_with_access(passes, committed.as_ref());
            }
            Ok(committed)
        }
    }
}

/// Hard-links `from` to `to` through `gated_fs`, optionally committing a `CommittedPass`.
/// Tests can simulate cross-device errors via `COPY_ACROSS`.
fn link_gated(
    passes: &PassSet,
    from: &str,
    to: &str,
    commit: bool,
) -> Result<(Made, Option<CommittedPass>), GatedFsError> {
    #[cfg(test)]
    if COPY_ACROSS.with(std::cell::Cell::get) {
        return Err(GatedFsError::UnrootedIo {
            op: "hard_link",
            path: PathBuf::from(to),
            source: std::io::Error::from(std::io::ErrorKind::CrossesDevices),
        });
    }
    if commit {
        let (made, committed) = gated_fs::commit_hard_link(passes, Path::new(from), Path::new(to))?;
        Ok((made, Some(committed)))
    } else {
        let made = gated_fs::hard_link(passes, Path::new(from), Path::new(to))?;
        Ok((made, None))
    }
}

#[cfg(test)]
thread_local! {
    /// Every link on this thread answers that the paths are on different file systems.
    pub(crate) static COPY_ACROSS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Run with the hidden copy and the name it is about to take, once the copy is whole.
    #[allow(clippy::type_complexity)]
    pub(crate) static AFTER_COPY: std::cell::RefCell<Option<Box<dyn FnMut(&Path, &str)>>> =
        const { std::cell::RefCell::new(None) };
    /// What the moves and recoveries on this thread did to make a rename last before a file
    /// goes, in order: `flush <folder>` and `remove <file>`.
    pub(crate) static SETTLING: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// How many kept copies the recoveries on this thread have said.
    pub(crate) static KEPT_REPORTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The files whose removal the disk refuses on this thread.
    pub(crate) static REFUSED_REMOVALS: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Whether the disk refuses to write a record marked moved on this thread.
    pub(crate) static REFUSED_MOVED_MARKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The folders the disk refuses to flush on this thread.
    pub(crate) static REFUSED_FLUSHES: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Removes the file at `path` through `gated_fs` (tests can refuse specific paths).
fn remove_file_gated<A: GateAccess + ?Sized>(access: &A, path: &Path) -> Result<(), GatedFsError> {
    #[cfg(test)]
    {
        SETTLING.with(|log| {
            log.borrow_mut()
                .push(format!("remove {}", path.to_string_lossy()))
        });
        if REFUSED_REMOVALS.with(|refused| refused.borrow().iter().any(|refused| refused == path)) {
            return Err(GatedFsError::UnrootedIo {
                op: "remove_file",
                path: path.to_path_buf(),
                source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            });
        }
    }
    gated_fs::remove_file(access, path)
}

/// Copies `from` onto `to` across file systems through `gated_fs`: copied to `staged`, synced and
/// marked whole in `record`, then linked or claimed onto `to` without overwriting.
fn copy_into_place_gated(
    passes: &PassSet,
    from: &str,
    staged: &Path,
    to: &str,
    record: &mut UnderWay,
    commit: bool,
) -> Result<Option<CommittedPass>, GatedFsError> {
    let (_, staged_made) = gated_fs::copy(passes, Path::new(from), staged)?;
    let synced = gated_fs::open_read_write(passes, staged)
        .and_then(|file| {
            file.sync_all().map_err(|io_err| GatedFsError::UnrootedIo {
                op: "copy_sync",
                path: staged.to_path_buf(),
                source: io_err,
            })
        })
        .and_then(|()| record.mark_whole_with_pass(passes));
    if let Err(err) = synced {
        if !is_gate_or_lost_disk(&err) {
            let _ = gated_fs::undo_create(&staged_made);
        }
        return Err(err);
    }
    #[cfg(test)]
    AFTER_COPY.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(staged, to);
        }
    });
    match place_new_gated(passes, staged, &staged_made, to, commit) {
        Ok(committed) => Ok(committed),
        Err(err) => {
            if !is_gate_or_lost_disk(&err) {
                let _ = gated_fs::undo_create(&staged_made);
            }
            Err(err)
        }
    }
}

/// Claims `to` with `create_new` (never clobbering an existing file) and renames `from` onto it.
fn claim_and_rename_gated(
    passes: &PassSet,
    from: &Path,
    to: &Path,
    commit: bool,
) -> Result<Option<CommittedPass>, GatedFsError> {
    let (claimed, claim_made) = gated_fs::create_new(passes, to)?;
    drop(claimed);
    let rename_res = if commit {
        gated_fs::commit_rename(passes, from, to).map(|(_, c)| Some(c))
    } else {
        gated_fs::rename(passes, from, to).map(|_| None)
    };
    match rename_res {
        Ok(committed) => Ok(committed),
        Err(err) => {
            if !is_gate_or_lost_disk(&err) {
                let _ = gated_fs::undo_create(&claim_made);
            }
            Err(err)
        }
    }
}

/// Gives the whole copy at `staged` the name `to` through `gated_fs`, never overwriting an
/// existing file.
fn place_new_gated(
    passes: &PassSet,
    staged: &Path,
    staged_made: &Made,
    to: &str,
    commit: bool,
) -> Result<Option<CommittedPass>, GatedFsError> {
    let link_res = if commit {
        gated_fs::commit_hard_link(passes, staged, Path::new(to)).map(|(_, c)| Some(c))
    } else {
        gated_fs::hard_link(passes, staged, Path::new(to)).map(|_| None)
    };
    match link_res {
        Ok(committed) => {
            let _ = gated_fs::undo_create(staged_made);
            Ok(committed)
        }
        Err(err) if err.is_already_exists() => Err(already_there_gated(to)),
        Err(err) if is_gate_or_lost_disk(&err) => Err(err),
        Err(_) => claim_and_rename_gated(passes, staged, Path::new(to), commit),
    }
}

/// `name` in the folder of `path`.
fn beside(path: &str, name: &str) -> PathBuf {
    match Path::new(path).parent() {
        Some(folder) => folder.join(name),
        None => PathBuf::from(name),
    }
}

/// The folder under the staging folder that holds the records of moves under way.
pub(super) const REPLACING_FOLDER: &str = "replacing";

/// How the old file of a replace is named while the new one moves in, and (with `.new`) the new
/// one while it is copied across file systems: dot names, which Navidrome and the tidy never read.
const REPLACING_PREFIX: &str = ".octo-replacing-";

/// How a file copied across file systems is named beside its place until it is whole.
const MOVING_PREFIX: &str = ".octo-moving-";

/// How a family pool copy is named, after the name it takes, until it is whole.
const COPY_SUFFIX: &str = ".octo-copy";

/// What a move into the library was doing, kept in the staging folder until it is done.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct ReplaceRecord {
    original: String,
    #[serde(default)]
    backup: String,
    #[serde(default)]
    staged: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    whole: bool,
    #[serde(default)]
    moved: bool,
    #[serde(default)]
    undo: bool,
    #[serde(default)]
    reported: bool,
}

/// Writes `record` at `path` atomically through `gated_fs` (`.tmp` write + sync + rename + folder
/// flush).
fn write_record_gated<A: GateAccess + ?Sized>(
    access: &A,
    path: &Path,
    record: &ReplaceRecord,
) -> Result<(), GatedFsError> {
    let mut side = path.as_os_str().to_owned();
    side.push(".tmp");
    let side = PathBuf::from(side);
    let bytes = serde_json::to_vec(record).map_err(|e| GatedFsError::UnrootedIo {
        op: "serialize_record",
        path: path.to_path_buf(),
        source: std::io::Error::other(e),
    })?;
    let (mut file, side_made) = gated_fs::create(access, &side)?;
    let write_res = std::io::Write::write_all(&mut file, &bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(io_err) = write_res {
        let _ = gated_fs::undo_create(&side_made);
        return Err(GatedFsError::UnrootedIo {
            op: "write_record",
            path: side,
            source: io_err,
        });
    }
    if let Err(err) = gated_fs::rename(access, &side, path) {
        if !is_gate_or_lost_disk(&err) {
            let _ = gated_fs::undo_create(&side_made);
        }
        return Err(err);
    }
    flush_folder_of_gated(access, path)
}

/// Reads and parses a `ReplaceRecord` through `gated_fs`. Returns `Err` on gate/lost-disk errors,
/// and `Ok(None)` when the file is missing or truncated.
fn read_record_gated<A: GateAccess + ?Sized>(
    access: &A,
    path: &Path,
) -> Result<Option<ReplaceRecord>, GatedFsError> {
    let bytes = match gated_fs::read(access, path) {
        Ok(bytes) => bytes,
        Err(err) if err.is_not_found() => return Ok(None),
        Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
        Err(_) => return Ok(None),
    };
    Ok(serde_json::from_slice::<ReplaceRecord>(&bytes).ok())
}

/// Size of the file at `path` through `gated_fs` (0 when absent).
fn size_of_gated<A: GateAccess + ?Sized>(access: &A, path: &Path) -> Result<u64, GatedFsError> {
    match gated_fs::stat(access, path) {
        Ok(st) => Ok(st.len()),
        Err(err) if err.is_not_found() => Ok(0),
        Err(err) if is_gate_or_lost_disk(&err) => Err(err),
        Err(_) => Ok(0),
    }
}

/// Flushes the folder holding `path` to its disk through `gated_fs`.
fn flush_folder_of_gated<A: GateAccess + ?Sized>(access: &A, path: &Path) -> Result<(), GatedFsError> {
    #[cfg(test)]
    SETTLING.with(|log| {
        let folder = path.parent().map(|folder| folder.to_string_lossy().into_owned());
        log.borrow_mut()
            .push(format!("flush {}", folder.unwrap_or_default()));
    });
    #[cfg(test)]
    if REFUSED_FLUSHES.with(|refused| {
        refused
            .borrow()
            .iter()
            .any(|refused| path.parent() == Some(refused.as_path()))
    }) {
        return Err(GatedFsError::UnrootedIo {
            op: "sync_dir",
            path: path.to_path_buf(),
            source: std::io::Error::other("the disk refused to flush the folder"),
        });
    }
    if let Some(folder) = path.parent().filter(|folder| !folder.as_os_str().is_empty()) {
        gated_fs::sync_dir(access, folder)?;
    }
    Ok(())
}

/// The records of the moves under way in this process, which a recovery leaves alone.
static UNDER_WAY: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// One move's record in the staging folder while the move is under way: written when it starts,
/// and removed when the move is done via its `File` receipt (skipping epoch checks on drop),
/// unless [`UnderWay::keep`] leaves it for recovery.
pub(crate) struct UnderWay {
    id: String,
    records: PathBuf,
    record: ReplaceRecord,
    /// `MadeKind::File` receipt for `<id>.json` so `Drop` unlinks through `RootDir` via
    /// `gated_fs::undo_create` without an epoch check.
    receipt: Option<Made>,
    kept: bool,
}

impl UnderWay {
    /// Writes `record` under `id` in `staging`'s records folder through `gated_fs` under `passes`,
    /// claiming `<id>.json` with `create_new` first so `Drop` holds a `MadeKind::File` receipt.
    fn record_with_pass(
        passes: &PassSet,
        staging: &Path,
        id: &str,
        record: &ReplaceRecord,
    ) -> Result<UnderWay, GatedFsError> {
        UNDER_WAY.lock().insert(id.to_string());
        let mut under_way = UnderWay {
            id: id.to_string(),
            records: staging.join(REPLACING_FOLDER),
            record: record.clone(),
            receipt: None,
            kept: true,
        };
        let _ = gated_fs::create_dir_all(passes, &under_way.records)?;
        flush_folder_of_gated(passes, &under_way.records)?;
        flush_folder_of_gated(passes, staging)?;
        let record_path = under_way.path();
        let (claimed, file_receipt) = gated_fs::create_new(passes, &record_path)?;
        drop(claimed);
        under_way.receipt = Some(file_receipt);
        under_way.kept = false;
        write_record_gated(passes, &record_path, record)?;
        Ok(under_way)
    }

    fn path(&self) -> PathBuf {
        self.records.join(format!("{}.json", self.id))
    }

    fn mark_with_access<A: GateAccess + ?Sized>(
        &mut self,
        access: &A,
        change: impl FnOnce(&mut ReplaceRecord),
    ) -> Result<(), GatedFsError> {
        #[cfg(test)]
        let was_moved = self.record.moved;
        change(&mut self.record);
        #[cfg(test)]
        if !was_moved && self.record.moved && REFUSED_MOVED_MARKS.with(std::cell::Cell::get) {
            return Err(GatedFsError::UnrootedIo {
                op: "mark_moved",
                path: self.path(),
                source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            });
        }
        write_record_gated(access, &self.path(), &self.record)
    }

    /// Marks the copy whole on disk through `gated_fs` under `passes`.
    pub(crate) fn mark_whole_with_pass(&mut self, passes: &PassSet) -> Result<(), GatedFsError> {
        self.mark_with_access(passes, |record| record.whole = true)
    }

    /// Flushes `to`'s folder and removes `from` through `gated_fs`, routing through `committed`
    /// when a path belongs to the committed target.
    fn settle_post_commit(
        &self,
        passes: &PassSet,
        committed: Option<&CommittedPass>,
        from: Option<&Path>,
        to: &Path,
    ) -> Result<(), GatedFsError> {
        if let Err(e) = flush_folder_post_commit(passes, committed, to) {
            warn!("Could not flush the folder of {}: {e}", to.display());
            return Err(e);
        }
        let Some(from) = from else {
            return Ok(());
        };
        match remove_file_post_commit(passes, committed, from) {
            Ok(()) => Ok(()),
            Err(e) if e.is_not_found() => Ok(()),
            Err(e) => {
                warn!(
                    "{} is in place, but its copy at {} could not be removed: {e}",
                    to.display(),
                    from.display()
                );
                Err(e)
            }
        }
    }

    /// Pass-gated `settle` for family pool copies.
    #[allow(dead_code)]
    pub(crate) fn settle_with_pass(
        &self,
        passes: &PassSet,
        from: Option<&Path>,
        to: &Path,
    ) -> Result<(), GatedFsError> {
        self.settle_post_commit(passes, None, from, to)
    }

    /// Pass-gated `settle_or_undo` for family pool moves.
    #[allow(dead_code)]
    pub(crate) fn settle_or_undo_with_pass(
        self,
        passes: &PassSet,
        from: &Path,
        to: &Path,
    ) -> Result<(), GatedFsError> {
        let Err(e) = self.settle_with_pass(passes, Some(from), to) else {
            return Ok(());
        };
        if is_gate_or_lost_disk(&e) {
            self.keep();
            return Err(e);
        }
        if gated_fs::is_file(passes, from).unwrap_or(false)
            && size_of_gated(passes, from).unwrap_or(0) == size_of_gated(passes, to).unwrap_or(u64::MAX)
        {
            match remove_file_gated(passes, to) {
                Ok(()) => {
                    warn!(
                        "{} stays where it was: its copy at {} was taken back",
                        from.display(),
                        to.display()
                    );
                    if let Err(flush) = flush_folder_of_gated(passes, to) {
                        warn!("Could not flush the folder of {}: {flush}", to.display());
                        self.keep();
                    }
                    return Err(e);
                }
                Err(undo) => warn!(
                    "Could not take back the copy at {}: {undo}; it is the song's now, and {} goes once it can",
                    to.display(),
                    from.display()
                ),
            }
        }
        if self.keep_moved_with_access(passes, None) {
            Ok(())
        } else {
            Err(e)
        }
    }

    /// Leaves the record for the next recovery to finish.
    pub(crate) fn keep(mut self) {
        self.kept = true;
    }

    fn keep_moved_with_access(mut self, passes: &PassSet, committed: Option<&CommittedPass>) -> bool {
        self.kept = true;
        let record_path = self.path();
        let marked = if let Some(committed) = committed
            && matches_committed(passes, Some(committed), &record_path)
        {
            self.mark_with_access(committed, |record| record.moved = true)
        } else {
            self.mark_with_access(passes, |record| record.moved = true)
        };
        match marked {
            Ok(()) => true,
            Err(e) => {
                warn!("Could not mark {} as moved: {e}", record_path.display());
                let read = if let Some(committed) = committed
                    && matches_committed(passes, Some(committed), &record_path)
                {
                    read_record_gated(committed, &record_path)
                } else {
                    read_record_gated(passes, &record_path)
                };
                read.ok().flatten().is_some_and(|record| record.moved)
            }
        }
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        if !self.kept
            && let Some(receipt) = self.receipt.as_ref()
        {
            let _ = gated_fs::undo_create(receipt);
        }
        UNDER_WAY.lock().remove(&self.id);
    }
}

/// Replaces `taken` with `from` through `gated_fs` under `passes`, never losing the song:
/// renames `taken` aside to a backup receipt, commits `from` onto `taken`, and restores the
/// backup via `gated_fs::undo_move` (no epoch check, no overwrite) if the move fails.
pub(super) fn replace_same_song_commit(
    passes: &PassSet,
    staging: &Path,
    taken: &str,
    from: &str,
) -> Result<Option<CommittedPass>, GatedFsError> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let backup = beside(taken, &format!("{REPLACING_PREFIX}{id}"));
    let staged = beside(taken, &format!("{REPLACING_PREFIX}{id}.new"));
    let size = size_of_gated(passes, Path::new(from))?;
    let mut record = UnderWay::record_with_pass(
        passes,
        staging,
        &id,
        &ReplaceRecord {
            original: taken.to_string(),
            backup: backup.to_string_lossy().into_owned(),
            staged: staged.to_string_lossy().into_owned(),
            source: from.to_string(),
            size,
            ..ReplaceRecord::default()
        },
    )?;
    let backup_made = gated_fs::rename(passes, Path::new(taken), &backup)?;
    let want_commit = matches!(
        passes.roots().match_path(Path::new(taken)),
        RootMatch::Under { .. }
    );
    let mut copied = false;
    let mut source_remove_failed = false;
    let moved: Result<Option<CommittedPass>, GatedFsError> = match link_gated(
        passes,
        from,
        taken,
        want_commit,
    ) {
        Ok((link_made, committed)) => {
            if let Err(err) = remove_file_post_commit(passes, committed.as_ref(), Path::new(from)) {
                if is_gate_or_lost_disk(&err) {
                    warn!(
                        "Replaced {taken} via hard link, but could not remove source {from} ({err}); keeping recovery record and committed placement"
                    );
                    source_remove_failed = true;
                    Ok(committed)
                } else {
                    let _ = gated_fs::undo_create(&link_made);
                    Err(err)
                }
            } else {
                Ok(committed)
            }
        }
        Err(err) if err.is_already_exists() => Err(already_there_gated(taken)),
        Err(err) if is_gate_or_lost_disk(&err) => Err(err),
        Err(err) => {
            let renamed = if !err.is_cross_device() {
                match claim_and_rename_gated(passes, Path::new(from), Path::new(taken), want_commit) {
                    Ok(committed) => Some(Ok(committed)),
                    Err(rename_err) if rename_err.is_cross_device() => None,
                    Err(rename_err) if rename_err.is_already_exists() => {
                        Some(Err(already_there_gated(taken)))
                    }
                    Err(rename_err) => Some(Err(rename_err)),
                }
            } else {
                None
            };
            match renamed {
                Some(result) => result,
                None => {
                    copied = true;
                    copy_into_place_gated(passes, from, &staged, taken, &mut record, want_commit)
                }
            }
        }
    };
    let committed = match moved {
        Ok(committed) => committed,
        Err(err) => {
            if let Err(back) = gated_fs::undo_move(&backup_made) {
                error!(
                    "Could not put {taken} back from {} after the new copy failed to move in: {back}; it goes back before the next file is placed",
                    backup.display()
                );
                record.keep();
            }
            return Err(err);
        }
    };
    if source_remove_failed {
        let _ = remove_file_post_commit(passes, committed.as_ref(), &backup);
        record.keep();
        return Ok(committed);
    }
    let source = copied.then(|| Path::new(from));
    let settled = record.settle_post_commit(passes, committed.as_ref(), source, Path::new(taken));
    let backup_removed = remove_file_post_commit(passes, committed.as_ref(), &backup);
    if settled.is_err() || backup_removed.is_err() {
        if copied {
            let _ = record.keep_moved_with_access(passes, committed.as_ref());
        } else {
            record.keep();
        }
    }
    Ok(committed)
}

/// Summary returned by [`recover_replacements`], naming any gated targets referenced by records
/// that were skipped because `passes` did not cover those targets.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecoveryReport {
    pub skipped_targets: TargetSet,
}

/// Returns any gated target referenced by `record`'s paths that is missing from `passes`, using
/// lexical root matching only (zero disk touches).
fn record_uncovered_targets(passes: &PassSet, record: &ReplaceRecord) -> TargetSet {
    let mut missing = TargetSet::empty();
    for raw in [
        record.original.as_str(),
        record.backup.as_str(),
        record.staged.as_str(),
        record.source.as_str(),
    ] {
        if raw.is_empty() {
            continue;
        }
        if let RootMatch::Under { target, .. } = passes.roots().match_path(Path::new(raw))
            && passes.get(target).is_none()
        {
            missing.insert(target);
        }
    }
    missing
}

/// Whether `staging` holds records of moves not yet put right, queried through `gated_fs`.
pub(super) fn replacements_pending_with_pass(staging: &Path, passes: &PassSet) -> Result<bool, GatedFsError> {
    let records = staging.join(REPLACING_FOLDER);
    let entries = match gated_fs::read_dir(passes, &records) {
        Ok(entries) => entries,
        Err(err) if err.is_not_found() => return Ok(false),
        Err(err) => return Err(err),
    };
    Ok(entries
        .iter()
        .any(|entry| Path::new(&entry.name).extension().and_then(|ext| ext.to_str()) == Some("json")))
}

/// Puts right every move into the library (and every family pool copy) a stop left half done,
/// from its record in `staging`, routing every read, stat, rename, flush, and remove through
/// `gated_fs` under `passes`.
///
/// Records that touch a gated target not present in `passes` are skipped with zero stats and zero
/// file calls, and their missing target is recorded in [`RecoveryReport::skipped_targets`].
/// Any stale pass, missing gate pass, or lost-disk error stops immediately without deleting the
/// record.
pub(crate) fn recover_replacements(staging: &Path, passes: &PassSet) -> Result<RecoveryReport, GatedFsError> {
    let mut report = RecoveryReport::default();
    let records = staging.join(REPLACING_FOLDER);
    let entries = match gated_fs::read_dir(passes, &records) {
        Ok(entries) => entries,
        Err(err) if err.is_not_found() => return Ok(report),
        Err(err) => return Err(err),
    };
    let ours = |path: &Path| {
        path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name.starts_with(REPLACING_PREFIX)
                || name.starts_with(MOVING_PREFIX)
                || name.ends_with(COPY_SUFFIX)
        })
    };
    for entry in entries {
        let name = entry.name.to_string_lossy().into_owned();
        let path = records.join(&entry.name);
        let id = name.split('.').next().unwrap_or_default();
        if UNDER_WAY.lock().contains(id) {
            continue;
        }
        if name.ends_with(".json.tmp") {
            match gated_fs::remove_file(passes, &path) {
                Ok(()) => {}
                Err(err) if err.is_not_found() => {}
                Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
                Err(_) => {}
            }
            continue;
        }
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        if let Some(record) = read_record_gated(passes, &path)? {
            let missing = record_uncovered_targets(passes, &record);
            if !missing.is_empty() {
                for target in missing.iter() {
                    report.skipped_targets.insert(target);
                }
                continue;
            }
            let staged = Path::new(&record.staged);
            let original = Path::new(&record.original);
            let mut unfinished = !record.staged.is_empty() && gated_fs::exists(passes, staged)?;
            let source_gone =
                !record.source.is_empty() && !gated_fs::exists(passes, Path::new(&record.source))?;
            if unfinished && ours(staged) && same_file_gated(passes, &record.staged, &record.original)? {
                match gated_fs::remove_file(passes, staged) {
                    Ok(()) => {}
                    Err(err) if err.is_not_found() => {}
                    Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
                    Err(_) => {}
                }
                unfinished = false;
            } else if unfinished
                && ours(staged)
                && record.whole
                && gated_fs::is_file(passes, original)?
                && size_of_gated(passes, original)? == 0
                && (record.size == 0 || size_of_gated(passes, staged)? == record.size)
            {
                match gated_fs::rename(passes, staged, original)
                    .and_then(|_| flush_folder_of_gated(passes, original))
                {
                    Ok(()) => unfinished = false,
                    Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
                    Err(e) => {
                        warn!(
                            "Could not give {} its name {}: {e}",
                            record.staged, record.original
                        );
                        continue;
                    }
                }
            }
            if unfinished && ours(staged) && source_gone {
                if !name_the_only_copy_gated(passes, &path, &record, staged, original)? {
                    continue;
                }
                unfinished = false;
            } else if unfinished && ours(staged) {
                match gated_fs::remove_file(passes, staged) {
                    Ok(()) => {
                        info!(
                            "Removed an unfinished copy of {} that a stop left",
                            record.original
                        );
                    }
                    Err(err) if err.is_not_found() => {}
                    Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
                    Err(e) => {
                        warn!(
                            "Could not remove {}, a copy a stop left unfinished: {e}",
                            record.staged
                        );
                        continue;
                    }
                }
            }
            let backup = Path::new(&record.backup);
            let backup_exists =
                !record.backup.is_empty() && ours(backup) && gated_fs::exists(passes, backup)?;
            let empty_claim = backup_exists
                && record.size > 0
                && gated_fs::is_file(passes, original)?
                && size_of_gated(passes, original)? == 0;
            let renamed = !unfinished
                && !empty_claim
                && gated_fs::is_file(passes, original)?
                && (record.backup.is_empty() || backup_exists);
            if renamed && pool_move_cut_short_gated(passes, &record, original)? {
                if !take_back_copy_gated(passes, original)? {
                    continue;
                }
            } else if renamed && !remove_copied_source_gated(passes, staging, &record, original)? {
                continue;
            }
            if backup_exists {
                if !empty_claim && gated_fs::exists(passes, original)? {
                    if let Err(e) = flush_folder_of_gated(passes, original) {
                        if is_gate_or_lost_disk(&e) {
                            return Err(e);
                        }
                        warn!("Could not flush the folder of {}: {e}", record.original);
                        continue;
                    }
                    if let Err(e) = gated_fs::remove_file(passes, backup) {
                        if is_gate_or_lost_disk(&e) {
                            return Err(e);
                        }
                        warn!(
                            "Could not remove {}, the old copy of {}: {e}",
                            record.backup, record.original
                        );
                        continue;
                    }
                    info!(
                        "Removed the old copy of {} that a stop left beside it",
                        record.original
                    );
                } else {
                    if let Err(e) = gated_fs::rename(passes, backup, Path::new(&record.original)) {
                        if is_gate_or_lost_disk(&e) {
                            return Err(e);
                        }
                        warn!(
                            "Could not put {} back from {}: {e}",
                            record.original, record.backup
                        );
                        continue;
                    }
                    if let Err(e) = flush_folder_of_gated(passes, original) {
                        if is_gate_or_lost_disk(&e) {
                            return Err(e);
                        }
                        warn!("Could not flush the folder of {}: {e}", record.original);
                    }
                    info!(
                        "Put {} back: Octo stopped before its new copy moved in",
                        record.original
                    );
                }
            }
        }
        match gated_fs::remove_file(passes, &path) {
            Ok(()) => {}
            Err(err) if err.is_not_found() => {}
            Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
            Err(_) => {}
        }
    }
    Ok(report)
}

fn name_the_only_copy_gated(
    passes: &PassSet,
    path: &Path,
    record: &ReplaceRecord,
    staged: &Path,
    original: &Path,
) -> Result<bool, GatedFsError> {
    if !record.whole {
        report_kept_copy_gated(passes, path, record, "Octo stopped before it was flushed whole")?;
        return Ok(false);
    }
    let staged_size = size_of_gated(passes, staged)?;
    if record.size > 0 && staged_size != record.size {
        let why = format!(
            "it holds {staged_size} of the {} bytes its original had",
            record.size
        );
        report_kept_copy_gated(passes, path, record, &why)?;
        return Ok(false);
    }
    if gated_fs::exists(passes, original)? {
        report_kept_copy_gated(passes, path, record, &format!("{} is taken", record.original))?;
        return Ok(false);
    }
    match gated_fs::rename(passes, staged, original).and_then(|_| flush_folder_of_gated(passes, original)) {
        Ok(()) => {
            info!(
                "{} took its name: a stop left its copy whole and its source gone",
                record.original
            );
            Ok(true)
        }
        Err(err) if is_gate_or_lost_disk(&err) => Err(err),
        Err(e) => {
            warn!(
                "Could not give {} its name {}: {e}",
                record.staged, record.original
            );
            Ok(false)
        }
    }
}

fn report_kept_copy_gated(
    passes: &PassSet,
    path: &Path,
    record: &ReplaceRecord,
    why: &str,
) -> Result<(), GatedFsError> {
    if record.reported {
        return Ok(());
    }
    let name = Path::new(&record.original)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| record.original.clone());
    warn!(
        "Octo kept an unfinished copy of {name} at {}, meant for {}: its original is gone, so nothing was replaced ({why})",
        record.staged, record.original
    );
    #[cfg(test)]
    KEPT_REPORTS.with(|reports| reports.set(reports.get() + 1));
    let marked = ReplaceRecord {
        reported: true,
        ..record.clone()
    };
    if let Err(e) = write_record_gated(passes, path, &marked) {
        if is_gate_or_lost_disk(&e) {
            return Err(e);
        }
        warn!("Could not mark {} as said: {e}", path.display());
    }
    Ok(())
}

fn pool_move_cut_short_gated(
    passes: &PassSet,
    record: &ReplaceRecord,
    original: &Path,
) -> Result<bool, GatedFsError> {
    let source = Path::new(&record.source);
    if !(record.undo && !record.moved && !record.source.is_empty()) {
        return Ok(false);
    }
    if !gated_fs::is_file(passes, source)? {
        return Ok(false);
    }
    Ok(size_of_gated(passes, source)? == size_of_gated(passes, original)?)
}

fn take_back_copy_gated(passes: &PassSet, copy: &Path) -> Result<bool, GatedFsError> {
    if let Err(e) = remove_file_gated(passes, copy) {
        if is_gate_or_lost_disk(&e) {
            return Err(e);
        }
        warn!(
            "Could not take back {}, the copy of a move a stop cut short: {e}",
            copy.display()
        );
        return Ok(false);
    }
    if let Err(e) = flush_folder_of_gated(passes, copy) {
        if is_gate_or_lost_disk(&e) {
            return Err(e);
        }
        warn!("Could not flush the folder of {}: {e}", copy.display());
        return Ok(false);
    }
    info!(
        "Took back {}: Octo stopped before its move was done, so the song stays where it was",
        copy.display()
    );
    Ok(true)
}

fn remove_copied_source_gated(
    passes: &PassSet,
    staging: &Path,
    record: &ReplaceRecord,
    original: &Path,
) -> Result<bool, GatedFsError> {
    let source = record.source.as_str();
    let from = Path::new(source);
    let anywhere = record.moved && record.whole;
    if source.is_empty() || !(anywhere || from.starts_with(staging)) || !gated_fs::is_file(passes, from)? {
        return Ok(true);
    }
    if size_of_gated(passes, from)? != size_of_gated(passes, original)? {
        warn!(
            "{source} stays: {} does not hold as many bytes",
            original.display()
        );
        return Ok(true);
    }
    if let Err(e) = flush_folder_of_gated(passes, original) {
        if is_gate_or_lost_disk(&e) {
            return Err(e);
        }
        warn!("Could not flush the folder of {}: {e}", original.display());
        return Ok(false);
    }
    match remove_file_gated(passes, from) {
        Ok(()) => {
            info!(
                "Removed {source}: it was left after its copy took the name {}",
                original.display()
            );
            Ok(true)
        }
        Err(err) if err.is_not_found() => Ok(true),
        Err(err) if is_gate_or_lost_disk(&err) => Err(err),
        Err(e) => {
            warn!(
                "Could not remove {source}, already copied to {}: {e}",
                original.display()
            );
            Ok(false)
        }
    }
}

/// Moves the files written beside `from` (such as lyrics) to beside `to` through `gated_fs`,
/// using `committed` when both folders belong to the committed target. Best effort.
fn move_beside_post_commit(
    passes: &PassSet,
    committed: Option<&CommittedPass>,
    from: &str,
    to: &str,
) -> Vec<String> {
    let mut moved = Vec::new();
    let (from, to) = (Path::new(from), Path::new(to));
    let (Some(from_dir), Some(to_dir)) = (from.parent(), to.parent()) else {
        return moved;
    };
    let (Some(from_stem), Some(to_stem)) = (from.file_stem(), to.file_stem()) else {
        return moved;
    };
    let same_committed = committed.is_some()
        && matches_committed(passes, committed, from_dir)
        && matches_committed(passes, committed, to_dir);
    let entries = if same_committed {
        gated_fs::read_dir(committed.expect("checked"), from_dir)
    } else {
        gated_fs::read_dir(passes, from_dir)
    };
    let Ok(entries) = entries else {
        return moved;
    };
    for entry in entries {
        let path = from_dir.join(&entry.name);
        if path.file_stem() != Some(from_stem) {
            continue;
        }
        let Some(extension) = path.extension() else {
            continue;
        };
        let beside = to_dir.join(format!(
            "{}.{}",
            to_stem.to_string_lossy(),
            extension.to_string_lossy()
        ));
        let ok = if same_committed {
            move_unrecorded_with_access(committed.expect("checked"), &path, &beside).is_ok()
        } else {
            move_unrecorded_with_access(passes, &path, &beside).is_ok()
        };
        if ok {
            moved.push(beside.to_string_lossy().into_owned());
        }
    }
    moved
}

/// The folder of a path: everything before the last separator, `"/"` for a file in the root,
/// empty for a bare name, and `None` for the root itself or an empty path.
pub(super) fn get_directory_name(path: &str) -> Option<String> {
    if path.is_empty() || path == "/" {
        return None;
    }
    match path.rfind('/') {
        Some(0) => Some("/".to_string()),
        Some(at) => Some(path[..at].to_string()),
        None => Some(String::new()),
    }
}

/// The file name of a path: what follows the last `/`, or the whole path when it has none.
pub(super) fn get_file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The first file under `dir`, at any depth, whose name starts with `prefix`.
fn find_file(dir: &Path, prefix: &str) -> std::io::Result<Option<String>> {
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else if entry.file_name().to_string_lossy().starts_with(prefix) {
                return Ok(Some(entry.path().to_string_lossy().into_owned()));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
#[path = "placement_follow_tests.rs"]
mod follow_tests;

pub(crate) async fn prepare_pending_replace(
    own_library: &OwnLibraryService,
    old_abs: &str,
    new_abs: &str,
    pending_slot: &mut Option<PendingIngestReplace>,
) {
    let Some((old_ingest, old_rel)) = own_library.ingest_for_path(Path::new(old_abs)) else {
        return;
    };
    let Some((_, new_rel)) = own_library.ingest_for_path(Path::new(new_abs)) else {
        return;
    };
    if old_rel == new_rel {
        return;
    }
    if pending_slot
        .as_ref()
        .is_some_and(|existing| existing.target_rel == new_rel)
    {
        return;
    }
    abandon_pending_replace(pending_slot).await;
    match old_ingest.begin_replace(&old_rel, &new_rel).await {
        Ok(pending) => {
            *pending_slot = Some(PendingIngestReplace {
                ingest: old_ingest,
                target_rel: new_rel,
                pending,
            });
        }
        Err(err) => {
            warn!(
                "own library begin_replace failed for {} -> {}: {err}",
                old_rel.display(),
                new_rel.display()
            );
        }
    }
}

pub(crate) async fn commit_own_library_replace(
    own_library: &OwnLibraryService,
    old_abs: &str,
    new_abs: &str,
    before_stat: Option<FsStat>,
    pending_slot: &mut Option<PendingIngestReplace>,
) {
    if let Some(pending) = pending_slot.take() {
        if let Err(err) = pending.ingest.replaced_by(pending.pending).await {
            warn!(
                "own library replaced_by failed for {}: {err}",
                pending.target_rel.display()
            );
        }
        return;
    }
    let Some((new_ingest, new_rel)) = own_library.ingest_for_path(Path::new(new_abs)) else {
        return;
    };
    let same_path = own_library
        .ingest_for_path(Path::new(old_abs))
        .is_some_and(|(_, old_rel)| old_rel == new_rel);
    if same_path && let Some(before) = before_stat {
        if let Err(err) = new_ingest.replaced(&new_rel, before).await {
            warn!("own library replaced failed for {}: {err}", new_rel.display());
        }
    } else if let Err(err) = new_ingest.ingest(&new_rel).await {
        warn!("own library ingest failed for {}: {err}", new_rel.display());
    }
}

pub(crate) async fn abandon_pending_replace(pending_slot: &mut Option<PendingIngestReplace>) {
    if let Some(pending) = pending_slot.take()
        && let Err(err) = pending.ingest.abandon(pending.pending).await
    {
        warn!(
            "own library abandon failed for {}: {err}",
            pending.target_rel.display()
        );
    }
}

#[cfg(test)]
mod own_library_replace_tests {
    use std::path::PathBuf;

    use super::*;
    use crate::services::own_library::seam_types::FsKind;
    use crate::services::own_library::service::service_kit::{ServiceKit, Setup};
    use crate::services::own_library::test_kit::song;

    fn disk_fs_stat(path: &Path) -> FsStat {
        let meta = std::fs::metadata(path).expect("stat");
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i64);
        FsStat {
            kind: FsKind::File,
            size: meta.len(),
            mtime_ns: mtime,
            ctime_ns: mtime,
            birth_ns: None,
            dev: 0,
            ino: 0,
        }
    }

    async fn pending_move_count(kit: &ServiceKit) -> i64 {
        kit.store()
            .read(|conn| conn.query_row("SELECT COUNT(*) FROM pending_move", [], |row| row.get(0)))
            .await
            .expect("count pending_move")
    }

    #[tokio::test]
    async fn same_path_replace_commits_synchronously_and_preserves_song_id() {
        let dir = tempfile::tempdir().expect("music dir");
        let music_root = dir.path().to_path_buf();
        let track_rel = "Artist/Album/01 Song.flac";
        let track_abs = music_root.join(track_rel);
        std::fs::create_dir_all(track_abs.parent().unwrap()).expect("mkdir");
        std::fs::write(&track_abs, song("Song", "Album", "Artist", 1)).expect("write original");

        let kit = ServiceKit::start(Setup {
            music_root: Some(music_root.clone()),
            use_disk_fs: true,
            ..Setup::default()
        })
        .await;
        kit.apply().await;
        kit.wholes(1).await;

        let before_ids = kit.ids().await;
        assert_eq!(before_ids.len(), 1);
        let original_id = before_ids[0].0.clone();
        let before = disk_fs_stat(&track_abs);

        let replacement_body = format!("{};dur=245", song("Song", "Album", "Artist", 1));
        std::fs::write(&track_abs, &replacement_body).expect("overwrite");

        let mut pending = None;
        let abs_str = track_abs.to_string_lossy().into_owned();
        prepare_pending_replace(&kit.service, &abs_str, &abs_str, &mut pending).await;
        assert!(pending.is_none());
        commit_own_library_replace(&kit.service, &abs_str, &abs_str, Some(before), &mut pending).await;

        let after_ids = kit.ids().await;
        assert_eq!(after_ids, vec![(original_id, Some(track_rel.to_string()))]);
        kit.stop().await;
    }

    #[tokio::test]
    async fn cross_extension_replace_reuses_pending_across_stale_retries_and_preserves_song_id() {
        let dir = tempfile::tempdir().expect("music dir");
        let music_root = dir.path().to_path_buf();
        let old_rel = "Artist/Album/01 Song.mp3";
        let new_rel = "Artist/Album/01 Song.flac";
        let old_abs = music_root.join(old_rel);
        let new_abs = music_root.join(new_rel);
        std::fs::create_dir_all(old_abs.parent().unwrap()).expect("mkdir");
        std::fs::write(&old_abs, song("Song", "Album", "Artist", 1)).expect("write mp3");

        let kit = ServiceKit::start(Setup {
            music_root: Some(music_root.clone()),
            use_disk_fs: true,
            ..Setup::default()
        })
        .await;
        kit.apply().await;
        kit.wholes(1).await;

        let before_ids = kit.ids().await;
        assert_eq!(before_ids.len(), 1);
        let original_id = before_ids[0].0.clone();

        let old_str = old_abs.to_string_lossy().into_owned();
        let new_str = new_abs.to_string_lossy().into_owned();
        let mut pending = None;

        prepare_pending_replace(&kit.service, &old_str, &new_str, &mut pending).await;
        assert!(pending.is_some());
        assert_eq!(pending_move_count(&kit).await, 1);
        let first_pk = pending.as_ref().expect("pending").pending.intent().pk;

        prepare_pending_replace(&kit.service, &old_str, &new_str, &mut pending).await;
        assert_eq!(pending_move_count(&kit).await, 1);
        assert_eq!(pending.as_ref().expect("pending").pending.intent().pk, first_pk);

        std::fs::remove_file(&old_abs).expect("remove old");
        std::fs::write(&new_abs, song("Song", "Album", "Artist", 1)).expect("write flac");

        commit_own_library_replace(&kit.service, &old_str, &new_str, None, &mut pending).await;
        assert!(pending.is_none());
        assert_eq!(pending_move_count(&kit).await, 0);

        let after_ids = kit.ids().await;
        assert_eq!(after_ids, vec![(original_id, Some(new_rel.to_string()))]);
        kit.stop().await;
    }

    #[tokio::test]
    async fn terminal_failure_abandons_pending_replace_without_stale_row() {
        let dir = tempfile::tempdir().expect("music dir");
        let music_root: PathBuf = dir.path().to_path_buf();
        let old_abs = music_root.join("Artist/Album/02 Track.mp3");
        let new_abs = music_root.join("Artist/Album/02 Track.flac");
        std::fs::create_dir_all(old_abs.parent().unwrap()).expect("mkdir");
        std::fs::write(&old_abs, song("Track", "Album", "Artist", 2)).expect("write mp3");

        let kit = ServiceKit::start(Setup {
            music_root: Some(music_root.clone()),
            use_disk_fs: true,
            ..Setup::default()
        })
        .await;
        kit.apply().await;
        kit.wholes(1).await;

        let old_str = old_abs.to_string_lossy().into_owned();
        let new_str = new_abs.to_string_lossy().into_owned();
        let mut pending = None;

        prepare_pending_replace(&kit.service, &old_str, &new_str, &mut pending).await;
        assert!(pending.is_some());
        assert_eq!(pending_move_count(&kit).await, 1);

        abandon_pending_replace(&mut pending).await;
        assert!(pending.is_none());
        assert_eq!(pending_move_count(&kit).await, 0);
        kit.stop().await;
    }

    #[tokio::test]
    async fn personal_cross_extension_collision_stays_in_member_root_and_updates_secondary_ingest() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use octo_core::settings::AppSettings;
        use octo_media::tags::KeptIdentity;

        use crate::services::common::base_download_service::DownloadServices;
        use crate::services::common::recent_placements::RecentPlacements;

        let dir = tempfile::tempdir().expect("temp dir");
        let shared_root = dir.path().join("music");
        let member_root = dir.path().join("members").join("alex");
        let old_rel = "Artist/Album/01 Song.mp3";
        let old_abs = member_root.join("Artist").join("Album").join("01 Song.mp3");
        let collide_abs = member_root.join("Artist").join("Album").join("01 Song.flac");
        std::fs::create_dir_all(&shared_root).expect("shared root");
        std::fs::create_dir_all(old_abs.parent().unwrap()).expect("member album dir");
        std::fs::write(&old_abs, song("Song", "Album", "Artist", 1)).expect("write mp3");
        std::fs::write(&collide_abs, song("Other Song", "Album", "Artist", 2)).expect("write colliding flac");

        let kit = ServiceKit::start(Setup {
            music_root: Some(shared_root.clone()),
            use_disk_fs: true,
            ..Setup::default()
        })
        .await;
        kit.apply().await;
        kit.wholes(1).await;

        let member_root_str = member_root.to_string_lossy().into_owned();
        let member_root_bytes = member_root_str.as_bytes().to_vec();
        kit.store()
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                     VALUES (2, 2, x'', 'alex', ?1, 0)",
                    rusqlite::params![member_root_bytes],
                )?;
                Ok(())
            })
            .await
            .expect("insert secondary library");
        kit.service.sync_secondary_libraries().await;

        let (sec_ingest, old_lib_path) = kit
            .service
            .ingest_for_path(&old_abs)
            .expect("secondary ingest for original");
        sec_ingest.ingest(&old_lib_path).await.expect("ingest mp3");
        let (_, collide_lib_path) = kit
            .service
            .ingest_for_path(&collide_abs)
            .expect("secondary ingest for colliding flac");
        sec_ingest
            .ingest(&collide_lib_path)
            .await
            .expect("ingest colliding flac");

        let before_ids = kit.ids().await;
        let original_id = before_ids
            .iter()
            .find_map(|(id, path)| (path.as_deref() == Some(old_rel)).then(|| id.clone()))
            .expect("original id in secondary root");
        let collide_id = before_ids
            .iter()
            .find_map(|(id, path)| (path.as_deref() == Some("Artist/Album/01 Song.flac")).then(|| id.clone()))
            .expect("colliding id in secondary root");

        let placements = Arc::new(RecentPlacements::new(None));
        let mut settings = AppSettings::default();
        settings.family.members_path = dir.path().join("members").to_string_lossy().into_owned();
        let harness = super::super::test_support::build(
            &shared_root,
            settings,
            None,
            None,
            DownloadServices {
                recent_placements: Some(Arc::clone(&placements)),
                ..Default::default()
            },
        );

        let staged = shared_root
            .join(INCOMING_FOLDER_NAME)
            .join("staged-replacement.flac");
        std::fs::create_dir_all(staged.parent().unwrap()).expect("incoming dir");
        std::fs::write(&staged, song("Song", "Album", "Artist", 1)).expect("write staged");
        std::fs::remove_file(&old_abs).expect("simulate quarantined original");

        let after_commit_called = Arc::new(AtomicBool::new(false));
        let after_commit_flag = Arc::clone(&after_commit_called);
        let handoff = ReplacementHandoff::new(
            old_abs.to_string_lossy(),
            KeptIdentity {
                title: "Song".into(),
                album: Some("Album".into()),
                album_artist: vec!["Artist".into()],
                album_artists: vec!["Artist".into()],
                album_version: None,
                release_date: None,
                album_id: None,
                release_track_id: None,
                track: 1,
                track_count: 1,
                disc: 1,
                disc_count: 1,
                compilation: false,
            },
            Arc::new(|_| Box::pin(async { None })),
            None,
        )
        .with_own_library(Arc::clone(&kit.service))
        .with_edit_scope(EditScope::PersonalOnly {
            user: "alex".into(),
            library_id: 2,
            root: member_root_str.clone(),
        })
        .with_after_commit(Arc::new(move |_| {
            after_commit_flag.store(true, Ordering::SeqCst);
        }));
        handoff.mark_admitted();

        let domain_song = Song {
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            track: Some(1),
            ..Default::default()
        };
        let requested = RequestedIdentity::new("Artist", "Song", "Album", Some(1));
        let placed = harness
            .service
            .reveal_replacement(&domain_song, &requested, &staged.to_string_lossy(), &handoff)
            .await
            .expect("personal collision reveal succeeds inside member root");

        let expected_abs = member_root.join("Artist").join("Album").join("01 Song (1).flac");
        assert_eq!(placed.path, expected_abs.to_string_lossy());
        assert!(expected_abs.is_file());
        assert!(collide_abs.is_file());
        assert!(!is_inside(
            &get_full_path(&placed.path),
            &shared_root.to_string_lossy()
        ));
        assert!(is_inside(&get_full_path(&placed.path), &member_root_str));
        assert!(after_commit_called.load(Ordering::SeqCst));
        assert_eq!(pending_move_count(&kit).await, 0);

        let after_ids = kit.ids().await;
        assert!(
            after_ids.contains(&(original_id, Some("Artist/Album/01 Song (1).flac".to_string()))),
            "song id preserved in secondary root: {after_ids:?}"
        );
        assert!(
            after_ids.contains(&(collide_id, Some("Artist/Album/01 Song.flac".to_string()))),
            "colliding song untouched in secondary root: {after_ids:?}"
        );

        assert!(
            placements.of(&PlacedScope::Shared, "album", "artist").is_empty(),
            "personal replacement must never record PlacedScope::Shared"
        );
        let member_placed = placements.of(&PlacedScope::Members(vec!["alex".into()]), "album", "artist");
        assert_eq!(member_placed.len(), 1);
        assert_eq!(member_placed[0].path, placed.path);
        kit.stop().await;
    }
}
