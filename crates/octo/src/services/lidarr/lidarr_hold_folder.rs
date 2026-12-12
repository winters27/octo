//! The album's tracks Octo holds while a hearted song's file is proven.
//!
//! - **Held at once.** When a heart's or a play's gate is on a song of the album, every track of
//!   Octo's own import is moved, the moment the follow judges it Octo's, into the album's hold
//!   folder under the download path's incoming dot folder, which no library scan and no sweep
//!   reads. Its Lidarr track file record is deleted once the file is moved, and the track is saved
//!   on the pending entry, so a restart finds it.
//! - **The hearted song first.** Each hearted song's candidates are the held tracks whose core
//!   title is the song's, those Lidarr matched to the song's own recording first: Lidarr's match
//!   only orders them. Each is handed to the download pipeline as the song, with every person's
//!   own gate for it, until one passes: that one is the hearted song. A refused candidate comes
//!   back to the hold folder, a track of the album in its own right; one whose gate waits (for
//!   AcoustID) waits in the one hold path, and the heart holds with it.
//! - **The rest.** Once a hearted song passed, the album's other tracks (refused candidates
//!   included) go on to the pipeline as the album's own tracks, under ids of their own; on a pick
//!   another artist leads they are deleted instead. When the follow ends and no hearted song
//!   passed, every held track is deleted. Octo deletes held files itself, and the hold folder goes
//!   with its pending entry.
//! - **One file.** A copy kept as heard (or kept by the person) waits for the follow until it is
//!   over, playing from the hold path. Once the song's own Lidarr file passes the gate of anyone
//!   it was kept for, that proof is saved first; in the shared library the copy then gives way
//!   (the library holds one file of the song), and in the family pool it lands later only in the
//!   libraries of the members whose gate did not pass that file. A file refused for them is never
//!   kept as one of the album's other tracks.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use octo_core::common::SongIdentity;
use octo_core::common::dotnet;
use octo_core::fingerprint::heart_gate::HeartGate;
use octo_core::fingerprint::verification::core_title;
use octo_core::lidarr::LidarrImportedTrack;
use octo_core::lidarr::lidarr_heart_acquisition_service::candidate_order;
use octo_core::models::domain::Song;
use octo_core::settings::{DownloadSource, LidarrSettings};
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use std::collections::HashMap;

use super::{AlbumJob, GatedRemove, Inner, key_of, match_song, song_entry_key, translate_imported_path};
use crate::services::common::folder_token::{self, FileState, MarkerRead};
use crate::services::common::{AcquisitionHeld, AcquisitionPlace, GateLedger};
use crate::services::fingerprint::download_verification_service::LabelSource;
use crate::services::gate::{
    Exit, GateCancel, LoopOutcome, PassSet, RootFileError, TargetSet, UNROOTED, gated_fs, normalize_lexical,
};
use crate::services::lidarr::LidarrImport;
use crate::services::lidarr::lidarr_pending_albums::{HELD_FOR_LIDARR, HeldTrack, PendingAlbum, SongGate};
use crate::services::lidarr::lidarr_pick::delete_moved_record;
use crate::services::soulseek::SoulseekMetadataService;
use crate::services::soulseek::soulseek_download_service::INCOMING_FOLDER_NAME;

/// The folder under the incoming dot folder that holds each album's held tracks.
pub(crate) use crate::services::common::folder_token::LIDARR_HOLD_FOLDER_NAME as HOLD_FOLDER_NAME;

/// How one candidate of a hearted song came out of the pipeline.
enum Candidate {
    /// Its file passed the gate: it is the hearted song.
    Passed,
    /// It is not the hearted song; `back` when its file is back in the hold folder.
    Refused { back: bool },
    /// Its file waits in the one hold path for what its gate needs.
    Held(AcquisitionHeld),
}

/// An album's hold folder name: its foreign id, with nothing a path could misread.
fn folder_name(foreign_album_id: &str) -> String {
    foreign_album_id
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Removes empty parent directories of `start_dir` walking upward until `stop_at` (never removing
/// `stop_at` itself), through `passes`.
fn remove_empty_parents_gated(passes: &PassSet, start_dir: Option<&Path>, stop_at: &Path) {
    let Some(start) = start_dir else {
        return;
    };
    let stop = normalize_lexical(stop_at).path;
    let mut current = normalize_lexical(start).path;
    while current != stop && current.starts_with(&stop) {
        let Ok(entries) = gated_fs::read_dir(passes, &current) else {
            break;
        };
        if !entries.is_empty() || gated_fs::remove_dir(passes, &current).is_err() {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent.to_path_buf();
    }
}

impl Inner {
    /// Where the album's tracks are held.
    pub(super) fn hold_folder(&self, foreign_album_id: &str) -> PathBuf {
        Path::new(&self.music.octo_root())
            .join(INCOMING_FOLDER_NAME)
            .join(HOLD_FOLDER_NAME)
            .join(folder_name(foreign_album_id))
    }

    /// The download's own file as delivered, when Octo can read it: at the path Lidarr names, or
    /// under Lidarr's root folder as Octo sees it.
    pub(super) fn delivered(&self, dropped: &str, settings: &LidarrSettings) -> Option<String> {
        if Path::new(dropped).is_file() {
            return Some(dropped.to_string());
        }
        translate_imported_path(
            dropped,
            settings.root_folder_path.as_deref(),
            &self.music.octo_root(),
        )
        .ok()
        .filter(|path| Path::new(path).is_file())
    }

    /// Where a file of Octo's import has its own labels: the download as delivered when Octo can
    /// still read it, else the file itself only when Lidarr writes no tags (read once per follow),
    /// else nowhere. Lidarr's own matching is never a label.
    pub(super) async fn labels(&self, foreign_album_id: &str, dropped: Option<String>) -> LabelSource {
        if let Some(dropped) = dropped.filter(|path| Path::new(path).is_file()) {
            return LabelSource::Delivered(PathBuf::from(dropped));
        }
        let known = self
            .pending
            .get(foreign_album_id)
            .and_then(|entry| entry.writes_audio_tags);
        let writes = match known {
            Some(writes) => writes,
            None => match self.client.writes_audio_tags().await {
                Ok(writes) => {
                    self.pending
                        .update(foreign_album_id, |entry| entry.writes_audio_tags = Some(writes));
                    writes
                }
                Err(e) => {
                    warn!("Could not read whether Lidarr writes tags: {e}; its files' own tags are not read");
                    true
                }
            },
        };
        if writes {
            LabelSource::None
        } else {
            LabelSource::TheFile
        }
    }

    /// Moves one file of Octo's import into the album's hold folder at once, saves it on the
    /// entry, and deletes its Lidarr record. False when it could not be moved.
    pub(super) async fn hold_track(
        &self,
        foreign_album_id: &str,
        track: &LidarrImportedTrack,
        album_id: i32,
        imported_path: &str,
        dropped: Option<String>,
    ) -> bool {
        let folder = self.hold_folder(foreign_album_id);
        let name = Path::new(imported_path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{}.audio", track.track_file_id));
        // A fresh id in front, so no other folder can hold the same path by chance.
        let held_path = folder.join(folder_token::unique_name(&name));
        let octo_root = self.music.octo_root();
        if let Err(e) = self
            .move_new_into_hold_gated(
                Path::new(imported_path),
                &folder,
                &held_path,
                Path::new(&octo_root),
            )
            .await
        {
            warn!("Could not hold {imported_path} back for its album: {e}");
            return false;
        }
        let held = HeldTrack {
            track_file_id: track.track_file_id,
            track_id: track.id,
            album_id,
            title: track.title.clone(),
            artist: track.artist.clone(),
            number: track.track_number,
            seconds: track.duration_seconds,
            quality: track.quality.clone(),
            recording: track.foreign_recording_id.clone(),
            path: held_path.to_string_lossy().into_owned(),
            dropped,
            refused_for: Vec::new(),
            token: self.pending.stamp(&held_path.to_string_lossy()).await,
        };
        info!(
            "Holding '{}' of {foreign_album_id} in its hold folder until a hearted song passes: {}",
            track.title, held.path
        );
        self.pending.update(foreign_album_id, |entry| {
            if !entry
                .held_tracks
                .iter()
                .any(|known| known.track_file_id == held.track_file_id)
            {
                entry.held_tracks.push(held);
            }
        });
        delete_moved_record(
            &self.client,
            Some(self.pending.as_ref()),
            foreign_album_id,
            track.track_file_id,
            imported_path,
        )
        .await;
        true
    }

    /// Settles the album's hold folder as far as it can now: each hearted song's next candidate is
    /// judged, one at a time, until a song passes or has none left; once one passed, the album's
    /// other tracks go on (or go, on a pick another artist leads). `last`: nothing more comes, so a
    /// candidate waits for nothing, and with no song passed every held track is deleted and the
    /// hold folder goes.
    pub(super) async fn settle(self: Arc<Self>, job: Arc<AlbumJob>, foreign_album_id: String, last: bool) {
        let _ = self.settle_told(&job, &foreign_album_id, last).await;
    }

    /// [`Self::settle`], answering true when a held track of the album cannot be told now (its
    /// folder is not there, or not the folder it was filed in): nothing of such a track is judged,
    /// handed on, deleted or taken off the entry, and the hold folder stays. Not `last`: the album
    /// is parked and settled again once its held tracks can be told. `last`: the follow's end
    /// parks it once its job has ended.
    pub(super) async fn settle_told(
        self: &Arc<Self>,
        job: &Arc<AlbumJob>,
        foreign_album_id: &str,
        last: bool,
    ) -> bool {
        if !self.settings.current().subsonic.outside_music.saves_outside() {
            if !last {
                self.park_album(foreign_album_id);
            }
            return true;
        }
        let _turn = job.settling.lock().await;
        while let Some(entry) = self.pending.get(foreign_album_id) {
            let Some((song, gates, track)) =
                next_candidate(job, &entry.gates, &entry.held_tracks, &entry.passed)
            else {
                break;
            };
            if self.pending.tell_track(foreign_album_id, &track).await == FileState::CannotTell {
                if !last {
                    self.park_album(foreign_album_id);
                }
                return true;
            }
            self.judge_candidate(job, foreign_album_id, &song, &gates, &track)
                .await;
        }
        let Some(entry) = self.pending.get(foreign_album_id) else {
            self.drop_hold_folder(foreign_album_id).await;
            return false;
        };
        let waits = if !entry.passed.is_empty() {
            self.release_held(job, foreign_album_id, last).await
        } else if last {
            let told = self.pending.tell_tracks(foreign_album_id).await;
            self.delete_held(foreign_album_id, "no hearted song of the album passed", &told)
                .await
        } else {
            false
        };
        if waits {
            if !last {
                self.park_album(foreign_album_id);
            }
            return true;
        }
        if last {
            self.drop_hold_folder(foreign_album_id).await;
        }
        false
    }

    /// Hands one candidate to the pipeline as the hearted song, with its gates, and saves what came
    /// of it.
    async fn judge_candidate(
        self: &Arc<Self>,
        job: &Arc<AlbumJob>,
        foreign_album_id: &str,
        song_key: &str,
        gates: &[SongGate],
        track: &HeldTrack,
    ) {
        let Some(first) = gates.first() else {
            return;
        };
        let (provider, id) = song_key.split_once(':').unwrap_or(("", song_key));
        let song = Song {
            title: first.title.clone(),
            artist: first.artist.clone(),
            album: job.album.title.clone(),
            external_provider: Some(provider.to_string()),
            external_id: Some(id.to_string()),
            ..Default::default()
        };
        let labels = self.labels(foreign_album_id, track.dropped.clone()).await;
        let ledger = GateLedger::default();
        // A saved heart's gate that heard nothing is built again before the file is judged.
        let heart_gates: Vec<HeartGate> = match &self.gates {
            Some(builder) => {
                crate::services::lidarr::lidarr_pending_albums::rebuilt_gates(
                    &self.pending,
                    builder.as_ref(),
                    foreign_album_id,
                    gates,
                )
                .await
            }
            None => gates.iter().map(|gate| gate.gate.clone()).collect(),
        };
        info!(
            "Lidarr's '{}' may be {song_key}; judging it by the gate of {}",
            track.title,
            heart_gates
                .iter()
                .map(|gate| gate.user.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let file_id = track.track_file_id;
        match self
            .hand_candidate(job, &song, track, heart_gates, labels, ledger.clone())
            .await
        {
            Candidate::Passed => {
                let users: Vec<String> = gates
                    .iter()
                    .map(|gate| gate.gate.user.clone())
                    .filter(|user| ledger.is_empty() || ledger.accepted(user))
                    .collect();
                info!(
                    "Lidarr's '{}' is {song_key}, proven for {}",
                    track.title,
                    users.join(", ")
                );
                job.accepted
                    .lock()
                    .entry(song_key.to_string())
                    .or_default()
                    .extend(users.iter().cloned());
                let key = song_key.to_string();
                self.pending.update(foreign_album_id, |entry| {
                    if !entry.passed.contains(&key) {
                        entry.passed.push(key);
                    }
                    entry.held_tracks.retain(|held| held.track_file_id != file_id);
                });
                job.add_landed(Some(&song), Some(&track.imported()), &job.view());
                self.drop_kept_copies(foreign_album_id, song_key, &users).await;
            }
            Candidate::Refused { back } => {
                let key = song_key.to_string();
                self.pending.update(foreign_album_id, |entry| {
                    if back {
                        for held in entry
                            .held_tracks
                            .iter_mut()
                            .filter(|held| held.track_file_id == file_id)
                        {
                            if !held.refused_for.contains(&key) {
                                held.refused_for.push(key.clone());
                            }
                        }
                    } else {
                        entry.held_tracks.retain(|held| held.track_file_id != file_id);
                    }
                });
            }
            Candidate::Held(held) => {
                self.pending.update(foreign_album_id, |entry| {
                    entry.held_tracks.retain(|known| known.track_file_id != file_id);
                });
                if job.waits_for(&key_of(&song)) {
                    job.hold(&key_of(&song), held);
                } else {
                    // Nobody waits on it any more, so nothing can hold for it: a late import that
                    // cannot be gated now is deleted.
                    for file in &held.files {
                        let _ = self.remove_gated_file(Path::new(file)).await;
                    }
                    info!(
                        "Lidarr's late '{}' could not be judged now and nobody waits on it; deleted",
                        track.title
                    );
                }
            }
        }
    }

    /// One candidate through the download pipeline as the hearted song: offered from the hold
    /// folder with its labels, judged by `gates`, and given back to the hold folder when refused.
    async fn hand_candidate(
        &self,
        job: &AlbumJob,
        song: &Song,
        track: &HeldTrack,
        gates: Vec<HeartGate>,
        labels: LabelSource,
        ledger: GateLedger,
    ) -> Candidate {
        let Some(downloads) = self.downloads.clone() else {
            warn!(
                "Lidarr brought '{}', but there is no download pipeline to judge it",
                track.title
            );
            return Candidate::Refused {
                back: self.held_back(job, track).await,
            };
        };
        let provider = SoulseekMetadataService::PROVIDER_NAME;
        let own = song
            .external_provider
            .as_deref()
            .is_some_and(|p| dotnet::eq_ignore_case(p, provider));
        let id = match song.external_id.as_deref().filter(|id| own && !id.is_empty()) {
            Some(id) => id.to_string(),
            None => match &self.ids {
                Some(ids) => {
                    let id = ids.register(SoulseekRouting {
                        kind: RoutingKind::Song,
                        artist: Some(song.artist.clone()),
                        title: Some(song.title.clone()),
                        album: Some(job.album.title.clone()),
                        duration: track.seconds,
                        track: track.number,
                        ..Default::default()
                    });
                    ids.remember_catalog(
                        &id,
                        track.seconds,
                        octo_core::soulseek::catalog_length::CatalogSource::Lidarr,
                    );
                    id
                }
                None => {
                    return Candidate::Refused {
                        back: self.held_back(job, track).await,
                    };
                }
            },
        };
        let origin = gates.first().map(|gate| gate.origin);
        self.imports.offer_import(
            &id,
            LidarrImport {
                path: track.path.clone(),
                quiet: job.album_heart(),
                labels,
                refused_to: Some(track.path.clone()),
                filed: None,
            },
        );
        let result = downloads
            .execute_acquisition_to(
                provider,
                &id,
                false,
                true,
                Some(DownloadSource::Lidarr),
                &CancellationToken::new(),
                job.asked_by(),
                false,
                None,
                AcquisitionPlace {
                    origin,
                    gates,
                    ledger,
                    ..Default::default()
                },
            )
            .await;
        let untouched = self.imports.withdraw(&id);
        match result {
            Ok(path) => {
                if untouched {
                    // The library already had the song for these people: this copy is not wanted.
                    let _ = self.remove_gated_file(Path::new(&track.path)).await;
                    info!(
                        "{} already had a copy for its gates ({path}); Lidarr's is deleted",
                        song.title
                    );
                }
                Candidate::Passed
            }
            Err(e) => {
                if let Some(held) = e.downcast_ref::<AcquisitionHeld>() {
                    return Candidate::Held(held.clone());
                }
                info!("Lidarr's '{}' is not {}: {e}", track.title, song.title);
                job.missed.lock().insert(key_of(song), e.to_string());
                Candidate::Refused {
                    back: self.held_back(job, track).await,
                }
            }
        }
    }

    /// Whether a refused candidate's file is back in the hold folder: anything but gone, so a
    /// track that cannot be told now stays listed and waits.
    async fn held_back(&self, job: &AlbumJob, track: &HeldTrack) -> bool {
        self.pending
            .tell_track(&job.candidate.foreign_album_id, track)
            .await
            != FileState::Gone
    }

    /// Once a hearted song passed: every held track no undecided hearted song may still be goes on
    /// to the pipeline as one of the album's own tracks, or is deleted on a pick another artist
    /// leads. `last`: none waits any more. A track that cannot be told now stays listed; true when
    /// any does.
    async fn release_held(self: &Arc<Self>, job: &Arc<AlbumJob>, foreign_album_id: &str, last: bool) -> bool {
        let Some(entry) = self.pending.get(foreign_album_id) else {
            return false;
        };
        let told = self.pending.tell_tracks(foreign_album_id).await;
        let mut waits = false;
        let hearted: Vec<&SongGate> = entry.gates.iter().filter(|gate| gate.personal()).collect();
        let led_by_another = entry.various_artists
            || (!hearted.is_empty()
                && !hearted
                    .iter()
                    .any(|gate| SongIdentity::artists_agree(&job.candidate.artist, &gate.artist)));
        let undecided: Vec<(&str, String)> = hearted
            .iter()
            .filter(|gate| !entry.passed.contains(&gate.song) && !job.held.lock().contains_key(&gate.song))
            .map(|gate| (gate.song.as_str(), core_title(&gate.title)))
            .collect();
        for track in &entry.held_tracks {
            let core = core_title(&track.title);
            let may_be_undecided = undecided.iter().any(|(song, title)| {
                *title == core && !track.refused_for.iter().any(|refused| refused == song)
            });
            if may_be_undecided && !last {
                continue;
            }
            let file_id = track.track_file_id;
            match told.get(&file_id).copied().unwrap_or(FileState::CannotTell) {
                FileState::CannotTell => {
                    waits = true;
                    continue;
                }
                FileState::Gone => {
                    self.pending.update(foreign_album_id, |entry| {
                        entry.held_tracks.retain(|held| held.track_file_id != file_id);
                    });
                    info!(
                        "The held '{}' of {foreign_album_id} is gone from its hold folder",
                        track.title
                    );
                    continue;
                }
                FileState::Present => {}
            }
            self.pending.update(foreign_album_id, |entry| {
                entry.held_tracks.retain(|held| held.track_file_id != file_id);
            });
            // A song whose file is a person's kept copy takes Lidarr's file only by that person's
            // gate, never as one of the album's other tracks: the library holds one file of it.
            let kept_song = match_song(&job.view(), &track.imported(), job.match_by_number())
                .and_then(song_entry_key)
                .is_some_and(|song| self.pending.kept_copy_for(&song));
            if kept_song {
                let _ = self.remove_gated_file(Path::new(&track.path)).await;
                info!(
                    "'{}' of {foreign_album_id} is not kept: a kept copy is that song's file",
                    track.title
                );
                continue;
            }
            if led_by_another {
                let _ = self.remove_gated_file(Path::new(&track.path)).await;
                info!(
                    "'{}' of {foreign_album_id}, a pick another artist leads, is not kept",
                    track.title
                );
                continue;
            }
            let labels = self.labels(foreign_album_id, track.dropped.clone()).await;
            if let Some(handoff) = self
                .take_import(job, &track.imported(), track.path.clone(), labels, false)
                .await
            {
                let _ = handoff.await;
            }
        }
        waits
    }

    /// Moves `from` into `folder` at `to` without overwriting an existing file and trims empty
    /// parent directories under `stop_at`, routing through `gated_fs` when any endpoint lies under
    /// a gated root (or `gate::unrooted` when outside every gated root).
    async fn move_new_into_hold_gated(
        &self,
        from: &Path,
        folder: &Path,
        to: &Path,
        stop_at: &Path,
    ) -> Result<(), String> {
        let mut targets = TargetSet::empty();
        let mut unrooted_guards = Vec::new();
        for p in [from, folder, to] {
            if let Some(target) = self.gate_parts.gate.root_of(p) {
                targets.insert(target);
            } else {
                unrooted_guards.push(UNROOTED.allow(p));
            }
        }
        if !targets.is_empty() {
            let from_p = from.to_path_buf();
            let folder_p = folder.to_path_buf();
            let to_p = to.to_path_buf();
            let stop_p = stop_at.to_path_buf();
            let gate = Arc::clone(&self.gate_parts.gate);
            let res = self
                .gate_parts
                .gate
                .run_root(|mut unlocked| async move {
                    match gate
                        .outer_loop(
                            &mut unlocked,
                            targets,
                            &GateCancel::none(),
                            &mut (),
                            |_locks, passes, ()| {
                                let from_p = from_p.clone();
                                let folder_p = folder_p.clone();
                                let to_p = to_p.clone();
                                let stop_p = stop_p.clone();
                                Box::pin(async move {
                                    gated_fs::create_dir_all(passes, &folder_p).map_err(Exit::from)?;
                                    if gated_fs::exists(passes, &to_p).map_err(Exit::from)? {
                                        return Err(Exit::Judge(anyhow::anyhow!(
                                            "hold destination already exists: {}",
                                            to_p.display()
                                        )));
                                    }
                                    match gated_fs::rename(passes, &from_p, &to_p) {
                                        Ok(_) => {}
                                        Err(err)
                                            if err.is_stale()
                                                || err.is_needs_gate()
                                                || err
                                                    .as_root_file()
                                                    .is_some_and(RootFileError::is_lost_disk) =>
                                        {
                                            return Err(Exit::from(err));
                                        }
                                        Err(_) => {
                                            gated_fs::copy(passes, &from_p, &to_p).map_err(Exit::from)?;
                                            gated_fs::remove_file(passes, &from_p).map_err(Exit::from)?;
                                        }
                                    }
                                    remove_empty_parents_gated(passes, from_p.parent(), &stop_p);
                                    Ok(())
                                })
                            },
                        )
                        .await
                    {
                        LoopOutcome::Done(()) => Ok(()),
                        LoopOutcome::JudgedError(err) => Err(err.to_string()),
                        LoopOutcome::GateClosed(wait) => Err(wait.line),
                        LoopOutcome::GateCancelled | LoopOutcome::TakenBack => Err("canceled".into()),
                    }
                })
                .await;
            drop(unrooted_guards);
            return res;
        }
        let folder_p = folder.to_path_buf();
        let from_p = from.to_path_buf();
        let to_p = to.to_path_buf();
        let stop_p = stop_at.to_path_buf();
        let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
            gated_fs::unrooted_create_dir_all(&folder_p).map_err(|err| err.to_string())?;
            if to_p.exists() {
                return Err("hold destination already exists".into());
            }
            if gated_fs::unrooted_rename(&from_p, &to_p).is_err() {
                gated_fs::unrooted_copy(&from_p, &to_p).map_err(|err| err.to_string())?;
                gated_fs::unrooted_remove_file(&from_p).map_err(|err| err.to_string())?;
            }
            if let Some(parent) = from_p.parent() {
                let stop = normalize_lexical(&stop_p).path;
                let mut cur = normalize_lexical(parent).path;
                while cur != stop && cur.starts_with(&stop) {
                    let empty = std::fs::read_dir(&cur)
                        .ok()
                        .is_some_and(|mut it| it.next().is_none());
                    if !empty {
                        break;
                    }
                    let _allow_cur = UNROOTED.allow(&cur);
                    if gated_fs::unrooted_sync(&cur, |p| std::fs::remove_dir(p)).is_err() {
                        break;
                    }
                    let Some(next) = cur.parent() else {
                        break;
                    };
                    cur = next.to_path_buf();
                }
            }
            Ok(())
        })
        .await
        .map_err(|err| err.to_string())
        .and_then(|inner| inner);
        drop(unrooted_guards);
        res
    }

    /// Deletes every track the album's hold folder still holds that `told` (by track file id) says
    /// is there, and takes those and the gone ones off the entry: Octo deletes each file itself. A
    /// track that cannot be told, or was not looked at, or whose root's gate is closed stays
    /// listed; true when any does.
    pub(super) async fn delete_held(
        &self,
        foreign_album_id: &str,
        why: &str,
        told: &HashMap<i32, FileState>,
    ) -> bool {
        let Some(entry) = self.pending.get(foreign_album_id) else {
            return false;
        };
        let mut kept: Vec<i32> = Vec::new();
        for track in &entry.held_tracks {
            match told
                .get(&track.track_file_id)
                .copied()
                .unwrap_or(FileState::CannotTell)
            {
                FileState::Present => match self.remove_gated_file(Path::new(&track.path)).await {
                    GatedRemove::Gone => {
                        info!("Deleted the held '{}' of {foreign_album_id}: {why}", track.title)
                    }
                    GatedRemove::StillPresent(e) => {
                        warn!("Could not delete the held {}: {e}", track.path);
                    }
                    GatedRemove::GateClosed(line) => {
                        warn!(
                            "Could not delete the held {} while its folder is closed: {line}",
                            track.path
                        );
                        kept.push(track.track_file_id);
                    }
                },
                FileState::Gone => {}
                FileState::CannotTell => kept.push(track.track_file_id),
            }
        }
        self.pending.update(foreign_album_id, |entry| {
            entry
                .held_tracks
                .retain(|held| kept.contains(&held.track_file_id));
        });
        !kept.is_empty()
    }

    /// The album's hold folder goes once it is empty, and the folder of hold folders with its last.
    async fn drop_hold_folder(&self, foreign_album_id: &str) {
        let folder = self.hold_folder(foreign_album_id);
        let parent = folder.parent().map(Path::to_path_buf);
        if let Some(target) = self.gate_parts.gate.root_of(&folder) {
            let gate = Arc::clone(&self.gate_parts.gate);
            let _ = self
                .gate_parts
                .gate
                .run_root(|mut unlocked| async move {
                    let _ = gate
                        .outer_loop(
                            &mut unlocked,
                            TargetSet::single(target),
                            &GateCancel::none(),
                            &mut (),
                            |_locks, passes, ()| {
                                let folder = folder.clone();
                                let parent = parent.clone();
                                Box::pin(async move {
                                    if gated_fs::remove_dir(passes, &folder).is_ok()
                                        && let Some(parent) = &parent
                                    {
                                        let _ = gated_fs::remove_dir(passes, parent);
                                    }
                                    Ok(())
                                })
                            },
                        )
                        .await;
                })
                .await;
            return;
        }
        let _allow_folder = UNROOTED.allow(&folder);
        let _allow_parent = parent.as_ref().map(|p| UNROOTED.allow(p));
        if gated_fs::unrooted(&folder, |dir| std::fs::remove_dir(dir))
            .await
            .is_ok()
            && let Some(parent) = parent
        {
            let _ = gated_fs::unrooted(&parent, |p| std::fs::remove_dir(p)).await;
        }
    }

    /// After a restart: a hold folder no pending entry names is left from a pick that is over, so
    /// it goes with what it holds.
    /// Only under a marker whose token the store's own held tracks carry: a folder Octo cannot
    /// tell is the one its tracks were filed in (not mounted yet, a bare mount point, an empty
    /// store) keeps everything.
    pub(super) async fn sweep_hold_folders(&self) {
        let root = Path::new(&self.music.octo_root())
            .join(INCOMING_FOLDER_NAME)
            .join(HOLD_FOLDER_NAME);
        let folder_proof = Arc::clone(self.pending.folder());
        let owner = self.pending.folder_owner();
        let root_for_marker = root.clone();
        let marker_ok = tokio::task::spawn_blocking(move || match folder_proof.marker_of(&root_for_marker) {
            MarkerRead::Token(token) if folder_token::owner_knows(owner, &root_for_marker, &token) => {
                Ok(true)
            }
            MarkerRead::Unknown => Ok(false),
            _ => Err(()),
        })
        .await
        .unwrap_or(Ok(false));
        match marker_ok {
            Ok(true) => {}
            Ok(false) => return,
            Err(()) => {
                info!(
                    "Kept the Lidarr hold folders under {}: Octo cannot tell yet that it is the folder their held tracks were filed in",
                    root.display()
                );
                return;
            }
        }
        let listed: Vec<String> = self
            .pending
            .entries()
            .iter()
            .map(|entry| folder_name(&entry.foreign_album_id))
            .collect();
        if let Some(target) = self.gate_parts.gate.root_of(&root) {
            let gate = Arc::clone(&self.gate_parts.gate);
            let _ = self
                .gate_parts
                .gate
                .run_root(|mut unlocked| async move {
                    let _ = gate
                        .outer_loop(
                            &mut unlocked,
                            TargetSet::single(target),
                            &GateCancel::none(),
                            &mut (),
                            |_locks, passes, ()| {
                                let root = root.clone();
                                let listed = listed.clone();
                                Box::pin(async move {
                                    let entries = match gated_fs::read_dir(passes, &root) {
                                        Ok(entries) => entries,
                                        Err(err) if err.is_stale() || err.is_needs_gate() => {
                                            return Err(Exit::from(err));
                                        }
                                        Err(_) => return Ok(()),
                                    };
                                    for entry in entries {
                                        let name = entry.name.to_string_lossy().into_owned();
                                        let path = root.join(&entry.name);
                                        let is_dir = match gated_fs::is_dir(passes, &path) {
                                            Ok(v) => v,
                                            Err(err) if err.is_stale() || err.is_needs_gate() => {
                                                return Err(Exit::from(err));
                                            }
                                            Err(_) => false,
                                        };
                                        if is_dir && !listed.contains(&name) {
                                            match gated_fs::remove_dir_all(passes, &path) {
                                                Ok(()) => info!(
                                                    "Removed the hold folder of a Lidarr pick that is over: {name}"
                                                ),
                                                Err(err)
                                                    if err.is_stale()
                                                        || err.is_needs_gate()
                                                        || err
                                                            .as_root_file()
                                                            .is_some_and(RootFileError::is_lost_disk) =>
                                                {
                                                    return Err(Exit::from(err));
                                                }
                                                Err(e) => warn!(
                                                    "Could not remove the hold folder {}: {e}",
                                                    path.display()
                                                ),
                                            }
                                        }
                                    }
                                    let _ = gated_fs::remove_dir(passes, &root);
                                    Ok(())
                                })
                            },
                        )
                        .await;
                })
                .await;
            return;
        }
        let _allow = UNROOTED.allow(&root);
        let _ = gated_fs::unrooted(&root, move |root_p| {
            let Ok(folders) = std::fs::read_dir(root_p) else {
                return Ok(());
            };
            for folder in folders.flatten() {
                let name = folder.file_name().to_string_lossy().into_owned();
                if folder.path().is_dir() && !listed.contains(&name) {
                    match std::fs::remove_dir_all(root_p.join(folder.file_name())) {
                        Ok(()) => info!("Removed the hold folder of a Lidarr pick that is over: {name}"),
                        Err(e) => warn!(
                            "Could not remove the hold folder {}: {e}",
                            folder.path().display()
                        ),
                    }
                }
            }
            let _ = std::fs::remove_dir(root_p);
            Ok(())
        })
        .await;
    }

    /// Parks the album until every held track of it can be told: it is settled again then.
    pub(super) fn park_album(self: &Arc<Self>, foreign_album_id: &str) {
        let files: Vec<(String, Option<String>)> = self
            .pending
            .read(foreign_album_id, |entry| {
                entry
                    .held_tracks
                    .iter()
                    .map(|track| (track.path.clone(), track.token.clone()))
                    .collect()
            })
            .unwrap_or_default();
        if self.settings.current().subsonic.outside_music.saves_outside() {
            warn!(
                "The held tracks of Lidarr's album {foreign_album_id} cannot be told while their folder is not there; the album waits for it to come back"
            );
        } else {
            info!(
                "Lidarr's album {foreign_album_id} waits with its held tracks until this server saves songs found online again"
            );
        }
        let (me, key) = (Arc::downgrade(self), foreign_album_id.to_string());
        self.pending.folder().park(
            &format!(
                "lidarr-album:{}",
                dotnet::ordinal_ignore_case_key(foreign_album_id)
            ),
            files,
            Arc::new(move || {
                me.upgrade().is_none_or(|me| {
                    me.settings.current().subsonic.outside_music.saves_outside() && me.wake_held(&key)
                })
            }),
        );
    }

    /// Wakes a parked album: settled again by its running follow's job, or, with no follow
    /// running, its follow started again as a restart starts it, and settled. False (looked at
    /// again on the next round) while a follow that ended is still winding up.
    fn wake_held(self: &Arc<Self>, foreign_album_id: &str) -> bool {
        let running = self
            .jobs
            .lock()
            .get(&dotnet::ordinal_ignore_case_key(foreign_album_id))
            .filter(|job| !*job.ended.lock())
            .cloned();
        if let Some(job) = running {
            tokio::spawn(self.clone().settle(job, foreign_album_id.to_string(), false));
            return true;
        }
        if self.pending.is_running(foreign_album_id) {
            return false;
        }
        let Some(entry) = self.pending.get(foreign_album_id).filter(PendingAlbum::searched) else {
            return true;
        };
        let job = self.resume_job(&entry);
        tokio::spawn(self.clone().settle(job, entry.foreign_album_id.clone(), false));
        true
    }

    /// The song's Lidarr file, imported for the follow `foreign_album_id`, passed the gates of
    /// `users`. That proof is saved on the follow and on each kept copy of the song (kept as heard,
    /// or kept by its person) held for one of them, before anything is dropped, so a copy that
    /// cannot give way now never lands beside that file once the follow is over. In the shared
    /// library each such copy then gives way at once (the library holds one file of the song); in
    /// the family pool only one kept for none but them does, and the rest land later in the
    /// libraries of the members still waiting on them.
    async fn drop_kept_copies(&self, foreign_album_id: &str, song_key: &str, users: &[String]) {
        let copies = self.pending.proven(foreign_album_id, song_key, users).await;
        let Some(downloads) = &self.downloads else {
            return;
        };
        for held in copies {
            if held.proven_for.is_empty() {
                continue;
            }
            if downloads.drop_held(&held, &held.proven_for).await {
                self.pending.unhold(&held.held_path);
                if let Some(tracker) = &self.tracker
                    && let Some((provider, id)) = song_key.split_once(':')
                {
                    let waiting = self.pending.kept_copies_waiting(song_key);
                    if waiting.is_empty() {
                        tracker.end_aside(provider, id, None);
                    } else {
                        let still: Vec<String> = waiting
                            .iter()
                            .flat_map(|copy| copy.users.iter().cloned())
                            .collect();
                        tracker.wait_aside(provider, id, &still, HELD_FOR_LIDARR);
                    }
                }
                info!(
                    "The kept copy of {song_key} gives way to its proven Lidarr file: {}",
                    held.held_path
                );
            }
        }
    }
}

/// The next candidate to judge, with its song and that song's gates: of the hearted songs with a
/// heart's or a play's gate that did not pass and whose file is not held, the first held track
/// in candidate order that the song's gates have not refused.
fn next_candidate(
    job: &AlbumJob,
    gates: &[SongGate],
    held_tracks: &[HeldTrack],
    passed: &[String],
) -> Option<(String, Vec<SongGate>, HeldTrack)> {
    let mut songs: Vec<(String, Vec<SongGate>)> = Vec::new();
    for gate in gates.iter().filter(|gate| gate.personal()) {
        match songs.iter_mut().find(|(song, _)| *song == gate.song) {
            Some((_, known)) => known.push(gate.clone()),
            None => songs.push((gate.song.clone(), vec![gate.clone()])),
        }
    }
    for (song, gates) in songs {
        if passed.contains(&song) || job.held.lock().contains_key(&song) {
            continue;
        }
        let tries: Vec<&HeldTrack> = held_tracks
            .iter()
            .filter(|track| !track.refused_for.contains(&song))
            .collect();
        let recordings: Vec<String> = gates
            .iter()
            .filter_map(|gate| gate.gate.r.as_ref())
            .flat_map(|r| r.ids.iter().cloned())
            .collect();
        let listed: Vec<(&str, Option<&str>)> = tries
            .iter()
            .map(|track| (track.title.as_str(), track.recording.as_deref()))
            .collect();
        let title = gates.first().map(|gate| gate.title.clone()).unwrap_or_default();
        if let Some(first) = candidate_order(&title, &recordings, &listed).first() {
            return Some((song, gates, tries[*first].clone()));
        }
    }
    None
}
