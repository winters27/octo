//! The Soulseek hold store, the store behind `soulseek-holds.json`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use octo_core::common::dotnet;
use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, AlbumContext, HeardRecord, HeardRecording, WaitingFor,
};
use octo_core::json::datetime;
use parking_lot::Mutex;
use serde::ser::{SerializeSeq, SerializeStruct};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_repr::{Deserialize_repr, Serialize_repr};
use tracing::warn;

use crate::services::common::folder_token::{self, FolderProof, Judged, MarkerRead, ProofTimes};
use crate::services::family::store_file;
use crate::services::fingerprint::download_verification_service::LabelSource;
use crate::services::soulseek::soulseek_download_service::INCOMING_FOLDER_NAME;
use crate::services::state_file;

/// Appended, never inserted: the file stores these as numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize_repr, Deserialize_repr)]
#[repr(i32)]
pub enum HeldKind {
    #[default]
    Track = 0,
    Album = 1,
}

impl HeldKind {
    /// The enum name, as `{Kind}` interpolated it.
    pub fn name(self) -> &'static str {
        match self {
            HeldKind::Track => "Track",
            HeldKind::Album => "Album",
        }
    }
}

/// One person waiting on a held acquisition, with what they heard. Written through `HolderWire`,
/// so a record Octo made itself never reaches the file as a listen.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "HolderWire", into = "HolderWire")]
pub struct Holder {
    pub user: String,
    /// The source this person heard, when it was first served to them, and its sample; or Octo's
    /// own imitation of a play (`server_made`), which nobody heard.
    pub heard: Option<HeardRecord>,
    /// The album this person listened from.
    pub context: Option<AlbumContext>,
    /// One print of this person's heard audio over the whole song, taken once when the catalog's
    /// clip lies past the stored sample.
    pub whole_heard_print: Option<Vec<u32>>,
    /// The sample [`Holder::whole_heard_print`] was printed from. A print stored without one is
    /// never read as any sample's.
    pub whole_heard_of: Option<String>,
    /// How this person's heard video has answered the shim's rounds.
    pub shim_tries: ShimTries,
    /// Which of this person's hearts keep them in the hold, when they are in it by more than the
    /// hold's own: a song heart and an album heart of one held track each keep them in it, and
    /// taking one back leaves the other. None listed is the hold's own route ([`HoldRoute::of`]).
    pub routes: Vec<HoldRoute>,
    /// The videos Octo's imitation of a play tried for this person, each once: a refused video, a
    /// dropped record's video and a video that answered gone once. A real play clears them.
    pub imitation_tries: Vec<String>,
    /// YouTube did not answer for this person's imitation of a play.
    pub imitation_busy: bool,
    /// The video this person's imitation waits on after it answered gone once.
    pub imitation_video: Option<String>,
    /// The video this person's wait on the shim's rounds asks about, kept when the hold is filed
    /// for the shim: the video they heard, the video a copy they heard was made from (the copy may
    /// be gone by the time a round asks), or the one their imitation waits on. None when none is
    /// known.
    pub shim_video: Option<String>,
    /// How many full verification rounds ended unproven for this person without a match; once at
    /// `MAX_UNPROVEN_TRIES`, automatic rechecks stop until the person plays the song.
    pub unproven_tries: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// A holder as `soulseek-holds.json` carries it: a listen under `Heard`, a record Octo made itself
/// under `Imitation`, so an older build reads a holder who heard nothing. Every field but the user
/// is written only when set.
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct HolderWire {
    user: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    heard: Option<HeardRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<AlbumContext>,
    #[serde(skip_serializing_if = "Option::is_none")]
    whole_heard_print: Option<Vec<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    whole_heard_of: Option<String>,
    #[serde(skip_serializing_if = "ShimTries::is_clear")]
    shim_tries: ShimTries,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    routes: Vec<HoldRoute>,
    #[serde(skip_serializing_if = "Option::is_none")]
    imitation: Option<HeardRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    imitation_tries: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    imitation_busy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    imitation_video: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    shim_video: Option<String>,
    #[serde(skip_serializing_if = "is_zero")]
    unproven_tries: u32,
}

impl From<HolderWire> for Holder {
    /// A listen under `Heard` wins over a record under `Imitation`, which is Octo's own.
    fn from(wire: HolderWire) -> Self {
        let heard = match (wire.heard, wire.imitation) {
            (Some(heard), _) => Some(heard),
            (None, Some(mut made)) => {
                made.server_made = true;
                Some(made)
            }
            (None, None) => None,
        };
        Holder {
            user: wire.user,
            heard,
            context: wire.context,
            whole_heard_print: wire.whole_heard_print,
            whole_heard_of: wire.whole_heard_of,
            shim_tries: wire.shim_tries,
            routes: wire.routes,
            imitation_tries: wire.imitation_tries,
            imitation_busy: wire.imitation_busy,
            imitation_video: wire.imitation_video,
            shim_video: wire.shim_video,
            unproven_tries: wire.unproven_tries,
        }
    }
}

impl From<Holder> for HolderWire {
    fn from(holder: Holder) -> Self {
        let (heard, imitation) = match holder.heard {
            Some(record) if record.server_made => (None, Some(record)),
            heard => (heard, None),
        };
        HolderWire {
            user: holder.user,
            heard,
            context: holder.context,
            whole_heard_print: holder.whole_heard_print,
            whole_heard_of: holder.whole_heard_of,
            shim_tries: holder.shim_tries,
            routes: holder.routes,
            imitation,
            imitation_tries: holder.imitation_tries,
            imitation_busy: holder.imitation_busy,
            imitation_video: holder.imitation_video,
            shim_video: holder.shim_video,
            unproven_tries: holder.unproven_tries,
        }
    }
}

/// Which heart keeps a person in a hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HoldRoute {
    /// Their heart of the song itself.
    Song,
    /// Their heart of the album the held track is on.
    Album,
}

impl HoldRoute {
    /// The route a hold keeps its holders by when they list none: a hearted album's held track by
    /// the album, every other hold by the song.
    pub fn of(record: &HeldAcquisition) -> Self {
        if record.album_track.is_some() {
            HoldRoute::Album
        } else {
            HoldRoute::Song
        }
    }
}

impl Holder {
    /// The hearts that keep this person in `record`.
    pub fn routes_in(&self, record: &HeldAcquisition) -> Vec<HoldRoute> {
        if self.routes.is_empty() {
            vec![HoldRoute::of(record)]
        } else {
            self.routes.clone()
        }
    }
}

/// How a heard video has answered the shim's rounds since its last other answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ShimTries {
    /// Rounds whose probe proved the shim works and in which this video still answered Busy or
    /// failed in another way, each counted at most once per counting window.
    pub busy_rounds: u32,
    /// The video answered gone once after a working-shim proof; a second gone answer after another
    /// proof means it is gone.
    pub gone_once: bool,
    /// When a round last counted against this video, in seconds since 1970: no other round counts
    /// for it until the counting window has passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_counted_at: Option<i64>,
}

impl ShimTries {
    /// Whether nothing has been counted.
    pub fn is_clear(&self) -> bool {
        *self == Self::default()
    }
}

/// A held track of an album heart: the album row it is listed under, the catalog track it is, and
/// the recording it must prove to be.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HeldAlbumTrack {
    /// The album row's acquisition key, which keeping the held tracks is asked with.
    pub album_key: String,
    /// The catalog track's song ids: the album listing's routing short id and its catalog id.
    pub song_ids: Vec<String>,
    pub artist: String,
    pub title: String,
    pub duration_seconds: Option<i32>,
    /// The catalog track's own recording.
    pub r: HeardRecording,
}

/// A held file Lidarr brought, and where its own labels are read from when it is judged again:
/// the download as delivered, or nowhere. Lidarr's own matching is never a label.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HeldLidarrFile {
    /// Where it waits in the one hold path.
    pub path: String,
    /// The download as delivered, which holds its labels; with none, it has no labels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered: Option<String>,
}

impl HeldLidarrFile {
    /// The file Lidarr brought that waits at `path`, with the labels it was judged by: a judgment
    /// of it later reads the download as delivered when that is where they came from, and no
    /// labels otherwise, never the held file's own tags.
    pub fn of(path: &str, labels: &LabelSource) -> Self {
        HeldLidarrFile {
            path: path.to_string(),
            delivered: match labels {
                LabelSource::Delivered(delivered) => Some(delivered.to_string_lossy().into_owned()),
                LabelSource::TheFile | LabelSource::None => None,
            },
        }
    }

    /// Where its labels are read from when it is judged again.
    pub fn labels(&self) -> LabelSource {
        match &self.delivered {
            Some(delivered) => LabelSource::Delivered(PathBuf::from(delivered)),
            None => LabelSource::None,
        }
    }
}

/// Candidate provenance of a held file so a refusal on resume remembers the right peer, video,
/// or source instead of re-fetching it forever.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HeldFileOrigin {
    /// The held file's path in the hold folder (matches an entry in `held_files`).
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub path: String,
    /// Candidate source: `"soulseek"`, `"youtube"`, or `"mornye"`.
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub source: String,
    /// Peer username for Soulseek, or `"youtube"` for YouTube; omitted for Mornye.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    /// Peer filename for Soulseek, or YouTube `video_id`; omitted for Mornye.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
}

impl HeldFileOrigin {
    pub fn soulseek(path: impl Into<String>, peer: impl Into<String>, filename: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            source: "soulseek".to_string(),
            peer: Some(peer.into()),
            candidate: Some(filename.into()),
        }
    }

    pub fn youtube(path: impl Into<String>, video_id: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            source: "youtube".to_string(),
            peer: Some("youtube".to_string()),
            candidate: Some(video_id.into()),
        }
    }

    pub fn mornye(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            source: "mornye".to_string(),
            peer: None,
            candidate: None,
        }
    }
}

/// A held acquisition: a heart waiting out a Soulseek outage, or a heart, a play's file or an
/// album track waiting for an answer, a proof or the person. HeldSinceUtc survives a restart, so
/// a Soulseek wait is the setting's length in total, not that long again after every restart.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HeldAcquisition {
    pub kind: HeldKind,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub provider: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub external_id: String,
    pub requested_by: Option<String>,
    #[serde(with = "datetime::utc")]
    pub held_since_utc: DateTime<Utc>,
    /// Why the acquisition runs; None on a record written before origins were kept, which is a
    /// heart of its kind.
    pub origin: Option<AcquisitionOrigin>,
    /// What the hold waits for; None for a heart waiting out a Soulseek outage.
    pub waiting_for: Option<WaitingFor>,
    /// Everyone waiting on it, each with what they heard; seeded from `requested_by` when none is
    /// listed.
    pub holders: Vec<Holder>,
    /// The people who asked to keep the heard audio anyway, saved before the keep is carried out.
    pub keep_requested: Vec<String>,
    /// The catalog track's clip print, taken once for the clip check.
    pub clip_print: Option<Vec<u32>>,
    /// The files this record holds in the one hold path.
    pub held_files: Vec<String>,
    /// Those of `held_files` Lidarr brought, each with where its labels are read from.
    pub lidarr_files: Vec<HeldLidarrFile>,
    /// The folder token each of `held_files` was stamped with when it was first seen in its hold folder (see
    /// `folder_token`); a file with none is judged by the unstamped rule.
    pub file_tokens: BTreeMap<String, String>,
    /// Candidate provenance for files in `held_files`, used on resume to remember refusals and
    /// restore source attribution on acceptance.
    pub file_origins: Vec<HeldFileOrigin>,
    /// How many held copies for this acquisition have already been refused on resume, bounding
    /// hold-and-retry loops.
    pub hold_refusals: u32,
    /// Whether a held Mornye copy for this acquisition was already refused on resume, so Mornye
    /// is skipped on subsequent retries.
    pub mornye_refused: bool,
    /// The album row and catalog track of a held album track.
    pub album_track: Option<HeldAlbumTrack>,
    /// The line its downloads row shows while it waits.
    pub line: Option<String>,
}

impl Default for HeldAcquisition {
    fn default() -> Self {
        HeldAcquisition {
            kind: HeldKind::Track,
            provider: String::new(),
            external_id: String::new(),
            requested_by: None,
            held_since_utc: datetime::min_value(),
            origin: None,
            waiting_for: None,
            holders: Vec::new(),
            keep_requested: Vec::new(),
            clip_print: None,
            held_files: Vec::new(),
            lidarr_files: Vec::new(),
            file_tokens: BTreeMap::new(),
            file_origins: Vec::new(),
            hold_refusals: 0,
            mornye_refused: false,
            album_track: None,
            line: None,
        }
    }
}

impl HeldAcquisition {
    /// The hold's key: the acquisition and, when it waits for something, what it waits for, so two
    /// holds of one song for different reasons never take each other's place.
    pub fn key(&self) -> String {
        match self.waiting_for {
            Some(waiting) => format!("{}:{}", self.base_key(), waiting.name()),
            None => self.base_key(),
        }
    }

    /// The acquisition's own key, `Kind:provider:id`, the same for every hold of it.
    pub fn base_key(&self) -> String {
        format!("{}:{}:{}", self.kind.name(), self.provider, self.external_id)
    }

    /// Why the acquisition runs: the stored origin, else a heart of the record's kind.
    pub fn origin(&self) -> AcquisitionOrigin {
        self.origin.unwrap_or(match self.kind {
            HeldKind::Track => AcquisitionOrigin::Heart,
            HeldKind::Album => AcquisitionOrigin::AlbumHeart,
        })
    }

    /// Whether its downloads row offers to keep the heard audio anyway: a song held while
    /// AcoustID is off, or a held track of an album heart.
    pub fn keeps_anyway(&self) -> bool {
        match self.waiting_for {
            Some(WaitingFor::AcoustIdOff) => true,
            Some(WaitingFor::NotYetProven) => self.album_track.is_some(),
            _ => false,
        }
    }

    /// The id a person's hold keeps a heard copy under: one per person and acquisition, the same
    /// whatever the hold waits for.
    pub fn copy_holder_id(&self, user: &str) -> String {
        let user = dotnet::to_lower_invariant(user.trim());
        format!("heart:{}:{user}", self.base_key())
    }

    /// The folder the record's files wait in: one per acquisition, under [`held_root`].
    pub fn hold_folder(&self, download_path: &Path) -> PathBuf {
        let name: String = self.base_key().chars().map(folder_char).collect();
        held_root(download_path).join(name)
    }

    /// The holders a record that lists none stands for: its one requester, with nothing known of
    /// what they heard.
    pub fn seeded_holders(requested_by: Option<&str>) -> Vec<Holder> {
        requested_by
            .filter(|user| !dotnet::is_blank(user))
            .map(|user| {
                vec![Holder {
                    user: user.to_string(),
                    ..Default::default()
                }]
            })
            .unwrap_or_default()
    }

    /// Fills `holders` from `requested_by` when none is listed.
    pub fn seed_holders(&mut self) {
        if self.holders.is_empty() {
            self.holders = Self::seeded_holders(self.requested_by.as_deref());
        }
    }

    /// Keeps the labels of the Lidarr files it still holds, one per file: a file that left the
    /// record takes its labels with it, its folder token, and its candidate origin.
    pub(crate) fn tidy_lidarr_files(&mut self) {
        let held = &self.held_files;
        let mut seen: Vec<String> = Vec::new();
        self.lidarr_files.retain(|file| {
            let keep = held.contains(&file.path) && !seen.contains(&file.path);
            if keep {
                seen.push(file.path.clone());
            }
            keep
        });
        self.tidy_file_tokens();
        self.tidy_file_origins();
    }

    /// Keeps only the folder tokens of files it still holds.
    fn tidy_file_tokens(&mut self) {
        let held = &self.held_files;
        self.file_tokens.retain(|path, _| held.contains(path));
    }

    /// Keeps only the candidate origins of files it still holds, one per file.
    fn tidy_file_origins(&mut self) {
        let held = &self.held_files;
        let mut seen: Vec<String> = Vec::new();
        self.file_origins.retain(|origin| {
            let keep = held.contains(&origin.path) && !seen.contains(&origin.path);
            if keep {
                seen.push(origin.path.clone());
            }
            keep
        });
    }

    /// Each held file with the token it carries, None when it carries none yet.
    pub fn files_with_tokens(&self) -> Vec<(String, Option<String>)> {
        self.held_files
            .iter()
            .map(|file| (file.clone(), self.file_tokens.get(file).cloned()))
            .collect()
    }

    /// Whether `holders` says more than `requested_by` already does, so the file must carry it.
    fn writes_holders(&self) -> bool {
        !self.holders.is_empty() && self.holders != Self::seeded_holders(self.requested_by.as_deref())
    }
}

/// The folder under the download path's incoming folder that every held file waits in.
pub const HELD_FOLDER_NAME: &str = "held";

/// How the folder of one person's keep copies, beside a hold's files, begins.
pub const KEPT_FOR_PREFIX: &str = "kept-for-";

/// Where every held file waits: `<download path>/<incoming folder>/held`.
pub fn held_root(download_path: &Path) -> PathBuf {
    download_path.join(INCOMING_FOLDER_NAME).join(HELD_FOLDER_NAME)
}

/// A character as a folder name holds it: letters, digits, '-', '_' and '.' as they are, any other
/// as '_'.
fn folder_char(c: char) -> char {
    if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
        c
    } else {
        '_'
    }
}

/// By hand, because the file also carries the computed `Key` (ignored on read). Why a hold runs,
/// what it waits for, who holds it and what it keeps are written only when set, so a hold with
/// none of them is written exactly as before.
impl Serialize for HeldAcquisition {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let holders = self.writes_holders();
        let optional = [
            self.origin.is_some(),
            self.waiting_for.is_some(),
            holders,
            !self.keep_requested.is_empty(),
            self.clip_print.is_some(),
            !self.held_files.is_empty(),
            !self.lidarr_files.is_empty(),
            !self.file_tokens.is_empty(),
            !self.file_origins.is_empty(),
            self.hold_refusals > 0,
            self.mornye_refused,
            self.album_track.is_some(),
            self.line.is_some(),
        ]
        .into_iter()
        .filter(|written| *written)
        .count();
        let mut s = serializer.serialize_struct("HeldAcquisition", 6 + optional)?;
        s.serialize_field("Kind", &self.kind)?;
        s.serialize_field("Provider", &self.provider)?;
        s.serialize_field("ExternalId", &self.external_id)?;
        s.serialize_field("RequestedBy", &self.requested_by)?;
        s.serialize_field("HeldSinceUtc", &datetime::format_utc(&self.held_since_utc))?;
        if let Some(origin) = &self.origin {
            s.serialize_field("Origin", origin)?;
        }
        if let Some(waiting) = &self.waiting_for {
            s.serialize_field("WaitingFor", waiting)?;
        }
        if holders {
            s.serialize_field("Holders", &self.holders)?;
        }
        if !self.keep_requested.is_empty() {
            s.serialize_field("KeepRequested", &self.keep_requested)?;
        }
        if let Some(print) = &self.clip_print {
            s.serialize_field("ClipPrint", print)?;
        }
        if !self.held_files.is_empty() {
            s.serialize_field("HeldFiles", &self.held_files)?;
        }
        if !self.lidarr_files.is_empty() {
            s.serialize_field("LidarrFiles", &self.lidarr_files)?;
        }
        if !self.file_tokens.is_empty() {
            s.serialize_field("FileTokens", &self.file_tokens)?;
        }
        if !self.file_origins.is_empty() {
            s.serialize_field("FileOrigins", &self.file_origins)?;
        }
        if self.hold_refusals > 0 {
            s.serialize_field("HoldRefusals", &self.hold_refusals)?;
        }
        if self.mornye_refused {
            s.serialize_field("MornyeRefused", &self.mornye_refused)?;
        }
        if let Some(track) = &self.album_track {
            s.serialize_field("AlbumTrack", track)?;
        }
        if let Some(line) = &self.line {
            s.serialize_field("Line", line)?;
        }
        s.serialize_field("Key", &self.key())?;
        s.end()
    }
}

/// The held acquisitions, on disk: hearts waiting out a Soulseek outage, and hearts, imports and
/// album tracks waiting for an answer, a proof or the person. Without it a restart during a six
/// hour wait would drop every one of them without a word, where before the wait existed they at
/// least landed as MP3s. Written whole on every change, after the change and outside the holds'
/// lock, one save at a time: each save reads the holds once it is its turn, so the later save
/// always writes the newer holds. Read record by record: one this build cannot read is kept as it
/// was and written back unchanged, and the files it names are never deleted.
pub struct SoulseekHoldStore {
    path: Option<PathBuf>,
    held: Arc<Mutex<DotnetDictionary<HeldAcquisition>>>,
    /// The records this build could not read (a value a newer build wrote), each exactly as it
    /// was on disk, written after the others.
    unread: Arc<Vec<Box<RawValue>>>,
    /// The files those records name.
    unread_files: HashSet<PathBuf>,
    /// What went wrong when the file was there but could not be read at all, and was kept aside.
    unreadable: Option<String>,
    /// Held for each save, so two saves never write at once.
    saving: Arc<Mutex<()>>,
    /// Runs once, in the next save, between its read of the holds and its write.
    #[cfg(test)]
    after_snapshot: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// The judge of its held files, with the wait for those that cannot be told.
    proof: Arc<FolderProof>,
    /// This store's id in the folder-token path registry.
    owner: u64,
    /// Runs a hold again by its key once its files can be told; set by the resumer.
    hook: Arc<Mutex<Option<WakeHook>>>,
    /// The stamping tasks `stamp_later` started, so a test can wait for them to end.
    #[cfg(test)]
    stamping: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

/// Runs a hold again by its key.
pub type WakeHook = Arc<dyn Fn(&str) + Send + Sync>;

/// The line a held download's row shows while its files cannot be told.
pub const FOLDER_LINE: &str = "Waiting for the download folder to come back";

/// The words the holds file's messages name its store by.
const HELD_DOWNLOADS: &str = "Held downloads";

/// What a save and a stamp need, shared with work that runs off the runtime's threads.
#[derive(Clone)]
struct Saver {
    path: Option<PathBuf>,
    held: Arc<Mutex<DotnetDictionary<HeldAcquisition>>>,
    unread: Arc<Vec<Box<RawValue>>>,
    saving: Arc<Mutex<()>>,
    owner: u64,
    #[cfg(test)]
    after_snapshot: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
}

impl Saver {
    /// Writes the holds whole, in the order they were added (a freed place taken first), then the
    /// records this build could not read as they were. Called after a change, never with the
    /// holds' lock held; a failed write is logged and the holds go on in memory.
    fn save(&self) {
        let _ = store_file::try_save_with(self.path.as_deref(), &self.saving, HELD_DOWNLOADS, || {
            let held: Vec<HeldAcquisition> = self.held.lock().values().cloned().collect();
            #[cfg(test)]
            if let Some(pause) = self.after_snapshot.lock().take() {
                pause();
            }
            OnDisk {
                held,
                unread: &self.unread,
            }
        });
    }

    /// Sets each stamped token on every record that still lists its file without a token, registers the tokens
    /// and saves once when one was set.
    fn apply_stamps(&self, stamped: &[(String, String)]) {
        let changed = {
            let mut map = self.held.lock();
            let records: Vec<HeldAcquisition> = map.values().cloned().collect();
            let mut changed = false;
            for mut record in records {
                let mut set = false;
                for (path, token) in stamped {
                    if record.held_files.contains(path) && !record.file_tokens.contains_key(path) {
                        record.file_tokens.insert(path.clone(), token.clone());
                        set = true;
                    }
                }
                if set {
                    map.set(record.key(), record);
                    changed = true;
                }
            }
            if changed {
                register_tokens(self.owner, &map);
            }
            changed
        };
        if changed {
            self.save();
        }
    }
}

/// Whether any held record for `base_key` still lists at least one held file.
fn has_held_files(map: &DotnetDictionary<HeldAcquisition>, base_key: &str) -> bool {
    map.values()
        .any(|record| record.base_key() == base_key && !record.held_files.is_empty())
}

/// Replaces this store's entry in the folder-token path registry with every token its records carry.
fn register_tokens(owner: u64, map: &DotnetDictionary<HeldAcquisition>) {
    folder_token::register(
        owner,
        map.values().flat_map(|record| {
            record
                .file_tokens
                .iter()
                .map(|(path, token)| (path.as_str(), token.as_str()))
        }),
    );
}

/// Judges `files` (none stamped yet) on the calling thread and applies the tokens of those seen in their folder.
fn stamp_files(proof: &FolderProof, saver: &Saver, files: Vec<String>) {
    let asked: Vec<(String, Option<String>)> = files.iter().map(|file| (file.clone(), None)).collect();
    let stamped: Vec<(String, String)> = files
        .into_iter()
        .zip(proof.judge(&asked))
        .filter_map(|(file, judged)| judged.stamped.map(|token| (file, token)))
        .collect();
    if !stamped.is_empty() {
        saver.apply_stamps(&stamped);
    }
}

impl SoulseekHoldStore {
    /// A store kept at `path` (loaded now), or in memory only when it is absent or blank. A file
    /// that cannot be read at all is kept aside as `<name>.broken-<unix time>` and the store
    /// starts empty, saying so ([`Self::unreadable`]).
    pub fn new(path: Option<impl AsRef<Path>>) -> Self {
        let path = path
            .map(|p| p.as_ref().to_path_buf())
            .filter(|p| !p.as_os_str().to_string_lossy().trim().is_empty());
        let mut held = DotnetDictionary::default();
        let mut unread = Vec::new();
        let mut unread_files = HashSet::new();
        let (records, unreadable) =
            store_file::load_in::<Option<Vec<Box<RawValue>>>>(path.as_deref(), HELD_DOWNLOADS);
        for raw in records.unwrap_or_default() {
            match serde_json::from_str::<HeldAcquisition>(raw.get()) {
                Ok(mut h) => {
                    h.seed_holders();
                    h.tidy_lidarr_files();
                    held.set(h.key(), h);
                }
                Err(e) => {
                    warn!("A held download could not be read and is kept as it is: {e}");
                    unread_files.extend(named_files(&raw));
                    unread.push(raw);
                }
            }
        }
        let owner = folder_token::new_owner();
        register_tokens(owner, &held);
        SoulseekHoldStore {
            path,
            held: Arc::new(Mutex::new(held)),
            unread: Arc::new(unread),
            unread_files,
            unreadable,
            saving: Arc::new(Mutex::new(())),
            #[cfg(test)]
            after_snapshot: Arc::new(Mutex::new(None)),
            proof: FolderProof::new(ProofTimes::default()),
            owner,
            hook: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            stamping: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// The judge of this store's held files.
    pub fn proof(&self) -> &Arc<FolderProof> {
        &self.proof
    }

    fn saver(&self) -> Saver {
        Saver {
            path: self.path.clone(),
            held: self.held.clone(),
            unread: self.unread.clone(),
            saving: self.saving.clone(),
            owner: self.owner,
            #[cfg(test)]
            after_snapshot: self.after_snapshot.clone(),
        }
    }

    /// Stamps the files `record` lists without a token, off the runtime's threads when a runtime is current
    /// (inline otherwise, as in sync tests). Does no disk work on the calling thread inside a runtime.
    fn stamp_later(&self, record: &HeldAcquisition) {
        let files: Vec<String> = record
            .held_files
            .iter()
            .filter(|file| !record.file_tokens.contains_key(*file))
            .cloned()
            .collect();
        if files.is_empty() {
            return;
        }
        let (proof, saver) = (self.proof.clone(), self.saver());
        let work = move || stamp_files(&proof, &saver, files);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let _task = runtime.spawn_blocking(work);
                #[cfg(test)]
                self.stamping.lock().push(_task);
            }
            Err(_) => work(),
        }
    }

    /// Waits until every stamping task `stamp_later` started has ended: for tests that move or empty a hold
    /// folder, which Windows refuses while a stamp has a file in it open.
    #[cfg(test)]
    pub(crate) async fn stamps_done(&self) {
        loop {
            let tasks: Vec<tokio::task::JoinHandle<()>> = std::mem::take(&mut *self.stamping.lock());
            if tasks.is_empty() {
                return;
            }
            for task in tasks {
                task.await.expect("a stamping task ends");
            }
        }
    }

    /// Stamps every file any record lists without a token, now, on the calling thread: for tests that file a
    /// hold and then change its folder.
    #[cfg(test)]
    pub(crate) fn stamp_now(&self) {
        let files: Vec<String> = self
            .held
            .lock()
            .values()
            .flat_map(|record| {
                record
                    .held_files
                    .iter()
                    .filter(|file| !record.file_tokens.contains_key(*file))
                    .cloned()
                    .collect::<Vec<String>>()
            })
            .collect();
        if !files.is_empty() {
            stamp_files(&self.proof, &self.saver(), files);
        }
    }

    /// Judges every held file of `record` by its token, off the runtime's threads, and stores the tokens of files
    /// stamped now. Answers each file with its judgment, in `held_files` order.
    pub async fn tell_async(&self, record: &HeldAcquisition) -> Vec<(String, Judged)> {
        let files = record.files_with_tokens();
        let judged = self.proof.judge_async(files.clone()).await;
        let stamped: Vec<(String, String)> = files
            .iter()
            .zip(&judged)
            .filter_map(|((path, _), judged)| judged.stamped.clone().map(|token| (path.clone(), token)))
            .collect();
        if !stamped.is_empty() {
            self.saver().apply_stamps(&stamped);
        }
        files.into_iter().map(|(path, _)| path).zip(judged).collect()
    }

    /// Sets what runs a hold again once its files can be told, and wakes every parked hold whose files can be
    /// told now.
    pub fn set_wake(&self, hook: WakeHook) {
        *self.hook.lock() = Some(hook);
        if tokio::runtime::Handle::try_current().is_ok() {
            self.proof.poke();
        }
    }

    /// Parks every hold of the acquisition `base_key` until none of their held files is left that cannot be told,
    /// then runs each again through the wake hook (by its key at that time, so a key changed meanwhile still
    /// runs). Their rows say [`FOLDER_LINE`] meanwhile, the line each showed before put back when they wake. A hold
    /// parked already keeps its wake and takes the files listed now. Nothing parks when the holds list no files,
    /// or outside a runtime.
    pub fn park_folder_wait(&self, base_key: &str) {
        let changed = {
            let mut before: HashMap<String, Option<String>> = HashMap::new();
            let mut map = self.held.lock();
            let records: Vec<HeldAcquisition> = map
                .values()
                .filter(|record| record.base_key() == base_key)
                .cloned()
                .collect();
            let mut files = Vec::new();
            for mut record in records {
                files.extend(record.files_with_tokens());
                if record.line.as_deref() != Some(FOLDER_LINE) {
                    before.insert(record.key(), record.line.take());
                    record.line = Some(FOLDER_LINE.to_string());
                    map.set(record.key(), record);
                }
            }
            let changed = !before.is_empty();
            if !files.is_empty() && tokio::runtime::Handle::try_current().is_ok() {
                let (saver, hook, base) = (self.saver(), self.hook.clone(), base_key.to_string());
                self.proof.park(
                    base_key,
                    files,
                    Arc::new(move || {
                        let Some(hook) = hook.lock().clone() else {
                            return false;
                        };
                        let keys: Vec<String> = {
                            let mut map = saver.held.lock();
                            let mut records: Vec<HeldAcquisition> = map
                                .values()
                                .filter(|record| record.base_key() == base)
                                .cloned()
                                .collect();
                            records.sort_by_key(|record| record.held_since_utc);
                            for record in &mut records {
                                if record.line.as_deref() == Some(FOLDER_LINE) {
                                    record.line = before.get(&record.key()).cloned().flatten();
                                    map.set(record.key(), record.clone());
                                }
                            }
                            records.iter().map(HeldAcquisition::key).collect()
                        };
                        saver.save();
                        for key in keys {
                            hook(&key);
                        }
                        true
                    }),
                );
            }
            changed
        };
        if changed {
            self.save();
            warn!("A held download ({base_key}) waits for its download folder to come back");
        }
    }

    /// Why the store started empty when its file was there but could not be read (the file is
    /// kept aside); None when it read.
    pub fn unreadable(&self) -> Option<&str> {
        self.unreadable.as_deref()
    }

    /// Whether the store's own lock is held now, for tests that watch where ends are told.
    #[cfg(test)]
    pub fn locked(&self) -> bool {
        self.held.is_locked()
    }

    /// Every hold, oldest first.
    pub fn snapshot(&self) -> Vec<HeldAcquisition> {
        let mut list: Vec<HeldAcquisition> = self.held.lock().values().cloned().collect();
        // A stable sort: holds from the same instant keep their order.
        list.sort_by_key(|h| h.held_since_utc);
        list
    }

    /// Records a hold, its holders seeded from its requester when it lists none, in one write. A
    /// hold already there under the same key keeps its first start time and takes in what the new
    /// record brings: a person not listed yet joins it (a listed person's entry is replaced only by
    /// one heard later), each joining person in it by the new record's route as well as by any
    /// they had; a song's hold that a hearted album's track joins becomes that album's held track,
    /// the people already in it kept there by their song; and its held files, their Lidarr labels,
    /// the keeps asked for and its line join the hold's own. Answers the hold as kept.
    pub fn hold(&self, held: HeldAcquisition) -> HeldAcquisition {
        let (kept, changed) = self.hold_in_memory(held);
        if changed {
            self.save();
        }
        self.stamp_later(&kept);
        kept
    }

    /// [`Self::hold`] without the save, with whether anything changed.
    fn hold_in_memory(&self, mut held: HeldAcquisition) -> (HeldAcquisition, bool) {
        held.seed_holders();
        held.tidy_lidarr_files();
        let mut map = self.held.lock();
        let key = held.key();
        // A file another hold of the same acquisition stamped keeps its token here too (a hold again).
        let base = held.base_key();
        for file in &held.held_files {
            if held.file_tokens.contains_key(file) {
                continue;
            }
            if let Some(token) = map
                .values()
                .filter(|record| record.base_key() == base)
                .find_map(|record| record.file_tokens.get(file))
            {
                held.file_tokens.insert(file.clone(), token.clone());
            }
        }
        if let Some(existing) = map.get(&key) {
            let mut kept = existing.clone();
            let joining = HoldRoute::of(&held);
            let mut changed = take_album_track(&mut kept, held.album_track.take());
            let own = HoldRoute::of(&kept);
            changed |= merge_holders(&mut kept.holders, held.holders, own, joining);
            for file in held.held_files {
                if !kept.held_files.contains(&file) {
                    kept.held_files.push(file);
                    changed = true;
                }
            }
            for file in held.lidarr_files {
                if !kept.lidarr_files.contains(&file) {
                    kept.lidarr_files.retain(|known| known.path != file.path);
                    kept.lidarr_files.push(file);
                    changed = true;
                }
            }
            for (path, token) in held.file_tokens {
                if let std::collections::btree_map::Entry::Vacant(slot) = kept.file_tokens.entry(path) {
                    slot.insert(token);
                    changed = true;
                }
            }
            for origin in held.file_origins {
                if !kept.file_origins.contains(&origin) {
                    kept.file_origins.retain(|known| known.path != origin.path);
                    kept.file_origins.push(origin);
                    changed = true;
                }
            }
            if held.hold_refusals > kept.hold_refusals {
                kept.hold_refusals = held.hold_refusals;
                changed = true;
            }
            if held.mornye_refused && !kept.mornye_refused {
                kept.mornye_refused = true;
                changed = true;
            }
            for user in held.keep_requested {
                if !kept
                    .keep_requested
                    .iter()
                    .any(|known| dotnet::eq_ignore_case(known.trim(), user.trim()))
                {
                    kept.keep_requested.push(user);
                    changed = true;
                }
            }
            if let Some(line) = held.line.filter(|line| kept.line.as_ref() != Some(line)) {
                kept.line = Some(line);
                changed = true;
            }
            if !changed {
                return (kept, false);
            }
            kept.tidy_lidarr_files();
            map.set(key, kept.clone());
            register_tokens(self.owner, &map);
            return (kept, true);
        }
        map.set(key, held.clone());
        register_tokens(self.owner, &map);
        (held, true)
    }

    /// Ends the hold `key`: its held files that no other record names go with it, and the labels
    /// of those Lidarr brought with them.
    pub fn release(&self, key: &str) {
        {
            let mut map = self.held.lock();
            let Some(ended) = map.get(key).cloned() else {
                return;
            };
            let base_key = ended.base_key();
            map.remove(key);
            self.delete_unnamed_files(&ended, &map);
            register_tokens(self.owner, &map);
            if !has_held_files(&map, &base_key) {
                self.proof.unpark(&base_key);
            }
        }
        self.save();
    }

    /// The hold under `key`, when there is one.
    pub fn get(&self, key: &str) -> Option<HeldAcquisition> {
        self.held.lock().get(key).cloned()
    }

    /// Takes `user` off the hold `key`, with any keep they asked for. The hold ends when nobody is
    /// left (its held files going with it, as [`Self::release`] takes them): None then, and None
    /// when there is no such hold. A hold that lists nobody, or not this person, is answered as it
    /// is. When the person who asked first leaves, the next holder is the one it is requested by.
    pub fn release_holder(&self, key: &str, user: &str) -> Option<HeldAcquisition> {
        let user = user.trim();
        let left = {
            let mut map = self.held.lock();
            let mut kept = map.get(key)?.clone();
            let before = kept.holders.len();
            kept.holders
                .retain(|holder| !dotnet::eq_ignore_case(holder.user.trim(), user));
            if kept.holders.len() == before {
                return Some(kept);
            }
            kept.keep_requested
                .retain(|asked| !dotnet::eq_ignore_case(asked.trim(), user));
            if kept.holders.is_empty() {
                let base_key = kept.base_key();
                map.remove(key);
                self.delete_unnamed_files(&kept, &map);
                register_tokens(self.owner, &map);
                if !has_held_files(&map, &base_key) {
                    self.proof.unpark(&base_key);
                }
                None
            } else {
                if kept
                    .requested_by
                    .as_deref()
                    .is_some_and(|first| dotnet::eq_ignore_case(first.trim(), user))
                {
                    kept.requested_by = Some(kept.holders[0].user.clone());
                }
                map.set(key.to_string(), kept.clone());
                Some(kept)
            }
        };
        self.save();
        left
    }

    /// Every hold of one acquisition (`Kind:provider:id`), whatever it waits for, oldest first.
    pub fn records_for(&self, base_key: &str) -> Vec<HeldAcquisition> {
        let mut list: Vec<HeldAcquisition> = self
            .held
            .lock()
            .values()
            .filter(|held| held.base_key() == base_key)
            .cloned()
            .collect();
        list.sort_by_key(|held| held.held_since_utc);
        list
    }

    /// Files the hold `key` under another wait, keeping everything else; into a hold already
    /// waiting for that, its holders join. Answers the hold as kept, or None when there is no
    /// such hold.
    pub fn move_to(&self, key: &str, waiting_for: Option<WaitingFor>) -> Option<HeldAcquisition> {
        let kept = {
            let mut map = self.held.lock();
            let mut moved = map.get(key)?.clone();
            if moved.waiting_for == waiting_for {
                return Some(moved);
            }
            map.remove(key);
            moved.waiting_for = waiting_for;
            let new_key = moved.key();
            let kept = match map.get(&new_key) {
                Some(existing) => {
                    let mut kept = existing.clone();
                    let joining = HoldRoute::of(&moved);
                    take_album_track(&mut kept, moved.album_track.take());
                    let own = HoldRoute::of(&kept);
                    merge_holders(&mut kept.holders, moved.holders, own, joining);
                    for file in moved.held_files {
                        if !kept.held_files.contains(&file) {
                            kept.held_files.push(file);
                        }
                    }
                    for file in moved.lidarr_files {
                        if !kept.lidarr_files.contains(&file) {
                            kept.lidarr_files.retain(|known| known.path != file.path);
                            kept.lidarr_files.push(file);
                        }
                    }
                    for (path, token) in moved.file_tokens {
                        kept.file_tokens.entry(path).or_insert(token);
                    }
                    for origin in moved.file_origins {
                        if !kept.file_origins.contains(&origin) {
                            kept.file_origins.retain(|known| known.path != origin.path);
                            kept.file_origins.push(origin);
                        }
                    }
                    kept.hold_refusals = kept.hold_refusals.max(moved.hold_refusals);
                    kept.mornye_refused |= moved.mornye_refused;
                    kept.tidy_lidarr_files();
                    kept
                }
                None => moved,
            };
            map.set(new_key, kept.clone());
            register_tokens(self.owner, &map);
            kept
        };
        self.save();
        self.stamp_later(&kept);
        Some(kept)
    }

    /// Removes the hold for `key` and deletes its held files through `gated_fs` under `passes`,
    /// stopping immediately on a stale pass or lost-disk error. The record is only removed and
    /// saved after file deletion succeeds (or reports `NotFound`).
    pub fn release_with_pass(
        &self,
        key: &str,
        passes: &crate::services::gate::gated_fs::PassSet,
    ) -> Result<(), crate::services::gate::gated_fs::GatedFsError> {
        let peeked = self.held.lock().get(key).cloned();
        if let Some(record) = peeked {
            delete_held_files_with_pass(passes, &record)?;
            let removed = {
                let mut map = self.held.lock();
                let removed = map.remove(key);
                if removed {
                    register_tokens(self.owner, &map);
                }
                removed
            };
            if removed {
                self.save();
            }
        }
        Ok(())
    }

    /// Drops `user` from `key`, deleting the held files through `gated_fs` under `passes` when
    /// `user` was the last holder. Only removes and saves the record after file deletion succeeds
    /// (or reports `NotFound`).
    pub fn release_holder_with_pass(
        &self,
        key: &str,
        user: &str,
        passes: &crate::services::gate::gated_fs::PassSet,
    ) -> Result<Option<HeldAcquisition>, crate::services::gate::gated_fs::GatedFsError> {
        let last_holder_record = {
            let map = self.held.lock();
            let Some(record) = map.get(key) else {
                return Ok(None);
            };
            let remaining_any = record
                .holders
                .iter()
                .any(|holder| !dotnet::eq_ignore_case(&holder.user, user));
            (!remaining_any).then(|| record.clone())
        };
        if let Some(record) = last_holder_record {
            delete_held_files_with_pass(passes, &record)?;
        }
        let remaining = {
            let mut map = self.held.lock();
            let Some(mut record) = map.get(key).cloned() else {
                return Ok(None);
            };
            record
                .holders
                .retain(|holder| !dotnet::eq_ignore_case(&holder.user, user));
            if record.holders.is_empty() {
                map.remove(key);
                register_tokens(self.owner, &map);
                None
            } else {
                map.set(key.to_string(), record.clone());
                register_tokens(self.owner, &map);
                Some(record)
            }
        };
        self.save();
        Ok(remaining)
    }

    /// Changes the hold `key` in place (who asked to keep it, its prints, the shim's tries, its
    /// held files) and saves it; a held file it no longer holds takes its Lidarr labels with it.
    /// A change of what it waits for files it under its new key. Answers the hold as kept, or None
    /// when there is no such hold.
    pub fn update(&self, key: &str, change: impl FnOnce(&mut HeldAcquisition)) -> Option<HeldAcquisition> {
        let kept = {
            let mut map = self.held.lock();
            let mut kept = map.get(key)?.clone();
            let old_base = kept.base_key();
            change(&mut kept);
            kept.tidy_lidarr_files();
            let new_key = kept.key();
            let new_base = kept.base_key();
            if new_key != key {
                map.remove(key);
            }
            map.set(new_key, kept.clone());
            register_tokens(self.owner, &map);
            if !has_held_files(&map, &old_base) {
                self.proof.unpark(&old_base);
            }
            if new_base != old_base && !has_held_files(&map, &new_base) {
                self.proof.unpark(&new_base);
            }
            kept
        };
        self.save();
        self.stamp_later(&kept);
        Some(kept)
    }

    /// Every file under `root` (the one hold path) that waits in a hold's own folder and that no
    /// hold names: a hold that ended before its files went, or a crash between. A keep's copies
    /// beside a hold's files ([`KEPT_FOR_PREFIX`]) go too, at Octo's start no keep being under
    /// way, except one a hold names (a joined keep's copy filed as held), and their folder once
    /// empty. Other folders there (a Lidarr follow's) are not a hold's and are left alone; an
    /// emptied hold folder goes. A file a record this build could not read names stays, and
    /// nothing goes at all when the holds file could not be read: the holds it kept are unknown.
    /// A file that a holds file kept aside beside the store's (`<name>.broken-*`) names, as
    /// written or as the holds file writes it, stays on every start for as long as that file is
    /// there, each start logging how many held files each such file keeps, and nothing goes when
    /// one of those cannot be read. Nothing goes either unless `root` shows a marker whose token this store's own
    /// records carry (`folder_token`): a share not mounted yet, a bare mount point or an empty store sweeps nothing.
    /// Answers how many files went.
    pub fn sweep_unnamed(&self, root: &Path) -> usize {
        if let Some(unreadable) = &self.unreadable {
            warn!(
                "Held files were left as they are, since the holds that name them are unknown: {unreadable}"
            );
            return 0;
        }
        let kept_aside = match self.kept_aside_texts() {
            Ok(texts) => texts,
            Err(unread) => {
                warn!(
                    "Held files were left as they are, since a kept-aside holds file could not be read: {unread}"
                );
                return 0;
            }
        };
        let licensed = match self.proof.marker_of(root) {
            MarkerRead::Token(token) => folder_token::owner_knows(self.owner, root, &token),
            _ => false,
        };
        if !licensed {
            warn!(
                "Held files in {} were left as they are: the folder does not show the marker its holds were filed under \
                 (its share may not be mounted yet)",
                root.display()
            );
        }
        let mut keeps = vec![0usize; kept_aside.len()];
        let mut is_named = |file: &Path| {
            let mut any = false;
            if !kept_aside.is_empty() {
                let needles = names_in_holds_file(file);
                for (i, (_, text)) in kept_aside.iter().enumerate() {
                    if needles.iter().any(|needle| text.contains(needle.as_str())) {
                        keeps[i] += 1;
                        any = true;
                    }
                }
            }
            any
        };
        let mut named: HashSet<PathBuf> = self
            .held
            .lock()
            .values()
            .flat_map(|record| record.held_files.iter().map(PathBuf::from))
            .collect();
        named.extend(self.unread_files.iter().cloned());
        let Ok(folders) = std::fs::read_dir(root) else {
            log_kept_aside(&kept_aside, &keeps);
            return 0;
        };
        let mut swept = 0;
        for folder in folders.flatten().map(|entry| entry.path()) {
            let is_holds = folder.is_dir()
                && folder.file_name().is_some_and(|name| {
                    let name = name.to_string_lossy();
                    [HeldKind::Track, HeldKind::Album]
                        .iter()
                        .any(|kind| name.starts_with(&format!("{}_", kind.name())))
                });
            if !is_holds {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&folder) else {
                continue;
            };
            for file in files.flatten().map(|entry| entry.path()) {
                let copies = file.is_dir()
                    && file
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with(KEPT_FOR_PREFIX));
                if copies {
                    if let Ok(left) = std::fs::read_dir(&file) {
                        for copy in left.flatten().map(|entry| entry.path()) {
                            if copy.is_file()
                                && !named.contains(&copy)
                                && !is_named(&copy)
                                && licensed
                                && std::fs::remove_file(&copy).is_ok()
                            {
                                swept += 1;
                            }
                        }
                    }
                    // Only an empty folder goes.
                    if licensed {
                        let _ = std::fs::remove_dir(&file);
                    }
                    continue;
                }
                if file.is_file()
                    && !named.contains(&file)
                    && !is_named(&file)
                    && licensed
                    && std::fs::remove_file(&file).is_ok()
                {
                    swept += 1;
                }
            }
            // Only an empty folder goes.
            if licensed {
                let _ = std::fs::remove_dir(&folder);
            }
        }
        log_kept_aside(&kept_aside, &keeps);
        swept
    }

    /// Pass-gated counterpart of [`Self::sweep_unnamed`]: routes every directory read and file
    /// removal under `root` through `gated_fs` under `passes`, stopping immediately on a stale
    /// pass, missing target pass, or lost-disk error.
    pub fn sweep_unnamed_with_pass(
        &self,
        root: &Path,
        passes: &crate::services::gate::gated_fs::PassSet,
    ) -> Result<usize, crate::services::gate::gated_fs::GatedFsError> {
        use crate::services::gate::gated_fs::{self, GatedFsError, RootFileError};

        if let Some(unreadable) = &self.unreadable {
            warn!(
                "Held files were left as they are, since the holds that name them are unknown: {unreadable}"
            );
            return Ok(0);
        }
        let kept_aside = match self.kept_aside_texts() {
            Ok(texts) => texts,
            Err(unread) => {
                warn!(
                    "Held files were left as they are, since a kept-aside holds file could not be read: {unread}"
                );
                return Ok(0);
            }
        };
        let marker_path = root.join(folder_token::MARKER_NAME);
        let licensed = match gated_fs::read_to_string(passes, &marker_path) {
            Ok(text) => folder_token::token_in(&text)
                .is_some_and(|token| folder_token::owner_knows(self.owner, root, &token)),
            Err(err) if err.is_not_found() => false,
            Err(err) => return Err(err),
        };
        if !licensed {
            warn!(
                "Held files in {} were left as they are: the folder does not show the marker its holds were filed under",
                root.display()
            );
            return Ok(0);
        }
        let mut keeps = vec![0usize; kept_aside.len()];
        let mut is_named = |file: &Path| {
            let mut any = false;
            if !kept_aside.is_empty() {
                let needles = names_in_holds_file(file);
                for (i, (_, text)) in kept_aside.iter().enumerate() {
                    if needles.iter().any(|needle| text.contains(needle.as_str())) {
                        keeps[i] += 1;
                        any = true;
                    }
                }
            }
            any
        };
        let mut named: HashSet<PathBuf> = self
            .held
            .lock()
            .values()
            .flat_map(|record| record.held_files.iter().map(PathBuf::from))
            .collect();
        named.extend(self.unread_files.iter().cloned());
        let folders = match gated_fs::read_dir(passes, root) {
            Ok(entries) => entries,
            Err(err) if err.is_not_found() => {
                log_kept_aside(&kept_aside, &keeps);
                return Ok(0);
            }
            Err(err) => return Err(err),
        };
        let mut swept = 0usize;
        for entry in folders {
            let folder = root.join(&entry.name);
            let name = entry.name.to_string_lossy();
            let is_holds = [HeldKind::Track, HeldKind::Album]
                .iter()
                .any(|kind| name.starts_with(&format!("{}_", kind.name())));
            if !is_holds || !gated_fs::is_dir(passes, &folder)? {
                continue;
            }
            let files = match gated_fs::read_dir(passes, &folder) {
                Ok(entries) => entries,
                Err(err) if err.is_not_found() => continue,
                Err(err) => return Err(err),
            };
            for file_entry in files {
                let file = folder.join(&file_entry.name);
                let file_name = file_entry.name.to_string_lossy();
                if file_name.starts_with(KEPT_FOR_PREFIX) && gated_fs::is_dir(passes, &file)? {
                    if let Ok(copies) = gated_fs::read_dir(passes, &file) {
                        for copy_entry in copies {
                            let copy = file.join(&copy_entry.name);
                            if gated_fs::is_file(passes, &copy)? && !named.contains(&copy) && !is_named(&copy)
                            {
                                match gated_fs::remove_file(passes, &copy) {
                                    Ok(()) => swept += 1,
                                    Err(err) if err.is_not_found() => {}
                                    Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => {
                                        return Err(err);
                                    }
                                    Err(err)
                                        if err.as_root_file().is_some_and(RootFileError::is_lost_disk) =>
                                    {
                                        return Err(err);
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                    }
                    let _ = gated_fs::remove_dir(passes, &file);
                    continue;
                }
                if gated_fs::is_file(passes, &file)? && !named.contains(&file) && !is_named(&file) {
                    match gated_fs::remove_file(passes, &file) {
                        Ok(()) => swept += 1,
                        Err(err) if err.is_not_found() => {}
                        Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => {
                            return Err(err);
                        }
                        Err(err) if err.as_root_file().is_some_and(RootFileError::is_lost_disk) => {
                            return Err(err);
                        }
                        Err(_) => {}
                    }
                }
            }
            let _ = gated_fs::remove_dir(passes, &folder);
        }
        log_kept_aside(&kept_aside, &keeps);
        Ok(swept)
    }

    /// Every holds file kept aside beside the store's own (`<name>.broken-*`) with its text, read
    /// as bytes since such a file seldom reads as JSON. Octo never deletes these. An error names
    /// the one that could not be read (or the folder, when it could not be listed).
    fn kept_aside_texts(&self) -> Result<Vec<(PathBuf, String)>, String> {
        let Some(path) = &self.path else {
            return Ok(Vec::new());
        };
        let Some(name) = path.file_name() else {
            return Ok(Vec::new());
        };
        let prefix = format!("{}.broken-", name.to_string_lossy());
        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        let mut texts = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with(&prefix) {
                continue;
            }
            let kept = entry.path();
            match std::fs::read(&kept) {
                Ok(bytes) => texts.push((kept, String::from_utf8_lossy(&bytes).into_owned())),
                Err(e) => return Err(format!("{}: {e}", kept.display())),
            }
        }
        Ok(texts)
    }

    /// Writes the holds whole, in the order they were added (a freed place taken first), then the
    /// records this build could not read as they were. Called after a change, never with the
    /// holds' lock held; a failed write is logged and the holds go on in memory.
    fn save(&self) {
        self.saver().save();
    }

    /// Deletes the held files of `ended`, a hold that just ended, that no hold left in `map` and
    /// no record this build could not read names.
    fn delete_unnamed_files(&self, ended: &HeldAcquisition, map: &DotnetDictionary<HeldAcquisition>) {
        for file in &ended.held_files {
            if !map.values().any(|record| record.held_files.contains(file))
                && !self.unread_files.contains(Path::new(file))
            {
                let _ = std::fs::remove_file(file);
            }
        }
    }
}

impl Drop for SoulseekHoldStore {
    /// A store that ends takes its paths out of the folder-token registry.
    fn drop(&mut self) {
        folder_token::register(self.owner, std::iter::empty::<(&str, &str)>());
    }
}

/// The holds file's list: the records read, then the ones that could not be, as they were.
struct OnDisk<'a> {
    held: Vec<HeldAcquisition>,
    unread: &'a [Box<RawValue>],
}

impl Serialize for OnDisk<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut list = serializer.serialize_seq(Some(self.held.len() + self.unread.len()))?;
        for held in &self.held {
            list.serialize_element(held)?;
        }
        for raw in self.unread {
            list.serialize_element(raw)?;
        }
        list.end()
    }
}

/// The ways a holds file can hold `file`'s path: as written, and as the holds file's own writer
/// puts it inside a string (quotes, backslashes, `&`, `'` and every letter past ASCII escaped).
fn delete_held_files_with_pass(
    passes: &crate::services::gate::gated_fs::PassSet,
    record: &HeldAcquisition,
) -> Result<(), crate::services::gate::gated_fs::GatedFsError> {
    use crate::services::gate::gated_fs::{self, GatedFsError, RootFileError};

    let mut parents: HashSet<PathBuf> = HashSet::new();
    for path in &record.held_files {
        let file = Path::new(path);
        match gated_fs::remove_file(passes, file) {
            Ok(()) => {}
            Err(err) if err.is_not_found() => {}
            Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
            Err(err) if err.as_root_file().is_some_and(RootFileError::is_lost_disk) => {
                return Err(err);
            }
            Err(err) => {
                warn!("Could not delete held file {}: {err}", file.display());
            }
        }
        if let Some(parent) = file.parent() {
            parents.insert(parent.to_path_buf());
        }
    }
    for parent in parents {
        let _ = gated_fs::remove_dir(passes, &parent);
    }
    Ok(())
}

fn names_in_holds_file(file: &Path) -> Vec<String> {
    let plain = file.to_string_lossy().into_owned();
    let quoted = octo_core::json::quote(&plain, octo_core::json::Escaping::Default);
    let escaped = quoted
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(&quoted)
        .to_string();
    let mut needles = vec![plain];
    if !escaped.is_empty() && escaped != needles[0] {
        needles.push(escaped);
    }
    needles.retain(|needle| !needle.is_empty());
    needles
}

/// Logs, for each holds file kept aside beside the store's own, how many held files it kept on
/// this start (`keeps`, in the same order as `kept_aside`).
fn log_kept_aside(kept_aside: &[(PathBuf, String)], keeps: &[usize]) {
    for ((path, _), kept) in kept_aside.iter().zip(keeps) {
        warn!(
            "{kept} held files are kept because {}, a holds file that could not be read, names them; they stay for as long as that file is there",
            path.display()
        );
    }
}

/// The files a record this build could not read names under `HeldFiles`, as far as that reads.
fn named_files(raw: &RawValue) -> Vec<PathBuf> {
    serde_json::from_str::<serde_json::Value>(raw.get())
        .ok()
        .as_ref()
        .and_then(|record| record.get("HeldFiles"))
        .and_then(serde_json::Value::as_array)
        .map(|files| {
            files
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

/// A song's hold that a hearted album's track joins becomes that album's held track, run as an
/// album heart's: it takes the track `joining` brings when it has none, and the people already in
/// it, there by their song, keep saying so. True when it changed.
fn take_album_track(kept: &mut HeldAcquisition, joining: Option<HeldAlbumTrack>) -> bool {
    let Some(track) = joining.filter(|_| kept.album_track.is_none()) else {
        return false;
    };
    for holder in &mut kept.holders {
        if holder.routes.is_empty() {
            holder.routes = vec![HoldRoute::Song];
        }
    }
    kept.album_track = Some(track);
    kept.origin = Some(AcquisitionOrigin::AlbumHeart);
    true
}

/// Takes `joining` into `holders` of a hold whose own route is `own`, one entry per person
/// (ignoring case), each joining person in it by the route they list, else by `route`, the route
/// of the record they came with: a person not listed is added; a listed person's entry is
/// replaced by one heard later (keeping the album context it had), otherwise takes the album
/// context it lacked, and either way is in it by every route they had and every route they join
/// by. A person in it by its own route only lists none. True when anything changed.
fn merge_holders(holders: &mut Vec<Holder>, joining: Vec<Holder>, own: HoldRoute, route: HoldRoute) -> bool {
    let listed = |routes: Vec<HoldRoute>| if routes == [own] { Vec::new() } else { routes };
    let mut changed = false;
    for mut holder in joining {
        if holder.user.trim().is_empty() {
            continue;
        }
        let joins_by = if holder.routes.is_empty() {
            vec![route]
        } else {
            std::mem::take(&mut holder.routes)
        };
        let Some(known) = holders
            .iter_mut()
            .find(|known| dotnet::eq_ignore_case(known.user.trim(), holder.user.trim()))
        else {
            holder.routes = listed(joins_by);
            holders.push(holder);
            changed = true;
            continue;
        };
        // A real play's record wins over one Octo made, whatever their times; of two of one kind
        // the later one wins.
        let heard_later = match (&known.heard, &holder.heard) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(was), Some(now)) => match (was.server_made, now.server_made) {
                (true, false) => true,
                (false, true) => false,
                _ => now.heard_at > was.heard_at,
            },
        };
        // The videos an imitation tried stay tried, until a real play clears them.
        let tried: Vec<String> =
            known
                .imitation_tries
                .iter()
                .chain(&holder.imitation_tries)
                .fold(Vec::new(), |mut all, video| {
                    if !all.contains(video) {
                        all.push(video.clone());
                    }
                    all
                });
        let tries = known.unproven_tries.max(holder.unproven_tries);
        if heard_later {
            let context = known.context.take();
            let had = std::mem::take(&mut known.routes);
            *known = holder;
            if known.context.is_none() {
                known.context = context;
            }
            known.routes = had;
            changed = true;
        } else if known.context.is_none() && holder.context.is_some() {
            known.context = holder.context;
            changed = true;
        }
        let real = known.heard.as_ref().is_some_and(|heard| !heard.server_made);
        if real {
            if !known.imitation_tries.is_empty()
                || known.imitation_busy
                || known.imitation_video.is_some()
                || known.unproven_tries > 0
            {
                known.imitation_tries.clear();
                known.imitation_busy = false;
                known.imitation_video = None;
                known.unproven_tries = 0;
                changed = true;
            }
        } else {
            if known.imitation_tries != tried {
                known.imitation_tries = tried;
                changed = true;
            }
            if known.unproven_tries != tries {
                known.unproven_tries = tries;
                changed = true;
            }
        }
        let mut routes = if known.routes.is_empty() {
            vec![own]
        } else {
            known.routes.clone()
        };
        for joined in joins_by {
            if !routes.contains(&joined) {
                routes.push(joined);
            }
        }
        let routes = listed(routes);
        if known.routes != routes {
            known.routes = routes;
            changed = true;
        }
    }
    changed
}

/// A `Dictionary<string, T>`'s enumeration order: insertion order, except that an entry added
/// after a removal takes the most recently freed slot. The file is written in this order.
#[derive(Debug)]
struct DotnetDictionary<T> {
    slots: Vec<Option<(String, T)>>,
    index: HashMap<String, usize>,
    /// Freed slots, the most recently freed last.
    free: Vec<usize>,
}

impl<T> Default for DotnetDictionary<T> {
    fn default() -> Self {
        DotnetDictionary {
            slots: Vec::new(),
            index: HashMap::new(),
            free: Vec::new(),
        }
    }
}

impl<T> DotnetDictionary<T> {
    fn get(&self, key: &str) -> Option<&T> {
        self.index
            .get(key)
            .and_then(|&i| self.slots[i].as_ref().map(|(_, v)| v))
    }

    /// `dict[key] = value`: replaces in place, or adds.
    fn set(&mut self, key: String, value: T) {
        if let Some(&i) = self.index.get(&key) {
            self.slots[i] = Some((key, value));
            return;
        }
        let i = match self.free.pop() {
            Some(i) => i,
            None => {
                self.slots.push(None);
                self.slots.len() - 1
            }
        };
        self.index.insert(key.clone(), i);
        self.slots[i] = Some((key, value));
    }

    fn remove(&mut self, key: &str) -> bool {
        let Some(i) = self.index.remove(key) else {
            return false;
        };
        self.slots[i] = None;
        self.free.push(i);
        true
    }

    fn values(&self) -> impl Iterator<Item = &T> {
        self.slots.iter().filter_map(|s| s.as_ref().map(|(_, v)| v))
    }
}

#[cfg(test)]
#[path = "soulseek_hold_store_wire_tests.rs"]
mod wire_tests;

#[cfg(test)]
#[path = "soulseek_hold_store_disk_tests.rs"]
mod disk_tests;

#[cfg(test)]
#[path = "soulseek_hold_store_folder_tests.rs"]
mod folder_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// Files a live hold with one real held file under `root` and stamps it now (minting `root`'s marker when it
    /// has none), so `store`'s records carry `root`'s token and its sweep may take files no hold names.
    fn stamp_live(store: &SoulseekHoldStore, root: &Path) {
        let folder = root.join("Track_soulseek_live");
        std::fs::create_dir_all(&folder).expect("a folder");
        let file = folder.join("live.flac");
        std::fs::write(&file, b"x").expect("written");
        store.hold(HeldAcquisition {
            held_files: vec![file.to_string_lossy().into_owned()],
            ..held(HeldKind::Track, "live", 1)
        });
        store.stamp_now();
    }

    const FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/rust-migration/fixtures/state/soulseek-holds.json"
    );

    fn held(kind: HeldKind, id: &str, minute: u32) -> HeldAcquisition {
        HeldAcquisition {
            kind,
            provider: "soulseek".into(),
            external_id: id.into(),
            requested_by: Some("brandon".into()),
            held_since_utc: Utc.with_ymd_and_hms(2026, 10, 3, 12, minute, 0).unwrap(),
            ..Default::default()
        }
    }

    fn heard_at(video: &str, minute: u32, server_made: bool) -> HeardRecord {
        HeardRecord {
            heard_at: Utc.with_ymd_and_hms(2026, 11, 15, 12, minute, 0).unwrap(),
            source: octo_core::fingerprint::heart_gate::HeardSource::Video {
                id: video.into(),
                size: Some(10),
                content_type: "audio/mp4".into(),
                itag: None,
            },
            sample_id: None,
            seconds: None,
            server_made,
        }
    }

    fn holding(record: HeardRecord, tries: &[&str]) -> HeldAcquisition {
        HeldAcquisition {
            holders: vec![Holder {
                user: "brandon".into(),
                heard: Some(record),
                imitation_tries: tries.iter().map(|video| video.to_string()).collect(),
                imitation_busy: !tries.is_empty(),
                ..Default::default()
            }],
            ..held(HeldKind::Track, "help", 1)
        }
    }

    /// A real play's record wins over the one Octo made, whatever their times and videos, and
    /// clears what the imitation left; Octo's later record never takes a real play's place, and
    /// the videos tried stay tried until a real play.
    #[test]
    fn a_real_play_of_another_video_wins() {
        let store = SoulseekHoldStore::new(None::<std::path::PathBuf>);
        store.hold(holding(heard_at("made-video1", 30, true), &["tried-vid01"]));
        let kept = store.hold(holding(heard_at("real-video1", 10, false), &[]));
        let holder = &kept.holders[0];
        assert_eq!(holder.heard, Some(heard_at("real-video1", 10, false)));
        assert!(holder.imitation_tries.is_empty() && !holder.imitation_busy);

        let store = SoulseekHoldStore::new(None::<std::path::PathBuf>);
        store.hold(holding(heard_at("real-video1", 10, false), &[]));
        let kept = store.hold(holding(heard_at("made-video1", 30, true), &["tried-vid01"]));
        assert_eq!(kept.holders[0].heard, Some(heard_at("real-video1", 10, false)));
        assert!(kept.holders[0].imitation_tries.is_empty());

        let store = SoulseekHoldStore::new(None::<std::path::PathBuf>);
        store.hold(holding(heard_at("made-video1", 10, true), &["tried-vid01"]));
        let kept = store.hold(holding(heard_at("made-video2", 30, true), &["tried-vid02"]));
        assert_eq!(kept.holders[0].heard, Some(heard_at("made-video2", 30, true)));
        assert_eq!(kept.holders[0].imitation_tries, ["tried-vid01", "tried-vid02"]);
    }

    #[test]
    fn the_fixture_round_trips_byte_for_byte() {
        let text = std::fs::read_to_string(FIXTURE).expect("the fixture is in the repo");
        let list: Vec<HeldAcquisition> = serde_json::from_str(&text).expect("the fixture reads");
        assert_eq!(list[1].key(), "Album:soulseek:Ab9Cd8Ef7Gh6Ij5Kl4Mn3o");
        assert_eq!(octo_core::json::to_string(&list), text.trim_end_matches('\n'));
    }

    #[test]
    fn holds_survive_a_restart_and_a_second_hold_keeps_the_first_start() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("config").join("soulseek-holds.json");
        let store = SoulseekHoldStore::new(Some(&path));
        let first = store.hold(held(HeldKind::Track, "a", 5));
        let again = store.hold(held(HeldKind::Track, "a", 9));
        assert_eq!(again, first);
        store.hold(held(HeldKind::Album, "b", 1));

        let reopened = SoulseekHoldStore::new(Some(&path));
        let keys: Vec<String> = reopened.snapshot().iter().map(HeldAcquisition::key).collect();
        assert_eq!(keys, vec!["Album:soulseek:b", "Track:soulseek:a"], "oldest first");

        reopened.release("Album:soulseek:b");
        reopened.release("nothing");
        assert_eq!(SoulseekHoldStore::new(Some(&path)).snapshot().len(), 1);
    }

    #[test]
    fn the_file_keeps_dictionary_order_with_freed_slots_reused() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("soulseek-holds.json");
        let store = SoulseekHoldStore::new(Some(&path));
        store.hold(held(HeldKind::Track, "a", 1));
        store.hold(held(HeldKind::Track, "b", 2));
        store.hold(held(HeldKind::Track, "c", 3));
        store.release("Track:soulseek:a");
        store.hold(held(HeldKind::Track, "d", 4));
        let written: Vec<HeldAcquisition> =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("reads")).expect("parses");
        let ids: Vec<&str> = written.iter().map(|h| h.external_id.as_str()).collect();
        assert_eq!(ids, vec!["d", "b", "c"]);
    }

    /// A holds file that cannot be read (torn, empty, not a list) is kept aside whole, the store
    /// starts empty and says so, and the start's sweep then deletes no held file, also after a
    /// change writes a new file. With no path the holds live in memory.
    #[test]
    fn an_unreadable_file_is_kept_aside_and_its_held_files_stay() {
        for text in [r#"[{"Kind":0,"Provider":"soul"#, "", "{}"] {
            let dir = tempfile::tempdir().expect("a temp dir");
            let path = dir.path().join("soulseek-holds.json");
            std::fs::write(&path, text).expect("writes");
            let root = dir.path().join("held");
            let folder = root.join("Track_soulseek_x");
            std::fs::create_dir_all(&folder).expect("a folder");
            let file = folder.join("a.flac");
            std::fs::write(&file, b"x").expect("written");

            let store = SoulseekHoldStore::new(Some(&path));
            assert!(store.snapshot().is_empty(), "{text:?}");
            let said = store.unreadable().expect("the store says it started empty");
            assert!(said.contains("soulseek-holds.json"), "{said}");
            let aside: Vec<PathBuf> = std::fs::read_dir(dir.path())
                .expect("the folder")
                .flatten()
                .map(|entry| entry.path())
                .filter(|kept| {
                    kept.file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with("soulseek-holds.json.broken-"))
                })
                .collect();
            assert_eq!(aside.len(), 1, "{text:?}");
            assert_eq!(std::fs::read_to_string(&aside[0]).expect("reads"), text);
            assert!(!path.exists(), "{text:?}");

            assert_eq!(store.sweep_unnamed(&root), 0, "{text:?}");
            assert!(file.is_file(), "{text:?}");
            store.hold(held(HeldKind::Track, "b", 1));
            assert_eq!(store.sweep_unnamed(&root), 0, "{text:?}");
            assert!(file.is_file(), "{text:?}");
            assert!(aside[0].is_file(), "{text:?}");
        }

        let memory = SoulseekHoldStore::new(None::<PathBuf>);
        memory.hold(held(HeldKind::Track, "a", 1));
        assert_eq!(memory.snapshot().len(), 1);
        assert!(memory.unreadable().is_none());
    }

    /// `file` as it sits inside a string of a holds file.
    fn in_json(file: &Path) -> String {
        let quoted = octo_core::json::to_string(&file.to_string_lossy());
        quoted[1..quoted.len() - 1].to_string()
    }

    /// A holds file written by the store itself, naming files with an accent, an apostrophe and
    /// an ampersand, and kept aside, keeps those files on every later start.
    #[test]
    fn a_kept_aside_holds_file_keeps_files_named_with_accents_apostrophes_and_ampersands() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("soulseek-holds.json");
        let root = held_root(dir.path());
        let track = root.join("Track_soulseek_x");
        std::fs::create_dir_all(&track).expect("a folder");
        let names = [
            "Beyoncé - Déjà Vu.flac",
            "Don't Stop.flac",
            "Simon & Garfunkel - Kathy.flac",
        ];
        let files: Vec<PathBuf> = names.iter().map(|name| track.join(name)).collect();
        for file in &files {
            std::fs::write(file, b"x").expect("written");
        }
        let stray = track.join("stray.flac");
        std::fs::write(&stray, b"x").expect("written");
        let writer = SoulseekHoldStore::new(Some(&path));
        writer.hold(HeldAcquisition {
            held_files: files
                .iter()
                .map(|file| file.to_string_lossy().into_owned())
                .collect(),
            ..held(HeldKind::Track, "x", 1)
        });
        drop(writer);
        let written = std::fs::read_to_string(&path).expect("written");
        for name in names {
            assert!(!written.contains(name), "the holds file escapes {name}");
        }
        let aside = dir.path().join("soulseek-holds.json.broken-5");
        std::fs::rename(&path, &aside).expect("kept aside");

        for start in 0..2 {
            let later = SoulseekHoldStore::new(Some(&path));
            assert!(later.unreadable().is_none(), "start {start}");
            stamp_live(&later, &root);
            later.sweep_unnamed(&root);
            later.hold(held(HeldKind::Track, "other", 1));
            for file in &files {
                assert!(
                    file.is_file(),
                    "start {start}: the kept-aside file names {}",
                    file.display()
                );
            }
            assert!(!stray.exists(), "start {start}: no hold names it");
        }
    }

    /// Every start names each kept-aside holds file and how many held files it keeps, a file a
    /// live hold names too not counted.
    #[test]
    fn every_start_says_which_kept_aside_holds_file_keeps_how_many_held_files() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("soulseek-holds.json");
        let root = held_root(dir.path());
        let track = root.join("Track_soulseek_x");
        std::fs::create_dir_all(&track).expect("a folder");
        let kept = [track.join("a.flac"), track.join("b.flac")];
        let live = track.join("c.flac");
        for file in kept.iter().chain([&live]) {
            std::fs::write(file, b"x").expect("written");
        }
        let store = SoulseekHoldStore::new(Some(&path));
        store.hold(HeldAcquisition {
            held_files: vec![live.to_string_lossy().into_owned()],
            ..held(HeldKind::Track, "live", 1)
        });
        drop(store);
        let aside = dir.path().join("soulseek-holds.json.broken-9");
        let text = format!(
            r#"[{{"HeldFiles":["{}","{}","{}"#,
            in_json(&kept[0]),
            in_json(&kept[1]),
            in_json(&live)
        );
        std::fs::write(&aside, text).expect("writes");

        for start in 0..2 {
            let (logs, _guard) = crate::services::test_support::LogCapture::start();
            let later = SoulseekHoldStore::new(Some(&path));
            assert_eq!(later.sweep_unnamed(&root), 0, "start {start}");
            let warned = logs.at(tracing::Level::WARN);
            let said: Vec<&String> = warned
                .iter()
                .filter(|line| line.contains(&aside.display().to_string()))
                .collect();
            assert_eq!(said.len(), 1, "start {start}: {warned:?}");
            assert!(
                said[0].starts_with("2 held files are kept"),
                "start {start}: {}",
                said[0]
            );
        }
    }

    /// The files a holds file that could not be read names stay on the start that kept it aside
    /// and on every later one, once a change has written a new holds file without them, while a
    /// file no hold names is still swept.
    #[test]
    fn a_kept_aside_holds_file_keeps_its_held_files_on_every_later_start() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("soulseek-holds.json");
        let root = held_root(dir.path());
        let track = root.join("Track_soulseek_x");
        let album = root.join("Album_soulseek_y");
        std::fs::create_dir_all(&track).expect("a folder");
        std::fs::create_dir_all(&album).expect("a folder");
        let song = track.join("a.flac");
        let side = album.join("01 b.flac");
        std::fs::write(&song, b"x").expect("written");
        std::fs::write(&side, b"x").expect("written");
        let torn = format!(
            r#"[{{"Kind":0,"Provider":"soulseek","HeldFiles":["{}"]}},{{"Kind":1,"HeldFiles":["{}","#,
            in_json(&song),
            in_json(&side)
        );
        std::fs::write(&path, torn).expect("writes");

        let first = SoulseekHoldStore::new(Some(&path));
        assert!(first.unreadable().is_some());
        assert_eq!(first.sweep_unnamed(&root), 0);
        first.hold(held(HeldKind::Track, "other", 1));
        assert!(path.is_file(), "a change writes a new holds file");

        let stray = track.join("stray.flac");
        std::fs::write(&stray, b"x").expect("written");
        for start in 0..2 {
            let later = SoulseekHoldStore::new(Some(&path));
            assert!(later.unreadable().is_none(), "start {start}");
            stamp_live(&later, &root);
            later.sweep_unnamed(&root);
            assert!(song.is_file(), "start {start}: the kept-aside file names it");
            assert!(side.is_file(), "start {start}: the kept-aside file names it");
            assert!(!stray.exists(), "start {start}: no hold names it");
        }
        let aside = std::fs::read_dir(dir.path())
            .expect("the folder")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("soulseek-holds.json.broken-")
            })
            .count();
        assert_eq!(aside, 1, "the kept-aside file stays");
    }

    /// A kept-aside holds file names a file the way JSON writes it, a quote escaped, and that
    /// file stays too.
    #[cfg(unix)]
    #[test]
    fn a_kept_aside_holds_file_keeps_a_file_it_names_in_json_escapes() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("soulseek-holds.json");
        let root = held_root(dir.path());
        let track = root.join("Track_soulseek_x");
        std::fs::create_dir_all(&track).expect("a folder");
        let quoted = track.join(r#"say "hi" \ there.flac"#);
        std::fs::write(&quoted, b"x").expect("written");
        let stray = track.join("stray.flac");
        std::fs::write(&stray, b"x").expect("written");
        let store = SoulseekHoldStore::new(Some(&path));
        stamp_live(&store, &root);
        drop(store);
        let text = format!(r#"[{{"HeldFiles":["{}"#, in_json(&quoted));
        assert!(!text.contains(quoted.to_string_lossy().as_ref()));
        std::fs::write(dir.path().join("soulseek-holds.json.broken-5"), text).expect("writes");

        let later = SoulseekHoldStore::new(Some(&path));
        assert_eq!(later.sweep_unnamed(&root), 1);
        assert!(quoted.is_file(), "the kept-aside file names it, escaped");
        assert!(!stray.exists());
    }

    /// A kept-aside holds file that cannot be read (here a folder by that name) keeps every held
    /// file: the holds it names are unknown.
    #[test]
    fn a_kept_aside_holds_file_that_cannot_be_read_sweeps_nothing() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("soulseek-holds.json");
        let root = dir.path().join("held");
        let track = root.join("Track_soulseek_x");
        std::fs::create_dir_all(&track).expect("a folder");
        let stray = track.join("stray.flac");
        std::fs::write(&stray, b"x").expect("written");
        let store = SoulseekHoldStore::new(Some(&path));
        store.hold(held(HeldKind::Track, "other", 1));
        std::fs::create_dir(dir.path().join("soulseek-holds.json.broken-7")).expect("a folder");

        let later = SoulseekHoldStore::new(Some(&path));
        assert!(later.unreadable().is_none());
        assert_eq!(later.sweep_unnamed(&root), 0);
        assert!(stray.is_file());
    }

    #[test]
    fn a_hold_with_holders_and_a_wait_round_trips_under_its_own_key() {
        let mut record = held(HeldKind::Track, "a", 1);
        record.waiting_for = Some(WaitingFor::AcoustId);
        record.origin = Some(AcquisitionOrigin::Heart);
        record.holders = vec![
            Holder {
                user: "brandon".into(),
                whole_heard_print: Some(vec![1, 2, 3]),
                ..Default::default()
            },
            Holder {
                user: "anna".into(),
                shim_tries: ShimTries {
                    busy_rounds: 2,
                    gone_once: false,
                    last_counted_at: None,
                },
                ..Default::default()
            },
        ];
        record.keep_requested = vec!["anna".into()];
        record.clip_print = Some(vec![7, 8]);
        record.held_files = vec!["/downloads/.octo-incoming/held/x/a.flac".into()];
        let text = octo_core::json::to_string(&record);
        let back: HeldAcquisition = serde_json::from_str(&text).expect("reads");
        assert_eq!(back, record);
        assert_eq!(record.key(), "Track:soulseek:a:AcoustId");
        assert_eq!(record.base_key(), "Track:soulseek:a");
        assert!(text.contains(r#""Key":"Track:soulseek:a:AcoustId""#), "{text}");
    }

    #[test]
    fn a_hold_whose_only_holder_is_its_requester_is_written_as_before() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("soulseek-holds.json");
        let store = SoulseekHoldStore::new(Some(&path));
        let kept = store.hold(held(HeldKind::Track, "a", 1));
        assert_eq!(kept.holders, HeldAcquisition::seeded_holders(Some("brandon")));
        let written = std::fs::read_to_string(&path).expect("written");
        assert!(!written.contains("Holders"), "{written}");
        let reopened = SoulseekHoldStore::new(Some(&path));
        assert_eq!(reopened.snapshot()[0].holders[0].user, "brandon");
    }

    #[test]
    fn copy_holder_ids_are_per_person_whatever_the_hold_waits_for() {
        let mut waiting = held(HeldKind::Track, "a", 1);
        waiting.waiting_for = Some(WaitingFor::Shim);
        let plain = held(HeldKind::Track, "a", 1);
        let id = waiting.copy_holder_id(" Brandon ");
        assert_eq!(id, "heart:Track:soulseek:a:brandon");
        assert_eq!(plain.copy_holder_id("BRANDON"), id);
    }

    #[test]
    fn only_a_song_held_while_acoustid_is_off_or_a_held_album_track_keeps_anyway() {
        let mut record = held(HeldKind::Track, "a", 1);
        assert!(!record.keeps_anyway());
        record.waiting_for = Some(WaitingFor::AcoustIdOff);
        assert!(record.keeps_anyway());
        record.waiting_for = Some(WaitingFor::NotYetProven);
        assert!(!record.keeps_anyway());
        record.album_track = Some(HeldAlbumTrack::default());
        assert!(record.keeps_anyway());
    }

    #[test]
    fn a_record_with_no_origin_is_a_heart_of_its_kind() {
        let track = held(HeldKind::Track, "a", 1);
        assert_eq!(track.origin(), AcquisitionOrigin::Heart);
        let album = held(HeldKind::Album, "b", 1);
        assert_eq!(album.origin(), AcquisitionOrigin::AlbumHeart);
        let mut play = held(HeldKind::Track, "c", 1);
        play.origin = Some(AcquisitionOrigin::Play);
        assert_eq!(play.origin(), AcquisitionOrigin::Play);
    }

    fn heard(video: &str, minute: u32) -> HeardRecord {
        HeardRecord {
            heard_at: Utc.with_ymd_and_hms(2026, 10, 29, 12, minute, 0).unwrap(),
            source: octo_core::fingerprint::heart_gate::HeardSource::Video {
                id: video.into(),
                size: Some(1000),
                content_type: "audio/webm".into(),
                itag: None,
            },
            sample_id: None,
            seconds: None,
            server_made: false,
        }
    }

    fn waiting(user: &str, video: &str, minute: u32) -> HeldAcquisition {
        let mut record = held(HeldKind::Track, "help", 1);
        record.requested_by = Some(user.into());
        record.origin = Some(AcquisitionOrigin::Heart);
        record.waiting_for = Some(WaitingFor::MusicBrainz);
        record.holders = vec![Holder {
            user: user.into(),
            heard: Some(heard(video, minute)),
            ..Default::default()
        }];
        record
    }

    fn videos(record: &HeldAcquisition) -> Vec<(String, Option<String>)> {
        record
            .holders
            .iter()
            .map(|h| {
                let video = h
                    .heard
                    .as_ref()
                    .and_then(|r| r.source.video_id())
                    .map(str::to_string);
                (h.user.clone(), video)
            })
            .collect()
    }

    #[test]
    fn two_people_heart_one_held_song_and_one_unheart_leaves_the_others_hold() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("soulseek-holds.json");
        let store = SoulseekHoldStore::new(Some(&path));
        let first = store.hold(waiting("brandon", "v2009", 1));
        let joined = store.hold(waiting("anna", "v2015", 2));
        assert_eq!(joined.key(), first.key(), "one record");
        assert_eq!(
            videos(&joined),
            [
                ("brandon".to_string(), Some("v2009".to_string())),
                ("anna".to_string(), Some("v2015".to_string()))
            ]
        );
        // An older heard source for a listed person changes nothing; a later one replaces it.
        store.hold(waiting("Brandon", "older", 0));
        let later = store.hold(waiting("BRANDON", "v2009-again", 5));
        assert_eq!(
            later.holders[0].heard.as_ref().unwrap().source.video_id(),
            Some("v2009-again")
        );

        let left = store
            .release_holder(&first.key(), " Brandon ")
            .expect("anna still holds it");
        assert_eq!(videos(&left), [("anna".to_string(), Some("v2015".to_string()))]);
        assert_eq!(left.requested_by.as_deref(), Some("anna"));
        let reopened = SoulseekHoldStore::new(Some(&path));
        assert_eq!(videos(&reopened.snapshot()[0]), videos(&left), "saved");

        assert!(
            reopened.release_holder(&first.key(), "nobody").is_some(),
            "not a holder"
        );
        assert!(
            reopened.release_holder(&first.key(), "anna").is_none(),
            "nobody left"
        );
        assert!(SoulseekHoldStore::new(Some(&path)).snapshot().is_empty());
    }

    /// A song's own hold that a hearted album's held track of the same wait joins becomes that
    /// album's held track: the person already in it by their song stays so, the same person joining
    /// by the album is in it by both, and another joining by the album is in it by the album alone.
    #[test]
    fn a_songs_hold_joined_by_an_album_track_becomes_it_and_each_person_keeps_their_routes() {
        let store = SoulseekHoldStore::new(None::<PathBuf>);
        let song = store.hold(waiting("brandon", "v2009", 1));
        assert_eq!(song.holders[0].routes_in(&song), [HoldRoute::Song]);
        let track = HeldAlbumTrack {
            album_key: "soulseek:album-1".into(),
            song_ids: vec!["help".into()],
            ..Default::default()
        };
        let album = |user: &str| {
            let mut record = waiting(user, "v2009", 1);
            record.album_track = Some(track.clone());
            record.holders[0].heard = None;
            record
        };
        let joined = store.hold(album("brandon"));
        assert_eq!(joined.key(), song.key(), "one record");
        assert_eq!(joined.album_track, Some(track.clone()));
        assert_eq!(
            joined.holders[0].routes_in(&joined),
            [HoldRoute::Song, HoldRoute::Album]
        );
        let joined = store.hold(album("anna"));
        assert_eq!(joined.holders[1].routes_in(&joined), [HoldRoute::Album]);
        assert!(
            joined.holders[1].routes.is_empty(),
            "the hold's own route lists none"
        );
        // The song's heart joining again by its own route changes nothing of the album's.
        let again = store.hold(waiting("brandon", "v2009", 1));
        assert_eq!(again.album_track, Some(track));
        assert_eq!(
            again.holders[0].routes_in(&again),
            [HoldRoute::Song, HoldRoute::Album]
        );
    }

    #[test]
    fn records_of_one_song_are_found_whatever_they_wait_for_and_move_between_waits() {
        let store = SoulseekHoldStore::new(None::<PathBuf>);
        let outage = store.hold(held(HeldKind::Track, "help", 1));
        let mb = store.hold(waiting("brandon", "v", 2));
        store.hold(held(HeldKind::Track, "other", 3));
        let keys: Vec<String> = store
            .records_for("Track:soulseek:help")
            .iter()
            .map(HeldAcquisition::key)
            .collect();
        assert_eq!(keys, vec![outage.key(), mb.key()]);

        let mut acoustid = waiting("anna", "w", 4);
        acoustid.waiting_for = Some(WaitingFor::AcoustId);
        store.hold(acoustid);
        let moved = store
            .move_to(&mb.key(), Some(WaitingFor::AcoustId))
            .expect("moved");
        assert_eq!(moved.key(), "Track:soulseek:help:AcoustId");
        let users: Vec<&str> = moved.holders.iter().map(|h| h.user.as_str()).collect();
        assert_eq!(users, ["anna", "brandon"], "the two holds became one");
        assert!(store.get(&mb.key()).is_none());

        let updated = store
            .update(&moved.key(), |record| {
                record.keep_requested.push("anna".into());
                record.clip_print = Some(vec![1, 2]);
            })
            .expect("updated");
        assert_eq!(store.get(&moved.key()), Some(updated));
        assert!(store.update("missing", |_| {}).is_none());
        assert!(store.move_to("missing", None).is_none());
    }

    #[test]
    fn holds_of_every_origin_survive_a_restart() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("soulseek-holds.json");
        let store = SoulseekHoldStore::new(Some(&path));
        store.hold(waiting("brandon", "v", 1));
        let mut album = held(HeldKind::Album, "help-album", 2);
        album.waiting_for = Some(WaitingFor::LidarrIndexers);
        album.origin = Some(AcquisitionOrigin::AlbumHeart);
        store.hold(album);
        let mut import = held(HeldKind::Track, "imported", 3);
        import.origin = Some(AcquisitionOrigin::Import);
        import.waiting_for = Some(WaitingFor::AcoustId);
        import.held_files = vec!["/downloads/.octo-incoming/held/x/a.flac".into()];
        store.hold(import);

        let reopened = SoulseekHoldStore::new(Some(&path)).snapshot();
        let read: Vec<(String, AcquisitionOrigin, usize)> = reopened
            .iter()
            .map(|h| (h.key(), h.origin(), h.holders.len()))
            .collect();
        assert_eq!(
            read,
            [
                (
                    "Track:soulseek:help:MusicBrainz".to_string(),
                    AcquisitionOrigin::Heart,
                    1
                ),
                (
                    "Album:soulseek:help-album:LidarrIndexers".to_string(),
                    AcquisitionOrigin::AlbumHeart,
                    1
                ),
                (
                    "Track:soulseek:imported:AcoustId".to_string(),
                    AcquisitionOrigin::Import,
                    1
                ),
            ]
        );
        assert_eq!(
            reopened[0].holders[0].heard.as_ref().unwrap().source.video_id(),
            Some("v")
        );
        assert_eq!(reopened[2].held_files.len(), 1);
    }

    #[test]
    fn held_files_wait_in_one_folder_per_acquisition() {
        let record = held(HeldKind::Track, "a|b c", 1);
        let folder = record.hold_folder(Path::new("/downloads"));
        let expected = Path::new("/downloads")
            .join(INCOMING_FOLDER_NAME)
            .join(HELD_FOLDER_NAME)
            .join("Track_soulseek_a_b_c");
        assert_eq!(folder, expected);
    }

    /// A held file Lidarr brought keeps where its labels are read from on its hold, across a
    /// restart; the labels end with the file whenever it leaves the hold (kept, refused or thrown
    /// away), and with the hold itself when it ends.
    #[test]
    fn a_held_lidarr_files_labels_live_and_end_with_its_place_on_the_hold() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("soulseek-holds.json");
        let store = SoulseekHoldStore::new(Some(&path));
        let (lidarr, other) = (
            "/downloads/.octo-incoming/held/Track_soulseek_x/a.flac",
            "/downloads/.octo-incoming/held/Track_soulseek_x/b.flac",
        );
        let brought = HeldLidarrFile::of(
            lidarr,
            &LabelSource::Delivered(PathBuf::from("/downloads/complete/a.flac")),
        );
        let mut record = held(HeldKind::Track, "x", 1);
        record.waiting_for = Some(WaitingFor::AcoustId);
        record.held_files = vec![lidarr.into(), other.into()];
        // One file the hold no longer holds, and one Lidarr label named twice.
        record.lidarr_files = vec![
            brought.clone(),
            brought.clone(),
            HeldLidarrFile::of("/gone.flac", &LabelSource::None),
        ];
        let key = store.hold(record).key();

        assert_eq!(
            store.get(&key).expect("held").lidarr_files,
            std::slice::from_ref(&brought)
        );
        let reopened = SoulseekHoldStore::new(Some(&path));
        let read = reopened.get(&key).expect("held after a restart");
        assert_eq!(read.lidarr_files, std::slice::from_ref(&brought));
        assert_eq!(
            read.lidarr_files[0].labels(),
            LabelSource::Delivered(PathBuf::from("/downloads/complete/a.flac"))
        );
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("written")).expect("JSON");
        assert_eq!(written[0]["LidarrFiles"][0]["Path"], lidarr);

        let left = reopened
            .update(&key, |kept| kept.held_files.retain(|file| file != lidarr))
            .expect("updated");
        assert!(left.lidarr_files.is_empty(), "{left:?}");
        assert_eq!(left.held_files, [other]);

        reopened.update(&key, |kept| {
            kept.held_files.push(lidarr.into());
            kept.lidarr_files.push(brought.clone());
        });
        reopened.release(&key);
        assert!(reopened.snapshot().is_empty());
        assert!(SoulseekHoldStore::new(Some(&path)).snapshot().is_empty());
    }

    /// A second record of a held key brings its files, their labels, its keeps and its line into
    /// the hold, in one write; a hold that ends takes its files with it, except those another hold
    /// names; at start, files of a hold's folder no hold names go, and a Lidarr follow's folder
    /// is left alone.
    #[test]
    fn a_hold_takes_in_what_joins_it_and_its_files_end_with_it() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let root = held_root(dir.path());
        let folder = root.join("Track_soulseek_x");
        std::fs::create_dir_all(&folder).expect("a folder");
        let file = |name: &str| {
            let path = folder.join(name);
            std::fs::write(&path, b"x").expect("written");
            path.to_string_lossy().into_owned()
        };
        let (first, second, shared) = (file("a.flac"), file("b.flac"), file("c.flac"));
        let store = SoulseekHoldStore::new(None::<PathBuf>);
        let mut record = held(HeldKind::Track, "x", 1);
        record.waiting_for = Some(WaitingFor::AcoustId);
        record.held_files = vec![first.clone()];
        let key = store.hold(record.clone()).key();
        let brought = HeldLidarrFile::of(&second, &LabelSource::None);
        let kept = store.hold(HeldAcquisition {
            held_files: vec![second.clone(), shared.clone()],
            lidarr_files: vec![brought.clone()],
            keep_requested: vec!["anna".into()],
            line: Some("Waiting for AcoustID".into()),
            holders: Vec::new(),
            requested_by: None,
            ..record.clone()
        });
        assert_eq!(kept.held_files, [first.clone(), second.clone(), shared.clone()]);
        assert_eq!(kept.lidarr_files, [brought]);
        assert_eq!(kept.keep_requested, ["anna"]);
        assert_eq!(kept.line.as_deref(), Some("Waiting for AcoustID"));

        // Another hold names one of its files: that one stays when this hold ends.
        let mut other = held(HeldKind::Track, "x", 2);
        other.waiting_for = Some(WaitingFor::NotYetProven);
        other.held_files = vec![shared.clone()];
        store.hold(other);
        assert!(store.release_holder(&key, "brandon").is_none());
        assert!(!Path::new(&first).exists() && !Path::new(&second).exists());
        assert!(Path::new(&shared).exists(), "another hold names it");

        // At start: a file no hold names goes, the named one stays, a follow's folder is not a hold's.
        stamp_live(&store, &root);
        let stray = file("stray.flac");
        let follow = root.join("lidarr-follow-x");
        std::fs::create_dir_all(&follow).expect("a folder");
        std::fs::write(follow.join("kept.flac"), b"x").expect("written");
        assert_eq!(store.sweep_unnamed(&root), 1);
        assert!(!Path::new(&stray).exists());
        assert!(Path::new(&shared).exists());
        assert!(follow.join("kept.flac").exists());
    }

    /// At start, a keep's copies left beside a hold's files (a stop between the copy and its
    /// landing) go with their folder, and a hold folder they leave empty goes too.
    #[test]
    fn a_keeps_copies_left_beside_a_holds_files_go_at_start() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let root = held_root(dir.path());
        let folder = root.join("Track_soulseek_x");
        let copies = folder.join(format!("{KEPT_FOR_PREFIX}0123456789abcdef"));
        std::fs::create_dir_all(&copies).expect("a folder");
        std::fs::write(copies.join("a.flac"), b"x").expect("written");
        std::fs::write(copies.join("b.flac"), b"x").expect("written");
        let store = SoulseekHoldStore::new(None::<PathBuf>);
        stamp_live(&store, &root);
        assert_eq!(store.sweep_unnamed(&root), 2);
        assert!(!copies.exists());
        assert!(!folder.exists(), "the emptied hold folder goes");
    }

    /// A keep's copy that a hold names (a joined keep's copy filed as held) stays at start, with its
    /// folder; the other copies beside it go.
    #[test]
    fn a_keeps_copy_a_hold_names_stays_at_start() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let root = held_root(dir.path());
        let folder = root.join("Track_soulseek_x");
        let copies = folder.join(format!("{KEPT_FOR_PREFIX}0123456789abcdef"));
        std::fs::create_dir_all(&copies).expect("a folder");
        let named = copies.join("a.flac");
        std::fs::write(&named, b"x").expect("written");
        std::fs::write(copies.join("b.flac"), b"x").expect("written");
        let store = SoulseekHoldStore::new(None::<PathBuf>);
        store.hold(HeldAcquisition {
            provider: "soulseek".into(),
            external_id: "x".into(),
            requested_by: Some("brandon".into()),
            waiting_for: Some(WaitingFor::NotYetProven),
            held_files: vec![named.to_string_lossy().into_owned()],
            ..Default::default()
        });
        stamp_live(&store, &root);
        assert_eq!(store.sweep_unnamed(&root), 1);
        assert!(named.is_file(), "the hold's own file stays");
        assert!(!copies.join("b.flac").exists());
    }

    /// A person's entry replaced by one heard later keeps the album they listened from and the
    /// hearts that keep them in the hold; a second route joins the first.
    #[test]
    fn a_holder_heard_later_keeps_their_context_and_routes() {
        let store = SoulseekHoldStore::new(None::<PathBuf>);
        let mut record = held(HeldKind::Track, "x", 1);
        record.waiting_for = Some(WaitingFor::NotYetProven);
        record.album_track = Some(HeldAlbumTrack::default());
        record.holders = vec![Holder {
            user: "brandon".into(),
            context: Some(AlbumContext {
                catalog_album_id: "302127".into(),
                ..Default::default()
            }),
            ..Default::default()
        }];
        let key = store.hold(record.clone()).key();
        let kept = store.hold(HeldAcquisition {
            holders: vec![Holder {
                user: "Brandon".into(),
                heard: Some(heard("v", 5)),
                routes: vec![HoldRoute::Song],
                ..Default::default()
            }],
            ..record
        });
        let holder = &kept.holders[0];
        assert!(holder.heard.is_some());
        assert_eq!(
            holder.context.as_ref().map(|c| c.catalog_album_id.as_str()),
            Some("302127")
        );
        assert_eq!(holder.routes, [HoldRoute::Album, HoldRoute::Song]);
        assert_eq!(store.get(&key).expect("held").holders.len(), 1);
    }

    /// A file Lidarr brought with Lidarr writing its tags, or whose delivered copy was not read,
    /// has no labels when it is judged again: never the held file's own tags.
    #[test]
    fn a_held_lidarr_file_without_a_delivered_copy_reads_as_no_labels() {
        for labels in [LabelSource::TheFile, LabelSource::None] {
            let brought = HeldLidarrFile::of("/held/a.flac", &labels);
            assert_eq!(brought.delivered, None, "{labels:?}");
            assert_eq!(brought.labels(), LabelSource::None, "{labels:?}");
        }
    }

    #[tokio::test]
    async fn sweep_unnamed_with_pass_refuses_stale_pass_and_sweeps_with_valid_pass() {
        use crate::services::gate::check::{GateCancel, PointOneOutcome, TargetSet};
        use crate::services::gate::gated_fs::{GatedFsError, Target};
        use crate::services::gate::test_kit::TestGate;

        let dir = tempfile::tempdir().expect("temp dir");
        let pool = tempfile::tempdir().expect("pool temp dir");
        let config = tempfile::tempdir().expect("config temp dir");
        let hold_root = held_root(dir.path());
        std::fs::create_dir_all(hold_root.join("Track_orphan")).expect("orphan dir");
        let orphan = hold_root.join("Track_orphan/stray.flac");
        std::fs::write(&orphan, b"orphan").expect("write orphan");
        let kept_dir = hold_root.join("Track_kept");
        std::fs::create_dir_all(&kept_dir).expect("kept dir");
        let kept_file = kept_dir.join("kept.flac");
        std::fs::write(&kept_file, b"kept").expect("write kept");

        let token = folder_token::new_token();
        std::fs::write(
            hold_root.join(folder_token::MARKER_NAME),
            folder_token::marker_text("Octo hold marker", &token),
        )
        .expect("write marker");

        let store = SoulseekHoldStore::new(Some(config.path().join("holds.json")));
        let mut record = HeldAcquisition {
            kind: HeldKind::Track,
            provider: "deezer".into(),
            external_id: "1".into(),
            held_files: vec![kept_file.to_string_lossy().into_owned()],
            ..Default::default()
        };
        record
            .file_tokens
            .insert(kept_file.to_string_lossy().into_owned(), token.clone());
        store.hold(record);

        let tg = TestGate::new(dir.path(), pool.path());
        let mut unlocked = tg.mint_unlocked();
        let stale_pass = match tg
            .gate
            .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Pass(p) => p.into_passes(),
            other => panic!("expected pass, got {other:?}"),
        };
        tg.checker.set_wait(Target::MusicRoot, "disk down", false);
        let _ = tg
            .gate
            .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
            .await;
        let refused = store.sweep_unnamed_with_pass(&hold_root, &stale_pass);
        assert!(
            matches!(refused, Err(GatedFsError::Stale(Target::MusicRoot))),
            "stale pass must refuse before touching disk: {refused:?}"
        );
        assert!(orphan.is_file(), "orphan file untouched when pass is stale");

        tg.checker.set_pass(Target::MusicRoot);
        let fresh_pass = match tg
            .gate
            .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Pass(p) => p.into_passes(),
            other => panic!("expected fresh pass, got {other:?}"),
        };
        let swept = store
            .sweep_unnamed_with_pass(&hold_root, &fresh_pass)
            .expect("sweep with valid pass");
        assert_eq!(swept, 1);
        assert!(!orphan.exists(), "orphan file removed");
        assert!(kept_file.is_file(), "named file preserved");
    }

    #[tokio::test]
    async fn unparks_folder_wait_on_release_release_holder_and_file_clear() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let root = held_root(dir.path());
        let folder = root.join("Track_soulseek_unpark");
        std::fs::create_dir_all(&folder).expect("folder");
        let file_a = folder.join("a.flac");
        let file_b = folder.join("b.flac");
        std::fs::write(&file_a, b"a").expect("file a");
        std::fs::write(&file_b, b"b").expect("file b");

        let store = SoulseekHoldStore::new(None::<PathBuf>);
        store.proof().set_times(ProofTimes {
            check_within: std::time::Duration::from_secs(5),
            retry_every: std::time::Duration::from_secs(60),
        });

        // Two holds sharing one base_key: releasing one keeps the waiter parked because the sibling still has files.
        let mut first = held(HeldKind::Track, "unpark", 1);
        first.waiting_for = Some(WaitingFor::NotYetProven);
        first.held_files = vec![file_a.to_string_lossy().into_owned()];
        first
            .file_tokens
            .insert(file_a.to_string_lossy().into_owned(), folder_token::new_token());
        let first_key = store.hold(first.clone()).key();
        let base_key = first.base_key();

        let mut second = held(HeldKind::Track, "unpark", 2);
        second.waiting_for = Some(WaitingFor::AcoustIdOff);
        second.held_files = vec![file_b.to_string_lossy().into_owned()];
        second
            .file_tokens
            .insert(file_b.to_string_lossy().into_owned(), folder_token::new_token());
        let second_key = store.hold(second).key();

        store.park_folder_wait(&base_key);
        assert_eq!(store.proof().parked(), vec![base_key.clone()]);

        // Releasing first leaves second with held_files, so waiter stays parked.
        store.release(&first_key);
        assert_eq!(store.proof().parked(), vec![base_key.clone()]);

        // Releasing second clears all held files for base_key, so waiter is unparked.
        store.release(&second_key);
        assert!(store.proof().parked().is_empty());

        // Re-hold and verify release_holder unparks when the last holder leaves.
        let mut third = held(HeldKind::Track, "unpark2", 3);
        third.waiting_for = Some(WaitingFor::NotYetProven);
        third.held_files = vec![file_a.to_string_lossy().into_owned()];
        third
            .file_tokens
            .insert(file_a.to_string_lossy().into_owned(), folder_token::new_token());
        let third_key = store.hold(third.clone()).key();
        let base_key_2 = third.base_key();
        store.park_folder_wait(&base_key_2);
        assert_eq!(store.proof().parked(), vec![base_key_2.clone()]);
        assert!(store.release_holder(&third_key, "brandon").is_none());
        assert!(store.proof().parked().is_empty());

        // Re-hold and verify update clearing held_files unparks the waiter.
        let mut fourth = held(HeldKind::Track, "unpark3", 4);
        fourth.waiting_for = Some(WaitingFor::NotYetProven);
        fourth.held_files = vec![file_a.to_string_lossy().into_owned()];
        fourth
            .file_tokens
            .insert(file_a.to_string_lossy().into_owned(), folder_token::new_token());
        let fourth_key = store.hold(fourth.clone()).key();
        let base_key_3 = fourth.base_key();
        store.park_folder_wait(&base_key_3);
        assert_eq!(store.proof().parked(), vec![base_key_3.clone()]);
        store.update(&fourth_key, |h| h.held_files.clear());
        assert!(store.proof().parked().is_empty());
    }

    /// `file_origins`, `hold_refusals`, and `mornye_refused` round-trip through disk, stay
    /// rollback-safe against `v2026_11_15::HeldAcquisition`, omit themselves when empty/default,
    /// tidy with `held_files`, and survive `move_to`.
    #[test]
    fn held_acquisition_provenance_and_refusals_round_trip_and_stay_rollback_safe() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("holds.json");
        let store = SoulseekHoldStore::new(Some(path.clone()));

        let mut plain = held(HeldKind::Track, "plain", 1);
        plain.waiting_for = Some(WaitingFor::AcoustId);
        store.hold(plain);
        let raw_plain = std::fs::read_to_string(&path).expect("saved plain");
        assert!(!raw_plain.contains("FileOrigins"), "{raw_plain}");
        assert!(!raw_plain.contains("HoldRefusals"), "{raw_plain}");
        assert!(!raw_plain.contains("MornyeRefused"), "{raw_plain}");

        let mut rich = held(HeldKind::Track, "rich", 2);
        rich.waiting_for = Some(WaitingFor::AcoustId);
        rich.held_files = vec!["/held/a.flac".into(), "/held/b.opus".into()];
        rich.file_origins = vec![
            HeldFileOrigin::soulseek("/held/a.flac", "peerA", r"A\song.flac"),
            HeldFileOrigin::youtube("/held/b.opus", "vid123"),
        ];
        rich.hold_refusals = 3;
        rich.mornye_refused = true;
        let key = store.hold(rich.clone()).key();

        let raw = std::fs::read_to_string(&path).expect("saved rich");
        let old_build: Vec<crate::services::v2026_11_15::HeldAcquisition> =
            serde_json::from_str(&raw).expect("v2026_11_15 deserializes newer holds cleanly");
        assert_eq!(old_build.len(), 2);

        let reloaded = SoulseekHoldStore::new(Some(path));
        let got = reloaded.get(&key).expect("reloaded rich hold");
        assert_eq!(got.file_origins, rich.file_origins);
        assert_eq!(got.hold_refusals, 3);
        assert!(got.mornye_refused);

        // Pruning a held file tidies its origin automatically.
        let updated = reloaded
            .update(&key, |kept| {
                kept.held_files.retain(|f| f != "/held/a.flac");
                kept.tidy_lidarr_files();
            })
            .expect("updated");
        assert_eq!(updated.file_origins.len(), 1);
        assert_eq!(updated.file_origins[0].path, "/held/b.opus");

        // `move_to` merging into an existing target hold preserves files, origins, and refusals.
        let mut target = held(HeldKind::Track, "rich", 3);
        target.waiting_for = Some(WaitingFor::MusicBrainz);
        target.hold_refusals = 1;
        reloaded.hold(target);
        let moved = reloaded
            .move_to(&key, Some(WaitingFor::MusicBrainz))
            .expect("moved");
        assert_eq!(moved.held_files, vec!["/held/b.opus".to_string()]);
        assert_eq!(moved.file_origins.len(), 1);
        assert_eq!(moved.hold_refusals, 3);
        assert!(moved.mornye_refused);
    }
}
