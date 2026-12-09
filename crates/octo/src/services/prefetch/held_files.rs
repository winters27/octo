//! What the next play of an outside song serves one caller, decided by one set of rules for the
//! stream path and for every row that lists the song: a file Octo holds for them (fetched ahead,
//! or kept by a heart), the library copy relayed at their audio ceiling, the lossless file a
//! wait serves, the FLAC stand-in, or the video. The stream path reads what is held from the
//! disk; rows read it from the stores' records, never the disk.
//!
//! Lock order: nothing here is called under a routing lock, and no store lock taken here is held
//! while another store's or a routing's is taken.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Utc};
use octo_core::settings::SettingsStore;
use octo_core::soulseek::DeclaredStream;
use octo_core::soulseek::row_facts::{FactsWanted, RowFacts};
use octo_subsonic::Parameters;
use octo_subsonic::subsonic_response_builder::SubsonicResponseBuilder;
use parking_lot::Mutex;

use super::PrefetchService;
use super::convert_rules::GateClient;
use crate::services::family::{
    FamilyCaller, LibraryIndex, LibraryScope, LibraryWriteGate, ScopeResolver, audio_gate,
};
use crate::services::gate::library_read::open_tags;
use crate::services::library::navidrome_song_list;
use crate::services::local::{ILocalLibraryService, KeptFile};
use crate::services::sonic::{NextPlay, RowBpm};
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::soulseek::external_id_registry::RoutingFacts;

/// How many file lengths read from tags are kept; all are forgotten when it fills.
pub const TAG_LENGTHS_MAX: usize = 4096;

/// The one file a caller's next play of a song would take, before the family scope: where it is,
/// its length and size when a record says them, and whether it is the copy fetched ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub path: String,
    pub seconds: Option<i32>,
    pub size: Option<u64>,
    pub ahead: bool,
}

impl Candidate {
    /// A file known by its path alone (one a running play started on).
    pub fn at(path: &str) -> Candidate {
        Candidate {
            path: path.to_string(),
            seconds: None,
            size: None,
            ahead: false,
        }
    }
}

/// What a caller's next play serves from a file Octo holds for the song.
#[derive(Debug, Clone, PartialEq)]
pub enum Held {
    /// The file itself.
    File {
        path: String,
        seconds: Option<i32>,
        suffix: String,
        size: Option<u64>,
        ahead: bool,
    },
    /// The library copy, relayed from Navidrome at the caller's audio ceiling in `format`.
    RelayedAtCeiling {
        format: String,
        seconds: Option<i32>,
        library_id: String,
    },
    /// Not this caller's to have as a file (another member's own): the song plays from its source.
    Withheld,
    /// No file for this caller: the song plays from its source.
    None,
}

/// Who asks and the serve rules now, as one play's choice and one row's facts are decided by.
#[derive(Debug, Clone)]
pub struct ServeInputs<'a> {
    pub user: Option<&'a str>,
    pub caller: Option<&'a FamilyCaller>,
    /// The request comes from an Octo app (`c=Octo`).
    pub octo_app: bool,
    /// Getting songs ahead is on.
    pub prefetch_on: bool,
    /// Wait for lossless on play, as the builder froze it.
    pub lossless: bool,
    pub client: GateClient,
    pub acoust_id_on: bool,
    /// The lossless wait has no time limit.
    pub lossless_timeout_zero: bool,
    /// The caller's plays keep a copy (`play_target`).
    pub play_target: bool,
    /// Presence read from the disk (the stream path) rather than the stores' records (rows).
    pub check_disk: bool,
    /// The video the next play starts on (a row: the routing snapshot's; the stream path: the
    /// video its play is bound to, else the snapshot's). None for a song with no routing.
    pub next_video: Option<&'a str>,
}

/// Owned snapshot of [`ServeInputs`] so `candidate_blocking` can evaluate `check_disk: true` on a
/// blocking pool thread without holding references across a `'static` spawn.
struct OwnedServeInputs {
    user: Option<String>,
    caller: Option<FamilyCaller>,
    octo_app: bool,
    prefetch_on: bool,
    lossless: bool,
    client: GateClient,
    acoust_id_on: bool,
    lossless_timeout_zero: bool,
    play_target: bool,
    check_disk: bool,
    next_video: Option<String>,
}

impl OwnedServeInputs {
    fn from_borrowed(inputs: &ServeInputs<'_>) -> Self {
        Self {
            user: inputs.user.map(str::to_string),
            caller: inputs.caller.cloned(),
            octo_app: inputs.octo_app,
            prefetch_on: inputs.prefetch_on,
            lossless: inputs.lossless,
            client: inputs.client,
            acoust_id_on: inputs.acoust_id_on,
            lossless_timeout_zero: inputs.lossless_timeout_zero,
            play_target: inputs.play_target,
            check_disk: inputs.check_disk,
            next_video: inputs.next_video.map(str::to_string),
        }
    }

    fn as_borrowed(&self) -> ServeInputs<'_> {
        ServeInputs {
            user: self.user.as_deref(),
            caller: self.caller.as_ref(),
            octo_app: self.octo_app,
            prefetch_on: self.prefetch_on,
            lossless: self.lossless,
            client: self.client,
            acoust_id_on: self.acoust_id_on,
            lossless_timeout_zero: self.lossless_timeout_zero,
            play_target: self.play_target,
            check_disk: self.check_disk,
            next_video: self.next_video.as_deref(),
        }
    }
}

/// A copy fetched ahead and not taken by a heart, with the video it was judged against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyCopy {
    pub path: String,
    pub seconds: Option<i32>,
    pub size: Option<u64>,
    pub judged_video: Option<String>,
}

/// A library file as the library index knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFile {
    pub id: String,
    pub seconds: Option<i32>,
    pub size: Option<u64>,
}

/// What the held-file choice reads: the app's stores ([`AppSources`]), or a test's.
pub trait HeldSources: Send + Sync {
    /// A song id's provider and external id, as the stream path reads them.
    fn parse_song_id(&self, id: &str) -> (String, String);
    /// The song's version kept for `user`, else one kept for nobody, else the newest
    /// (`ILocalLibraryService::kept_version`).
    fn kept_version(
        &self,
        user: Option<&str>,
        provider: &str,
        id: &str,
        check_disk: bool,
    ) -> Option<KeptFile>;
    /// The copy fetched ahead, not taken by a heart: the disk's for a play, the record's for a row.
    fn ready_copy(&self, provider: &str, id: &str, check_disk: bool) -> Option<ReadyCopy>;
    fn may_keep_copies(&self, user: &str, caller: Option<&FamilyCaller>) -> bool;
    /// The full path the library index knows a file by.
    fn full_path(&self, path: &str) -> String;
    fn indexed(&self, full_path: &str) -> Option<IndexedFile>;
    /// The file is in a library `caller` may be served from.
    fn allows(&self, caller: &FamilyCaller, song_id: Option<&str>, full_path: &str) -> bool;
    /// The caller's audio ceiling, in kbps.
    fn ceiling(&self, caller: &FamilyCaller) -> Option<u32>;
    /// The format the library copy is relayed in at the caller's ceiling.
    fn ceiling_format(
        &self,
        caller: &FamilyCaller,
        client: GateClient,
        library_id: &str,
        path: &str,
    ) -> String;
    fn play_target(&self, user: Option<&str>) -> bool;
    /// Tells lists that hold these songs that a served value changed.
    fn stamp_ids(&self, ids: &[String]);
}

/// The app's stores, as the held-file choice reads them.
pub struct AppSources {
    pub prefetch: Arc<PrefetchService>,
    pub local: Arc<dyn ILocalLibraryService>,
    pub index: Arc<LibraryIndex>,
    pub scope: ScopeResolver,
    pub registry: Arc<ExternalIdRegistry>,
    pub write_gate: Arc<LibraryWriteGate>,
}

impl HeldSources for AppSources {
    fn parse_song_id(&self, id: &str) -> (String, String) {
        let (_, provider, external) = self.local.parse_song_id(id);
        (
            provider.unwrap_or_default(),
            external.unwrap_or_else(|| id.to_string()),
        )
    }

    fn kept_version(
        &self,
        user: Option<&str>,
        provider: &str,
        id: &str,
        check_disk: bool,
    ) -> Option<KeptFile> {
        // Non-waiting read: returns None immediately while mappings are loading or failed.
        self.local.kept_version(user, provider, id, check_disk)
    }

    fn ready_copy(&self, provider: &str, id: &str, check_disk: bool) -> Option<ReadyCopy> {
        let store = self.prefetch.store();
        let record = store.record(provider, id).filter(|record| !record.promoted)?;
        let path = if check_disk {
            store.ready(provider, id)?.to_string_lossy().into_owned()
        } else {
            record.path.to_string_lossy().into_owned()
        };
        Some(ReadyCopy {
            path,
            seconds: record.seconds,
            size: Some(record.size).filter(|size| *size > 0),
            judged_video: record.judged_video,
        })
    }

    fn may_keep_copies(&self, user: &str, caller: Option<&FamilyCaller>) -> bool {
        self.prefetch.may_keep_copies(user, caller)
    }

    fn full_path(&self, path: &str) -> String {
        navidrome_song_list::full_path(path)
    }

    fn indexed(&self, full_path: &str) -> Option<IndexedFile> {
        self.index.find_by_path(full_path).map(|song| IndexedFile {
            seconds: i32::try_from(song.duration).ok().filter(|seconds| *seconds > 0),
            size: Some(song.size).filter(|size| *size > 0),
            id: song.id,
        })
    }

    fn allows(&self, caller: &FamilyCaller, song_id: Option<&str>, full_path: &str) -> bool {
        let scope = if caller.managed {
            LibraryScope::Viewer(caller.user.clone())
        } else {
            LibraryScope::Shared
        };
        self.scope.allows(&scope, song_id, Some(full_path))
    }

    fn ceiling(&self, caller: &FamilyCaller) -> Option<u32> {
        audio_gate::ceiling(caller)
    }

    fn ceiling_format(
        &self,
        caller: &FamilyCaller,
        client: GateClient,
        library_id: &str,
        path: &str,
    ) -> String {
        let mut parameters = Parameters::new();
        parameters.insert("id".into(), library_id.to_string());
        audio_gate::rewrite_parameters(caller, "stream", &mut parameters, client, false);
        parameters
            .get("format")
            .map(|format| format.trim().to_ascii_lowercase())
            .filter(|format| !format.is_empty() && format != "raw")
            .unwrap_or_else(|| suffix_of(path))
    }

    fn play_target(&self, user: Option<&str>) -> bool {
        self.write_gate.play_target(user).is_some()
    }

    fn stamp_ids(&self, ids: &[String]) {
        self.registry.stamp_ids(ids);
    }
}

/// Everything [`HeldFiles`] reads.
pub struct HeldFilesParts {
    pub sources: Arc<dyn HeldSources>,
    pub settings: Arc<SettingsStore>,
    pub acoust_id_on: Arc<dyn Fn() -> bool + Send + Sync>,
    pub lossless: bool,
}

/// How many tag reads for held files' lengths run at once.
pub const TAG_READS_AT_ONCE: usize = 4;

/// Lengths read from files' tags, by path and size, the reads running, and the permits they run
/// under.
struct TagLengths {
    known: Mutex<HashMap<(String, Option<u64>), Option<i32>>>,
    /// The reads running, each with whether its path was forgotten while it ran (its answer is
    /// then dropped).
    reading: Mutex<HashMap<(String, Option<u64>), bool>>,
    permits: Arc<tokio::sync::Semaphore>,
}

impl Default for TagLengths {
    fn default() -> Self {
        TagLengths {
            known: Mutex::new(HashMap::new()),
            reading: Mutex::new(HashMap::new()),
            permits: Arc::new(tokio::sync::Semaphore::new(TAG_READS_AT_ONCE)),
        }
    }
}

/// The files Octo holds for outside songs, as the next play of each serves them.
pub struct HeldFiles {
    parts: HeldFilesParts,
    lengths: Arc<TagLengths>,
    bpm: OnceLock<Arc<dyn RowBpm>>,
}

impl HeldFiles {
    pub fn new(parts: HeldFilesParts) -> Self {
        HeldFiles {
            parts,
            lengths: Arc::new(TagLengths::default()),
            bpm: OnceLock::new(),
        }
    }

    /// Forgets the tag lengths read from `paths` (the mapping index changed what is there), so
    /// the next row that serves one of them reads it again.
    pub fn forget_lengths(&self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        let named = |path: &String| paths.iter().any(|gone| gone == path);
        for ((path, _), forgotten) in self.lengths.reading.lock().iter_mut() {
            if named(path) {
                *forgotten = true;
            }
        }
        self.lengths.known.lock().retain(|(path, _), _| !named(path));
    }

    /// The live settings.
    pub fn settings(&self) -> &Arc<SettingsStore> {
        &self.parts.settings
    }

    /// Whether `user`'s plays keep a copy.
    pub fn play_target(&self, user: Option<&str>) -> bool {
        self.parts.sources.play_target(user)
    }

    pub fn acoust_id_on(&self) -> bool {
        (self.parts.acoust_id_on)()
    }

    /// Wait for lossless on play, as the builder froze it.
    pub fn lossless(&self) -> bool {
        self.parts.lossless
    }

    /// A song id's provider and external id, as the stream path reads them.
    pub fn parse_song_id(&self, id: &str) -> (String, String) {
        self.parts.sources.parse_song_id(id)
    }

    /// Where rows read their tempo from, set once (by the tempo store's wiring).
    pub fn set_bpm(&self, bpm: Arc<dyn RowBpm>) {
        let _ = self.bpm.set(bpm);
    }

    /// The tempo of the song under `id` for what its next play serves, with when it was read.
    pub fn bpm(
        &self,
        id: &str,
        provider: &str,
        external: &str,
        next: NextPlay<'_>,
    ) -> Option<(u16, DateTime<Utc>)> {
        self.bpm
            .get()
            .and_then(|bpm| bpm.bpm(id, provider, external, next))
    }

    /// The copy fetched ahead that was judged to be `video`, read from its record.
    pub fn judged_copy(&self, provider: &str, id: &str, video: Option<&str>) -> Option<String> {
        let video = video?;
        self.parts
            .sources
            .ready_copy(provider, id, false)
            .filter(|copy| copy.judged_video.as_deref() == Some(video))
            .map(|copy| copy.path)
    }

    /// What the caller's next play of the song serves from a file: [`Self::candidate`], then
    /// [`Self::scope_of`] that one file.
    pub fn held_file_for(&self, inputs: &ServeInputs<'_>, provider: &str, id: &str) -> Held {
        match self.candidate(inputs, provider, id) {
            Some(file) => self.scope_of(inputs, id, &file),
            None => Held::None,
        }
    }

    /// Runs [`Self::candidate`] on a blocking pool thread when `inputs.check_disk` is true so sync
    /// disk stats never run on a Tokio runtime worker thread. Bounded by `Gate:PlacementCheckMs`:
    /// if a hung mount stalls the stat past the budget, answers `None` so the stream falls back to
    /// its other choices immediately. When `inputs.check_disk` is false, runs inline with no I/O.
    pub async fn candidate_blocking(
        self: &Arc<Self>,
        inputs: &ServeInputs<'_>,
        provider: &str,
        id: &str,
    ) -> Option<Candidate> {
        if !inputs.check_disk {
            return self.candidate(inputs, provider, id);
        }
        let owned = OwnedServeInputs::from_borrowed(inputs);
        let held = Arc::clone(self);
        let provider = provider.to_string();
        let id = id.to_string();
        let budget = self.parts.settings.current().gate.placement_check();
        let join = tokio::task::spawn_blocking(move || {
            let borrowed = owned.as_borrowed();
            held.candidate(&borrowed, &provider, &id)
        });
        let timer = octo_gate_ticket::sleep("held-candidate", budget);
        tokio::pin!(timer);
        tokio::select! {
            biased;
            res = join => res.ok().flatten(),
            () = &mut timer => None,
        }
    }

    /// The one file the stream path takes for this caller, in its order: an Octo app with getting
    /// songs ahead on takes the copy fetched ahead, else its kept version; an Octo app without
    /// getting songs ahead and without Wait for lossless on play takes its kept version when the
    /// song has any; with Wait for lossless on play any app takes its kept version first, then a
    /// fitting copy fetched ahead. Anything else takes no file.
    ///
    /// While mappings are loading or failed, `kept_version` answers `None` at once without waiting,
    /// leaving the stream path's other choices unaffected.
    pub fn candidate(&self, inputs: &ServeInputs<'_>, provider: &str, id: &str) -> Option<Candidate> {
        if inputs.octo_app && inputs.prefetch_on {
            return self
                .ahead_copy(inputs, provider, id)
                .or_else(|| self.own_version(inputs, provider, id));
        }
        if inputs.octo_app && !inputs.lossless {
            self.parts
                .sources
                .kept_version(None, provider, id, inputs.check_disk)?;
            return self.own_version(inputs, provider, id);
        }
        if inputs.lossless {
            return self.own_version(inputs, provider, id).or_else(|| {
                if inputs.prefetch_on {
                    self.ahead_copy(inputs, provider, id)
                } else {
                    None
                }
            });
        }
        None
    }

    /// The copy fetched ahead, for a caller whose plays may keep copies, while it was judged
    /// against the video the next play starts on (any copy, for a song with no routing).
    fn ahead_copy(&self, inputs: &ServeInputs<'_>, provider: &str, id: &str) -> Option<Candidate> {
        let sources = &self.parts.sources;
        let copy = sources.ready_copy(provider, id, inputs.check_disk)?;
        if !sources.may_keep_copies(inputs.user.unwrap_or(""), inputs.caller) {
            return None;
        }
        if let Some(video) = inputs.next_video
            && copy.judged_video.as_deref() != Some(video)
        {
            return None;
        }
        Some(Candidate {
            path: copy.path,
            seconds: copy.seconds,
            size: copy.size,
            ahead: true,
        })
    }

    /// The song's version kept for the caller, else one kept for nobody in particular, else the
    /// most recently landed one.
    fn own_version(&self, inputs: &ServeInputs<'_>, provider: &str, id: &str) -> Option<Candidate> {
        let user = inputs.user.map(str::trim).filter(|user| !user.is_empty());
        self.parts
            .sources
            .kept_version(user, provider, id, inputs.check_disk)
            .map(|kept| Candidate {
                path: kept.path,
                seconds: kept.seconds,
                size: kept.size,
                ahead: false,
            })
    }

    /// The family scope of the one file the next play would take: another member's own file (or
    /// the family pool's, for a member) is withheld; a caller with an audio ceiling gets the
    /// library copy relayed at it (withheld when the library index does not know the file yet);
    /// anyone else gets the file, with its length from the library index, else its record, else
    /// its tags (read off the request; until then the row uses the catalog's).
    pub fn scope_of(&self, inputs: &ServeInputs<'_>, id: &str, file: &Candidate) -> Held {
        let sources = &self.parts.sources;
        let full = sources.full_path(&file.path);
        let song = sources.indexed(&full);
        if let Some(caller) = inputs.caller {
            if !sources.allows(caller, song.as_ref().map(|song| song.id.as_str()), &full) {
                return Held::Withheld;
            }
            if sources.ceiling(caller).is_some() {
                let Some(song) = song else {
                    return Held::Withheld;
                };
                return Held::RelayedAtCeiling {
                    format: sources.ceiling_format(caller, inputs.client, &song.id, &file.path),
                    seconds: song.seconds.or(file.seconds),
                    library_id: song.id,
                };
            }
        }
        let size = song.as_ref().and_then(|song| song.size).or(file.size);
        let seconds = song
            .as_ref()
            .and_then(|song| song.seconds)
            .or(file.seconds)
            .or_else(|| self.tag_seconds(id, &file.path, size, !inputs.check_disk));
        Held::File {
            path: file.path.clone(),
            seconds,
            suffix: suffix_of(&file.path),
            size,
            ahead: file.ahead,
        }
    }

    /// A file's length from its tags when read before; else, for a row (`read`), a read started on
    /// a blocking thread when one of [`TAG_READS_AT_ONCE`] permits is free (else the row keeps the
    /// catalog's length and asks again next time), whose landing stamps the song so lists that hold
    /// it say they changed.
    fn tag_seconds(&self, id: &str, path: &str, size: Option<u64>, read: bool) -> Option<i32> {
        let key = (path.to_string(), size);
        if let Some(known) = self.lengths.known.lock().get(&key) {
            return *known;
        }
        if !read {
            return None;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return None;
        };
        let Ok(permit) = Arc::clone(&self.lengths.permits).try_acquire_owned() else {
            return None;
        };
        {
            let mut reading = self.lengths.reading.lock();
            if reading.contains_key(&key) {
                return None;
            }
            reading.insert(key.clone(), false);
        }
        let lengths = Arc::clone(&self.lengths);
        let sources = Arc::clone(&self.parts.sources);
        let id = id.to_string();
        runtime.spawn_blocking(move || {
            let _permit = permit;
            let seconds = open_tags(&key.0)
                .ok()
                .map(|file| file.duration_seconds())
                .filter(|seconds| *seconds > 0);
            if land(&lengths, key, seconds) && seconds.is_some() {
                sources.stamp_ids(&[id]);
            }
        });
        None
    }
}

/// Lands one tag read: its read ends, and its length is kept unless its path was forgotten while
/// it ran (then nothing is kept). Under the reading lock, so a forget either marks the read
/// before it lands or clears what it put after. Whether the length was kept.
fn land(lengths: &TagLengths, key: (String, Option<u64>), seconds: Option<i32>) -> bool {
    let mut reading = lengths.reading.lock();
    if reading.remove(&key).unwrap_or(false) {
        return false;
    }
    let mut known = lengths.known.lock();
    if known.len() >= TAG_LENGTHS_MAX {
        known.clear();
    }
    known.insert(key, seconds);
    true
}

/// A file's suffix, lowercase.
fn suffix_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Which row of the serve table answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeBranch {
    /// A held file, or the library copy at a ceiling.
    Held,
    /// The lossless file a wait serves.
    Lossless,
    /// The FLAC stand-in made from the video.
    StandIn,
    /// The video.
    Video,
}

/// The serve table, first match: a held file (a withheld one counts as none); an Octo app with
/// getting songs ahead on plays the video; Wait for lossless off, or a caller whose plays keep no
/// copy, plays the video; AcoustID on, no time limit on the wait and a song that can be proven
/// gets the lossless file; anything else the FLAC stand-in. With no inputs (outside a request),
/// the video.
pub fn serve_branch(held: &Held, inputs: Option<&ServeInputs<'_>>, not_provable: bool) -> ServeBranch {
    if matches!(held, Held::File { .. } | Held::RelayedAtCeiling { .. }) {
        return ServeBranch::Held;
    }
    let Some(inputs) = inputs else {
        return ServeBranch::Video;
    };
    if inputs.octo_app && inputs.prefetch_on {
        return ServeBranch::Video;
    }
    if !inputs.lossless || !inputs.play_target {
        return ServeBranch::Video;
    }
    if inputs.acoust_id_on && inputs.lossless_timeout_zero && !not_provable {
        return ServeBranch::Lossless;
    }
    ServeBranch::StandIn
}

/// What the tempo store is asked about for a row: the held file, the video (or the stand-in
/// made from it) with the copy judged to be that video, or anything else.
pub fn next_play<'a>(held: &'a Held, branch: ServeBranch, judged_copy: Option<&'a str>) -> NextPlay<'a> {
    match (held, branch) {
        (Held::File { path, size, .. }, ServeBranch::Held) => NextPlay::File {
            path: path.as_str(),
            size: *size,
        },
        (_, ServeBranch::Video | ServeBranch::StandIn) => NextPlay::Video { judged_copy },
        _ => NextPlay::Other,
    }
}

fn flac() -> DeclaredStream {
    DeclaredStream {
        suffix: "flac".into(),
        content_type: "audio/flac".into(),
        bit_rate: None,
    }
}

/// YouTube's format 140, AAC in mp4 at 128: what a video with no known stream is declared as.
fn stream_default() -> DeclaredStream {
    DeclaredStream {
        suffix: "m4a".into(),
        content_type: "audio/mp4".into(),
        bit_rate: Some(128),
    }
}

/// One row's facts from the registry's snapshot, what the row still lacks, what is held, the
/// serve rules and the tempo: what the next play serves this caller (length, declared format,
/// exact size, gain), the catalog's length, the tempo, the later of when a served value and the
/// tempo last changed, and what is still to be learned. The video always declares its own format
/// (else format 140), Wait for lossless or not. Proven ids go only with the video they were
/// proven on (the video and the stand-in made from it).
pub fn served_row_facts(
    raw: &RoutingFacts,
    wanted: FactsWanted,
    held: &Held,
    inputs: Option<&ServeInputs<'_>>,
    bpm: Option<(u16, DateTime<Utc>)>,
) -> RowFacts {
    let video_gain = raw.facts.track_gain.map(|gain| (gain, raw.facts.track_peak));
    let changed_at = match (raw.changed_at, bpm.map(|(_, at)| at)) {
        (Some(served), Some(tempo)) => Some(served.max(tempo)),
        (served, tempo) => served.or(tempo),
    };
    let mut facts = RowFacts {
        catalog: raw.catalog,
        bpm: bpm.map(|(bpm, _)| bpm),
        changed_at,
        ..Default::default()
    };
    match serve_branch(held, inputs, raw.not_provable) {
        ServeBranch::Held => match held {
            Held::File {
                seconds,
                suffix,
                size,
                ..
            } => {
                facts.seconds = seconds.or(raw.catalog);
                facts.declared = Some(DeclaredStream {
                    suffix: suffix.clone(),
                    content_type: SubsonicResponseBuilder::content_type_for(suffix).to_string(),
                    bit_rate: None,
                });
                facts.size = *size;
                facts.lossless_declared = suffix == "flac";
            }
            Held::RelayedAtCeiling { format, seconds, .. } => {
                facts.seconds = seconds.or(raw.catalog);
                facts.declared = Some(DeclaredStream {
                    suffix: format.clone(),
                    content_type: SubsonicResponseBuilder::content_type_for(format).to_string(),
                    bit_rate: None,
                });
            }
            Held::Withheld | Held::None => {}
        },
        ServeBranch::Lossless => {
            facts.seconds = raw.catalog;
            facts.declared = Some(flac());
            facts.lossless_declared = true;
        }
        ServeBranch::StandIn => {
            facts.seconds = raw.seconds;
            facts.declared = Some(flac());
            facts.lossless_declared = true;
            facts.gain = video_gain;
            facts.proven = raw.proven.clone();
            facts.wanted = FactsWanted {
                size: false,
                ..wanted
            };
        }
        ServeBranch::Video => {
            facts.seconds = raw.seconds;
            facts.declared = Some(raw.facts.declared().unwrap_or_else(stream_default));
            facts.size = raw.facts.size;
            facts.gain = video_gain;
            facts.proven = raw.proven.clone();
            facts.wanted = wanted;
        }
    }
    facts
}

#[cfg(test)]
#[path = "held_files_tests.rs"]
mod tests;
