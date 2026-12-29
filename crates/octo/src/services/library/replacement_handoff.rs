use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use futures::future::BoxFuture;
use octo_core::common::SongIdentity;
use octo_core::common::dotnet;
use octo_core::common::version_gap::{self, Against};
use octo_core::fingerprint::compressed_print;
use octo_core::fingerprint::recording_identity::RecordingKind;
use octo_core::models::domain::Song;
use octo_core::settings::LibraryAction;
use octo_core::tagging::explicit_advisory;
use octo_library::LibPath;
use octo_media::audio::{
    AudioFingerprinter, AudioIntegrity, FingerprintOutcome, IntegrityVerdict, VocalDetector, VocalProfile,
    VocalVerdict, detect_vocal_drop, verify_vocals,
};
use octo_media::tags::KeptIdentity;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::bad_copy_registry::{BadCopyRegistry, BadCopyScope, FingerprintRule};
use super::library_edit_service::EditScope;
use super::library_tag_edits;
use crate::services::gate::library_read::{open_tags, while_child_reads, with_file_lock};
use crate::services::gate::{Exit, GatedFsError, LockOnly, LocksRef, PassSet, gated_fs};
use crate::services::own_library::ingest::{Ingest, Pending};
use crate::services::own_library::seam_types::FsStat;
use crate::services::own_library::service::OwnLibraryService;

/// Called once the replacement is tagged and still out of the scanner's sight, with its path.
/// `None` means go ahead, and the original has been moved out; otherwise why it is refused.
pub type BeforeReveal = Arc<dyn Fn(String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// Pass-gated [`BeforeReveal`]: runs inside the replacement download's active part using its
/// passes so every rooted stat, quarantine move, and mapping update goes through `gated_fs`.
pub type BeforeRevealWithPass =
    Arc<dyn Fn(PassSet, String) -> BoxFuture<'static, Result<Option<String>, Exit>> + Send + Sync>;

pub type BeforeRevealWithLocks =
    Arc<dyn Fn(LockOnly, PassSet, String) -> BoxFuture<'static, Result<Option<String>, Exit>> + Send + Sync>;

pub type FixProgressCallback = Arc<dyn Fn(usize, usize, &str) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FixIssue {
    Instrumental,
    WrongVersion,
    QualityGlitch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WrongVersionKind {
    Clean,
    LiveOrAcoustic,
    RemixOrSpeed,
    DifferentSong,
}

impl FixIssue {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Instrumental => "instrumental",
            Self::WrongVersion => "wrongVersion",
            Self::QualityGlitch => "qualityGlitch",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "instrumental" => Some(Self::Instrumental),
            "wrongversion" => Some(Self::WrongVersion),
            "qualityglitch" => Some(Self::QualityGlitch),
            _ => None,
        }
    }

    pub const fn library_action(self) -> LibraryAction {
        match self {
            Self::Instrumental | Self::WrongVersion => LibraryAction::WrongVersion,
            Self::QualityGlitch => LibraryAction::BetterQuality,
        }
    }

    pub const fn bypasses_sound_deny_recordings(self, mismatch: Option<WrongVersionKind>) -> bool {
        matches!(self, Self::Instrumental | Self::QualityGlitch)
            || matches!(
                (self, mismatch),
                (Self::WrongVersion, Some(WrongVersionKind::Clean))
            )
    }

    pub const fn uses_exact_master_fingerprint(self, mismatch: Option<WrongVersionKind>) -> bool {
        matches!(
            (self, mismatch),
            (
                Self::WrongVersion,
                Some(
                    WrongVersionKind::LiveOrAcoustic
                        | WrongVersionKind::RemixOrSpeed
                        | WrongVersionKind::DifferentSong
                )
            )
        )
    }
}

impl WrongVersionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::LiveOrAcoustic => "liveOrAcoustic",
            Self::RemixOrSpeed => "remixOrSpeed",
            Self::DifferentSong => "differentSong",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "clean" => Some(Self::Clean),
            "liveoracoustic" => Some(Self::LiveOrAcoustic),
            "remixorspeed" => Some(Self::RemixOrSpeed),
            "differentsong" => Some(Self::DifferentSong),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct FixSpec {
    pub fix_id: String,
    pub issue: FixIssue,
    pub mismatch: Option<WrongVersionKind>,
    pub scope: BadCopyScope,
    pub bad_sha256: String,
    pub old_vocal_profile: Option<VocalProfile>,
    pub lrc_text: Option<String>,
    pub expected_duration_s: Option<f64>,
    pub progress_cb: Option<FixProgressCallback>,
}

impl fmt::Debug for FixSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixSpec")
            .field("fix_id", &self.fix_id)
            .field("issue", &self.issue)
            .field("mismatch", &self.mismatch)
            .field("scope", &self.scope)
            .field("bad_sha256", &self.bad_sha256)
            .field("old_vocal_profile", &self.old_vocal_profile)
            .field("expected_duration_s", &self.expected_duration_s)
            .field("has_progress_cb", &self.progress_cb.is_some())
            .finish()
    }
}

impl FixSpec {
    pub fn emit_progress(&self, index: usize, total: usize, stage: &str) {
        if let Some(cb) = &self.progress_cb {
            cb(index, total, stage);
        }
    }
}

#[derive(Clone)]
pub struct ActiveCandidateContext {
    pub song_id: String,
    pub fix_spec: Option<Arc<FixSpec>>,
    pub is_better_quality: bool,
    pub any_quality: bool,
    pub original_path: Option<String>,
    pub original_title: String,
    pub original_album: String,
    pub original_duration_s: Option<f64>,
    pub scope: BadCopyScope,
    pub bad_copies: Option<Arc<BadCopyRegistry>>,
    cached_old_vocal: Arc<Mutex<Option<Option<VocalProfile>>>>,
}

impl ActiveCandidateContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        song_id: impl Into<String>,
        fix_spec: Option<Arc<FixSpec>>,
        is_better_quality: bool,
        any_quality: bool,
        original_path: Option<String>,
        original_title: impl Into<String>,
        original_album: impl Into<String>,
        original_duration_s: Option<f64>,
        scope: BadCopyScope,
        bad_copies: Option<Arc<BadCopyRegistry>>,
    ) -> Self {
        Self {
            song_id: song_id.into(),
            fix_spec,
            is_better_quality,
            any_quality,
            original_path,
            original_title: original_title.into(),
            original_album: original_album.into(),
            original_duration_s,
            scope,
            bad_copies,
            cached_old_vocal: Arc::new(Mutex::new(None)),
        }
    }

    pub fn vocal_cache(&self) -> &Mutex<Option<Option<VocalProfile>>> {
        &self.cached_old_vocal
    }
}

#[derive(Default)]
pub struct FixSpecStore {
    entries: Mutex<HashMap<String, ActiveCandidateContext>>,
}

impl FixSpecStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pin(self: &Arc<Self>, external_id: impl Into<String>, ctx: ActiveCandidateContext) -> FixSpecPin {
        let key = external_id.into();
        self.entries.lock().insert(key.clone(), ctx);
        FixSpecPin {
            store: Arc::clone(self),
            key,
        }
    }

    pub fn get(&self, external_id: &str) -> Option<ActiveCandidateContext> {
        self.entries.lock().get(external_id).cloned()
    }

    pub fn remove(&self, external_id: &str) {
        self.entries.lock().remove(external_id);
    }
}

pub struct FixSpecPin {
    store: Arc<FixSpecStore>,
    key: String,
}

impl Drop for FixSpecPin {
    fn drop(&mut self) {
        self.store.remove(&self.key);
    }
}

pub fn active_fix_specs() -> Arc<FixSpecStore> {
    static STORE: OnceLock<Arc<FixSpecStore>> = OnceLock::new();
    Arc::clone(STORE.get_or_init(|| Arc::new(FixSpecStore::new())))
}

pub type VocalAnalyzeFn =
    Arc<dyn Fn(PathBuf, f64, Option<String>) -> BoxFuture<'static, VocalVerdict> + Send + Sync>;
pub type IntegrityCheckFn =
    Arc<dyn Fn(PathBuf, Option<f64>) -> BoxFuture<'static, IntegrityVerdict> + Send + Sync>;
pub type RawPrintFn = Arc<dyn Fn(PathBuf) -> BoxFuture<'static, Option<Vec<u32>>> + Send + Sync>;
pub type CompressedPrintFn = Arc<dyn Fn(PathBuf) -> BoxFuture<'static, Option<String>> + Send + Sync>;

#[derive(Clone)]
pub struct CandidateCheckDeps {
    pub vocal_detector: Arc<VocalDetector>,
    pub audio_integrity: Arc<AudioIntegrity>,
    pub fingerprinter: Arc<AudioFingerprinter>,
    pub vocal_override: Option<VocalAnalyzeFn>,
    pub integrity_override: Option<IntegrityCheckFn>,
    pub raw_print_override: Option<RawPrintFn>,
    pub compressed_print_override: Option<CompressedPrintFn>,
}

impl Default for CandidateCheckDeps {
    fn default() -> Self {
        Self::new()
    }
}

impl CandidateCheckDeps {
    pub fn new() -> Self {
        Self {
            vocal_detector: Arc::new(VocalDetector::new()),
            audio_integrity: Arc::new(AudioIntegrity::new()),
            fingerprinter: Arc::new(AudioFingerprinter::new()),
            vocal_override: None,
            integrity_override: None,
            raw_print_override: None,
            compressed_print_override: None,
        }
    }

    /// For rigs whose files are only a header: every file's audio is sound.
    #[cfg(test)]
    pub(crate) fn with_sound_audio(mut self) -> Self {
        self.integrity_override = Some(Arc::new(|_, _| {
            Box::pin(async {
                IntegrityVerdict::Clean {
                    decoded_seconds: 0.0,
                    elapsed_ms: 0,
                }
            })
        }));
        self
    }

    pub async fn analyze_vocals(&self, path: &Path, duration_s: f64, lrc_text: Option<&str>) -> VocalVerdict {
        if let Some(cb) = &self.vocal_override {
            return cb(path.to_path_buf(), duration_s, lrc_text.map(str::to_string)).await;
        }
        while_child_reads(path, self.vocal_detector.analyze(path, duration_s, lrc_text)).await
    }

    pub async fn check_integrity(&self, path: &Path, expected_duration_s: Option<f64>) -> IntegrityVerdict {
        if let Some(cb) = &self.integrity_override {
            return cb(path.to_path_buf(), expected_duration_s).await;
        }
        while_child_reads(path, self.audio_integrity.check(path, expected_duration_s)).await
    }

    /// [`Self::check_integrity`] of a download nobody complained of: by the length the file
    /// states, leaving out what may follow its end.
    pub async fn check_download_integrity(
        &self,
        path: &Path,
        stated_seconds: Option<f64>,
    ) -> IntegrityVerdict {
        if let Some(cb) = &self.integrity_override {
            return cb(path.to_path_buf(), stated_seconds).await;
        }
        while_child_reads(
            path,
            self.audio_integrity.check_to_stated_end(path, stated_seconds),
        )
        .await
    }

    pub async fn raw_print(&self, path: &Path) -> Option<Vec<u32>> {
        if let Some(cb) = &self.raw_print_override {
            return cb(path.to_path_buf()).await;
        }
        while_child_reads(path, self.fingerprinter.raw_fingerprint(path, 120, 20))
            .await
            .map(|raw| raw.items)
    }

    pub async fn compressed_fingerprint(&self, path: &Path) -> Option<String> {
        if let Some(cb) = &self.compressed_print_override {
            return cb(path.to_path_buf()).await;
        }
        let result = while_child_reads(path, self.fingerprinter.fingerprint(path, 120, 20)).await;
        (result.outcome == FingerprintOutcome::Ok)
            .then_some(result.fingerprint)
            .flatten()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateRejection {
    pub reason: String,
    pub sha256: String,
    pub fingerprint_rule: FingerprintRule,
    pub issue: String,
    pub record_bad_copy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateCheckOutcome {
    Accept,
    Reject(CandidateRejection),
}

pub fn is_explicit_instrumental_song(title: &str, album: &str) -> bool {
    let check = |text: &str| {
        if dotnet::is_blank(text) {
            return false;
        }
        let kinds = RecordingKind::named_in(text);
        kinds.contains(&RecordingKind::Instrumental) || kinds.contains(&RecordingKind::Karaoke)
    };
    check(title) || check(album)
}

pub fn sha256_file_blocking(path: &Path) -> io::Result<String> {
    with_file_lock(path, || {
        let mut file = std::fs::File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let read = file.read(&mut buf)?;
            if read == 0 {
                break;
            }
            hasher.update(&buf[..read]);
        }
        Ok(hex::encode(hasher.finalize()))
    })
}

pub async fn sha256_file(path: &Path) -> io::Result<String> {
    let owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || sha256_file_blocking(&owned))
        .await
        .map_err(|err| io::Error::other(err.to_string()))?
}

fn title_says_clean(text: &str) -> bool {
    if dotnet::is_blank(text) {
        return false;
    }
    SongIdentity::parse_title(text, None)
        .versions
        .iter()
        .any(|v| v == "clean")
}

fn file_leaf_stem(path: &str) -> Option<String> {
    if dotnet::is_blank(path) {
        return None;
    }
    let leaf = path.split(['\\', '/']).rfind(|part| !part.is_empty())?;
    let stem = match leaf.rfind('.') {
        Some(dot) if dot > 0 => &leaf[..dot],
        _ => leaf,
    };
    (!stem.is_empty()).then(|| stem.to_string())
}

fn read_embedded_title_and_advisory(path: &Path) -> (Option<String>, Option<String>) {
    let Ok(file) = open_tags(path) else {
        return (None, None);
    };
    (file.title(), library_tag_edits::read_advisory(&file))
}

#[allow(clippy::too_many_arguments)]
pub async fn evaluate_fix_candidate(
    spec: &FixSpec,
    candidate_path: &Path,
    song: &Song,
    source_file: Option<&str>,
    verdict_title: Option<&str>,
    candidate_duration_s: f64,
    candidate_compressed_print: Option<&str>,
    bad_copies: Option<&BadCopyRegistry>,
    deps: &CandidateCheckDeps,
) -> CandidateCheckOutcome {
    let sha256 = sha256_file(candidate_path).await.unwrap_or_default();
    let issue_name = spec.issue.as_str().to_string();

    if !spec.bad_sha256.is_empty() && !sha256.is_empty() && sha256.eq_ignore_ascii_case(&spec.bad_sha256) {
        return CandidateCheckOutcome::Reject(CandidateRejection {
            reason: "This copy is identical to the file being replaced.".to_string(),
            sha256,
            fingerprint_rule: FingerprintRule::HashOnly,
            issue: issue_name,
            record_bad_copy: true,
        });
    }

    let uses_exact_master = spec.issue.uses_exact_master_fingerprint(spec.mismatch);
    let mut compressed_opt: Option<String> = candidate_compressed_print
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let raw_print = if uses_exact_master {
        if let Some(cp) = compressed_opt.as_deref() {
            compressed_print::decompress(cp)
        } else {
            let raw = deps.raw_print(candidate_path).await;
            if compressed_opt.is_none() {
                compressed_opt = deps.compressed_fingerprint(candidate_path).await;
            }
            raw
        }
    } else {
        None
    };

    let rejection_rule = if uses_exact_master {
        match compressed_opt.clone() {
            Some(cp) => FingerprintRule::ExactMasterOnly(cp),
            None => FingerprintRule::HashOnly,
        }
    } else {
        FingerprintRule::HashOnly
    };

    if let Some(registry) = bad_copies
        && registry
            .is_rejected(&spec.scope, &sha256, raw_print.as_deref())
            .is_some()
    {
        return CandidateCheckOutcome::Reject(CandidateRejection {
            reason: "This copy matches a version you already rejected.".to_string(),
            sha256,
            fingerprint_rule: rejection_rule,
            issue: issue_name,
            record_bad_copy: true,
        });
    }

    match spec.issue {
        FixIssue::Instrumental => {
            if !is_explicit_instrumental_song(&song.title, &song.album) {
                let leaf_is_inst = source_file
                    .and_then(file_leaf_stem)
                    .is_some_and(|stem| is_explicit_instrumental_song(&stem, ""));
                let verdict_is_inst =
                    verdict_title.is_some_and(|title| is_explicit_instrumental_song(title, ""));
                if leaf_is_inst || verdict_is_inst {
                    return CandidateCheckOutcome::Reject(CandidateRejection {
                        reason: "This copy is labeled as an instrumental.".to_string(),
                        sha256,
                        fingerprint_rule: FingerprintRule::HashOnly,
                        issue: issue_name,
                        record_bad_copy: true,
                    });
                }
            }
            let duration_s = if candidate_duration_s > 0.0 {
                candidate_duration_s
            } else {
                spec.expected_duration_s
                    .unwrap_or_else(|| f64::from(song.duration.unwrap_or(0).max(0)))
            };
            let verdict = deps
                .analyze_vocals(candidate_path, duration_s, spec.lrc_text.as_deref())
                .await;
            match verdict {
                VocalVerdict::Present(ref profile) | VocalVerdict::Absent(ref profile) => {
                    if !verify_vocals(spec.old_vocal_profile.as_ref(), profile) {
                        return CandidateCheckOutcome::Reject(CandidateRejection {
                            reason: "This copy does not have vocals.".to_string(),
                            sha256,
                            fingerprint_rule: FingerprintRule::HashOnly,
                            issue: issue_name,
                            record_bad_copy: true,
                        });
                    }
                }
                VocalVerdict::Inconclusive(reason) => {
                    return CandidateCheckOutcome::Reject(CandidateRejection {
                        reason: format!("Could not verify vocals in this copy ({reason})."),
                        sha256,
                        fingerprint_rule: FingerprintRule::HashOnly,
                        issue: issue_name,
                        record_bad_copy: false,
                    });
                }
            }
        }
        FixIssue::WrongVersion => match spec.mismatch {
            Some(WrongVersionKind::Clean) => {
                let decided_clean = explicit_advisory::decide(song, song.tag_plan.as_deref(), source_file)
                    .is_some_and(|decision| decision.value == explicit_advisory::CLEAN);
                let source_clean = source_file
                    .and_then(file_leaf_stem)
                    .is_some_and(|stem| title_says_clean(&stem));
                let verdict_clean = verdict_title.is_some_and(title_says_clean);
                let path_owned = candidate_path.to_path_buf();
                let (embedded_title, embedded_advisory) =
                    tokio::task::spawn_blocking(move || read_embedded_title_and_advisory(&path_owned))
                        .await
                        .unwrap_or((None, None));
                let tag_clean = embedded_advisory.as_deref() == Some("2")
                    || embedded_title.as_deref().is_some_and(title_says_clean);
                if decided_clean || source_clean || verdict_clean || tag_clean {
                    return CandidateCheckOutcome::Reject(CandidateRejection {
                        reason: "This copy is the clean edit.".to_string(),
                        sha256,
                        fingerprint_rule: FingerprintRule::HashOnly,
                        issue: issue_name,
                        record_bad_copy: true,
                    });
                }
            }
            Some(WrongVersionKind::LiveOrAcoustic) => {
                let asked_kinds = RecordingKind::named_in(&song.title);
                let path_owned = candidate_path.to_path_buf();
                let (embedded_title, _) =
                    tokio::task::spawn_blocking(move || read_embedded_title_and_advisory(&path_owned))
                        .await
                        .unwrap_or((None, None));
                let leaf = source_file.and_then(file_leaf_stem);
                for got in [verdict_title, embedded_title.as_deref(), leaf.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    let got_kinds = RecordingKind::named_in(got);
                    let unwanted_live = got_kinds.contains(&RecordingKind::Live)
                        && !asked_kinds.contains(&RecordingKind::Live);
                    let gap = version_gap::version_gap(&song.title, got, Against::Title);
                    if unwanted_live || gap.is_some() {
                        return CandidateCheckOutcome::Reject(CandidateRejection {
                            reason: "This copy appears to be a live or acoustic version.".to_string(),
                            sha256,
                            fingerprint_rule: rejection_rule,
                            issue: issue_name,
                            record_bad_copy: true,
                        });
                    }
                }
            }
            Some(WrongVersionKind::RemixOrSpeed) => {
                let asked_kinds = RecordingKind::named_in(&song.title);
                let path_owned = candidate_path.to_path_buf();
                let (embedded_title, _) =
                    tokio::task::spawn_blocking(move || read_embedded_title_and_advisory(&path_owned))
                        .await
                        .unwrap_or((None, None));
                let leaf = source_file.and_then(file_leaf_stem);
                for got in [verdict_title, embedded_title.as_deref(), leaf.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    let got_kinds = RecordingKind::named_in(got);
                    let unwanted_remix_or_speed =
                        [RecordingKind::Remix, RecordingKind::Sped, RecordingKind::Slowed]
                            .iter()
                            .any(|kind| got_kinds.contains(kind) && !asked_kinds.contains(kind));
                    let gap = version_gap::version_gap(&song.title, got, Against::Title);
                    if unwanted_remix_or_speed || gap.is_some() {
                        return CandidateCheckOutcome::Reject(CandidateRejection {
                            reason: "This copy appears to be a remix or speed-altered version.".to_string(),
                            sha256,
                            fingerprint_rule: rejection_rule,
                            issue: issue_name,
                            record_bad_copy: true,
                        });
                    }
                }
                let asked_speed_changed = asked_kinds.contains(&RecordingKind::Sped)
                    || asked_kinds.contains(&RecordingKind::Slowed);
                if !asked_speed_changed
                    && let Some(expected_s) = spec.expected_duration_s
                    && expected_s >= 30.0
                    && candidate_duration_s > 0.0
                {
                    let ratio = candidate_duration_s / expected_s;
                    if !(0.88..=1.12).contains(&ratio) {
                        return CandidateCheckOutcome::Reject(CandidateRejection {
                            reason: "This copy's tempo or length differs from the studio recording."
                                .to_string(),
                            sha256,
                            fingerprint_rule: rejection_rule,
                            issue: issue_name,
                            record_bad_copy: true,
                        });
                    }
                }
            }
            Some(WrongVersionKind::DifferentSong) | None => {
                let path_owned = candidate_path.to_path_buf();
                let (embedded_title, _) =
                    tokio::task::spawn_blocking(move || read_embedded_title_and_advisory(&path_owned))
                        .await
                        .unwrap_or((None, None));
                for got in [verdict_title, embedded_title.as_deref()].into_iter().flatten() {
                    if version_gap::version_gap(&song.title, got, Against::Title).is_some() {
                        return CandidateCheckOutcome::Reject(CandidateRejection {
                            reason: "This copy appears to be a different version of the song.".to_string(),
                            sha256,
                            fingerprint_rule: rejection_rule,
                            issue: issue_name,
                            record_bad_copy: true,
                        });
                    }
                }
            }
        },
        FixIssue::QualityGlitch => {
            let expected = spec
                .expected_duration_s
                .or((candidate_duration_s > 0.0).then_some(candidate_duration_s));
            if let IntegrityVerdict::Corrupt { reason, .. } =
                deps.check_integrity(candidate_path, expected).await
            {
                return CandidateCheckOutcome::Reject(CandidateRejection {
                    reason: format!("This copy has audio errors ({reason})."),
                    sha256,
                    fingerprint_rule: FingerprintRule::HashOnly,
                    issue: issue_name,
                    record_bad_copy: true,
                });
            }
        }
    }

    CandidateCheckOutcome::Accept
}

#[allow(clippy::too_many_arguments)]
pub async fn evaluate_better_quality_vocal_guard(
    any_quality: bool,
    original_path: &Path,
    original_title: &str,
    original_album: &str,
    original_duration_s: f64,
    candidate_path: &Path,
    candidate_duration_s: f64,
    lrc_text: Option<&str>,
    cached_old_vocal: Option<&Mutex<Option<Option<VocalProfile>>>>,
    deps: &CandidateCheckDeps,
) -> CandidateCheckOutcome {
    if any_quality || is_explicit_instrumental_song(original_title, original_album) {
        return CandidateCheckOutcome::Accept;
    }
    let old_profile = {
        let cached = cached_old_vocal.and_then(|cache| cache.lock().clone());
        match cached {
            Some(profile) => profile,
            None => {
                let verdict = deps
                    .analyze_vocals(original_path, original_duration_s, lrc_text)
                    .await;
                let profile = verdict.profile().cloned();
                if let Some(cache) = cached_old_vocal {
                    *cache.lock() = Some(profile.clone());
                }
                profile
            }
        }
    };
    let Some(old_profile) = old_profile else {
        return CandidateCheckOutcome::Accept;
    };
    let new_verdict = deps
        .analyze_vocals(candidate_path, candidate_duration_s, lrc_text)
        .await;
    let Some(new_profile) = new_verdict.profile() else {
        return CandidateCheckOutcome::Accept;
    };
    let comparison = detect_vocal_drop(&old_profile, new_profile);
    if comparison.rejected {
        let sha256 = sha256_file(candidate_path).await.unwrap_or_default();
        return CandidateCheckOutcome::Reject(CandidateRejection {
            reason: "This replacement dropped vocals compared to the existing file.".to_string(),
            sha256,
            fingerprint_rule: FingerprintRule::HashOnly,
            issue: "vocalDrop".to_string(),
            record_bad_copy: true,
        });
    }
    CandidateCheckOutcome::Accept
}

pub struct PendingIngestReplace {
    pub ingest: Ingest,
    pub target_rel: LibPath,
    pub pending: Pending,
}

/// Stamps `revealing_to` into the quarantined original's manifest through `passes` right before
/// the replacement renames into place.
pub type MarkRevealing = Arc<dyn Fn(&PassSet, &str, &str) -> Result<(), GatedFsError> + Send + Sync>;

/// Called with the new path right after the replacement moved in.
pub type OnRevealed = Arc<dyn Fn(&str) + Send + Sync>;

/// What a library action hands the download so the replacement takes the original's place in
/// Navidrome rather than arriving as a new song.
pub struct ReplacementHandoff {
    pub original_path: String,
    pub identity: KeptIdentity,

    /// Called once the replacement is tagged and still out of the scanner's sight.
    /// `None` means go ahead, and the original has been moved out; otherwise why it is refused.
    pub before_reveal: BeforeReveal,

    /// Optional pass-gated admission callback invoked by `reveal_replacement_with_pass`.
    before_reveal_with_pass: Option<BeforeRevealWithPass>,

    before_reveal_with_locks: Option<BeforeRevealWithLocks>,

    /// Optional pass-gated callback stamping `revealing_to` on the quarantine manifest.
    mark_revealing: Option<MarkRevealing>,

    /// Set by the download once the replacement moved in. `None` when the download ran
    /// without this handoff, because it joined one already in flight.
    revealed_path: Mutex<Option<String>>,

    /// Where the original waits in quarantine once admitted, or `None` before admission or after
    /// the original has been put back.
    quarantine_path: Mutex<Option<String>>,

    /// Called with the new path right after the replacement moved in, so the library
    /// action can record the swap before anything else that could fail runs.
    pub on_revealed: Option<OnRevealed>,

    after_commit: Option<OnRevealed>,

    /// The replacement's own title and album, as the download tagged it, read just before the
    /// original's identity was written over them.
    arrived: Mutex<Option<ArrivedTags>>,

    before_stat: Mutex<Option<FsStat>>,
    own_library: Option<Arc<OwnLibraryService>>,
    fix_spec: Option<Arc<FixSpec>>,
    edit_scope: Option<EditScope>,
    admitted: AtomicBool,
    pending_replace: Mutex<Option<PendingIngestReplace>>,
}

/// A replacement's own title and album, before it took the original's identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArrivedTags {
    pub title: Option<String>,
    pub album: Option<String>,
}

impl ReplacementHandoff {
    pub fn new(
        original_path: impl Into<String>,
        identity: KeptIdentity,
        before_reveal: BeforeReveal,
        on_revealed: Option<OnRevealed>,
    ) -> Self {
        ReplacementHandoff {
            original_path: original_path.into(),
            identity,
            before_reveal,
            before_reveal_with_pass: None,
            before_reveal_with_locks: None,
            mark_revealing: None,
            revealed_path: Mutex::new(None),
            quarantine_path: Mutex::new(None),
            on_revealed,
            after_commit: None,
            arrived: Mutex::new(None),
            before_stat: Mutex::new(None),
            own_library: None,
            fix_spec: None,
            edit_scope: None,
            admitted: AtomicBool::new(false),
            pending_replace: Mutex::new(None),
        }
    }

    pub fn with_gated_admit_locks(mut self, callback: BeforeRevealWithLocks) -> Self {
        self.before_reveal_with_locks = Some(callback);
        self
    }

    pub fn with_own_library(mut self, own_library: Arc<OwnLibraryService>) -> Self {
        self.own_library = Some(own_library);
        self
    }

    pub fn with_fix_spec(mut self, fix_spec: Arc<FixSpec>) -> Self {
        self.fix_spec = Some(fix_spec);
        self
    }

    pub fn with_after_commit(mut self, callback: OnRevealed) -> Self {
        self.after_commit = Some(callback);
        self
    }

    pub fn with_edit_scope(mut self, edit_scope: EditScope) -> Self {
        self.edit_scope = Some(edit_scope);
        self
    }

    pub fn after_commit(&self) -> Option<&OnRevealed> {
        self.after_commit.as_ref()
    }

    pub fn edit_scope(&self) -> Option<&EditScope> {
        self.edit_scope.as_ref()
    }

    pub fn is_personal(&self) -> bool {
        matches!(self.edit_scope, Some(EditScope::PersonalOnly { .. }))
    }

    pub fn personal_library_id(&self) -> Option<i64> {
        match &self.edit_scope {
            Some(EditScope::PersonalOnly { library_id, .. }) => Some(*library_id),
            _ => None,
        }
    }

    pub fn own_library(&self) -> Option<&Arc<OwnLibraryService>> {
        self.own_library.as_ref()
    }

    pub fn fix_spec(&self) -> Option<&Arc<FixSpec>> {
        self.fix_spec.as_ref()
    }

    pub fn before_stat(&self) -> Option<FsStat> {
        *self.before_stat.lock()
    }

    pub fn set_before_stat(&self, stat: FsStat) {
        *self.before_stat.lock() = Some(stat);
    }

    pub fn is_admitted(&self) -> bool {
        self.admitted.load(Ordering::Acquire)
    }

    pub fn mark_admitted(&self) {
        self.admitted.store(true, Ordering::Release);
    }

    pub fn take_pending_replace(&self) -> Option<PendingIngestReplace> {
        self.pending_replace.lock().take()
    }

    pub fn store_pending_replace(&self, pending: PendingIngestReplace) {
        *self.pending_replace.lock() = Some(pending);
    }

    /// The replacement's own title and album, once the download has read them.
    pub fn arrived(&self) -> Option<ArrivedTags> {
        self.arrived.lock().clone()
    }

    pub fn set_arrived(&self, tags: ArrivedTags) {
        *self.arrived.lock() = Some(tags);
    }

    pub fn revealed_path(&self) -> Option<String> {
        self.revealed_path.lock().clone()
    }

    /// Where the original waits in quarantine once admitted, or `None` before admission or after
    /// the original has been put back.
    pub fn quarantine_path(&self) -> Option<String> {
        self.quarantine_path.lock().clone()
    }

    /// Records the quarantined original's path once it has moved out of the library.
    pub fn set_quarantine_path(&self, path: Option<String>) {
        *self.quarantine_path.lock() = path;
    }

    /// Clears the quarantined path after a put-back restores the original to the library.
    pub fn clear_quarantine_path(&self) {
        *self.quarantine_path.lock() = None;
    }

    /// `RevealedPath { internal set; }`: the download records where the replacement moved in.
    pub fn set_revealed_path(&self, path: impl Into<String>) {
        *self.revealed_path.lock() = Some(path.into());
    }

    /// The original's folder and name with the new extension, or `None` when another
    /// file holds that name. With the same extension this is the original's own path, which
    /// Navidrome updates in place.
    pub fn target_for(&self, extension: &str) -> Option<String> {
        let original = Path::new(&self.original_path);
        let directory = original
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = original
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // The stem: everything before the last dot of the name.
        let stem = match name.rfind('.') {
            Some(dot) => &name[..dot],
            None => name.as_str(),
        };
        let file = format!("{stem}{extension}");
        let target = if directory.is_empty() {
            file
        } else {
            Path::new(&directory).join(file).to_string_lossy().into_owned()
        };
        if std::fs::metadata(&target).is_ok_and(|m| m.is_file()) {
            None
        } else {
            Some(target)
        }
    }

    /// Attaches a pass-gated admission callback invoked by `reveal_replacement_with_pass`.
    pub fn with_gated_admit(mut self, callback: BeforeRevealWithPass) -> Self {
        self.before_reveal_with_pass = Some(callback);
        self
    }

    /// Attaches a pass-gated callback stamping `revealing_to` into the quarantine manifest.
    pub fn with_mark_revealing(mut self, callback: MarkRevealing) -> Self {
        self.mark_revealing = Some(callback);
        self
    }

    /// Runs the pass-gated admission callback when wired, falling back to `before_reveal`.
    pub async fn admit_with_pass(&self, passes: &PassSet, staged: &str) -> Result<Option<String>, Exit> {
        if let Some(gated) = &self.before_reveal_with_pass {
            return (gated)(passes.for_child(), staged.to_string()).await;
        }
        Ok((self.before_reveal)(staged.to_string()).await)
    }

    pub async fn admit_with_locks(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        staged: &str,
    ) -> Result<Option<String>, Exit> {
        if let Some(gated) = &self.before_reveal_with_locks {
            let cb = Arc::clone(gated);
            let staged_owned = staged.to_string();
            return match crate::services::gate::spawner::child(
                locks,
                passes.for_child(),
                move |lock_only, child_passes| (cb)(lock_only, child_passes, staged_owned),
            )
            .await
            {
                Ok(res) => res,
                Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
                Err(err) => Err(Exit::Judge(err.into())),
            };
        }
        self.admit_with_pass(passes, staged).await
    }

    /// Stamps `revealing_to` into the quarantine manifest beside `quarantine_path` through
    /// `passes`, using the wired callback or falling back to `stamp_revealing_to_with_pass`.
    pub fn mark_revealing_with_pass(
        &self,
        passes: &PassSet,
        quarantine_path: &str,
        target: &str,
    ) -> Result<(), GatedFsError> {
        if let Some(mark) = &self.mark_revealing {
            return (mark)(passes, quarantine_path, target);
        }
        super::library_action_quarantine::stamp_revealing_to_with_pass(passes, quarantine_path, target)
    }

    /// Blocking-pool wrapper around [`Self::mark_revealing_with_pass`] for async callers.
    pub async fn mark_revealing_with_pass_async(
        &self,
        passes: &PassSet,
        quarantine_path: &str,
        target: &str,
    ) -> Result<(), GatedFsError> {
        let child = passes.for_child();
        let mark = self.mark_revealing.clone();
        let qpath = quarantine_path.to_string();
        let target = target.to_string();
        gated_fs::run_blocking(move || {
            if let Some(mark) = mark {
                (mark)(&child, &qpath, &target)
            } else {
                super::library_action_quarantine::stamp_revealing_to_with_pass(&child, &qpath, &target)
            }
        })
        .await
    }

    pub fn candidate_target_path(&self, extension: &str) -> String {
        let original = Path::new(&self.original_path);
        let directory = original
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = original
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stem = match name.rfind('.') {
            Some(dot) => &name[..dot],
            None => name.as_str(),
        };
        let file = format!("{stem}{extension}");
        if directory.is_empty() {
            file
        } else {
            Path::new(&directory).join(file).to_string_lossy().into_owned()
        }
    }

    /// Pass-gated [`Self::target_for`]: checks target occupancy through `gated_fs::is_file`.
    pub fn target_for_with_pass(
        &self,
        passes: &PassSet,
        extension: &str,
    ) -> Result<Option<String>, GatedFsError> {
        let target = self.candidate_target_path(extension);
        if gated_fs::is_file(passes, &target)? {
            Ok(None)
        } else {
            Ok(Some(target))
        }
    }

    /// Blocking-pool wrapper around [`Self::target_for_with_pass`] for async callers.
    pub async fn target_for_with_pass_async(
        &self,
        passes: &PassSet,
        extension: &str,
    ) -> Result<Option<String>, GatedFsError> {
        let target = self.candidate_target_path(extension);
        let child = passes.for_child();
        let probe = target.clone();
        if gated_fs::run_blocking(move || gated_fs::is_file(&child, &probe)).await? {
            Ok(None)
        } else {
            Ok(Some(target))
        }
    }
}

/// The library action refused the replacement before it was ever in the library.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{problem}")]
pub struct ReplacementRejectedException {
    pub problem: String,
}

impl ReplacementRejectedException {
    pub fn new(problem: impl Into<String>) -> Self {
        ReplacementRejectedException {
            problem: problem.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> KeptIdentity {
        KeptIdentity {
            title: "Song".into(),
            album: None,
            album_artist: Vec::new(),
            album_artists: Vec::new(),
            album_version: None,
            release_date: None,
            album_id: None,
            release_track_id: None,
            track: 0,
            track_count: 0,
            disc: 0,
            disc_count: 0,
            compilation: false,
        }
    }

    /// The target keeps the original's folder and name, takes the new extension, and
    /// is refused when another file holds it (the original's own path is the original itself).
    #[test]
    fn the_target_is_the_originals_place_with_the_new_extension() {
        let dir = tempfile::tempdir().expect("temp dir");
        let original = dir.path().join("01 Song.mp3");
        std::fs::write(&original, [1]).expect("write");
        let handoff = ReplacementHandoff::new(
            original.to_string_lossy(),
            identity(),
            Arc::new(|_| Box::pin(async { None })),
            None,
        );

        assert_eq!(
            handoff.target_for(".flac").as_deref(),
            Some(dir.path().join("01 Song.flac").to_string_lossy().as_ref())
        );
        assert_eq!(handoff.target_for(".mp3"), None);
        assert_eq!(handoff.revealed_path(), None);
        handoff.set_revealed_path("/music/01 Song.flac");
        assert_eq!(handoff.revealed_path().as_deref(), Some("/music/01 Song.flac"));
        assert_eq!(ReplacementRejectedException::new("no").to_string(), "no");
    }

    #[tokio::test]
    async fn target_for_with_pass_uses_pass_and_refuses_stale_pass() {
        use crate::services::gate::{Target, TargetSet, TestGate};

        let dir = tempfile::tempdir().expect("temp dir");
        let music = dir.path().join("music");
        let pool = dir.path().join("pool");
        std::fs::create_dir_all(&music).expect("music");
        std::fs::create_dir_all(&pool).expect("pool");
        let original = music.join("01 Song.mp3");
        std::fs::write(&original, [1]).expect("write");
        let handoff = ReplacementHandoff::new(
            original.to_string_lossy(),
            identity(),
            Arc::new(|_| Box::pin(async { None })),
            None,
        );

        let gate = TestGate::new(&music, &pool);
        let mut unlocked = gate.mint_unlocked();
        let pass = match gate
            .gate
            .point_one(
                &mut unlocked,
                TargetSet::music_root(),
                &crate::services::gate::GateCancel::none(),
            )
            .await
        {
            crate::services::gate::PointOneOutcome::Pass(p) => p.into_passes(),
            other => panic!("expected fresh pass, got {other:?}"),
        };

        assert_eq!(
            handoff
                .target_for_with_pass(&pass, ".flac")
                .expect("free")
                .as_deref(),
            Some(music.join("01 Song.flac").to_string_lossy().as_ref())
        );
        assert_eq!(
            handoff.target_for_with_pass(&pass, ".mp3").expect("occupied"),
            None
        );

        gate.gate.bump_epoch_for_tests(Target::MusicRoot);
        let err = handoff
            .target_for_with_pass(&pass, ".flac")
            .expect_err("stale pass refused");
        assert!(err.is_stale(), "{err:?}");
    }

    #[test]
    fn quarantine_path_tracks_and_clears() {
        let handoff = ReplacementHandoff::new(
            "/music/artist/song.flac",
            identity(),
            Arc::new(|_| Box::pin(async { None })),
            None,
        );
        assert_eq!(handoff.quarantine_path(), None);
        handoff.set_quarantine_path(Some("/music/.octo-trash/1/song.flac".to_string()));
        assert_eq!(
            handoff.quarantine_path().as_deref(),
            Some("/music/.octo-trash/1/song.flac")
        );
        handoff.clear_quarantine_path();
        assert_eq!(handoff.quarantine_path(), None);
    }
}
