//! The songs asked to be found in higher quality (`<config>/upgrades.json`), the worker that runs
//! them, and `AudioSummary`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use futures::FutureExt;
use futures::future::BoxFuture;
use octo_core::common::Clock;
use octo_core::common::acquisition_tracker::user_safe;
use octo_core::common::dotnet;
use octo_core::json::datetime;
use octo_core::settings::{DownloadSource, LibraryAction, SettingsStore, SoulseekSettings};
use octo_core::soulseek::soulseek_link::SoulseekLinkState;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use super::bad_copy_registry::{BadCopyScope, truncate_to_100ns};
use super::library_action_executor::{
    JournalName, LibraryActionCodes, LibraryActionExecutor, LibraryActionRequest,
};
use super::library_action_journal::Via;
use super::library_action_policy::LibraryActionPolicy;
use super::library_api::LibraryApi;
use super::library_edit_service::EditScope;
use super::quality_upgrade_worker::{QualityUpgradeAttempt, QualityUpgradeStore};
use super::replacement_handoff::{FixIssue, FixProgressCallback, FixSpec, WrongVersionKind};
use super::{LibraryActionOutcome, LibraryActionState, ResolvedSongFile, UpgradeSources};
use crate::controllers::admin::run_caller::{DashboardAdmin, queued_job_caller, via_of};
use octo_media::audio::VocalProfile;
use crate::services::common::acquisition_tracker::{Attempt, acquisition_event_kinds, acquisition_kinds};
use crate::services::common::download_picks::{DownloadPicks, PickedCopy};
use crate::services::common::shown_names::shown_one;
use crate::services::common::{AcquisitionTracker, DownloadConcurrency};
use crate::services::fingerprint::acoust_id_rate_limiter::LookupClass;
use crate::services::fingerprint::download_verification_service::{
    ANOTHER_SONG_PLAYED, became_with_duplicates,
};
use crate::services::fingerprint::heard_length::recorded_seconds;
use crate::services::fingerprint::music_brainz_client::{CatalogQuestions, HeartQuestions, Lane};
use crate::services::fingerprint::{AcoustIdClient, MusicBrainzClient};
use crate::services::framework::DotnetDictionary;
use crate::services::gate::library_read::{open_tags, with_file_lock};
use crate::services::gate::{GateParts, GatedFsError, LastAnswer, PassSet, Target, TargetSet, gated_fs};
use crate::services::library::navidrome_song_path_resolver::get_full_path;
use crate::services::local::{ILocalLibraryService, KeptHeart, LocalSongMapping};
use crate::services::prefetch::HeardSamples;
use crate::services::prefetch::heard_samples::{FpcalcClass, HeardPrints, sample_id_of};
use crate::services::soulseek::{ExternalIdRegistry, ISoulseekLink, PickState, SoulseekMetadataService};
use crate::services::state_file;
use octo_core::fingerprint::acoust_id_client::AcoustIdOutcome;
use octo_core::fingerprint::compressed_print;
use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, ExpectedSeconds, HeardAnswerReading, HeardReading, HeardRecord, HeardRecording,
    HeardSource, HeartGate, heard_codes, read_heard_answer,
};
use octo_core::fingerprint::verification::{Reading, SongName, read_answer};

/// The words a job's state goes by on the wire. A contract with the Octo apps.
pub struct UpgradeStates;

impl UpgradeStates {
    pub const QUEUED: &'static str = "queued";
    pub const WAITING: &'static str = "waiting";
    pub const WORKING: &'static str = "working";
    pub const UPGRADED: &'static str = "upgraded";
    pub const NOT_FOUND: &'static str = "notFound";
    pub const REHEARSED: &'static str = "rehearsed";
    pub const SKIPPED: &'static str = "skipped";
    pub const FAILED: &'static str = "failed";

    /// Still to run or running: not an answer yet.
    pub fn open(state: &str) -> bool {
        matches!(state, Self::QUEUED | Self::WAITING | Self::WORKING)
    }
}

/// One song someone asked to find in higher quality.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UpgradeJob {
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub navidrome_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub suffix: Option<String>,

    /// The weekly upgrade's key for this file (path and size), when the page knew it, so a
    /// song with no FLAC anywhere is not tried again by the weekly run for four weeks.
    #[serde(default)]
    pub attempt_key: Option<String>,

    /// Who it acts as: the person who asked in an app, or the admin signed in on the page.
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub requested_by: String,
    #[serde(default = "default_origin", deserialize_with = "state_file::null_as_default")]
    pub origin: String,
    #[serde(default = "default_state", deserialize_with = "state_file::null_as_default")]
    pub state: String,
    #[serde(default)]
    pub detail: Option<String>,

    /// provider:externalId of the replacement download, once it is queued.
    #[serde(default)]
    pub acquisition_key: Option<String>,
    #[serde(default = "datetime::min_value", with = "datetime::utc")]
    pub queued_utc: DateTime<Utc>,
    #[serde(default = "datetime::min_value", with = "datetime::utc")]
    pub updated_utc: DateTime<Utc>,

    /// When it started running, for how long it took.
    #[serde(default, with = "datetime::utc_option")]
    pub started_utc: Option<DateTime<Utc>>,

    /// What a finished job found and did, for a person to read.
    #[serde(default)]
    pub result: Option<UpgradeResult>,

    /// The copy someone picked in Find songs, fetched instead of searching; None to search.
    #[serde(default)]
    pub pick: Option<crate::services::common::download_picks::PickedCopy>,

    /// What a waiting job waits for, as its outcome's code: `mornyeKept` goes back in the queue
    /// by its own Mornye pause ([`Self::mornye_hold`]), any other wait once a source can search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,

    /// For a job Mornye's check kept: when that pause ends and the checks it named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mornye_hold: Option<MornyeHold>,

    /// The job that went back alone when its Mornye pause ended: while it is queued or running,
    /// the others held on Mornye's check wait for what its try shows. Kept on disk, so a restart
    /// does not send a second one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mornye_scout: bool,

    /// `Dashboard` when a dashboard ask queued this job or took it over: it then runs as the
    /// dashboard, for the person in `requested_by`. Absent for every other job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<Via>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<PersistedFixJob>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PersistedFixJob {
    pub fix_id: String,
    pub issue: FixIssue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mismatch: Option<WrongVersionKind>,
    pub scope: BadCopyScope,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub requested_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_vocal_profile: Option<VocalProfile>,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub bad_sha256: String,
    #[serde(default = "datetime::min_value", with = "datetime::utc")]
    pub started_utc: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lrc_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_duration_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_library_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_root: Option<String>,
}

impl PersistedFixJob {
    pub fn to_fix_spec(&self) -> FixSpec {
        FixSpec {
            fix_id: self.fix_id.clone(),
            issue: self.issue,
            mismatch: self.mismatch,
            scope: self.scope.normalized(),
            bad_sha256: self.bad_sha256.trim().to_ascii_lowercase(),
            old_vocal_profile: self.old_vocal_profile.clone(),
            lrc_text: self.lrc_text.clone(),
            expected_duration_s: self.expected_duration_s,
            progress_cb: None,
        }
    }

    pub fn edit_scope(&self) -> Option<EditScope> {
        match (&self.scope, self.personal_library_id, self.personal_root.as_deref()) {
            (BadCopyScope::Personal(user), Some(library_id), Some(root)) if !root.is_empty() => {
                Some(EditScope::PersonalOnly {
                    user: user.clone(),
                    library_id,
                    root: root.to_string(),
                })
            }
            _ => None,
        }
    }
}

pub trait FixJobObserver: Send + Sync {
    fn on_fix_started(&self, song_id: &str, fix: &PersistedFixJob) -> Option<FixProgressCallback>;

    fn on_fix_finished(
        &self,
        song_id: &str,
        fix: &PersistedFixJob,
        upgrade_state: &str,
        detail: Option<&str>,
    );
}

/// The Mornye pause a job waits on: it goes back once the pause ends (one job at a time, the
/// others following once that one's try is known), once a read shows its checks passing, or all
/// at once when the Mornye that paused is switched off or moved to another address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct MornyeHold {
    #[serde(default = "datetime::min_value", with = "datetime::utc")]
    pub until_utc: DateTime<Utc>,
    /// The checks whose passing lets the job go early.
    #[serde(default)]
    pub labels: Vec<String>,
    /// The checks it shares with other held jobs; empty means `labels` (see
    /// `CheckPause::holding`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holding: Vec<String>,
    /// How many times another job's try on a shared check has reached this hold, so a pass
    /// read before such a try never lets the job go.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub moved: u32,
    /// The address of the Mornye whose check paused; empty when Octo does not know it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

impl MornyeHold {
    pub fn of(pause: &octo_core::spotiflac::check::CheckPause) -> MornyeHold {
        MornyeHold {
            until_utc: pause.until_utc,
            labels: pause.labels.clone(),
            holding: pause.holding.clone(),
            moved: 0,
            url: pause.url.clone(),
        }
    }

    /// A hold Octo knows only the end of.
    pub fn until(until_utc: DateTime<Utc>) -> MornyeHold {
        MornyeHold {
            until_utc,
            labels: Vec::new(),
            holding: Vec::new(),
            moved: 0,
            url: String::new(),
        }
    }

    fn shared(&self) -> &[String] {
        if self.holding.is_empty() {
            &self.labels
        } else {
            &self.holding
        }
    }

    /// Whether the two wait on a check in common. A hold that names no check at all may wait on
    /// any of them.
    fn shares_a_check(&self, other: &MornyeHold) -> bool {
        let (mine, theirs) = (self.shared(), other.shared());
        mine.is_empty() || theirs.is_empty() || mine.iter().any(|label| theirs.contains(label))
    }
}

fn default_origin() -> String {
    "app".to_string()
}

fn default_state() -> String {
    UpgradeStates::QUEUED.to_string()
}

impl Default for UpgradeJob {
    fn default() -> Self {
        UpgradeJob {
            navidrome_id: String::new(),
            title: None,
            artist: None,
            album: None,
            suffix: None,
            attempt_key: None,
            requested_by: String::new(),
            origin: default_origin(),
            state: default_state(),
            detail: None,
            acquisition_key: None,
            queued_utc: datetime::min_value(),
            updated_utc: datetime::min_value(),
            started_utc: None,
            result: None,
            pick: None,
            wait: None,
            mornye_hold: None,
            mornye_scout: false,
            via: None,
            fix: None,
        }
    }
}

/// What an upgrade did, in words: the file before and after, the checks the new one passed,
/// where the original is kept, and how long it took. Proof that "Upgraded" really means it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UpgradeResult {
    #[serde(default)]
    pub before: Option<String>,
    #[serde(default)]
    pub before_bytes: Option<i64>,
    #[serde(default)]
    pub after: Option<String>,
    #[serde(default)]
    pub after_bytes: Option<i64>,
    #[serde(default)]
    pub new_file: Option<String>,
    #[serde(default)]
    pub kept_at: Option<String>,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub checks: Vec<String>,
    #[serde(default)]
    pub seconds: Option<f64>,
}

/// A song to look for, with what the asker already knows about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpgradeAsk {
    pub navidrome_id: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub suffix: Option<String>,
    pub attempt_key: Option<String>,
    /// The copy someone picked in Find songs, fetched instead of searching.
    pub pick: Option<PickedCopy>,
}

impl UpgradeAsk {
    /// An ask for one Navidrome id, everything else unknown.
    pub fn new(navidrome_id: impl Into<String>) -> Self {
        UpgradeAsk {
            navidrome_id: navidrome_id.into(),
            ..Default::default()
        }
    }
}

/// The songs waiting to be found in higher quality, from the apps and the Better quality page, on
/// disk so a restart keeps them. One job per song: asking again for a song already queued or
/// running changes nothing. A job left running by a restart is queued again, and the action
/// journal reconciles any replacement it had started. Finished jobs stay a week so the apps can
/// read how they went.
pub struct UpgradeQueue {
    path: Option<PathBuf>,
    jobs: Mutex<DotnetDictionary<UpgradeJob>>,
    clock: Clock,
}

impl Default for UpgradeQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl UpgradeQueue {
    /// Jobs still to run at once, across everyone. Past it a request is refused with a reason.
    pub const MAX_OPEN_JOBS: usize = 5000;
    pub const KEEP_FINISHED: TimeDelta = TimeDelta::days(7);
    /// Maximum number of finished jobs retained regardless of age.
    pub const MAX_FINISHED_JOBS: usize = 2_000;

    /// A queue in memory only.
    pub fn new() -> Self {
        Self::with_path(None)
    }

    /// A queue kept in `path`, read now. None, or a blank path, keeps it in memory. A file that
    /// cannot be read is logged and the queue starts empty; it is overwritten on the next change.
    pub fn with_path(path: Option<PathBuf>) -> Self {
        let path = path.filter(|p| !dotnet::is_blank(&p.to_string_lossy()));
        let mut jobs = DotnetDictionary::new();
        if let Some(path) = &path
            && let Err(e) = Self::load(path, &mut jobs)
        {
            warn!("the upgrade queue could not be read: {e}");
        }
        UpgradeQueue {
            path,
            jobs: Mutex::new(jobs),
            clock: Clock::system(),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The `Clock` seam the tests set.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    fn load(path: &Path, jobs: &mut DotnetDictionary<UpgradeJob>) -> anyhow::Result<()> {
        let Some(text) = state_file::read_text(path)? else {
            return Ok(());
        };
        for mut job in serde_json::from_str::<Option<Vec<UpgradeJob>>>(&text)?.unwrap_or_default() {
            if job.state == UpgradeStates::WORKING {
                job.state = UpgradeStates::QUEUED.to_string();
            }
            jobs.set(job.navidrome_id.clone(), job);
        }
        Self::cap_finished(jobs);
        Ok(())
    }

    /// Queues one job per song not already queued or running. Answers each song's job as it now
    /// stands, and a reason for the songs left out because the queue is full. A dashboard ask
    /// (`via`) marks its new jobs, and takes over an open job of the same song that has no pick
    /// and has not started: that job keeps its asker and origin and runs as the dashboard.
    pub fn add(
        &self,
        asks: Vec<UpgradeAsk>,
        requester: &str,
        origin: &str,
        via: Option<&DashboardAdmin>,
    ) -> (Vec<UpgradeJob>, Option<String>) {
        #[cfg(test)]
        crate::services::outside_music::counted::admit();
        let mut jobs = self.jobs.lock();
        let now = self.clock.now();
        let mut open = jobs
            .values()
            .filter(|job| UpgradeStates::open(&job.state))
            .count();
        let mut answer = Vec::new();
        let mut refused = 0;
        let mut seen: Vec<String> = Vec::new();
        for ask in asks {
            // One ask per Navidrome id: the first ask for an id wins.
            if seen.contains(&ask.navidrome_id) {
                continue;
            }
            seen.push(ask.navidrome_id.clone());
            if dotnet::is_blank(&ask.navidrome_id) {
                continue;
            }
            if let Some(job) = jobs.get_mut(&ask.navidrome_id)
                && UpgradeStates::open(&job.state)
            {
                if let Some(admin) = via
                    && job.pick.is_none()
                    && matches!(job.state.as_str(), UpgradeStates::QUEUED | UpgradeStates::WAITING)
                {
                    job.via = Some(via_of(admin));
                }
                answer.push(job.clone());
                continue;
            }
            if open >= Self::MAX_OPEN_JOBS {
                refused += 1;
                continue;
            }
            let job = UpgradeJob {
                navidrome_id: ask.navidrome_id,
                title: ask.title,
                artist: ask.artist,
                album: ask.album,
                suffix: ask.suffix,
                attempt_key: ask.attempt_key,
                pick: ask.pick,
                requested_by: requester.to_string(),
                origin: origin.to_string(),
                state: UpgradeStates::QUEUED.to_string(),
                queued_utc: now,
                updated_utc: now,
                via: via.map(via_of),
                ..Default::default()
            };
            jobs.set(job.navidrome_id.clone(), job.clone());
            open += 1;
            answer.push(job);
        }
        self.prune(&mut jobs);
        self.save(&jobs);
        let refused = (refused > 0).then(|| {
            format!(
                "{refused} {} left out: {} are already waiting.",
                if refused == 1 { "song was" } else { "songs were" },
                Self::MAX_OPEN_JOBS
            )
        });
        (answer, refused)
    }

    pub fn promote_or_enqueue_fix(
        &self,
        ask: UpgradeAsk,
        mut fix: PersistedFixJob,
    ) -> Result<UpgradeJob, String> {
        if dotnet::is_blank(&ask.navidrome_id) {
            return Err("Song id is required.".to_string());
        }
        fix.scope = fix.scope.normalized();
        fix.bad_sha256 = fix.bad_sha256.trim().to_ascii_lowercase();
        fix.started_utc = truncate_to_100ns(fix.started_utc);

        let mut jobs = self.jobs.lock();
        let now = truncate_to_100ns(self.clock.now());
        if let Some(existing) = jobs.get_mut(&ask.navidrome_id) {
            match existing.state.as_str() {
                UpgradeStates::QUEUED | UpgradeStates::WAITING => {
                    if existing.fix.is_some() {
                        return Ok(existing.clone());
                    }
                    existing.state = UpgradeStates::QUEUED.to_string();
                    existing.wait = None;
                    existing.mornye_hold = None;
                    existing.mornye_scout = false;
                    existing.detail = None;
                    existing.requested_by = fix.requested_by.clone();
                    existing.origin = "fix".to_string();
                    existing.via = None;
                    if existing.title.is_none() {
                        existing.title = ask.title;
                    }
                    if existing.artist.is_none() {
                        existing.artist = ask.artist;
                    }
                    if existing.album.is_none() {
                        existing.album = ask.album;
                    }
                    if existing.suffix.is_none() {
                        existing.suffix = ask.suffix;
                    }
                    existing.fix = Some(fix);
                    existing.updated_utc = now;
                    let promoted = existing.clone();
                    self.save(&jobs);
                    return Ok(promoted);
                }
                UpgradeStates::WORKING => {
                    if existing.fix.is_some() {
                        return Ok(existing.clone());
                    }
                    return Err(
                        "An upgrade is already running for this song. Try again in a moment.".to_string(),
                    );
                }
                _ => {}
            }
        }

        let open = jobs
            .values()
            .filter(|job| UpgradeStates::open(&job.state))
            .count();
        if open >= Self::MAX_OPEN_JOBS {
            return Err(format!(
                "Could not queue this fix: {} jobs are already waiting.",
                Self::MAX_OPEN_JOBS
            ));
        }

        let job = UpgradeJob {
            navidrome_id: ask.navidrome_id,
            title: ask.title,
            artist: ask.artist,
            album: ask.album,
            suffix: ask.suffix,
            attempt_key: ask.attempt_key,
            pick: ask.pick,
            requested_by: fix.requested_by.clone(),
            origin: "fix".to_string(),
            state: UpgradeStates::QUEUED.to_string(),
            queued_utc: now,
            updated_utc: now,
            fix: Some(fix),
            ..Default::default()
        };
        jobs.set(job.navidrome_id.clone(), job.clone());
        self.prune(&mut jobs);
        self.save(&jobs);
        Ok(job)
    }

    pub fn job_for_song(&self, navidrome_id: &str) -> Option<UpgradeJob> {
        self.jobs.lock().get(navidrome_id).cloned()
    }

    pub fn job_by_fix_id(&self, fix_id: &str) -> Option<UpgradeJob> {
        self.jobs
            .lock()
            .values()
            .find(|job| job.fix.as_ref().is_some_and(|fix| fix.fix_id == fix_id))
            .cloned()
    }

    /// Puts another picked copy on a job that has not started, for the person who asked for it,
    /// or for a dashboard admin on a job a dashboard ask queued or took over. Answers the job as
    /// it now stands, or None when it has started or is someone else's: the copy it fetches is
    /// settled then. A pick from the dashboard (`via`) marks the job, so it runs as the dashboard.
    pub fn replace_pick(
        &self,
        navidrome_id: &str,
        requester: &str,
        pick: PickedCopy,
        via: Option<&DashboardAdmin>,
    ) -> Option<UpgradeJob> {
        let mut jobs = self.jobs.lock();
        let now = self.clock.now();
        let job = jobs.get_mut(navidrome_id).filter(|job| {
            let open = matches!(job.state.as_str(), UpgradeStates::QUEUED | UpgradeStates::WAITING);
            let asker = dotnet::eq_ignore_case(&job.requested_by, requester.trim());
            let taken_over = via.is_some() && job.via.is_some_and(|mark| mark.is_dashboard());
            open && (asker || taken_over)
        })?;
        if let Some(admin) = via {
            job.via = Some(via_of(admin));
        }
        job.pick = Some(pick);
        job.updated_utc = now;
        let copy = job.clone();
        self.save(&jobs);
        Some(copy)
    }

    /// Every job, as copies, oldest first (`Snapshot()`).
    pub fn snapshot(&self) -> Vec<UpgradeJob> {
        self.snapshot_for(None)
    }

    /// Every job, or only one person's, as copies, oldest first (`Snapshot(requester)`).
    pub fn snapshot_for(&self, requester: Option<&str>) -> Vec<UpgradeJob> {
        let mut jobs = self.jobs.lock();
        if self.prune(&mut jobs) {
            self.save(&jobs);
        }
        let mut mine: Vec<UpgradeJob> = jobs
            .values()
            .filter(|job| requester.is_none_or(|r| dotnet::eq_ignore_case(&job.requested_by, r)))
            .cloned()
            .collect();
        mine.sort_by_key(|job| job.queued_utc);
        mine
    }

    pub fn open_count(&self) -> usize {
        self.jobs
            .lock()
            .values()
            .filter(|job| UpgradeStates::open(&job.state))
            .count()
    }

    /// Takes back jobs that have not started. A running job runs to its end.
    pub fn cancel<S: AsRef<str>>(&self, ids: &[S]) -> usize {
        let mut jobs = self.jobs.lock();
        let mut removed = 0;
        for id in ids {
            let id = id.as_ref();
            let cancellable = jobs.get(id).is_some_and(|job| {
                matches!(job.state.as_str(), UpgradeStates::QUEUED | UpgradeStates::WAITING)
            });
            if cancellable && jobs.remove(id).is_some() {
                removed += 1;
            }
        }
        if removed > 0 {
            self.save(&jobs);
        }
        removed
    }

    /// Forgets every finished job.
    pub fn clear_finished(&self) -> usize {
        let mut jobs = self.jobs.lock();
        let finished: Vec<String> = jobs
            .values()
            .filter(|job| !UpgradeStates::open(&job.state))
            .map(|job| job.navidrome_id.clone())
            .collect();
        for id in &finished {
            jobs.remove(id);
        }
        if !finished.is_empty() {
            self.save(&jobs);
        }
        finished.len()
    }

    /// The oldest queued job, now working, or None.
    pub fn take_next(&self) -> Option<UpgradeJob> {
        let mut jobs = self.jobs.lock();
        let next = jobs
            .values()
            .filter(|job| job.state == UpgradeStates::QUEUED)
            .fold(None::<&UpgradeJob>, |best, job| match best {
                Some(best) => {
                    let best_key = (best.fix.is_none(), best.queued_utc);
                    let job_key = (job.fix.is_none(), job.queued_utc);
                    if best_key <= job_key {
                        Some(best)
                    } else {
                        Some(job)
                    }
                }
                None => Some(job),
            })?
            .navidrome_id
            .clone();
        let started = self.clock.now();
        let updated = self.clock.now();
        let job = jobs.get_mut(&next).expect("the job was just found");
        job.state = UpgradeStates::WORKING.to_string();
        job.detail = None;
        job.started_utc = Some(started);
        job.result = None;
        job.updated_utc = updated;
        let copy = job.clone();
        self.save(&jobs);
        Some(copy)
    }

    /// Waiting jobs back in the queue, once Soulseek is back. Jobs Mornye's check kept wait for
    /// their own pause ([`Self::release_mornye`]), and jobs waiting on a closed root folder wait
    /// for that folder to reopen ([`Self::requeue_folder`]).
    pub fn requeue(&self) -> usize {
        self.requeue_where(|job| !Self::kept_by_mornye(job) && Self::waiting_for_folder(job).is_none())
    }

    /// Requeues waiting jobs held for a closed `target` root once that root passes again.
    pub fn requeue_folder(&self, target: Target) -> usize {
        self.requeue_where(|job| Self::waiting_for_folder(job) == Some(target))
    }

    /// Distinct gated targets currently waited on by jobs in [`UpgradeStates::WAITING`].
    pub fn folder_waits(&self) -> Vec<Target> {
        let jobs = self.jobs.lock();
        let mut targets = Vec::new();
        for job in jobs.values() {
            if let Some(target) = Self::waiting_for_folder(job)
                && !targets.contains(&target)
            {
                targets.push(target);
            }
        }
        targets
    }

    /// The waiting jobs `ready` lets go back in the queue, each by what it waits for.
    pub fn requeue_where(&self, ready: impl Fn(&UpgradeJob) -> bool) -> usize {
        let mut jobs = self.jobs.lock();
        let mut count = 0;
        for job in jobs.values_mut() {
            if job.state == UpgradeStates::WAITING && ready(job) {
                job.state = UpgradeStates::QUEUED.to_string();
                job.wait = None;
                job.mornye_hold = None;
                job.mornye_scout = false;
                job.updated_utc = self.clock.now();
                count += 1;
            }
        }
        if count > 0 {
            self.save(&jobs);
        }
        count
    }

    fn kept_by_mornye(job: &UpgradeJob) -> bool {
        job.state == UpgradeStates::WAITING && job.wait.as_deref() == Some(LibraryActionCodes::MORNYE_KEPT)
    }

    fn waiting_for_folder(job: &UpgradeJob) -> Option<Target> {
        if job.state != UpgradeStates::WAITING {
            return None;
        }
        match job.wait.as_deref() {
            Some(LibraryActionCodes::MUSIC_FOLDER_UNAVAILABLE) => Some(Target::MusicRoot),
            Some(LibraryActionCodes::POOL_FOLDER_UNAVAILABLE) => Some(Target::Pool),
            _ => None,
        }
    }

    /// Sends back the jobs Mornye's check kept that may try again, from the queue as it is now:
    /// each in `passing` (a read showed the checks of that hold passing) whose hold is still the
    /// one the read judged, and, unless the job sent back alone is still queued or running, the
    /// oldest whose pause has ended by `now`, marked as that one (the scout). One lock: a scout
    /// that finished while the checks were read, and moved the others' pause, is seen here.
    /// Answers how many went back.
    pub fn release_mornye(&self, passing: &HashMap<String, MornyeHold>, now: DateTime<Utc>) -> usize {
        let mut jobs = self.jobs.lock();
        let passes = |job: &UpgradeJob| {
            passing
                .get(&job.navidrome_id)
                .is_some_and(|judged| job.mornye_hold.as_ref() == Some(judged))
        };
        let scout = if Self::scout_on_its_way(&jobs) {
            None
        } else {
            jobs.values()
                .filter(|job| Self::kept_by_mornye(job) && !passes(job))
                .filter(|job| {
                    job.mornye_hold
                        .as_ref()
                        .map_or(job.updated_utc, |hold| hold.until_utc)
                        <= now
                })
                .min_by(|a, b| {
                    a.queued_utc
                        .cmp(&b.queued_utc)
                        .then_with(|| a.navidrome_id.cmp(&b.navidrome_id))
                })
                .map(|job| job.navidrome_id.clone())
        };
        let stamp = self.clock.now();
        let mut count = 0;
        for job in jobs.values_mut() {
            let is_scout = scout.as_deref() == Some(job.navidrome_id.as_str());
            if Self::kept_by_mornye(job) && (is_scout || passes(job)) {
                job.state = UpgradeStates::QUEUED.to_string();
                job.wait = None;
                job.mornye_hold = None;
                job.mornye_scout = is_scout;
                job.updated_utc = stamp;
                count += 1;
            }
        }
        if count > 0 {
            self.save(&jobs);
        }
        count
    }

    /// The waiting jobs Mornye's check kept, oldest first, with their holds.
    pub fn mornye_holds(&self) -> Vec<(String, MornyeHold)> {
        let jobs = self.jobs.lock();
        let mut held: Vec<(DateTime<Utc>, String, MornyeHold)> = jobs
            .values()
            .filter(|job| job.state == UpgradeStates::WAITING)
            .filter(|job| job.wait.as_deref() == Some(LibraryActionCodes::MORNYE_KEPT))
            .map(|job| {
                let hold = job
                    .mornye_hold
                    .clone()
                    .unwrap_or_else(|| MornyeHold::until(job.updated_utc));
                (job.queued_utc, job.navidrome_id.clone(), hold)
            })
            .collect();
        held.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        held.into_iter().map(|(_, id, hold)| (id, hold)).collect()
    }

    /// Whether the job sent back alone when its Mornye pause ended is still queued or running.
    pub fn mornye_scout_on_its_way(&self) -> bool {
        Self::scout_on_its_way(&self.jobs.lock())
    }

    fn scout_on_its_way(jobs: &DotnetDictionary<UpgradeJob>) -> bool {
        jobs.values().any(|job| {
            job.mornye_scout && matches!(job.state.as_str(), UpgradeStates::QUEUED | UpgradeStates::WORKING)
        })
    }

    /// Ends a job's run: `change` sets what it found, and its scout mark goes (its try is known).
    /// When it waits on a Mornye pause again, the other jobs held on a pause that shares a check
    /// wait at least until that pause's new end, and a pass read before this try no longer lets
    /// them go. One lock for all of it, so no tick sees the job's new hold before the others have
    /// moved.
    pub fn finish_run(&self, navidrome_id: &str, change: impl FnOnce(&mut UpgradeJob)) {
        let mut jobs = self.jobs.lock();
        let Some(job) = jobs.get_mut(navidrome_id) else {
            return;
        };
        change(job);
        job.mornye_scout = false;
        job.updated_utc = self.clock.now();
        let hold = job
            .mornye_hold
            .clone()
            .filter(|_| job.state == UpgradeStates::WAITING);
        if let Some(hold) = &hold {
            for other in jobs.values_mut() {
                if other.navidrome_id != navidrome_id
                    && other.state == UpgradeStates::WAITING
                    && let Some(held) = other.mornye_hold.as_mut()
                    && held.shares_a_check(hold)
                {
                    // A try on this check just failed: a pass read before it says nothing now.
                    held.moved = held.moved.saturating_add(1);
                    held.until_utc = held.until_utc.max(hold.until_utc);
                }
            }
        }
        self.prune(&mut jobs);
        self.save(&jobs);
    }

    pub fn any_waiting(&self) -> bool {
        self.jobs
            .lock()
            .values()
            .any(|job| job.state == UpgradeStates::WAITING)
    }

    pub fn update(&self, navidrome_id: &str, change: impl FnOnce(&mut UpgradeJob)) {
        let mut jobs = self.jobs.lock();
        let Some(job) = jobs.get_mut(navidrome_id) else {
            return;
        };
        change(job);
        job.updated_utc = self.clock.now();
        self.prune(&mut jobs);
        self.save(&jobs);
    }

    // Clock-independent cap on finished jobs, ordered oldest-updated first. Never touches open jobs.
    fn cap_finished(jobs: &mut DotnetDictionary<UpgradeJob>) -> bool {
        let mut finished: Vec<(DateTime<Utc>, String)> = jobs
            .values()
            .filter(|job| !UpgradeStates::open(&job.state))
            .map(|job| (job.updated_utc, job.navidrome_id.clone()))
            .collect();
        if finished.len() <= Self::MAX_FINISHED_JOBS {
            return false;
        }
        finished.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let drop_count = finished.len() - Self::MAX_FINISHED_JOBS;
        for (_, id) in finished.into_iter().take(drop_count) {
            jobs.remove(&id);
        }
        true
    }

    // Called with the lock held. Returns true when any finished jobs were removed.
    fn prune(&self, jobs: &mut DotnetDictionary<UpgradeJob>) -> bool {
        let cutoff = self.clock.now() - Self::KEEP_FINISHED;
        let stale: Vec<String> = jobs
            .values()
            .filter(|job| !UpgradeStates::open(&job.state) && job.updated_utc < cutoff)
            .map(|job| job.navidrome_id.clone())
            .collect();
        let mut pruned = !stale.is_empty();
        for id in stale {
            jobs.remove(&id);
        }
        pruned |= Self::cap_finished(jobs);
        pruned
    }

    // Called with the lock held.
    fn save(&self, jobs: &DotnetDictionary<UpgradeJob>) {
        let Some(path) = &self.path else {
            return;
        };
        let json = octo_core::json::to_string(&jobs.values().collect::<Vec<_>>());
        if let Err(e) = state_file::save_atomic(path, &json) {
            warn!("the upgrade queue could not be written: {e}");
        }
    }
}

/// Runs Better quality on one request (`LibraryActionExecutor::apply`).
pub type ApplyFn = Arc<
    dyn Fn(LibraryActionRequest) -> BoxFuture<'static, anyhow::Result<LibraryActionOutcome>> + Send + Sync,
>;

/// Describes a song from the library (`LibraryApi::resolve`).
pub type DescribeFn = Arc<dyn Fn(String) -> BoxFuture<'static, Option<ResolvedSongFile>> + Send + Sync>;

/// Whether every source is out because Soulseek is.
pub type OfflineFn = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

/// `LibraryActionExecutor::apply` as a seam.
pub(crate) fn apply_with(executor: Arc<LibraryActionExecutor>) -> ApplyFn {
    Arc::new(move |request| {
        let executor = executor.clone();
        async move { executor.apply(request).await }.boxed()
    })
}

/// The default `soulseek_offline` seam: waiting only when every source is out. With Lidarr set
/// up, a Soulseek outage leaves Lidarr.
pub(crate) fn soulseek_offline_with(
    sources: Option<Arc<UpgradeSources>>,
    soulseek: Option<Arc<dyn ISoulseekLink>>,
) -> OfflineFn {
    Arc::new(move || {
        let sources = sources.clone();
        let soulseek = soulseek.clone();
        async move {
            if let Some(sources) = sources {
                return sources.waiting_for_soulseek().await;
            }
            match soulseek {
                Some(link) => link
                    .read(false)
                    .await
                    .is_some_and(|reading| reading.link == SoulseekLinkState::NotLoggedIn),
                None => false,
            }
        }
        .boxed()
    })
}

/// The worker's seams, which tests replace, the same way the weekly upgrade exposes them.
#[derive(Clone)]
pub struct UpgradeWorkerSeams {
    pub apply: ApplyFn,
    pub describe: DescribeFn,
    pub width: Arc<dyn Fn() -> i32 + Send + Sync>,
    pub soulseek_offline: OfflineFn,
    /// Whether a Mornye hold may end before its pause does (a Pass, Mornye's own try passing,
    /// or the Mornye that paused switched off or moved).
    pub mornye_hold_over: HoldOverFn,
    pub source_name: Arc<dyn Fn() -> String + Send + Sync>,
    /// Whether AcoustID is usable now, so a report claims its check only when it ran.
    pub acoust_id_on: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// Whether a Mornye hold may end before its pause does.
pub type HoldOverFn = Arc<dyn Fn(MornyeHold) -> BoxFuture<'static, bool> + Send + Sync>;

/// The default `mornye_hold_over` seam: the Mornye the hold was made against is off or has
/// another address now, or a read of Mornye shows every check the hold named working.
pub(crate) fn mornye_hold_over_with(sources: Option<Arc<UpgradeSources>>) -> HoldOverFn {
    Arc::new(move |hold| {
        let sources = sources.clone();
        async move {
            match sources {
                Some(sources) => sources.mornye_wait_over(&hold.url, &hold.labels).await,
                None => true,
            }
        }
        .boxed()
    })
}

/// What the worker is built from besides the queue, the optional services as `Option`.
pub struct UpgradeWorkerParts {
    pub executor: Arc<LibraryActionExecutor>,
    pub resolver: Arc<dyn LibraryApi>,
    pub concurrency: Option<Arc<DownloadConcurrency>>,
    pub soulseek: Option<Arc<dyn ISoulseekLink>>,
    pub tracker: Option<Arc<AcquisitionTracker>>,
    pub attempts: Option<Arc<QualityUpgradeStore>>,
    pub settings: Option<Arc<SettingsStore>>,
    pub sources: Option<Arc<UpgradeSources>>,
    pub picks: Option<Arc<DownloadPicks>>,
    pub acoust_id: Option<Arc<AcoustIdClient>>,
}

/// Runs the upgrade queue: Better quality on each song, up to as many at once as downloads may
/// run, with every safety the action has (the allowlist, dry run, the quarantine, the original
/// back when the new file is not really lossless, and the same Navidrome id after). While
/// Soulseek is out a job waits rather than failing, and goes again once slskd is logged in.
pub struct UpgradeWorker {
    queue: Arc<UpgradeQueue>,
    tracker: Option<Arc<AcquisitionTracker>>,
    attempts: Option<Arc<QualityUpgradeStore>>,
    /// The Soulseek settings, read at each report.
    settings: Option<Arc<SettingsStore>>,
    seams: UpgradeWorkerSeams,
    running: Mutex<Vec<JoinHandle<()>>>,
    /// Copies picked in Find songs, handed to the replacement's download.
    picks: Option<Arc<DownloadPicks>>,
    /// Gate handle for watching closed roots and requeuing folder-waiting jobs once they reopen.
    gate_parts: Option<GateParts>,
    fix_observer: OnceLock<Arc<dyn FixJobObserver>>,
}

impl UpgradeWorker {
    pub const TICK_EVERY: Duration = Duration::from_secs(2);

    pub fn new(queue: Arc<UpgradeQueue>, parts: UpgradeWorkerParts) -> Self {
        let gate_parts = Some(parts.executor.gate_parts());
        let resolver = parts.resolver;
        let concurrency = parts.concurrency;
        let name_sources = parts.sources.clone();
        let acoust_id = parts.acoust_id;
        let seams = UpgradeWorkerSeams {
            apply: apply_with(parts.executor),
            describe: Arc::new(move |id| {
                let resolver = resolver.clone();
                async move { resolver.resolve(&id).await }.boxed()
            }),
            width: Arc::new(move || concurrency.as_ref().map_or(1, |c| c.current()).max(1)),
            soulseek_offline: soulseek_offline_with(parts.sources.clone(), parts.soulseek),
            mornye_hold_over: mornye_hold_over_with(parts.sources),
            source_name: Arc::new(move || {
                name_sources
                    .as_ref()
                    .map_or_else(|| "Soulseek".to_string(), |s| s.name())
            }),
            acoust_id_on: Arc::new(move || acoust_id.as_ref().is_some_and(|client| client.is_on())),
        };
        Self::with_seams(queue, seams, parts.tracker, parts.attempts, parts.settings)
            .with_picks(parts.picks)
            .with_gate_parts(gate_parts)
    }

    /// The picks a job's chosen copy is pinned in for its download.
    pub fn with_picks(mut self, picks: Option<Arc<DownloadPicks>>) -> Self {
        self.picks = picks;
        self
    }

    /// Attaches gate parts so `tick` watches closed roots and requeues folder-waiting jobs when
    /// they reopen.
    pub fn with_gate_parts(mut self, gate_parts: Option<GateParts>) -> Self {
        self.gate_parts = gate_parts;
        self
    }

    pub fn use_fix_observer(&self, observer: Arc<dyn FixJobObserver>) {
        let _ = self.fix_observer.set(observer);
    }

    /// A worker over the given seams (tests).
    pub fn with_seams(
        queue: Arc<UpgradeQueue>,
        seams: UpgradeWorkerSeams,
        tracker: Option<Arc<AcquisitionTracker>>,
        attempts: Option<Arc<QualityUpgradeStore>>,
        settings: Option<Arc<SettingsStore>>,
    ) -> Self {
        UpgradeWorker {
            queue,
            tracker,
            attempts,
            settings,
            seams,
            running: Mutex::new(Vec::new()),
            picks: None,
            gate_parts: None,
            fix_observer: OnceLock::new(),
        }
    }

    /// Jobs this worker is running now.
    pub fn running(&self) -> usize {
        self.running
            .lock()
            .iter()
            .filter(|task| !task.is_finished())
            .count()
    }

    /// One pass: queued jobs started while there is room, then waiting jobs back in the queue
    /// once a source can search, then the jobs Mornye's check kept back once Mornye may try
    /// again, each set started too. Whether a source can search, and Mornye's checks, are read
    /// only after the first start, so a slow Mornye never holds up a song that is ready to go.
    /// Answers how many it started.
    pub async fn tick(self: &Arc<Self>, ct: &CancellationToken) -> usize {
        let mut started = self.start_queued(ct);
        if self.queue.any_waiting() {
            if let Some(parts) = &self.gate_parts {
                for target in self.queue.folder_waits() {
                    match parts.gate.last_answer(target) {
                        LastAnswer::Pass | LastAnswer::NoGuard => {
                            if self.queue.requeue_folder(target) > 0 {
                                started += self.start_queued(ct);
                            }
                        }
                        LastAnswer::Unknown | LastAnswer::Wait { .. } => {
                            parts.gate.ensure_probe_loops_started(TargetSet::single(target));
                        }
                    }
                }
            }
            if !(self.seams.soulseek_offline)().await && self.queue.requeue() > 0 {
                started += self.start_queued(ct);
            }
            let passing = self.mornye_passing().await;
            if self.queue.release_mornye(&passing, Utc::now()) > 0 {
                started += self.start_queued(ct);
            }
        }
        started
    }

    /// Starts queued jobs while there is room. Answers how many it started.
    fn start_queued(self: &Arc<Self>, ct: &CancellationToken) -> usize {
        let mut started = 0;
        self.running.lock().retain(|task| !task.is_finished());
        while (self.running() as i64) < i64::from((self.seams.width)()) {
            let Some(job) = self.queue.take_next() else {
                break;
            };
            let worker = self.clone();
            let ct = ct.clone();
            let run = tokio::spawn(async move {
                tokio::select! {
                    _ = worker.run_job(job) => {}
                    // Stopped mid-job: the job stays working, and the next start queues it again.
                    _ = ct.cancelled() => {}
                }
            });
            self.running.lock().push(run);
            started += 1;
        }
        started
    }

    /// The jobs Mornye's check kept that may go back now, all at once: a read shows their checks
    /// passing, or the Mornye that paused is switched off or moved. Each comes with the hold that
    /// was judged. Which of the others goes back alone once its pause ends is decided by the queue
    /// as it stands after this.
    async fn mornye_passing(&self) -> HashMap<String, MornyeHold> {
        let holds = self.queue.mornye_holds();
        let mut released = HashMap::new();
        if holds.is_empty() {
            return released;
        }
        // One answer per Mornye and set of checks.
        let mut judged: Vec<((String, Vec<String>), bool)> = Vec::new();
        for (id, hold) in &holds {
            let key = (hold.url.clone(), hold.labels.clone());
            let known = judged
                .iter()
                .find(|(seen, _)| *seen == key)
                .map(|(_, over)| *over);
            let over = match known {
                Some(over) => over,
                None => {
                    let over = (self.seams.mornye_hold_over)(hold.clone()).await;
                    judged.push((key, over));
                    over
                }
            };
            if over {
                released.insert(id.clone(), hold.clone());
            }
        }
        released
    }

    /// Waits for every job started so far. Only tests need it.
    pub async fn drain(&self) {
        let running: Vec<JoinHandle<()>> = std::mem::take(&mut *self.running.lock());
        for task in running {
            let _ = task.await;
        }
    }

    async fn run_job(self: Arc<Self>, mut job: UpgradeJob) {
        if let Err(e) = self.try_run_job(&mut job).await {
            let err_text = e.to_string();
            warn!("Higher quality for {} failed: {err_text}", job.navidrome_id);
            self.queue.update(&job.navidrome_id, |j| {
                j.state = UpgradeStates::FAILED.to_string();
                j.detail = Some(err_text.clone());
            });
            if let (Some(fix), Some(observer)) = (&job.fix, self.fix_observer.get()) {
                observer.on_fix_finished(
                    &job.navidrome_id,
                    fix,
                    UpgradeStates::FAILED,
                    Some(&err_text),
                );
            }
        }
    }

    async fn try_run_job(&self, job: &mut UpgradeJob) -> anyhow::Result<()> {
        if job.title.is_none()
            && let Some(song) = (self.seams.describe)(job.navidrome_id.clone()).await
        {
            self.queue.update(&job.navidrome_id, |j| {
                j.title = Some(song.title.clone());
                j.artist = Some(song.artist.clone());
                j.album = Some(song.album.clone());
                j.suffix = Some(song.suffix.clone());
            });
            job.title = Some(song.title);
            job.artist = Some(song.artist);
            job.album = Some(song.album);
        }

        let queue = self.queue.clone();
        let tracker = self.tracker.clone();
        let picks = self.picks.clone();
        let followed = job.clone();
        // One pick for the whole job, so the one pinned is the one let go below.
        let pick = job.pick.clone().map(Arc::new);
        let acquired: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        // The job's own turn at its replacement's row: its verdict, not the chain's, ends it.
        let turn: Arc<Mutex<Option<Attempt>>> = Arc::new(Mutex::new(None));
        // A copy picked for a song the person said is the wrong version replaces it as Wrong
        // version does; every other job is Better quality.
        let wrong_version = pick.as_ref().is_some_and(|pick| pick.wrong_version);
        let action = if let Some(fix) = &job.fix {
            fix.issue.library_action()
        } else if wrong_version {
            LibraryAction::WrongVersion
        } else {
            LibraryAction::BetterQuality
        };
        // The job runs as the caller that queued it, gated by the settings as they are now.
        let saved = self
            .settings
            .as_ref()
            .map(|settings| settings.current().library_actions.clone())
            .unwrap_or_default();
        let policy = LibraryActionPolicy::for_run(&queued_job_caller(job), &saved);
        let mut request = LibraryActionRequest::new(action, &job.navidrome_id, &job.requested_by, policy);
        request.picked = wrong_version;
        if let Some(fix) = &job.fix {
            let mut spec = fix.to_fix_spec();
            if let Some(observer) = self.fix_observer.get() {
                spec.progress_cb = observer.on_fix_started(&job.navidrome_id, fix);
            }
            request.fix_spec = Some(Arc::new(spec));
            request.edit_scope = fix.edit_scope();
            request.by_person = true;
        }
        // A replacement Octo started after someone's download (a heart's, a recheck's, a family
        // request's) names them on its record only as Show who asked shows them. A job the person
        // queued, and a copy they picked themselves, is their own act and keeps their name, as
        // does every job of a runner with no settings.
        if job.pick.is_none()
            && matches!(job.origin.as_str(), "heart" | "recheck" | "request")
            && let Some(settings) = &self.settings
        {
            request.journal_name =
                JournalName::Shown(shown_one(&settings.current(), Some(job.requested_by.as_str())));
        }
        let (pinned, heard, held_turn) = (pick.clone(), acquired.clone(), turn.clone());
        request.on_replacement_queued = Some(Arc::new(move |provider: &str, external_id: &str| {
            *heard.lock() = Some(external_id.to_string());
            queue.update(&followed.navidrome_id, |j| {
                j.acquisition_key = Some(format!("{provider}:{external_id}"));
            });
            // A copy picked in Find songs is fetched as it is, with no search.
            if let (Some(pick), Some(picks)) = (&pinned, &picks) {
                picks.pin(external_id, pick.clone());
            }
            // The tracker follows only rows that were opened, so the replacement gets one. It
            // carries the library song's id, so the apps draw that song's cover on it.
            if let Some(tracker) = &tracker {
                tracker.begin_kind(
                    provider,
                    external_id,
                    Some(&followed.navidrome_id),
                    Some(&followed.requested_by),
                    followed.artist.as_deref(),
                    followed.title.as_deref(),
                    followed.album.as_deref(),
                    acquisition_kinds::UPGRADE,
                );
                // The upgrade speaks for its own person alone: someone else's want of the same
                // song is theirs to end.
                *held_turn.lock() = tracker.attempt_for(
                    provider,
                    external_id,
                    std::slice::from_ref(&followed.requested_by),
                );
                let note = match &pinned {
                    Some(chosen) => format!("Getting {}", chosen.describe()),
                    None => format!(
                        "Your copy is {}; looking for a lossless one",
                        followed
                            .suffix
                            .as_deref()
                            .map_or_else(|| "lossy".to_string(), dotnet::to_upper_invariant)
                    ),
                };
                tracker.log(
                    provider,
                    external_id,
                    acquisition_event_kinds::NOTE,
                    &note,
                    Some("Your copy stays until the new one passes every check"),
                );
            }
        }));
        request.only_source = pick.as_ref().map(|only| {
            if only.is_soulseek() {
                DownloadSource::Soulseek
            } else {
                DownloadSource::Lidarr
            }
        });
        request.picked_id = pick.as_deref().map(pick_identity);
        request.anyway = pick.as_ref().and_then(|only| only.anyway.clone());
        let outcome = (self.seams.apply)(request).await;
        // A pick the replacement never used (it joined another download, or found the song
        // needed nothing) is let go with the job, not left for a later download.
        let acquired = acquired.lock().clone();
        if let (Some(acquired), Some(unused), Some(picks)) = (&acquired, &pick, &self.picks) {
            picks.forget(acquired, unused);
        }
        let outcome = outcome?;

        let state = Self::state_for(&outcome);
        let result = if state == UpgradeStates::UPGRADED {
            let outcome_copy = outcome.clone();
            let job_copy = job.clone();
            let settings = self.settings.clone();
            let acoust_id_on = (self.seams.acoust_id_on)();
            tokio::task::spawn_blocking(move || {
                build_report(settings.as_deref(), acoust_id_on, &outcome_copy, &job_copy)
            })
            .await
            .ok()
        } else {
            None
        };
        let folder_wait = outcome.state == LibraryActionState::FolderUnavailable;
        let mornye_check = LibraryActionCodes::waits_on_mornye(outcome.code.as_deref());
        let detail = match state {
            UpgradeStates::WAITING if folder_wait => outcome.detail.clone().or_else(|| {
                Some(
                    if outcome.code.as_deref() == Some(LibraryActionCodes::POOL_FOLDER_UNAVAILABLE) {
                        "Waiting for the members folder".to_string()
                    } else {
                        "Waiting for the music folder".to_string()
                    },
                )
            }),
            UpgradeStates::WAITING if mornye_check => outcome.detail.clone(),
            UpgradeStates::WAITING if outcome.code.as_deref() == Some(LibraryActionCodes::MORNYE_OUT) => {
                Some("Waiting for Mornye, which is not answering or cannot download now".to_string())
            }
            UpgradeStates::WAITING => Some("Waiting for Soulseek".to_string()),
            UpgradeStates::UPGRADED if result.as_ref().is_some_and(|r| r.after.is_some()) => {
                let result = result.as_ref().expect("checked above");
                Some(format!(
                    "Now {}{}, was {}{}.",
                    result.after.as_deref().unwrap_or(""),
                    size(result.after_bytes),
                    result
                        .before
                        .clone()
                        .or_else(|| job.suffix.as_deref().map(dotnet::to_upper_invariant))
                        .unwrap_or_default(),
                    size(result.before_bytes)
                ))
            }
            // A copy someone picked that did not go in: what stopped it, in plain words.
            UpgradeStates::NOT_FOUND | UpgradeStates::SKIPPED | UpgradeStates::FAILED
                if job.pick.is_some() =>
            {
                Some(Self::pick_not_taken(outcome.detail.as_deref()))
            }
            UpgradeStates::NOT_FOUND if job.fix.is_some() => {
                Some("Could not find a working replacement copy right now. Your copy is unchanged.".to_string())
            }
            UpgradeStates::NOT_FOUND => Some(format!(
                "No lossless copy of this song on {} right now. Your copy is unchanged.",
                (self.seams.source_name)()
            )),
            _ => outcome.detail.clone(),
        };
        // The replacement's row ends as the verdict says: a wait for Soulseek or Mornye leaves it
        // open with that line, a landing is the pipeline's to end, and any other verdict fails it
        // with the verdict's words.
        if let Some(turn) = turn.lock().take() {
            match state {
                UpgradeStates::UPGRADED => turn.withdraw(),
                UpgradeStates::WAITING => turn.later(detail.as_deref().unwrap_or("Waiting for Soulseek")),
                _ => turn.failed(detail.as_deref().unwrap_or("Your copy is unchanged")),
            }
        }
        // The verdict comes after the download's own row has ended, so it is a line of its own.
        if let (Some(acquired), Some(tracker)) = (&acquired, &self.tracker) {
            let text = match state {
                UpgradeStates::UPGRADED => "Took the place of your old copy",
                _ if job.pick.is_some()
                    && state != UpgradeStates::UPGRADED
                    && state != UpgradeStates::WAITING =>
                {
                    "The copy you picked did not go in; your copy was kept"
                }
                UpgradeStates::NOT_FOUND => "No lossless copy found; your copy is unchanged",
                UpgradeStates::WAITING if folder_wait => {
                    if outcome.code.as_deref() == Some(LibraryActionCodes::POOL_FOLDER_UNAVAILABLE) {
                        "Waiting for the members folder"
                    } else {
                        "Waiting for the music folder"
                    }
                }
                UpgradeStates::WAITING if mornye_check => "Waiting for Mornye's check",
                UpgradeStates::WAITING => "Waiting for Soulseek",
                UpgradeStates::REHEARSED => "Only rehearsed; nothing changed",
                _ => "Your copy is unchanged",
            };
            let verdict = match result
                .as_ref()
                .and_then(|r| r.after.as_deref().map(|now| (r, now)))
            {
                Some((result, now)) if state == UpgradeStates::UPGRADED => Some(format!(
                    "Now {now}{}, was {}{}",
                    size(result.after_bytes),
                    result
                        .before
                        .clone()
                        .or_else(|| job.suffix.as_deref().map(dotnet::to_upper_invariant))
                        .unwrap_or_default(),
                    size(result.before_bytes)
                )),
                _ => user_safe(outcome.detail.as_deref()),
            };
            tracker.log(
                SoulseekMetadataService::PROVIDER_NAME,
                acquired,
                if state == UpgradeStates::UPGRADED {
                    acquisition_event_kinds::DONE
                } else {
                    acquisition_event_kinds::NOTE
                },
                text,
                verdict.as_deref(),
            );
        }
        let hold = outcome
            .mornye_wait
            .as_deref()
            .filter(|_| state == UpgradeStates::WAITING)
            .map(MornyeHold::of);
        // A scout's try is known: it failed again (the others now wait for its new pause), or it
        // ended any other way (the others go back once a read shows the check passing, or their
        // pause ends with the next scout).
        let wait_code = if state == UpgradeStates::WAITING {
            outcome
                .code
                .clone()
                .or_else(|| folder_wait.then(|| LibraryActionCodes::MUSIC_FOLDER_UNAVAILABLE.to_string()))
        } else {
            None
        };
        let detail_for_observer = detail.clone();
        self.queue.finish_run(&job.navidrome_id, |j| {
            j.state = state.to_string();
            j.result = result;
            j.detail = detail;
            j.wait = wait_code;
            j.mornye_hold = hold;
        });
        if let (Some(fix), Some(observer)) = (&job.fix, self.fix_observer.get()) {
            observer.on_fix_finished(
                &job.navidrome_id,
                fix,
                state,
                detail_for_observer.as_deref(),
            );
        }
        if state == UpgradeStates::NOT_FOUND
            && let (Some(key), Some(attempts)) = (&job.attempt_key, &self.attempts)
        {
            let attempt = QualityUpgradeAttempt {
                at_utc: Utc::now(),
                outcome: outcome.state.name().to_string(),
                detail: outcome.detail.clone(),
            };
            attempts.update(|s| s.attempts.set(key.clone(), attempt));
        }
        info!(
            "Higher quality for {} ('{} - {}') by {}: {state} - {}",
            job.navidrome_id,
            job.artist.as_deref().unwrap_or(""),
            job.title.as_deref().unwrap_or(""),
            job.requested_by,
            outcome.detail.as_deref().unwrap_or("")
        );
        Ok(())
    }

    /// The proof for a replacement that went in: both files described from their own headers,
    /// the checks the new one passed to get there, and where the original waits. Never fails: a
    /// file that cannot be read is simply not described.
    pub fn report(&self, outcome: &LibraryActionOutcome, job: &UpgradeJob) -> UpgradeResult {
        build_report(
            self.settings.as_deref(),
            (self.seams.acoust_id_on)(),
            outcome,
            job,
        )
    }

    /// Why a copy someone picked did not take their song's place, ending with what happened to
    /// theirs: "The copy you picked did not replace yours: it was the wrong recording. Your copy
    /// was kept."
    pub fn pick_not_taken(detail: Option<&str>) -> String {
        if detail == Some(LibraryActionExecutor::SAME_AS_REJECTED) {
            return LibraryActionExecutor::SAME_AS_REJECTED.to_string();
        }
        let why = user_safe(detail).unwrap_or_default();
        let why = why.split(", so nothing changed").next().unwrap_or("").trim();
        let why = why.trim_end_matches('.');
        let why = why
            .strip_prefix("The replacement ")
            .map_or_else(|| why.to_string(), |rest| format!("it {rest}"));
        if why.is_empty() {
            "The copy you picked did not replace yours. Your copy was kept.".to_string()
        } else {
            let mut chars = why.chars();
            let first = chars
                .next()
                .map(|c| c.to_lowercase().collect::<String>())
                .unwrap_or_default();
            let why = if why.starts_with("Octo") || why.starts_with("Soulseek") || why.starts_with("Lidarr") {
                why.clone()
            } else {
                format!("{first}{}", chars.as_str())
            };
            format!("The copy you picked did not replace yours: {why}. Your copy was kept.")
        }
    }

    /// How an action's outcome reads as a job state. On the reason code, never the words.
    pub fn state_for(outcome: &LibraryActionOutcome) -> &'static str {
        match (outcome.state, outcome.code.as_deref()) {
            (LibraryActionState::Applied, _) => UpgradeStates::UPGRADED,
            (LibraryActionState::Rehearsed, _) => UpgradeStates::REHEARSED,
            (LibraryActionState::FolderUnavailable, _) => UpgradeStates::WAITING,
            (
                _,
                Some(
                    LibraryActionCodes::SOULSEEK_OFFLINE
                    | LibraryActionCodes::MORNYE_OUT
                    | LibraryActionCodes::MORNYE_CHECK
                    | LibraryActionCodes::MORNYE_KEPT,
                ),
            ) => UpgradeStates::WAITING,
            (_, Some(LibraryActionCodes::NO_REPLACEMENT)) => UpgradeStates::NOT_FOUND,
            (LibraryActionState::Skipped, _) => UpgradeStates::SKIPPED,
            _ => UpgradeStates::FAILED,
        }
    }

    /// The worker loop, until the host stops.
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        while !stopping.is_cancelled() {
            // Per-tick catch: a tick that panics is logged and the loop goes on.
            let tick = std::panic::AssertUnwindSafe(self.tick(&stopping))
                .catch_unwind()
                .await;
            if tick.is_err() {
                error!("Upgrade queue tick failed");
            }
            tokio::select! {
                _ = tokio::time::sleep(Self::TICK_EVERY) => {}
                _ = stopping.cancelled() => break,
            }
        }
        Ok(())
    }
}

fn build_report(
    settings: Option<&SettingsStore>,
    acoust_id_on: bool,
    outcome: &LibraryActionOutcome,
    job: &UpgradeJob,
) -> UpgradeResult {
    let settings = settings.map_or_else(SoulseekSettings::default, |s| s.current().soulseek.clone());
    let mut result = UpgradeResult {
        new_file: outcome.new_path.as_deref().map(file_name),
        kept_at: outcome.quarantine_path.as_deref().map(kept_folder),
        seconds: job.started_utc.map(|started| {
            let elapsed = (Utc::now() - started).num_microseconds().unwrap_or(i64::MAX) as f64 / 1e6;
            dotnet::round(elapsed, 0)
        }),
        ..Default::default()
    };
    (result.after, result.after_bytes) = AudioSummary::describe(outcome.new_path.as_deref());
    (result.before, result.before_bytes) = AudioSummary::describe(outcome.quarantine_path.as_deref());
    // Every replacement is held to these before it may take the original's place. One the
    // person said to take whatever its quality is held to the song they picked it as.
    let anyway = job.pick.as_ref().is_some_and(|pick| pick.anyway.is_some());
    result.checks.push(
        if anyway {
            "the length of the song you picked"
        } else {
            "the same length"
        }
        .to_string(),
    );
    if settings.verify_downloads {
        if acoust_id_on {
            result.checks.push("AcoustID: the same recording".to_string());
        } else if job.pick.is_none() && job.fix.is_none() {
            // A picked copy skips the sound comparison, so it claims none.
            result
                .checks
                .push("Same recording by sound (no AcoustID account)".to_string());
        }
    }
    if anyway {
        result
            .checks
            .push("no quality check: you said to replace yours anyway".to_string());
    } else if settings.detect_transcodes {
        result
            .checks
            .push("the spectrum: really lossless, not a converted MP3".to_string());
    }
    result
}

/// Stable identity for a Find songs pick so distinct picks open distinct action rows.
fn pick_identity(pick: &PickedCopy) -> String {
    if pick.is_soulseek() {
        format!(
            "slsk:{}:{}",
            pick.peer.as_deref().unwrap_or(""),
            pick.file.as_deref().unwrap_or("")
        )
    } else {
        format!(
            "lidarr:{}:{}",
            pick.release_guid.as_deref().unwrap_or(""),
            pick.indexer_id.unwrap_or(0)
        )
    }
}

/// Everything after the last separator.
fn file_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// The directory: everything before the last separator (and any separators right before it), the
/// root kept; None for the root itself.
fn directory_name(path: &str) -> Option<String> {
    if path.is_empty() || path == "/" {
        return None;
    }
    match path.rfind('/') {
        None => Some(String::new()),
        Some(last) => {
            let head = path[..last].trim_end_matches('/');
            Some(if head.is_empty() && path.starts_with('/') {
                "/".to_string()
            } else {
                head.to_string()
            })
        }
    }
}

// ".octo-trash/2026-10-03", the part of the quarantine path a person can find again.
fn kept_folder(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').filter(|p| !p.is_empty()).collect();
    match parts
        .iter()
        .position(|p| p.starts_with('.') && dotnet::to_lower_invariant(p).contains("trash"))
    {
        Some(trash) if trash < parts.len() => parts[trash..parts.len() - 1].join("/"),
        _ => directory_name(path).unwrap_or_else(|| path.to_string()),
    }
}

fn size(bytes: Option<i64>) -> String {
    match bytes {
        Some(bytes) if bytes > 0 => format!(", {} MB", fixed_one(bytes as f64 / 1_048_576.0)),
        _ => String::new(),
    }
}

/// The custom format `"0.0"`: always one decimal.
fn fixed_one(value: f64) -> String {
    let text = dotnet::format_optional_decimals(value, 1);
    if text.contains('.') {
        text
    } else {
        format!("{text}.0")
    }
}

/// A file described from its own header: "FLAC 16-bit 44.1 kHz" or "MP3 320 kbps".
pub struct AudioSummary;

impl AudioSummary {
    const LOSSLESS: [&'static str; 7] = ["flac", "wav", "aiff", "aif", "alac", "ape", "wv"];

    pub fn describe(path: Option<&str>) -> (Option<String>, Option<i64>) {
        let Some(path) = path.filter(|p| !p.is_empty()) else {
            return (None, None);
        };
        let Ok(metadata) = std::fs::metadata(path) else {
            return (None, None);
        };
        if !metadata.is_file() {
            return (None, None);
        }
        let bytes = metadata.len() as i64;
        let format = dotnet::to_upper_invariant(&extension(path));
        if let Ok(tagged) = with_file_lock(path, || lofty::read_from_path(path)) {
            use lofty::file::AudioFile;
            let properties = tagged.properties();
            let bits = properties.bit_depth().map_or(0, i32::from);
            let rate = properties.sample_rate().unwrap_or(0);
            if Self::LOSSLESS.iter().any(|l| dotnet::eq_ignore_case(l, &format)) && bits > 0 && rate > 0 {
                let khz = dotnet::format_optional_decimals(f64::from(rate) / 1000.0, 1);
                return (Some(format!("{format} {bits}-bit {khz} kHz")), Some(bytes));
            }
            if let Some(bitrate) = properties.audio_bitrate().filter(|b| *b > 0) {
                return (Some(format!("{format} {bitrate} kbps")), Some(bytes));
            }
        }
        // Unreadable: the format from the name is still worth saying.
        (Some(format), Some(bytes))
    }

    pub fn describe_with_pass(
        passes: &PassSet,
        path: Option<&str>,
    ) -> Result<(Option<String>, Option<i64>), GatedFsError> {
        let Some(path) = path.filter(|p| !p.is_empty()) else {
            return Ok((None, None));
        };
        let stat = match gated_fs::stat(passes, path) {
            Ok(st) if st.is_file() => st,
            Ok(_) => return Ok((None, None)),
            Err(err) if err.is_not_found() => return Ok((None, None)),
            Err(err) => return Err(err),
        };
        let bytes = stat.len() as i64;
        let format = dotnet::to_upper_invariant(&extension(path));
        let tagged = with_file_lock(path, || match gated_fs::open_read(passes, path) {
            Ok(mut file) => Ok(lofty::read_from(&mut file).ok()),
            Err(err) if err.is_not_found() => Ok(None),
            Err(err) => Err(err),
        })?;
        if let Some(tagged) = tagged {
            use lofty::file::AudioFile;
            let properties = tagged.properties();
            let bits = properties.bit_depth().map_or(0, i32::from);
            let rate = properties.sample_rate().unwrap_or(0);
            if Self::LOSSLESS.iter().any(|l| dotnet::eq_ignore_case(l, &format)) && bits > 0 && rate > 0 {
                let khz = dotnet::format_optional_decimals(f64::from(rate) / 1000.0, 1);
                return Ok((Some(format!("{format} {bits}-bit {khz} kHz")), Some(bytes)));
            }
            if let Some(bitrate) = properties.audio_bitrate().filter(|b| *b > 0) {
                return Ok((Some(format!("{format} {bitrate} kbps")), Some(bytes)));
            }
        }
        Ok((Some(format), Some(bytes)))
    }
}

/// The extension without its dot, or empty.
fn extension(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rfind('.') {
        Some(dot) if dot + 1 < name.len() => name[dot + 1..].trim_start_matches('.').to_string(),
        _ => String::new(),
    }
}

/// What reading a kept file's AcoustID answer again came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reread {
    /// AcoustID did not answer: nothing changes until the next event.
    Busy,
    /// R stays as the heart had it: a copy is accepted by its own clear reading against R, or as
    /// the very master the kept file is, then tagged `tag` with only the `codes` its sound proved.
    Stays { tag: Option<String>, codes: Vec<String> },
    /// What played was this recording: R becomes it.
    Became { r: HeardRecording, tag: Option<String> },
    /// Nothing proves which recording the kept file is: only the very master it is can replace it.
    OnlyHeardOrMaster,
    /// The kept file is another song than the one hearted: nothing is tried for it, its video is
    /// refused for the song, and the heart holds for a play.
    AnotherSong,
    /// Nothing to read it by: no print was kept with it, or AcoustID is off.
    Unread,
    /// The kept file is the version Octo plays, and its reading proves nothing of it: nobody heard
    /// it, so a copy is accepted only by its own clear reading against R.
    ByRAlone,
}

impl Reread {
    /// Whether a search for a better copy can succeed against this: only when a copy can be
    /// accepted by more than the kept file's own master, which the heart's chain already looked
    /// for when it kept it.
    pub fn can_succeed(&self) -> bool {
        matches!(
            self,
            Reread::Stays { .. } | Reread::Became { .. } | Reread::ByRAlone
        )
    }
}

/// Starts the search for a better copy of one kept file.
pub type KeptUpgrade = Arc<dyn Fn(LocalSongMapping) -> BoxFuture<'static, ()> + Send + Sync>;

/// Holds a song's heart for these people "not yet proven", with this line: the provider, the
/// song's id, the people and the line.
pub type HoldHeart = Arc<dyn Fn(&str, &str, &[String], &str) + Send + Sync>;

/// The holds a person waits on ("not yet proven" hearts and hearted albums' held tracks), each by
/// its key with since when it waits.
pub type WaitingHolds = Arc<dyn Fn() -> Vec<(String, DateTime<Utc>)> + Send + Sync>;

/// Checks one hold again by its key.
pub type RecheckHold = Arc<dyn Fn(&str) + Send + Sync>;

/// One item a heart's proof may check again.
enum Recheckable {
    Kept(Box<LocalSongMapping>),
    Held(String),
}

/// Files kept as heard or kept anyway, checked again on the events tied to work: a play or a heart
/// of the song, a heart AcoustID's clear reading accepts, and the person's own Retry. Each check sends one
/// lookup of the print kept with the file (no `fpcalc`), reads it as what was heard is read, and
/// only when a better copy could then be proven starts the search for one, whatever the weekly
/// upgrade's settings and however recently it last tried. A check that finds nothing new fetches
/// nothing. Each proof checks the one item of every kind (kept files, hearts held "not yet proven"
/// and hearted albums' held tracks) checked longest ago, one pool for all three.
pub struct KeptRechecks {
    library: Arc<dyn ILocalLibraryService>,
    acoust_id: Arc<AcoustIdClient>,
    settings: Arc<SettingsStore>,
    registry: Arc<ExternalIdRegistry>,
    upgrade: std::sync::OnceLock<KeptUpgrade>,
    /// How a heart whose kept file is another song is held for a play.
    hold: std::sync::OnceLock<HoldHeart>,
    /// What MusicBrainz is asked when R becomes the recording that played: its same-note
    /// duplicates.
    music_brainz: std::sync::OnceLock<(Arc<MusicBrainzClient>, Arc<dyn CatalogQuestions>)>,
    /// Where a kept file's own print waits as the sample its replacements are compared with.
    samples: std::sync::OnceLock<Arc<HeardSamples>>,
    /// The holds a person waits on, and how one is checked again.
    holds: std::sync::OnceLock<(WaitingHolds, RecheckHold)>,
    /// When each item was last checked, by its kind and key, in the order of checks.
    checked: Mutex<std::collections::HashMap<String, u64>>,
    turn: std::sync::atomic::AtomicU64,
    /// What the last check of each kept file read, taken by the search it started, so the
    /// search sends no second lookup.
    read: Mutex<std::collections::HashMap<String, Reread>>,
}

impl KeptRechecks {
    pub fn new(
        library: Arc<dyn ILocalLibraryService>,
        acoust_id: Arc<AcoustIdClient>,
        settings: Arc<SettingsStore>,
        registry: Arc<ExternalIdRegistry>,
    ) -> Self {
        KeptRechecks {
            library,
            acoust_id,
            settings,
            registry,
            upgrade: std::sync::OnceLock::new(),
            hold: std::sync::OnceLock::new(),
            music_brainz: std::sync::OnceLock::new(),
            samples: std::sync::OnceLock::new(),
            holds: std::sync::OnceLock::new(),
            checked: Mutex::new(std::collections::HashMap::new()),
            turn: std::sync::atomic::AtomicU64::new(0),
            read: Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// How a search for a better copy is started. Once only.
    pub fn use_upgrade(&self, upgrade: KeptUpgrade) {
        let _ = self.upgrade.set(upgrade);
    }

    /// How a heart is held "not yet proven" when its kept file turns out to be another song.
    /// Once only.
    pub fn use_hold(&self, hold: HoldHeart) {
        let _ = self.hold.set(hold);
    }

    /// MusicBrainz, for the recordings it files under a recording's own codes with its note.
    /// Once only.
    pub fn use_music_brainz(&self, client: Arc<MusicBrainzClient>, catalog: Arc<dyn CatalogQuestions>) {
        let _ = self.music_brainz.set((client, catalog));
    }

    /// Where a kept file's own print is stored as the sample proof 2 compares its replacements
    /// with, and where files are printed. Once only.
    pub fn use_samples(&self, samples: Arc<HeardSamples>) {
        let _ = self.samples.set(samples);
    }

    /// AcoustID cannot be asked now: no key is usable.
    pub fn keyless(&self) -> bool {
        !self.acoust_id.is_on()
    }

    /// The whole raw print of `path` (every item of the file), in the `fpcalc` queue's ordinary
    /// place. None when there is no sample store or the file cannot be printed.
    pub async fn whole_print(&self, path: &str) -> Option<Vec<u32>> {
        self.samples
            .get()?
            .raw_print(Path::new(path), 0, FpcalcClass::Other)
            .await
            .filter(|items| !items.is_empty())
    }

    /// MusicBrainz's questions at the background lane, when it is there.
    fn questions(&self) -> Option<HeartQuestions> {
        self.music_brainz
            .get()
            .map(|(client, catalog)| HeartQuestions::new(client.clone(), catalog.clone(), Lane::Background))
    }

    /// The kept files of one outside song. Readers never wait on the initial mappings load.
    async fn kept_of(&self, provider: &str, external_id: &str) -> Vec<LocalSongMapping> {
        let candidates: Vec<LocalSongMapping> = self
            .library
            .get_mappings()
            .await
            .into_iter()
            .filter(|mapping| {
                mapping.external_provider == provider
                    && mapping.external_id == external_id
                    && rechecked(mapping)
            })
            .collect();
        if candidates.is_empty() {
            return candidates;
        }
        tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .filter(|mapping| Path::new(&mapping.local_path).is_file())
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    /// A play or a heart of the song: each of its kept files is checked again, once.
    pub async fn song_event(&self, provider: &str, external_id: &str) {
        for mapping in self.kept_of(provider, external_id).await {
            self.recheck(mapping).await;
        }
    }

    /// The holds a person waits on, and how one is checked again: they join kept files in the
    /// order a heart's proof checks items in. Once only.
    pub fn use_holds(&self, waiting: WaitingHolds, recheck: RecheckHold) {
        let _ = self.holds.set((waiting, recheck));
    }

    /// The hold `key` was checked again now, by whatever event: it goes to the back of the order.
    pub fn checked_hold(&self, key: &str) {
        self.mark(&held_item(key));
    }

    fn mark(&self, item: &str) {
        let turn = self.turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.checked.lock().insert(item.to_string(), turn);
    }

    /// A heart AcoustID's clear reading accepted: the one item checked longest ago (never before
    /// counts as longest; ties go to the one kept or held longest), of every kind at once (a file
    /// kept as heard, a heart held "not yet proven", a hearted album's held track), is checked
    /// next, so checks follow real proofs and never loop on their own answers.
    pub async fn after_a_proof(&self) {
        let (checked, turn_at) = {
            let checked = self.checked.lock();
            (
                checked.clone(),
                self.turn.load(std::sync::atomic::Ordering::SeqCst),
            )
        };
        let mappings = self.library.get_mappings().await;
        let listed = !mappings.is_empty();
        let candidates: Vec<LocalSongMapping> = mappings.into_iter().filter(rechecked).collect();
        let existing = if candidates.is_empty() {
            candidates
        } else {
            tokio::task::spawn_blocking(move || {
                candidates
                    .into_iter()
                    .filter(|mapping| Path::new(&mapping.local_path).is_file())
                    .collect()
            })
            .await
            .unwrap_or_default()
        };
        let mut items: Vec<(u64, DateTime<Utc>, Recheckable)> = existing
            .into_iter()
            .map(|mapping| {
                (
                    checked.get(&kept_item(&mapping)).copied().unwrap_or(0),
                    mapping.downloaded_at,
                    Recheckable::Kept(Box::new(mapping)),
                )
            })
            .collect();
        if let Some((waiting, _)) = self.holds.get() {
            items.extend(waiting().into_iter().map(|(key, since)| {
                (
                    checked.get(&held_item(&key)).copied().unwrap_or(0),
                    since,
                    Recheckable::Held(key),
                )
            }));
        }
        // A list read empty may be one that could not be read: it forgets nothing.
        if listed {
            self.forget_gone_items(&items, turn_at);
        }
        // A stable sort: items of one turn and one time keep their order.
        items.sort_by_key(|(turn, since, _)| (*turn, *since));
        match items.into_iter().next().map(|(_, _, item)| item) {
            Some(Recheckable::Kept(mapping)) => {
                self.recheck(*mapping).await;
            }
            Some(Recheckable::Held(key)) => {
                info!("A proof checks the held {key} again");
                self.checked_hold(&key);
                if let Some((_, recheck)) = self.holds.get() {
                    recheck(&key);
                }
            }
            None => {}
        }
    }

    /// Forgets the place in the order and the last reading of every item no longer kept or held:
    /// only `items` (the kept files and the holds a proof looks at now) and items checked since
    /// `turn_at` keep theirs.
    fn forget_gone_items(&self, items: &[(u64, DateTime<Utc>, Recheckable)], turn_at: u64) {
        let mut live = std::collections::HashSet::new();
        let mut kept = std::collections::HashSet::new();
        for (_, _, item) in items {
            match item {
                Recheckable::Kept(mapping) => {
                    live.insert(kept_item(mapping));
                    kept.insert(mapping.key());
                }
                Recheckable::Held(key) => {
                    live.insert(held_item(key));
                }
            }
        }
        self.checked
            .lock()
            .retain(|item, turn| *turn >= turn_at || live.contains(item));
        self.read.lock().retain(|key, _| kept.contains(key));
    }

    /// Checks one kept file again: one lookup, read as what was heard is read, and the search for
    /// a better copy only when one could then be proven.
    pub async fn recheck(&self, mapping: LocalSongMapping) -> Reread {
        let Some(heart) = mapping.heart.clone() else {
            return Reread::Unread;
        };
        self.mark(&kept_item(&mapping));
        let read = self.reread(&heart, &mapping.external_id).await;
        info!("Checked the kept-as-heard {} again: {read:?}", mapping.local_path);
        if read == Reread::AnotherSong {
            self.another_song(&mapping, &heart);
            return read;
        }
        if self.worth_a_search(&mapping, &heart, &read)
            && let Some(upgrade) = self.upgrade.get().cloned()
        {
            self.read.lock().insert(mapping.key(), read.clone());
            upgrade(mapping).await;
        }
        read
    }

    /// Whether a search for a better copy of a kept file could prove one: by its sound as it now
    /// reads, or, for a file kept anyway that nobody heard, against what its person has heard of the
    /// song since, whose master a copy may then be.
    fn worth_a_search(&self, mapping: &LocalSongMapping, heart: &KeptHeart, read: &Reread) -> bool {
        read.can_succeed()
            || (!heart.as_heard
                && matches!(read, Reread::OnlyHeardOrMaster | Reread::Unread)
                && heart
                    .users
                    .first()
                    .is_some_and(|user| self.registry.heard_by(&mapping.external_id, user).is_some()))
    }

    /// The kept file is another song than the one hearted: its video is refused for the song, as
    /// a heart's gate refuses what played when it was another song, and the heart holds "not yet
    /// proven" until a play of the song proves a copy. The kept file stays where it is.
    fn another_song(&self, mapping: &LocalSongMapping, heart: &KeptHeart) {
        if let Some(video) = heart.heard.as_ref().and_then(|heard| heard.source.video_id()) {
            let routing = self
                .registry
                .resolve_song(&mapping.external_id, false)
                .map(|shared| shared.snapshot());
            let artist = routing
                .as_ref()
                .and_then(|routing| routing.artist.clone())
                .unwrap_or_else(|| mapping.artist.clone());
            let title = routing
                .as_ref()
                .and_then(|routing| routing.title.clone())
                .unwrap_or_else(|| mapping.title.clone());
            info!(
                "The kept {} is another song than {artist} - {title}; its video {video} is refused for the song",
                mapping.local_path
            );
            self.registry.refuse_video(&mapping.external_id, video);
            self.registry.refuse_song_video(&artist, &title, video);
        }
        if let Some(hold) = self.hold.get() {
            hold(
                &mapping.external_provider,
                &mapping.external_id,
                &heart.users,
                another_song_line(heart),
            );
        }
    }

    /// The kept file's AcoustID answer read again, from the print kept with it, as the heart's
    /// gate reads what was heard against R. When the recording that played becomes R, R is it and
    /// its same-note duplicates, asked of MusicBrainz as the gate asks them; MusicBrainz not
    /// answering changes nothing until the next event. A kept file that is the version Octo plays
    /// (`server_made`) is read as the gate reads Octo's own record: another recording than the
    /// catalog's, unless a person chose its video, and a reading that proves nothing, leave it to
    /// R alone.
    pub async fn reread(&self, heart: &KeptHeart, external_id: &str) -> Reread {
        let (Some(print), Some(seconds)) = (heart.print.as_deref(), heart.seconds) else {
            return Reread::Unread;
        };
        let r = heart.recording.clone().unwrap_or_default();
        let min = self.settings.current().soulseek.effective_min_score_fraction();
        let outcome = self
            .acoust_id
            .lookup_answer(LookupClass::Bulk, print, seconds)
            .await;
        let made = heart.server_made;
        match read_heard_answer(&outcome, &r, min) {
            HeardAnswerReading::Becomes(_)
                if made && !r.ids.is_empty() && !self.chosen(heart, external_id) =>
            {
                Reread::ByRAlone
            }
            HeardAnswerReading::OnlyHeardOrMaster if made => Reread::ByRAlone,
            HeardAnswerReading::Busy => Reread::Busy,
            HeardAnswerReading::NeedsClip => Reread::Unread,
            HeardAnswerReading::AnotherSong => Reread::AnotherSong,
            HeardAnswerReading::RStays { tag } => {
                let codes = match (&tag, &outcome) {
                    (Some(id), AcoustIdOutcome::Answered(answer)) => heard_codes(answer, id),
                    _ => Vec::new(),
                };
                Reread::Stays { tag, codes }
            }
            HeardAnswerReading::Becomes(dominant) => match &outcome {
                AcoustIdOutcome::Answered(answer) => {
                    let questions = self.questions();
                    match became_with_duplicates(questions.as_ref(), answer, &dominant, &r, min).await {
                        Ok((r, tag)) => Reread::Became { r, tag },
                        Err(_) => Reread::Busy,
                    }
                }
                _ => Reread::OnlyHeardOrMaster,
            },
            HeardAnswerReading::OnlyHeardOrMaster => Reread::OnlyHeardOrMaster,
        }
    }

    /// Whether a person chose, for the song under `external_id`, the video the kept file was
    /// streamed from.
    fn chosen(&self, heart: &KeptHeart, external_id: &str) -> bool {
        let Some(video) = heart.heard.as_ref().and_then(|heard| heard.source.video_id()) else {
            return false;
        };
        self.registry
            .resolve_song(external_id, false)
            .is_some_and(|routing| {
                matches!(
                    self.registry.pick_for(&routing.snapshot()),
                    PickState::Person(chosen) if chosen.video == video
                )
            })
    }

    /// The kept file's own print stored as its sample, so proof 2 compares each replacement with
    /// the kept file itself: the print kept with it, read back into its items. A file whose print
    /// was not kept, or whose sample is stored already, is left to proof 2, which prints the file.
    fn keep_reference(&self, heart: &KeptHeart, sample_id: &str) {
        let (Some(samples), Some(print)) = (self.samples.get(), heart.print.as_deref()) else {
            return;
        };
        if samples
            .prints(sample_id)
            .is_some_and(|prints| !prints.raw.is_empty())
        {
            return;
        }
        let Some(raw) = compressed_print::decompress(print).filter(|raw| !raw.is_empty()) else {
            return;
        };
        let mut prints = HeardPrints {
            raw,
            compressed: print.to_string(),
            seconds: 0,
            whole: false,
            reaches_end: false,
        };
        prints.seconds = prints.covered_seconds().round() as i32;
        samples.store(sample_id, &prints, None);
    }

    /// The gate a replacement of a kept file is judged by, so nothing short of a proof replaces
    /// it: A1 against R as it now reads, or A2 against the kept file, which is the heard audio,
    /// with proof 2 against the kept file too. For a file kept anyway (not heard), the heard audio
    /// is the hearting person's latest play of the song, and with none only A1 accepts. A kept
    /// file that is another song refuses its video and holds the heart, as a check of it does.
    /// While AcoustID cannot be asked every kept file answers `NotKept`, and a reading cached
    /// from an earlier keyed time is dropped: its replacement then meets the executor's own
    /// whole-sound comparison, which a gate from a short clip would skip.
    pub async fn gate_for(&self, original_path: &str, requester: &str) -> KeptFor {
        let wanted = get_full_path(original_path);
        let Some(mapping) = self.library.get_mappings().await.into_iter().find(|mapping| {
            (mapping.heart.is_some() || mapping.kept_unproven())
                && dotnet::eq_ignore_case(&get_full_path(&mapping.local_path), &wanted)
        }) else {
            return KeptFor::NotKept;
        };
        if self.keyless() {
            self.read.lock().remove(&mapping.key());
            return KeptFor::NotKept;
        }
        let heart = mapping.heart.clone().unwrap_or_default();
        let user = heart
            .users
            .first()
            .cloned()
            .unwrap_or_else(|| requester.to_string());
        // Heard: the kept file's print covered `heart.seconds`; expected: a heart's kept file's own
        // length, which the better copy must match. A file kept by its person with nothing proven
        // vouches for no length: the download works its expectation out from the catalog.
        let kept_by_you = !heart.as_heard
            && mapping
                .proof_mark
                .as_deref()
                .is_some_and(|mark| mark.starts_with("kept by you"));
        let expected = if mapping.heart.is_some() && !kept_by_you {
            let local_path = mapping.local_path.clone();
            let seconds = tokio::task::spawn_blocking(move || {
                open_tags(&local_path)
                    .ok()
                    .map(|file| file.duration_seconds())
                    .filter(|seconds| *seconds > 0)
                    .and_then(|seconds| u32::try_from(seconds).ok())
            })
            .await
            .ok()
            .flatten();
            ExpectedSeconds::of(seconds)
        } else {
            ExpectedSeconds::NotComputed
        };
        let mut gate = HeartGate {
            user: user.clone(),
            origin: AcquisitionOrigin::Heart,
            r: heart.recording.clone(),
            heard: None,
            heard_seconds: heart.seconds,
            expected_seconds: expected,
            legacy_heard_seconds: None,
            keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
            reading: HeardReading::RStays { tag: None },
        };
        if heart.as_heard {
            let known = self.read.lock().remove(&mapping.key());
            let read = match known {
                Some(read) => read,
                None => self.reread(&heart, &mapping.external_id).await,
            };
            // The version Octo plays, unproven: nobody heard it, so a replacement is judged by R
            // alone.
            if matches!(read, Reread::ByRAlone)
                || (heart.server_made && matches!(read, Reread::Unread | Reread::OnlyHeardOrMaster))
            {
                gate.heard = None;
                gate.reading = HeardReading::NotHeard;
                return KeptFor::Gate(Box::new(gate));
            }
            gate.reading = match read {
                Reread::Stays { tag, codes } => {
                    if let Some(r) = gate.r.as_mut() {
                        r.tag_isrcs = codes;
                    }
                    HeardReading::RStays { tag }
                }
                Reread::Became { r, tag } => {
                    gate.r = Some(r);
                    HeardReading::RBecame { tag }
                }
                Reread::OnlyHeardOrMaster | Reread::Unread => HeardReading::OnlyHeardOrMaster,
                Reread::ByRAlone => HeardReading::NotHeard,
                Reread::AnotherSong => {
                    self.another_song(&mapping, &heart);
                    return KeptFor::Nothing(another_song_line(&heart));
                }
                Reread::Busy => return KeptFor::Nothing(KEPT_BUSY),
            };
            let source = HeardSource::Library {
                path: mapping.local_path.clone(),
            };
            let sample_id = sample_id_of(&source);
            self.keep_reference(&heart, &sample_id);
            gate.heard = Some(HeardRecord {
                heard_at: mapping.downloaded_at,
                source,
                sample_id: Some(sample_id),
                // The file's own length is read from it where it is judged (`heard_seconds`).
                seconds: None,
                server_made: heart.server_made,
            });
        } else {
            gate.heard = self.registry.heard_by(&mapping.external_id, &user);
            // The heard play's own length: its record's, else the length the song knows for the
            // heard video; never the catalog's.
            gate.heard_seconds = recorded_seconds(
                Some(self.registry.as_ref()),
                &mapping.external_id,
                gate.heard.as_ref(),
            );
        }
        KeptFor::Gate(Box::new(gate))
    }
}

/// What a library file's own AcoustID answer says of it, read once before a Wrong song or a
/// Wrong version replacement downloads anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginalSound {
    /// Nothing of its sound is known: AcoustID is off, or the file could not be printed or read.
    Unread,
    /// AcoustID or MusicBrainz did not answer.
    Busy,
    /// No result reaches the match score: AcoustID does not know it.
    Empty,
    /// No result at the match score links a recording, or an unlinked fingerprint scores above
    /// every linked one.
    Unknown,
    /// One recording, clearly: it and the recordings MusicBrainz files under its codes with its
    /// note.
    Clear(HeardRecording),
    /// The same song, but AcoustID cannot tell which version: the song its dominant recording is,
    /// with that recording first and then the recordings MusicBrainz files under its codes with
    /// its note.
    Ambiguous { song: SongName, recordings: Vec<String> },
}

impl KeptRechecks {
    /// What `path`'s own sound says it is: one lookup of its print (of the length downloads are
    /// printed at, in the `fpcalc` queue's ordinary place) on `class`'s lane, sent with the file's
    /// length. Its dominant recording read clear (with that recording's same-note duplicates, as R
    /// becomes what played) is Clear; any other dominant recording is Ambiguous: that recording's
    /// song, with the recording and its same-note duplicates.
    pub async fn original_sound(
        &self,
        path: &str,
        seconds: Option<i32>,
        class: LookupClass,
    ) -> OriginalSound {
        if self.keyless() {
            return OriginalSound::Unread;
        }
        let Some(samples) = self.samples.get() else {
            return OriginalSound::Unread;
        };
        let settings = self.settings.current().soulseek.clone();
        let Some((print, decoded)) = samples
            .compressed_print(
                Path::new(path),
                settings.effective_fingerprint_seconds(),
                FpcalcClass::Other,
            )
            .await
        else {
            return OriginalSound::Unread;
        };
        let Some(length) = seconds.filter(|s| *s > 0).or(Some(decoded).filter(|s| *s > 0)) else {
            return OriginalSound::Unread;
        };
        let min = settings.effective_min_score_fraction();
        let answer = match self.acoust_id.lookup_answer(class, &print, length).await {
            AcoustIdOutcome::Answered(answer) => answer,
            AcoustIdOutcome::Busy => return OriginalSound::Busy,
            AcoustIdOutcome::Off | AcoustIdOutcome::Unreadable { .. } => return OriginalSound::Unread,
        };
        let reading = read_answer(&answer, &HeardRecording::default(), min);
        if reading.reading == Reading::Empty {
            return OriginalSound::Empty;
        }
        let Some(dominant) = reading.dominant().cloned() else {
            return OriginalSound::Unknown;
        };
        let named = HeardRecording {
            title: dominant.title.clone(),
            artist: dominant
                .artists
                .first()
                .map(|artist| artist.name.clone())
                .unwrap_or_default(),
            ..Default::default()
        };
        let questions = self.questions();
        match became_with_duplicates(questions.as_ref(), &answer, &dominant, &named, min).await {
            Ok((r, Some(_))) => OriginalSound::Clear(r),
            Ok((r, None)) => OriginalSound::Ambiguous {
                song: dominant.song(),
                recordings: r.duplicates,
            },
            Err(_) => OriginalSound::Busy,
        }
    }
}

/// Whether a library file is checked again on the events tied to work: one a heart kept with no
/// proven recording, kept as heard or kept anyway.
fn rechecked(mapping: &LocalSongMapping) -> bool {
    mapping.heart.is_some() && mapping.kept_unproven()
}

/// A kept file's place in the order checks follow proofs in.
fn kept_item(mapping: &LocalSongMapping) -> String {
    format!("kept|{}", mapping.key())
}

/// A hold's place in the order checks follow proofs in.
fn held_item(key: &str) -> String {
    format!("held|{key}")
}

/// Why nothing is tried for a kept file while AcoustID does not answer.
pub const KEPT_BUSY: &str = "AcoustID is busy, try again";

/// The line a heart holds with when the kept version Octo plays turns out to be another song.
pub const KEPT_VIDEO_ANOTHER_SONG: &str = "The song's YouTube video turned out to be another song";

/// The line a kept file's heart holds with when the kept file is another song.
fn another_song_line(heart: &KeptHeart) -> &'static str {
    if heart.server_made {
        KEPT_VIDEO_ANOTHER_SONG
    } else {
        ANOTHER_SONG_PLAYED
    }
}

/// What a replacement of a library file is judged by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeptFor {
    /// Nobody's heart kept the file: the replacement keeps its own checks.
    NotKept,
    /// A heart kept the file: only a copy this gate passes replaces it.
    Gate(Box<HeartGate>),
    /// A heart kept the file and nothing can be proven against it now, with why.
    Nothing(&'static str),
}

#[cfg(test)]
#[path = "upgrade_queue_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "kept_rechecks_tests.rs"]
mod kept_tests;

#[cfg(test)]
#[path = "kept_proof_two_tests.rs"]
mod kept_proof_two_tests;

#[cfg(test)]
#[path = "kept_pool_tests.rs"]
mod kept_pool_tests;

#[cfg(test)]
#[path = "kept_anyway_rechecks_tests.rs"]
mod kept_anyway_rechecks_tests;

#[cfg(test)]
mod fix_queue_tests {
    use chrono::TimeZone;

    use super::*;

    fn sample_fix(fix_id: &str, user: &str, started: DateTime<Utc>) -> PersistedFixJob {
        PersistedFixJob {
            fix_id: fix_id.to_string(),
            issue: FixIssue::Instrumental,
            mismatch: None,
            scope: BadCopyScope::Shared,
            requested_by: user.to_string(),
            old_vocal_profile: None,
            bad_sha256: "ABCDEF0123456789".to_string(),
            started_utc: started,
            lrc_text: None,
            expected_duration_s: Some(210.0),
            personal_library_id: None,
            personal_root: None,
        }
    }

    #[test]
    fn promote_or_enqueue_fix_promotes_waiting_plain_upgrade_with_interactive_priority() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("upgrades.json");
        let t0 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        let queue = UpgradeQueue::with_path(Some(path.clone())).with_clock(Clock::fixed(t0));

        let (added, refused) = queue.add(
            vec![UpgradeAsk::new("song-trickle"), UpgradeAsk::new("song-target")],
            "system",
            "weekly",
            None,
        );
        assert!(refused.is_none());
        assert_eq!(added.len(), 2);

        queue.update("song-target", |job| {
            job.state = UpgradeStates::WAITING.to_string();
            job.wait = Some(LibraryActionCodes::MORNYE_KEPT.to_string());
        });

        let fix_started = t0 + TimeDelta::nanoseconds(123_456_789);
        let promoted = queue
            .promote_or_enqueue_fix(
                UpgradeAsk::new("song-target"),
                sample_fix("fix-100", "brandon", fix_started),
            )
            .expect("promoted");

        assert_eq!(promoted.state, UpgradeStates::QUEUED);
        assert!(promoted.wait.is_none());
        assert_eq!(promoted.origin, "fix");
        assert_eq!(promoted.requested_by, "brandon");
        let fix = promoted.fix.as_ref().expect("fix attached");
        assert_eq!(fix.fix_id, "fix-100");
        assert_eq!(fix.bad_sha256, "abcdef0123456789");

        let next = queue.take_next().expect("interactive fix takes priority");
        assert_eq!(next.navidrome_id, "song-target");
        assert_eq!(
            next.fix.as_ref().map(|f| f.fix_id.as_str()),
            Some("fix-100")
        );

        let reloaded = UpgradeQueue::with_path(Some(path));
        let restored = reloaded.job_by_fix_id("fix-100").expect("fix persisted");
        assert_eq!(restored.navidrome_id, "song-target");
        assert_eq!(restored.state, UpgradeStates::QUEUED);
        assert_eq!(
            restored.fix.as_ref().map(|f| f.started_utc),
            Some(truncate_to_100ns(fix_started))
        );
    }

    #[test]
    fn promote_or_enqueue_fix_enqueues_ahead_of_older_background_upgrades() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        let queue = UpgradeQueue::new().with_clock(Clock::fixed(t0));
        queue.add(vec![UpgradeAsk::new("bg-1")], "system", "weekly", None);

        let fix_job = queue
            .promote_or_enqueue_fix(
                UpgradeAsk::new("fix-song"),
                sample_fix("fix-200", "alice", t0 + TimeDelta::seconds(30)),
            )
            .expect("enqueued");
        assert_eq!(fix_job.navidrome_id, "fix-song");

        let first = queue.take_next().expect("first");
        assert_eq!(first.navidrome_id, "fix-song");
        let second = queue.take_next().expect("second");
        assert_eq!(second.navidrome_id, "bg-1");
    }

    #[test]
    fn promote_or_enqueue_fix_joins_existing_queued_or_waiting_fix_without_overwriting() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        let queue = UpgradeQueue::new().with_clock(Clock::fixed(t0));

        let first = queue
            .promote_or_enqueue_fix(
                UpgradeAsk::new("song-dup"),
                sample_fix("fix-first", "brandon", t0),
            )
            .expect("first fix queued");
        assert_eq!(
            first.fix.as_ref().map(|f| f.fix_id.as_str()),
            Some("fix-first")
        );

        let second = queue
            .promote_or_enqueue_fix(
                UpgradeAsk::new("song-dup"),
                sample_fix("fix-second", "alex", t0 + TimeDelta::seconds(5)),
            )
            .expect("second fix joins first");
        assert_eq!(
            second.fix.as_ref().map(|f| f.fix_id.as_str()),
            Some("fix-first")
        );
        assert_eq!(second.requested_by, "brandon");
        assert_eq!(
            queue
                .job_for_song("song-dup")
                .and_then(|j| j.fix.map(|f| f.fix_id)),
            Some("fix-first".to_string())
        );

        queue.update("song-dup", |job| {
            job.state = UpgradeStates::WAITING.to_string();
        });
        let third = queue
            .promote_or_enqueue_fix(
                UpgradeAsk::new("song-dup"),
                sample_fix("fix-third", "alex", t0 + TimeDelta::seconds(10)),
            )
            .expect("third fix joins waiting fix without overwriting");
        assert_eq!(
            third.fix.as_ref().map(|f| f.fix_id.as_str()),
            Some("fix-first")
        );
        assert_eq!(third.state, UpgradeStates::WAITING);
    }
}

#[cfg(test)]
#[path = "kept_keyless_tests.rs"]
mod kept_keyless_tests;
