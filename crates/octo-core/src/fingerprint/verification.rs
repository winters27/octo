//! The data half of download verification: the verdict, why it was inconclusive, the result a
//! download carries, and the reading of AcoustID's whole answer against the recording a person
//! heard ([`read_answer`]). The service (fingerprinting, the AcoustID and MusicBrainz calls, the
//! decision and its helpers) is `octo::services::fingerprint::download_verification_service`.

use std::fmt;

use unicode_script::{Script, UnicodeScript};

use crate::common::song_identity::SongIdentity;
use crate::fingerprint::acoust_id_client::{
    AcoustIdAnswer, AcoustIdLookup, AcoustIdRecording, AcoustIdResult, AnswerArtist,
};
use crate::fingerprint::heart_gate::HeardRecording;
use crate::fingerprint::name_check::{
    ArtistTest, AskedIdentity, NameDecision, SongSays, artist_decision, asked_titles, comparable,
    decisive_ids, digits_beside_other_letters, fold_every_form, fold_forms,
};
use crate::models::domain::song::Song;
use crate::models::download::acquisition_event::AcquisitionHeard;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VerificationVerdict {
    /// AcoustID identified the file as the track that was asked for, or the ISRC that
    /// was asked for is on the file's tags or on the recording AcoustID named.
    Confirmed,

    /// Nothing could be established: verification off, no key, no fpcalc, AcoustID down or
    /// rate limited, no result above the score threshold, or no AcoustID entry at all. The
    /// file is kept and nothing is remembered.
    ///
    /// The last of those is the one that matters. A legitimately obscure track, which is the
    /// music Soulseek is best at and the reason Octo uses it, has no AcoustID entry. Treating
    /// absence as evidence would make this feature worst exactly where the library is rarest.
    #[default]
    Inconclusive,

    /// The file was identified with confidence and it is a different recording, or it holds
    /// no decodable audio at all. The only verdict that discards a file or writes a denial.
    Mismatch,
}

impl VerificationVerdict {
    /// The verdict's name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Confirmed => "Confirmed",
            Self::Inconclusive => "Inconclusive",
            Self::Mismatch => "Mismatch",
        }
    }
}

impl fmt::Display for VerificationVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Why a verdict was Inconclusive, or, for the last two, why the library sweep asks about a file
/// whose verdict was not. NoEntry, BelowThreshold and SourceDisagreed are questions a person can
/// settle by listening, so only those reach the Review playlist from a download (#47). The sweep
/// also asks about a confident answer, because it never acts on one (#72). Appended, never
/// inserted: the notice queue stores these by name, but order is still what the code reads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum InconclusiveReason {
    #[default]
    None,
    Disabled,
    NotFingerprinted,
    LookupFailed,
    NoEntry,
    BelowThreshold,
    SourceDisagreed,
    SoundsLikeAnother,
    LengthOff,
    /// AcoustID had never heard the sound, and the song's YouTube preview, one that can be
    /// believed, sounds nothing like the file.
    DiffersFromYouTube,
    /// AcoustID ties the sound to the song, but only through submissions that one person made, so it is
    /// not proof on its own.
    LoneLink,
    /// The recording AcoustID ties the sound to is named in another script than the request, so
    /// its names can neither confirm nor refuse it. Stored as `SourceDisagreed`.
    OtherScript,
    /// MusicBrainz did not answer, so the request was checked by its names alone, which would have
    /// confirmed the file. Stored as `SourceDisagreed`.
    NamesOnly,
    /// AcoustID cannot answer, and neither the catalog's clip of the song nor the file's ISRC could
    /// say whether the file is the song. A person can settle it by listening.
    KeylessUnproven,
}

impl InconclusiveReason {
    /// Every member, in declaration order.
    pub const ALL: [InconclusiveReason; 14] = [
        Self::None,
        Self::Disabled,
        Self::NotFingerprinted,
        Self::LookupFailed,
        Self::NoEntry,
        Self::BelowThreshold,
        Self::SourceDisagreed,
        Self::SoundsLikeAnother,
        Self::LengthOff,
        Self::DiffersFromYouTube,
        Self::LoneLink,
        Self::OtherScript,
        Self::NamesOnly,
        Self::KeylessUnproven,
    ];

    /// The reason's name, which the notice queue stores.
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Disabled => "Disabled",
            Self::NotFingerprinted => "NotFingerprinted",
            Self::LookupFailed => "LookupFailed",
            Self::NoEntry => "NoEntry",
            Self::BelowThreshold => "BelowThreshold",
            Self::SourceDisagreed => "SourceDisagreed",
            Self::SoundsLikeAnother => "SoundsLikeAnother",
            Self::LengthOff => "LengthOff",
            Self::DiffersFromYouTube => "DiffersFromYouTube",
            Self::LoneLink => "LoneLink",
            Self::OtherScript => "OtherScript",
            Self::NamesOnly => "NamesOnly",
            Self::KeylessUnproven => "KeylessUnproven",
        }
    }
}

impl fmt::Display for InconclusiveReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What AcoustID said about a downloaded file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VerificationResult {
    pub verdict: VerificationVerdict,
    pub score: f64,
    pub matched_title: Option<String>,
    pub matched_artist: Option<String>,
    pub matched_album: Option<String>,
    pub matched_year: Option<i32>,
    pub recording_id: Option<String>,
    pub deny_reason: String,
    pub tags_authoritative: bool,

    pub reason: InconclusiveReason,

    /// The recording that agreed with the request. Set when Confirmed, and when the right song
    /// and artist were doubted only for their length (LengthOff), to say how long it runs.
    pub r#match: Option<AcoustIdRecording>,

    /// Kept so a person's confirmation can be sent back to AcoustID (#47).
    pub fingerprint: Option<String>,
    pub duration_seconds: i32,

    /// The whole answer, every result and release, so the chooser can weigh them all.
    /// Set whenever the service answered, even below the threshold.
    pub lookup: Option<AcoustIdLookup>,

    /// The service's id for the fingerprint that confirmed the recording.
    pub acoust_id: Option<String>,

    /// The one recording AcoustID proposed below the threshold that agrees with the request on
    /// title, artist and length. The first MusicBrainz id a person's Keep may submit, and None
    /// when there were none or more than one.
    pub candidate_recording_id: Option<String>,

    /// What confirmed or kept the file when it was not the fingerprint's title and artist alone,
    /// in words for the log: an ISRC in the file's tags, or one on the MusicBrainz recording the
    /// fingerprint named, or how far a file is from its YouTube preview. None otherwise.
    pub evidence: Option<String>,

    /// The kind of take the recording named in `recording_id` is, when one was named.
    pub kind: Option<crate::fingerprint::recording_identity::RecordingKind>,

    /// The file's exact length is what chose `recording_id` among takes that share the
    /// fingerprint. The tagger then tags from that recording and no other.
    pub by_length: bool,

    /// The take in `kind` is known: the exact length decided it, or every recording that agreed
    /// with the request is that take.
    pub kind_certain: bool,

    /// `recording_id` was the only recording of the fingerprint that agreed with the song, so
    /// no other take could be the file.
    pub sole: bool,

    /// The score an AcoustID answer had to reach to count, in 0..1, as the decision used it.
    /// 0 when no answer was weighed.
    pub threshold: f64,

    /// What the sound proved about which recording the file is, which decides whether its
    /// recording-level tags are written.
    pub proof: RecordingProof,

    /// The file was confirmed by the song's ISRC: its own tags carry it, or MusicBrainz lists it
    /// on the recording AcoustID named. Set only by those two confirmations.
    pub by_code: bool,
}

/// How many of the other recordings AcoustID heard a check line keeps.
pub const MAX_HEARD: usize = 3;

/// A link this many submissions or more stand behind, summed over the recordings that agree,
/// confirms a file on its own; fewer is one person's word.
pub const MIN_SOURCES_TO_CONFIRM: i32 = 2;

/// A score in 0..1 as a whole percent, rounded down so it never reads as more than it was.
pub fn whole_percent(fraction: f64) -> i32 {
    (fraction * 100.0 + 1e-9).floor().clamp(0.0, 100.0) as i32
}

/// A threshold in 0..1 as the whole percent it was set as.
pub fn threshold_percent(fraction: f64) -> i32 {
    (fraction * 100.0).round().clamp(0.0, 100.0) as i32
}

impl VerificationResult {
    /// The best score among AcoustID's results; None when it did not answer or listed none.
    pub fn best_score(&self) -> Option<f64> {
        self.lookup
            .as_ref()?
            .results
            .iter()
            .map(|r| r.score)
            .reduce(f64::max)
    }

    /// Whether the verdict names a recording (a title or an artist).
    pub fn names_recording(&self) -> bool {
        self.matched_title.as_deref().is_some_and(|t| !t.is_empty())
            || self.matched_artist.as_deref().is_some_and(|a| !a.is_empty())
    }

    /// The score to show beside the verdict: its own when it names a recording, otherwise the
    /// best of AcoustID's results. None when AcoustID gave no score at all.
    pub fn shown_score(&self) -> Option<f64> {
        if self.names_recording() && self.score > 0.0 {
            Some(self.score)
        } else {
            self.best_score()
        }
    }

    /// What AcoustID matched, "Artist - Title": the recording the verdict names. None when it
    /// named none, even when it heard something below the threshold.
    pub fn matched_text(&self) -> Option<String> {
        self.names_recording().then(|| {
            format!(
                "{} - {}",
                self.matched_artist.as_deref().unwrap_or(""),
                self.matched_title.as_deref().unwrap_or("")
            )
        })
    }

    /// The best recording AcoustID heard, "Artist - Title", when the verdict names none: what
    /// came closest without counting as a match. None when the verdict names a recording or
    /// AcoustID heard nothing.
    pub fn closest_text(&self) -> Option<String> {
        if self.names_recording() {
            return None;
        }
        self.ranked_heard(|_| false)
            .into_iter()
            .next()
            .map(|heard| format!("{} - {}", heard.artist, heard.title))
    }

    /// The recordings AcoustID heard other than the one the verdict names, best first, at most
    /// [`MAX_HEARD`]. A result holding the named recording is left out whole.
    pub fn heard(&self) -> Vec<AcquisitionHeard> {
        let named_id = self.recording_id.as_deref().filter(|id| !id.is_empty());
        let named_key = self.names_recording().then(|| {
            heard_key(
                self.matched_artist.as_deref().unwrap_or(""),
                self.matched_title.as_deref().unwrap_or(""),
            )
        });
        let mut heard = self.ranked_heard(|result| {
            result.recordings.iter().any(|recording| {
                named_id.is_some_and(|id| crate::common::dotnet::eq_ignore_case(id, &recording.recording_id))
                    || named_key
                        .as_ref()
                        .is_some_and(|key| *key == heard_key(&recording.artist_credit(), &recording.title))
            })
        });
        heard.truncate(MAX_HEARD);
        heard
    }

    /// One recording per result, best score first (equal scores keep their order): the one
    /// most submissions tie the audio to, the first listed on a tie. Results that name no
    /// recording, and those `skip` refuses, are left out, and an artist and title already
    /// listed is not listed again.
    fn ranked_heard(&self, skip: impl Fn(&AcoustIdResult) -> bool) -> Vec<AcquisitionHeard> {
        let Some(lookup) = &self.lookup else {
            return Vec::new();
        };
        let mut results: Vec<&AcoustIdResult> = lookup
            .results
            .iter()
            .filter(|r| !r.recordings.is_empty() && !skip(r))
            .collect();
        results.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut keys: Vec<String> = Vec::new();
        let mut heard = Vec::new();
        for result in results {
            let Some(recording) = result.recordings.iter().rev().max_by_key(|r| r.sources) else {
                continue;
            };
            let artist = recording.artist_credit();
            let key = heard_key(&artist, &recording.title);
            if keys.contains(&key) {
                continue;
            }
            keys.push(key);
            heard.push(AcquisitionHeard {
                title: recording.title.clone(),
                artist,
                score: whole_percent(result.score),
            });
        }
        heard
    }

    /// What AcoustID said about the file, in plain words with its numbers: "AcoustID: the same
    /// recording, 92% sure (needs 85%)", "AcoustID says this is 'Artist - Title', 97% sure
    /// (needs 85%)", "AcoustID: no match above 85% (best 61%)", "AcoustID has no entry for this
    /// sound". What else stood behind the verdict (an ISRC) follows it. None when AcoustID was
    /// not asked and nothing else decided, and for a file with no audio in it.
    pub fn acoust_id_text(&self) -> Option<String> {
        let needs = threshold_percent(self.threshold);
        let sure = |score: f64| format!("{}% sure (needs {needs}%)", whole_percent(score));
        let by_acoust_id = self.verdict == VerificationVerdict::Confirmed && self.r#match.is_some();
        let said = match (self.verdict, self.reason) {
            (VerificationVerdict::Mismatch, _) if !self.names_recording() => return None,
            // A take `describe` already names is not named twice.
            (VerificationVerdict::Mismatch, _)
                if self.deny_reason.starts_with("is a live recording")
                    && self.kind.is_none_or(|kind| {
                        kind == crate::fingerprint::recording_identity::RecordingKind::Studio
                    }) =>
            {
                Some(format!(
                    "AcoustID says this is a live recording of {}, {}",
                    self.describe(),
                    sure(self.score)
                ))
            }
            (VerificationVerdict::Mismatch, _) => Some(format!(
                "AcoustID says this is {}, {}",
                self.describe(),
                sure(self.score)
            )),
            _ if by_acoust_id => Some(format!("AcoustID: the same recording, {}", sure(self.score))),
            (VerificationVerdict::Inconclusive, InconclusiveReason::LengthOff) => {
                let runs = self
                    .r#match
                    .as_ref()
                    .and_then(|m| m.duration_seconds)
                    .filter(|seconds| *seconds > 0);
                Some(match runs {
                    Some(seconds) => format!(
                        "AcoustID: the same song, {}, but that recording runs {}:{:02}",
                        sure(self.score),
                        seconds / 60,
                        seconds % 60
                    ),
                    None => format!(
                        "AcoustID: the same song, {}, but not at this length",
                        sure(self.score)
                    ),
                })
            }
            (VerificationVerdict::Inconclusive, _) if self.names_recording() => Some(format!(
                "AcoustID says this is {}, {}",
                self.describe(),
                sure(self.score)
            )),
            _ => self.unsettled_text(needs),
        };
        match (said, self.evidence.as_deref().filter(|e| !e.is_empty())) {
            (Some(said), Some(evidence)) if by_acoust_id => Some(format!("{said}, and {evidence}")),
            (Some(said), Some(evidence)) => Some(format!("{said}, but {evidence}")),
            (said, evidence) => said.or_else(|| evidence.map(str::to_string)),
        }
    }

    /// What AcoustID's answer was when it named nothing that decided: no answer, no entry, or
    /// nothing at the threshold.
    fn unsettled_text(&self, needs: i32) -> Option<String> {
        let Some(lookup) = &self.lookup else {
            return match self.reason {
                InconclusiveReason::LookupFailed => Some("AcoustID did not answer".to_string()),
                InconclusiveReason::NotFingerprinted => {
                    Some("AcoustID was not asked: the file could not be fingerprinted".to_string())
                }
                _ => None,
            };
        };
        let Some(best) = lookup.results.iter().map(|r| r.score).reduce(f64::max) else {
            return Some("AcoustID has no entry for this sound".to_string());
        };
        if best >= self.threshold {
            return Some(format!(
                "AcoustID knows this sound, {}% sure, but no recording is linked to it",
                whole_percent(best)
            ));
        }
        Some(format!(
            "AcoustID: no match above {needs}% (best {}%)",
            whole_percent(best)
        ))
    }

    /// `VerificationResult.Inconclusive`: verification is off.
    pub fn inconclusive() -> Self {
        Self {
            reason: InconclusiveReason::Disabled,
            ..Default::default()
        }
    }

    pub fn needs_review(&self) -> bool {
        self.verdict == VerificationVerdict::Inconclusive
            && matches!(
                self.reason,
                InconclusiveReason::NoEntry
                    | InconclusiveReason::BelowThreshold
                    | InconclusiveReason::SourceDisagreed
                    | InconclusiveReason::LengthOff
                    | InconclusiveReason::LoneLink
                    | InconclusiveReason::OtherScript
                    | InconclusiveReason::NamesOnly
                    | InconclusiveReason::KeylessUnproven
            )
    }

    /// Whether a song's album IS the MusicBrainz release its fingerprint matched, so the ids and
    /// artwork that belong to that release describe the album the tags name. A download tagged
    /// with a compilation's name must not get the original album's cover or group id.
    pub fn album_is_from_release(song: &Song) -> bool {
        match song.music_brainz_album_title.as_deref() {
            Some(title) if !crate::common::dotnet::is_blank(title) => {
                let release = SongIdentity::key(title);
                SongIdentity::key(&song.album) == release
                    || SongIdentity::key(song.catalog_album()) == release
            }
            _ => false,
        }
    }

    pub fn describe(&self) -> String {
        let artist = self.matched_artist.as_deref().unwrap_or("");
        let title = self.matched_title.as_deref().unwrap_or("");
        let take = self
            .kind
            .filter(|kind| *kind != crate::fingerprint::recording_identity::RecordingKind::Studio);
        match take {
            _ if artist.is_empty() && title.is_empty() => "a different recording".to_string(),
            Some(kind) => format!("{} of '{artist} - {title}'", kind.described()),
            None => format!("'{artist} - {title}'"),
        }
    }

    /// Record what a confirmed match proved, and overwrite the song's name from it when
    /// tagging from MusicBrainz is on.
    ///
    /// The ids are written whenever the match is confirmed. An id says what the file IS and
    /// changes nothing a person reads, and it is what lets every later pass skip identifying
    /// the same file again (#48). The release id stays in memory for the cover lookup and is
    /// never written: Navidrome groups albums by MUSICBRAINZ_ALBUMID before the album name, so
    /// one track carrying it beside another without it would split an album in two.
    ///
    /// The name overwrite is unconditional where the Deezer fill is conditional. That one fills
    /// only what is missing, because a peer's own tags beat nothing. A confirmed fingerprint
    /// match beats the peer, which is the entire point of the setting.
    ///
    /// A file the sound did not prove as a catalog recording (kept as heard, confirmed only by a
    /// shipped check its sound could not settle, kept by the person) takes no recording-level
    /// tags and no name from the match: no tag claims a version the sound did not prove.
    pub fn apply_tags_to(&self, song: &mut Song) {
        if self.verdict != VerificationVerdict::Confirmed || !self.proof.allows_recording_tags() {
            return;
        }

        if let Some(id) = self.recording_id.as_deref().filter(|id| !id.is_empty()) {
            song.music_brainz_recording_id = Some(id.to_string());
        }
        if let Some(found) = &self.r#match {
            if found.credits.len() > 1 {
                song.artists = found.credits.iter().map(|credit| credit.name.clone()).collect();
            }
            if found.credits.len() == 1
                && let Some(artist_id) = found.credits[0].artist_id.as_deref().filter(|id| !id.is_empty())
            {
                song.music_brainz_artist_ids = vec![artist_id.to_string()];
            }
            if let Some(primary) = found.primary_artist().filter(|primary| !primary.is_empty()) {
                song.primary_artist = Some(primary.to_string());
            }
            song.music_brainz_release_id = found.release.as_ref().and_then(|r| r.release_id.clone());
            song.music_brainz_release_group_id =
                found.release.as_ref().and_then(|r| r.release_group_id.clone());
            song.music_brainz_album_title = found.album_title.clone();
        }

        if !self.tags_authoritative {
            return;
        }
        if let Some(title) = self.matched_title.as_deref().filter(|v| !v.is_empty()) {
            song.title = title.to_string();
        }
        if let Some(artist) = self.matched_artist.as_deref().filter(|v| !v.is_empty()) {
            song.artist = artist.to_string();
        }
        let matched_album = self.matched_album.as_deref().filter(|v| !v.is_empty());
        if let Some(album) = matched_album {
            song.album = album.to_string();
        }
        if let Some(year) = self.matched_year.filter(|&year| year > 0) {
            song.year = Some(year);
        }

        if let (Some(release), Some(_)) = (
            self.r#match.as_ref().and_then(|m| m.release.as_ref()),
            matched_album,
        ) {
            if let Some(track) = release.track_number.filter(|&n| n > 0) {
                song.track = Some(track);
            }
            if let Some(count) = release.track_count.filter(|&n| n > 0) {
                song.total_tracks = Some(count);
            }
            if let Some(disc) = release.disc_number.filter(|&n| n > 0) {
                song.disc_number = Some(disc);
            }
            if let Some(album_artist) = release.album_artist.as_deref().filter(|v| !v.is_empty()) {
                song.album_artist = Some(album_artist.to_string());
            }
            song.is_compilation = release.is_compilation;
        }
    }
}

/// How one AcoustID answer reads against R, the recording a person heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reading {
    /// The dominant recording is R's, no recording of the same song outside R carries an ISRC of
    /// its own, those without one hold under 1% together, and R's recordings carry at least
    /// [`MIN_SOURCES_TO_CONFIRM`] submissions: the file is R by its sound alone.
    Clear,
    /// The same song, but AcoustID cannot tell which version the file is.
    Ambiguous,
    /// The dominant recording is another song, or R holds under 1% while the dominant recording is
    /// not R's.
    Another,
    /// No result reaches the match score.
    Empty,
    /// No result at the match score links a recording, or a fingerprint AcoustID has not linked
    /// scores above every linked one.
    Unknown,
}

/// One recording an answer links, with its submissions summed over the results that reach the
/// match score.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WeighedRecording {
    pub id: String,
    pub title: String,
    pub artists: Vec<AnswerArtist>,
    pub isrcs: Vec<String>,
    /// The recording's length in seconds, as AcoustID lists it.
    pub duration_seconds: Option<f64>,
    /// Submissions tying the matched fingerprints to this recording, a negative count read as 0.
    pub weight: i64,
}

impl WeighedRecording {
    /// The recording's song name, as two songs are compared.
    pub fn song(&self) -> SongName {
        SongName {
            title: self.title.clone(),
            artists: self.artists.iter().map(|a| a.name.clone()).collect(),
            artist_ids: self.artists.iter().filter_map(|a| a.id.clone()).collect(),
            ..Default::default()
        }
    }
}

/// A song's name as two songs are compared: the title, and the artists by name and by
/// MusicBrainz id. R's song (`r_song`) also carries what R knows of its names: the routing's
/// artist whole, R's artists' MusicBrainz names and aliases, and R's recording titles. A
/// recording's own name leaves those empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SongName {
    pub title: String,
    pub artists: Vec<String>,
    pub artist_ids: Vec<String>,
    /// The routing's artist credit whole. Split as an artist credit is, its names (and the title's
    /// featured names) pair with a recording's credited names when a "no" is read; they never make
    /// two songs one.
    pub routing_artist: String,
    /// R's artists' MusicBrainz names and aliases, which count as R's names.
    pub artist_names: Vec<String>,
    /// R's recording titles that may stand for its title: a recording whose folded core title is
    /// one of theirs has R's title.
    pub mb_titles: Vec<String>,
}

/// One AcoustID answer read against R.
#[derive(Debug, Clone, PartialEq)]
pub struct AnswerReading {
    pub reading: Reading,
    /// Every recording the qualifying results link, each once, in the order the answer first lists
    /// it.
    pub recordings: Vec<WeighedRecording>,
    /// The share of the total weight R's recordings hold, 0 to 1.
    pub r_share: f64,
}

impl AnswerReading {
    /// Every recording's weight together.
    pub fn total_weight(&self) -> i64 {
        self.recordings.iter().map(|r| r.weight).sum()
    }

    /// The dominant recording: the one with the most weight, the one listed first on a tie.
    pub fn dominant(&self) -> Option<&WeighedRecording> {
        let mut best: Option<&WeighedRecording> = None;
        for recording in &self.recordings {
            if best.is_none_or(|b| recording.weight > b.weight) {
                best = Some(recording);
            }
        }
        best
    }
}

/// What the sound proved about which recording a file is, which decides whether its
/// recording-level tags (MusicBrainz recording id, ISRC, disambiguation) are written.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum RecordingProof {
    /// The shipped checks alone decided.
    #[default]
    Shipped,
    /// A clear reading proved the recording.
    Proven,
    /// Kept as heard: the very audio or the very master that played, with no clear reading of
    /// which catalog recording it is. Names come from the routing, marked unconfirmed.
    AsHeard {
        /// The video it played from, when it was a direct stream.
        video_id: Option<String>,
        /// The record was Octo's own imitation of a play: the file is the version Octo plays for
        /// the song, which nobody heard.
        by_octo: bool,
    },
    /// A shipped check confirmed it, but its sound could not settle the version.
    NotProven,
    /// The person kept it anyway.
    KeptByYou,
    /// Kept with nothing proving it is the song asked for: AcoustID named it only in another
    /// script, it was checked by names alone, or it came from a search by its title alone.
    SongNotProven,
    /// The person kept it anyway, from a gate whose record Octo made itself: the version Octo
    /// plays for the song, which nobody heard.
    KeptByYouAsOctoPlays,
}

impl RecordingProof {
    /// Kept as a listen's own audio, from `video_id` when it was a direct stream.
    pub fn as_heard(video_id: Option<String>) -> Self {
        Self::AsHeard {
            video_id,
            by_octo: false,
        }
    }

    /// Whether a file of this proof may carry a MusicBrainz recording id, an ISRC and the names a
    /// match gives: only when the sound proved the recording, or the shipped checks alone decided
    /// as they always have.
    pub fn allows_recording_tags(&self) -> bool {
        matches!(self, Self::Shipped | Self::Proven)
    }

    /// The words an import row carries for a file of this proof, when there are any: "version not
    /// proven", "as heard", "as heard on YouTube", "as Octo plays it".
    pub fn row_mark(&self) -> Option<&'static str> {
        match self {
            Self::Shipped | Self::Proven => None,
            Self::AsHeard { by_octo: true, .. } => Some(AS_OCTO_PLAYS_IT),
            Self::AsHeard {
                video_id: Some(_), ..
            } => Some("as heard on YouTube"),
            Self::AsHeard { video_id: None, .. } => Some("as heard"),
            Self::NotProven => Some("version not proven"),
            Self::KeptByYou => Some("kept by you, version not proven"),
            Self::SongNotProven => Some(NOT_PROVEN_THIS_SONG),
            Self::KeptByYouAsOctoPlays => Some(KEPT_BY_YOU_AS_OCTO_PLAYS_IT),
        }
    }
}

/// The mark of a file kept with nothing proving it is the song asked for.
pub const NOT_PROVEN_THIS_SONG: &str = "not proven to be this song";

/// The mark of a file kept as the version Octo plays for its song.
pub const AS_OCTO_PLAYS_IT: &str = "as Octo plays it";

/// The mark of a file a person kept anyway from a gate whose record Octo made itself.
pub const KEPT_BY_YOU_AS_OCTO_PLAYS_IT: &str = "kept by you, as Octo plays it";

/// Whether a file's mark says the record it was kept for is Octo's own, not a listen.
pub fn marks_octo_plays(mark: &str) -> bool {
    mark.trim_end().ends_with(AS_OCTO_PLAYS_IT)
}

/// One percent of an answer's weight. While the dominant recording is not R's, R's recordings
/// holding less read as another recording; recordings of R's song outside R with no ISRC of their
/// own, holding less together, leave a reading clear.
pub const MIN_SHARE: f64 = 0.01;

/// A title's core, as two songs are compared: the title up to its first bracketed or " - " tail
/// ("Help! (Remastered 2009)" and "Help! - 2009 Mix" are both "Help!"), folded by
/// [`SongIdentity::key`] (case, accents and punctuation aside, "&" read as "and").
pub fn core_title(title: &str) -> String {
    let is_non_latin_letter = |ch: char| !ch.is_ascii() && ch.is_alphabetic() && ch.script() != Script::Latin;
    let bracket = title
        .chars()
        .zip(title.char_indices().skip(1))
        .find(|(prev, (_, next))| {
            matches!(next, '(' | '[') && (prev.is_whitespace() || is_non_latin_letter(*prev))
        })
        .map(|(_, (at, _))| at);
    let end = [bracket, title.find(" - ")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(title.len());
    SongIdentity::key(&title[..end])
}

/// Whether two lengths, in seconds, can be one recording's: at most max(7 s, 4% of `b_seconds`)
/// apart.
pub fn length_fits(a_seconds: f64, b_seconds: f64) -> bool {
    (a_seconds - b_seconds).abs() <= (0.04 * b_seconds).max(7.0)
}

/// A title's core as the heart compares titles: [`core_title`] of the title after [`fold_forms`],
/// so a full-width bracket or dash cuts a tail as a plain one does, and a character written in a
/// clean older or simplified form reads as its class's.
fn folded_core(title: &str) -> String {
    core_title(&fold_forms(title))
}

/// What a recording's names say about R's song `song`, for the heart's reading:
///
/// - [`SongSays::Same`] exactly when the two are one song by the heart's own test: the recording's
///   folded core title is R's or one of R's recording titles', and they share an artist, by
///   MusicBrainz id when both carry ids (so two spellings of one artist agree), else by whole name
///   ([`SongIdentity::same_artist_name`]), R's MusicBrainz names and aliases counting as R's
///   names. Split and featured names never make two songs one.
/// - [`SongSays::CantTell`] when the recording names no title or no artist, or when neither its
///   title nor its artists say "no" where they can be compared: titles written in other scripts
///   than every one of R's, titles that differ only at characters written two ways, digits beside
///   letters of another script, artists [`artist_decision`] cannot tell apart.
/// - [`SongSays::Other`] when its title or its artists differ from R's where they can be compared.
pub fn song_says(recording: &SongName, song: &SongName) -> SongSays {
    if names_one_song(recording, song) {
        return SongSays::Same;
    }
    let named = recording
        .artists
        .iter()
        .any(|name| !SongIdentity::key(name).is_empty())
        || !recording.artist_ids.is_empty();
    if folded_core(&recording.title).is_empty() || !named {
        return SongSays::CantTell;
    }
    if title_says(recording, song) == NameDecision::Differ
        || artists_say(recording, song) == NameDecision::Differ
    {
        SongSays::Other
    } else {
        SongSays::CantTell
    }
}

/// Whether a recording's name and R's song are one song ([`song_says`] gives
/// [`SongSays::Same`]).
pub fn is_same_song(recording: &SongName, song: &SongName) -> bool {
    song_says(recording, song) == SongSays::Same
}

/// The heart's own test of one song: the folded core titles are equal (R's own, or one of R's
/// recording titles), and an artist is shared, by id when both sides carry ids, else by whole name
/// with R's MusicBrainz names counting as R's. A title with nothing left of its core names no song.
fn names_one_song(recording: &SongName, song: &SongName) -> bool {
    let core = folded_core(&recording.title);
    if core.is_empty() {
        return false;
    }
    let titled =
        folded_core(&song.title) == core || song.mb_titles.iter().any(|title| folded_core(title) == core);
    if !titled {
        return false;
    }
    if !recording.artist_ids.is_empty() && !song.artist_ids.is_empty() {
        return recording
            .artist_ids
            .iter()
            .any(|id| song.artist_ids.iter().any(|other| id.eq_ignore_ascii_case(other)));
    }
    let known: Vec<String> = song
        .artists
        .iter()
        .chain(&song.artist_names)
        .map(String::as_str)
        .map(fold_forms)
        .collect();
    recording.artists.iter().any(|name| {
        let name = fold_forms(name);
        known
            .iter()
            .any(|other| SongIdentity::same_artist_name(&name, other))
    })
}

/// What a recording's title says against R's titles (R's own and R's recording titles), by folded
/// cores: one that is equal agrees; a difference only at characters written two ways can't tell;
/// otherwise it differs only when the cores can be compared (the same scripts, or one with no
/// letter, and not digits beside letters of another script), else it can't tell.
fn title_says(recording: &SongName, song: &SongName) -> NameDecision {
    let core = folded_core(&recording.title);
    let asked: Vec<&str> = std::iter::once(song.title.as_str())
        .chain(song.mb_titles.iter().map(String::as_str))
        .filter(|title| !folded_core(title).is_empty())
        .collect();
    if core.is_empty() || asked.is_empty() {
        return NameDecision::CantTell;
    }
    if asked.iter().any(|title| folded_core(title) == core) {
        return NameDecision::Agree;
    }
    let every_form = core_title(&fold_every_form(&recording.title));
    if asked
        .iter()
        .any(|title| core_title(&fold_every_form(title)) == every_form)
    {
        return NameDecision::CantTell;
    }
    let differs = asked.iter().any(|title| {
        let other = folded_core(title);
        comparable(&other, &core) && !digits_beside_other_letters(&other, &core)
    });
    if differs {
        NameDecision::Differ
    } else {
        NameDecision::CantTell
    }
}

/// What a recording's artists say against R's, by [`artist_decision`] with the heart's own
/// agreement test: R's names (its recordings' credits or the routing's artist, and R's MusicBrainz
/// names) and its artist ids on the asked side, the routing's artist whole for its split and
/// featured names to pair with.
fn artists_say(recording: &SongName, song: &SongName) -> NameDecision {
    let identity = AskedIdentity {
        artist_ids: song.artist_ids.clone(),
        artist_names: song.artists.iter().chain(&song.artist_names).cloned().collect(),
        ..Default::default()
    };
    artist_decision(
        &identity,
        &song.routing_artist,
        &song.title,
        "",
        &recording.artists,
        &recording.artist_ids,
        ArtistTest::Heart,
    )
}

/// R's song as an answer shows it: from R's recordings in the answer (the first one's title, and
/// every one's artists and artist ids), else from the routing (`r.title`, `r.artist` and
/// `r.artist_ids`). Either way it carries the routing's artist whole, R's MusicBrainz artist names
/// and the recording titles [`kept_mb_titles`] keeps. None when neither gives a title.
pub fn r_song(reading: &AnswerReading, r: &HeardRecording) -> Option<SongName> {
    let in_r: Vec<&WeighedRecording> = reading
        .recordings
        .iter()
        .filter(|recording| r.holds(&recording.id))
        .collect();
    if let Some(first) = in_r.first().filter(|first| !first.title.is_empty()) {
        let mut song = SongName {
            title: first.title.clone(),
            routing_artist: r.artist.clone(),
            artist_names: r.artist_names.clone(),
            mb_titles: kept_mb_titles(r),
            ..Default::default()
        };
        for artist in in_r.iter().flat_map(|recording| &recording.artists) {
            if !artist.name.is_empty() && !song.artists.contains(&artist.name) {
                song.artists.push(artist.name.clone());
            }
            if let Some(id) = &artist.id
                && !song.artist_ids.contains(id)
            {
                song.artist_ids.push(id.clone());
            }
        }
        return Some(song);
    }
    if r.title.is_empty() {
        return None;
    }
    Some(SongName {
        title: r.title.clone(),
        artists: if r.artist.is_empty() {
            Vec::new()
        } else {
            vec![r.artist.clone()]
        },
        artist_ids: r.artist_ids.clone(),
        routing_artist: r.artist.clone(),
        artist_names: r.artist_names.clone(),
        mb_titles: kept_mb_titles(r),
    })
}

/// R's recording titles that may stand for its title: those [`asked_titles`] keeps against the
/// routing's title, so one that disagrees with it in the same scripts, or names a version it does
/// not, is left out.
fn kept_mb_titles(r: &HeardRecording) -> Vec<String> {
    if r.mb_titles.is_empty() {
        return Vec::new();
    }
    let identity = AskedIdentity {
        mb_titles: r.mb_titles.clone(),
        ..Default::default()
    };
    let kept: Vec<String> = asked_titles(&identity, &r.title)
        .iter()
        .map(|title| SongIdentity::key(&fold_forms(title)))
        .collect();
    r.mb_titles
        .iter()
        .filter(|title| kept.contains(&SongIdentity::key(&fold_forms(title))))
        .cloned()
        .collect()
}

/// What a recording of the answer says about R's song ([`song_says`] against [`r_song`]): another
/// song when R names no song.
pub fn recording_says(reading: &AnswerReading, r: &HeardRecording, recording: &WeighedRecording) -> SongSays {
    r_song(reading, r).map_or(SongSays::Other, |song| song_says(&recording.song(), &song))
}

/// Whether a recording of the answer is R's song ([`recording_says`] gives [`SongSays::Same`]).
pub fn same_song(reading: &AnswerReading, r: &HeardRecording, recording: &WeighedRecording) -> bool {
    recording_says(reading, r, recording) == SongSays::Same
}

/// Whether a recording of the answer is a song other than R's that the answer believes the audio
/// is: its names say another song ([`SongSays::Other`]), it holds at least half the weight and at
/// least [`MIN_SOURCES_TO_CONFIRM`] submissions, and either its title differs from R's where the
/// two can be compared or both sides carry decisive MusicBrainz artist ids and share none. A title
/// R shares, told apart by artist names alone, is never believed another song: one artist spelled
/// two ways must not refuse the right audio.
pub fn believed_other_song(
    reading: &AnswerReading,
    r: &HeardRecording,
    recording: &WeighedRecording,
) -> bool {
    let Some(song) = r_song(reading, r) else {
        return false;
    };
    let other = recording.song();
    if song_says(&other, &song) != SongSays::Other {
        return false;
    }
    let total = reading.total_weight().max(1);
    if 2 * recording.weight < total || recording.weight < i64::from(MIN_SOURCES_TO_CONFIRM) {
        return false;
    }
    let (ours, theirs) = (decisive_ids(&song.artist_ids), decisive_ids(&other.artist_ids));
    let ids_differ = !ours.is_empty()
        && !theirs.is_empty()
        && !theirs
            .iter()
            .any(|id| ours.iter().any(|known| known.eq_ignore_ascii_case(id)));
    title_says(&other, &song) == NameDecision::Differ || ids_differ
}

/// Reads AcoustID's whole answer against R. Results scoring at least `min_score` (0 to 1)
/// qualify. With none the reading is [`Reading::Empty`]; with none that links a recording, or one
/// that links none scoring above every one that does (a fingerprint AcoustID holds but has not
/// linked may be the real match), it is [`Reading::Unknown`], and either way no recording is
/// weighed. Otherwise each linked recording is weighed by its submissions summed over the
/// qualifying results (a negative count as 0), each once, in the order the answer first lists it.
/// R's recordings are R's ids alone: an ISRC one of them shares never makes another recording
/// R's, since MusicBrainz files one code under more than one mix. An id MusicBrainz has merged
/// into one of R's is not followed here; the caller asks for it. The reading is then:
///
/// - [`Reading::Another`]: R has no song name, the dominant recording's names say another song
///   ([`SongSays::Other`]), or R holds under [`MIN_SHARE`] while the dominant recording is not R's
///   (never when R names no recording: a dominant recording that may be R's song then reads
///   [`Reading::Ambiguous`]);
/// - [`Reading::Clear`]: the dominant recording is R's, no recording outside R that may be R's
///   song (its names say so, or cannot tell) carries an ISRC of its own, those without one hold
///   under [`MIN_SHARE`] together,
///   and R's recordings carry at least [`MIN_SOURCES_TO_CONFIRM`] submissions together (a lone
///   submission is one person's word);
/// - [`Reading::Ambiguous`]: anything else.
pub fn read_answer(answer: &AcoustIdAnswer, r: &HeardRecording, min_score: f64) -> AnswerReading {
    let unweighed = |reading| AnswerReading {
        reading,
        recordings: Vec::new(),
        r_share: 0.0,
    };
    let qualifying = || answer.results.iter().filter(|result| result.score >= min_score);
    let best_linked = qualifying()
        .filter(|result| !result.recordings.is_empty())
        .map(|result| result.score)
        .reduce(f64::max);
    let Some(best_linked) = best_linked else {
        return unweighed(if qualifying().next().is_some() {
            Reading::Unknown
        } else {
            Reading::Empty
        });
    };
    if qualifying().any(|result| result.recordings.is_empty() && result.score > best_linked) {
        return unweighed(Reading::Unknown);
    }

    let mut recordings: Vec<WeighedRecording> = Vec::new();
    for linked in qualifying().flat_map(|result| &result.recordings) {
        let weight = linked.sources.max(0);
        match recordings.iter_mut().find(|known| known.id == linked.id) {
            Some(known) => known.weight += weight,
            None => recordings.push(WeighedRecording {
                id: linked.id.clone(),
                title: linked.title.clone(),
                artists: linked.artists.clone(),
                isrcs: linked.isrcs.clone(),
                duration_seconds: linked.duration_seconds,
                weight,
            }),
        }
    }
    let total = recordings
        .iter()
        .map(|recording| recording.weight)
        .sum::<i64>()
        .max(1);
    let r_weight: i64 = recordings
        .iter()
        .filter(|recording| r.holds(&recording.id))
        .map(|recording| recording.weight)
        .sum();
    let mut reading = AnswerReading {
        reading: Reading::Ambiguous,
        recordings,
        r_share: r_weight as f64 / total as f64,
    };
    reading.reading = weigh(&reading, r, r_weight, total);
    reading
}

/// The reading of a weighed answer whose dominant recording exists; `r_weight` is what R's
/// recordings hold of `total`. A recording whose names say another song ([`SongSays::Other`]) is
/// another; one outside R whose names say it is R's song, or cannot tell, is a recording AcoustID
/// may be hearing in R's place, so it stands against a clear reading.
fn weigh(reading: &AnswerReading, r: &HeardRecording, r_weight: i64, total: i64) -> Reading {
    let (Some(song), Some(dominant)) = (r_song(reading, r), reading.dominant()) else {
        return Reading::Another;
    };
    let is_song = |recording: &WeighedRecording| song_says(&recording.song(), &song) != SongSays::Other;
    let dominant_in_r = r.holds(&dominant.id);
    if !is_song(dominant) {
        return Reading::Another;
    }
    // An R that names no recording cannot tell one recording of its song from another.
    if r.ids.is_empty() {
        return Reading::Ambiguous;
    }
    if !dominant_in_r && reading.r_share < MIN_SHARE {
        return Reading::Another;
    }
    let outside: Vec<&WeighedRecording> = reading
        .recordings
        .iter()
        .filter(|recording| !r.holds(&recording.id) && is_song(recording))
        .collect();
    let another_with_isrc = outside.iter().any(|recording| !recording.isrcs.is_empty());
    let without_isrc: i64 = outside
        .iter()
        .filter(|recording| recording.isrcs.is_empty())
        .map(|recording| recording.weight)
        .sum();
    let lone = r_weight < i64::from(MIN_SOURCES_TO_CONFIRM);
    if dominant_in_r && !another_with_isrc && (without_isrc as f64 / total as f64) < MIN_SHARE && !lone {
        Reading::Clear
    } else {
        Reading::Ambiguous
    }
}

/// The one recording an answer gives for R, before its same-ISRC duplicates are added: the
/// dominant recording, when it holds at least half the weight and is R's song
/// ([`SongSays::Same`]; a recording whose names cannot tell never is). None otherwise.
pub fn one_recording<'a>(reading: &'a AnswerReading, r: &HeardRecording) -> Option<&'a WeighedRecording> {
    let dominant = reading.dominant()?;
    (2 * dominant.weight >= reading.total_weight() && same_song(reading, r, dominant)).then_some(dominant)
}

/// An artist and title compared the way song names are: case, accents and punctuation aside.
fn heard_key(artist: &str, title: &str) -> String {
    format!("{}|{}", SongIdentity::key(artist), SongIdentity::key(title))
}

#[cfg(test)]
#[path = "verification_reading_tests.rs"]
mod reading_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fingerprint::acoust_id_client::{AcoustIdCredit, AcoustIdRelease};

    /// No tag claims a version the sound did not prove: a confirmed file kept as heard, one whose
    /// sound could not settle the version, and one kept by the person take no recording id and no
    /// name from the match, and carry their import row's mark; a proven one and the shipped
    /// checks' own are tagged as before.
    #[test]
    fn only_a_proven_or_shipped_confirmation_writes_recording_tags() {
        let confirmed = |proof: RecordingProof| VerificationResult {
            verdict: VerificationVerdict::Confirmed,
            recording_id: Some("rec".into()),
            matched_title: Some("Help!".into()),
            tags_authoritative: true,
            proof,
            ..Default::default()
        };
        for (proof, writes, mark) in [
            (RecordingProof::Shipped, true, None),
            (RecordingProof::Proven, true, None),
            (
                RecordingProof::as_heard(Some("vid".into())),
                false,
                Some("as heard on YouTube"),
            ),
            (RecordingProof::as_heard(None), false, Some("as heard")),
            (
                RecordingProof::AsHeard {
                    video_id: Some("vid".into()),
                    by_octo: true,
                },
                false,
                Some("as Octo plays it"),
            ),
            (RecordingProof::NotProven, false, Some("version not proven")),
            (
                RecordingProof::KeptByYou,
                false,
                Some("kept by you, version not proven"),
            ),
        ] {
            let mut song = Song {
                title: "Help".into(),
                ..Default::default()
            };
            confirmed(proof.clone()).apply_tags_to(&mut song);
            assert_eq!(song.music_brainz_recording_id.is_some(), writes, "{proof:?}");
            assert_eq!(song.title == "Help!", writes, "{proof:?}");
            assert_eq!(proof.row_mark(), mark);
        }
    }

    #[test]
    fn needs_review_only_for_questions_a_person_can_settle() {
        let cases = [
            (InconclusiveReason::Disabled, false),
            (InconclusiveReason::NotFingerprinted, false),
            (InconclusiveReason::LookupFailed, false),
            (InconclusiveReason::NoEntry, true),
            (InconclusiveReason::BelowThreshold, true),
            (InconclusiveReason::SourceDisagreed, true),
            (InconclusiveReason::LengthOff, true),
            (InconclusiveReason::SoundsLikeAnother, false),
            (InconclusiveReason::LoneLink, true),
            (InconclusiveReason::OtherScript, true),
            (InconclusiveReason::NamesOnly, true),
            (InconclusiveReason::KeylessUnproven, true),
        ];
        for (reason, expected) in cases {
            let result = VerificationResult {
                reason,
                ..Default::default()
            };
            assert_eq!(result.needs_review(), expected, "{reason}");
        }
    }

    #[test]
    fn keyless_unproven_is_a_review_question_stored_after_every_older_reason() {
        assert_eq!(InconclusiveReason::ALL.len(), 14);
        assert_eq!(InconclusiveReason::ALL[12], InconclusiveReason::NamesOnly);
        assert_eq!(InconclusiveReason::ALL[13], InconclusiveReason::KeylessUnproven);
        assert_eq!(InconclusiveReason::KeylessUnproven.name(), "KeylessUnproven");
        assert_eq!(InconclusiveReason::KeylessUnproven.to_string(), "KeylessUnproven");
        let kept = VerificationResult {
            verdict: VerificationVerdict::Inconclusive,
            reason: InconclusiveReason::KeylessUnproven,
            ..Default::default()
        };
        assert!(kept.needs_review());
        assert_eq!(kept.acoust_id_text(), None);
        // A confirmed file never asks, whatever its reason says.
        let confirmed = VerificationResult {
            verdict: VerificationVerdict::Confirmed,
            reason: InconclusiveReason::KeylessUnproven,
            ..Default::default()
        };
        assert!(!confirmed.needs_review());
    }

    #[test]
    fn defaults_are_an_inconclusive_result_with_no_reason() {
        let result = VerificationResult::default();
        assert_eq!(result.verdict, VerificationVerdict::Inconclusive);
        assert_eq!(result.reason, InconclusiveReason::None);
        assert_eq!(result.deny_reason, "");
        assert_eq!(
            VerificationResult::inconclusive().reason,
            InconclusiveReason::Disabled
        );
        assert_eq!(result.describe(), "a different recording");
        let named = VerificationResult {
            matched_artist: Some("Massive Attack".into()),
            matched_title: Some("Teardrop".into()),
            ..Default::default()
        };
        assert_eq!(named.describe(), "'Massive Attack - Teardrop'");
    }

    /// Applying tags from a confirmed result: when its tags are not authoritative it still
    /// records the recording id, and when they are it takes the release's track and album
    /// artist. The result is the one the service builds for a confirmation (the decision itself
    /// is tested with the service).
    #[test]
    fn apply_tags_to_records_ids_and_takes_the_release_only_when_authoritative() {
        let release = AcoustIdRelease {
            release_id: Some("rel-1".into()),
            release_group_id: Some("rg-1".into()),
            title: Some("Mezzanine".into()),
            year: Some(1998),
            track_number: Some(3),
            track_count: Some(11),
            disc_number: Some(1),
            album_artist: Some("Massive Attack".into()),
            ..Default::default()
        };
        let found = AcoustIdRecording {
            credits: vec![
                AcoustIdCredit::new("Bizarrap", Some("a1"), " & "),
                AcoustIdCredit::new("Rauw Alejandro", Some("a2"), ""),
            ],
            release: Some(release),
            ..AcoustIdRecording::new(
                "rec-1",
                "Teardrop",
                ["Bizarrap", "Rauw Alejandro"],
                Some("Mezzanine"),
                Some(1998),
            )
        };
        let confirmed = |authoritative: bool| VerificationResult {
            verdict: VerificationVerdict::Confirmed,
            score: 0.99,
            matched_title: Some(found.title.clone()),
            matched_artist: Some(found.artist_credit()),
            matched_album: found.album_title.clone(),
            matched_year: found.year,
            recording_id: Some(found.recording_id.clone()),
            tags_authoritative: authoritative,
            r#match: Some(found.clone()),
            ..Default::default()
        };

        let mut song = Song {
            title: "peer title".into(),
            artist: "a".into(),
            ..Default::default()
        };
        confirmed(false).apply_tags_to(&mut song);
        assert_eq!(song.title, "peer title");
        assert_eq!(song.music_brainz_recording_id.as_deref(), Some("rec-1"));
        assert_eq!(song.primary_artist.as_deref(), Some("Bizarrap"));
        assert_eq!(song.artists, ["Bizarrap", "Rauw Alejandro"]);
        assert_eq!(song.music_brainz_release_id.as_deref(), Some("rel-1"));
        assert_eq!(song.music_brainz_release_group_id.as_deref(), Some("rg-1"));
        assert_eq!(song.track, None);
        assert_eq!(song.album_artist, None);

        let mut song = Song::default();
        confirmed(true).apply_tags_to(&mut song);
        assert_eq!(song.title, "Teardrop");
        assert_eq!(song.album, "Mezzanine");
        assert_eq!(song.year, Some(1998));
        assert_eq!(song.track, Some(3));
        assert_eq!(song.total_tracks, Some(11));
        assert_eq!(song.disc_number, Some(1));
        assert_eq!(song.album_artist.as_deref(), Some("Massive Attack"));

        let mut song = Song {
            title: "peer title".into(),
            ..Default::default()
        };
        VerificationResult {
            verdict: VerificationVerdict::Mismatch,
            ..confirmed(true)
        }
        .apply_tags_to(&mut song);
        assert_eq!(song.title, "peer title");
        assert_eq!(song.music_brainz_recording_id, None);
    }

    #[test]
    fn the_dominant_recording_is_the_first_with_the_most_weight() {
        let weighed = |id: &str, weight: i64| WeighedRecording {
            id: id.into(),
            weight,
            ..Default::default()
        };
        let reading = AnswerReading {
            reading: Reading::Ambiguous,
            recordings: vec![weighed("a", 3), weighed("b", 5), weighed("c", 5)],
            r_share: 0.0,
        };
        assert_eq!(reading.total_weight(), 13);
        assert_eq!(reading.dominant().map(|r| r.id.as_str()), Some("b"));
        let empty = AnswerReading {
            reading: Reading::Empty,
            recordings: Vec::new(),
            r_share: 0.0,
        };
        assert_eq!(empty.dominant(), None);
        let song = WeighedRecording {
            title: "Help!".into(),
            artists: vec![AnswerArtist {
                id: Some("b10bbbfc".into()),
                name: "The Beatles".into(),
            }],
            ..Default::default()
        }
        .song();
        assert_eq!(song.artists, ["The Beatles"]);
        assert_eq!(song.artist_ids, ["b10bbbfc"]);
    }

    #[test]
    fn album_is_from_release_compares_the_album_keys() {
        let mut song = Song {
            album: "Mezzanine (Deluxe)".into(),
            ..Default::default()
        };
        assert!(!VerificationResult::album_is_from_release(&song));
        song.music_brainz_album_title = Some("  ".into());
        assert!(!VerificationResult::album_is_from_release(&song));
        song.music_brainz_album_title = Some("mezzanine".into());
        song.album = "Mezzanine".into();
        assert!(VerificationResult::album_is_from_release(&song));
    }
}
