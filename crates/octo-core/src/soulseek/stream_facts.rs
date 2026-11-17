//! What Octo knows of the stream it relays for an outside song: the format YouTube serves it in
//! (the itag), its container, its bit rate, its exact size in bytes, its length and its loudness.

use serde::{Deserialize, Serialize};

/// Where a video's length came from: the stream's own bytes as YouTube serves them in one
/// format (`Stream`), or the length YouTube lists for the video (`Listed`). A stream length is
/// the more exact of the two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecondsFrom {
    Stream,
    Listed,
}

impl SecondsFrom {
    /// The word the shim and the routing file write for it.
    pub fn word(self) -> &'static str {
        match self {
            Self::Stream => "stream",
            Self::Listed => "listed",
        }
    }

    /// The source a word names, or None for a word it does not know.
    pub fn from_word(word: &str) -> Option<SecondsFrom> {
        match word.trim() {
            "stream" => Some(Self::Stream),
            "listed" => Some(Self::Listed),
            _ => None,
        }
    }
}

/// What is known of a stream's loudness. A merge keeps the strongest: `Known` (measured), then
/// `Failed` (the measurement ended with no answer), then `Queued` (the shim will measure it),
/// then `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoudnessState {
    #[default]
    None,
    Queued,
    Failed,
    Known,
}

impl LoudnessState {
    /// The word the shim writes for it.
    pub fn word(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Queued => "queued",
            Self::Failed => "failed",
            Self::Known => "known",
        }
    }

    /// The state a word names, or None for a word it does not know.
    pub fn from_word(word: &str) -> Option<LoudnessState> {
        match word.trim() {
            "none" => Some(Self::None),
            "queued" => Some(Self::Queued),
            "failed" => Some(Self::Failed),
            "known" => Some(Self::Known),
            _ => None,
        }
    }
}

/// The facts of one video's audio stream. Every field is optional: each is filled when an
/// answer named it, and none is ever guessed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamFacts {
    /// The exact byte count of the whole stream.
    pub size: Option<u64>,
    /// Whether `size` came from bytes that were played (their Content-Length or Content-Range)
    /// rather than from a lookup that only reported it.
    pub size_confirmed: bool,
    /// YouTube's format id: "140" is AAC in mp4, "251" Opus in webm.
    pub itag: Option<String>,
    /// The container, as yt-dlp names it ("m4a", "webm").
    pub ext: Option<String>,
    /// The average bit rate in kbps.
    pub bit_rate: Option<i32>,
    /// ReplayGain track gain in dB (EBU R128 loudness against -18 LUFS), once a play measured it.
    pub track_gain: Option<f64>,
    /// ReplayGain track peak, linear (1.0 is full scale), measured with the gain.
    pub track_peak: Option<f64>,
    /// The video's length in whole seconds, as its stream in one format runs or as YouTube lists
    /// it.
    pub seconds: Option<i32>,
    /// Where `seconds` came from.
    pub seconds_from: Option<SecondsFrom>,
    /// The format whose stream `seconds` was read from, for a stream length.
    pub seconds_itag: Option<String>,
    /// What is known of the loudness: `Known` with `track_gain`, else whether it waits for a
    /// measurement or the measurement failed.
    pub loudness: LoudnessState,
}

/// The gain and peak are plain measured numbers, never NaN, so equality is total.
impl Eq for StreamFacts {}

/// What a client is told about the stream: the suffix and content type it picks a decoder
/// from, and the bit rate when it is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredStream {
    pub suffix: String,
    pub content_type: String,
    pub bit_rate: Option<i32>,
}

impl StreamFacts {
    /// Whether nothing is known.
    pub fn is_empty(&self) -> bool {
        self.size.is_none()
            && self.itag.is_none()
            && self.ext.is_none()
            && self.bit_rate.is_none()
            && self.track_gain.is_none()
            && self.track_peak.is_none()
            && self.seconds.is_none()
            && self.loudness == LoudnessState::None
    }

    /// Fills what `other` knows; what it does not know is kept. The format these facts describe
    /// once merged (`other`'s, else their own) is the one whose stream lengths count as the
    /// pin's ([`Self::merge_for`]).
    pub fn merge(&mut self, other: &StreamFacts) {
        let pinned = other.itag.clone().or_else(|| self.itag.clone());
        self.merge_for(other, pinned.as_deref());
    }

    /// [`Self::merge`] with the pin's format named. A stream length replaces a listed one and an
    /// earlier stream length; a stream length of another format than `pinned_itag` fills only a
    /// blank, and so does a listed length. A length of nothing is never taken. The loudness
    /// keeps the strongest state, and a measured gain makes it known.
    pub fn merge_for(&mut self, other: &StreamFacts, pinned_itag: Option<&str>) {
        if other.size.is_some() {
            // The same size again keeps a confirmation; another size is only as sure as its
            // own answer.
            self.size_confirmed = other.size_confirmed || (other.size == self.size && self.size_confirmed);
            self.size = other.size;
        }
        if other.itag.is_some() {
            self.itag = other.itag.clone();
        }
        if other.ext.is_some() {
            self.ext = other.ext.clone();
        }
        if other.bit_rate.is_some() {
            self.bit_rate = other.bit_rate;
        }
        if other.track_gain.is_some() {
            self.track_gain = other.track_gain;
            self.track_peak = other.track_peak;
        }
        if let Some(seconds) = other.seconds.filter(|seconds| *seconds > 0) {
            let from = other.seconds_from.unwrap_or(SecondsFrom::Listed);
            // A stream length of an unnamed format, or with no pin's format to hold it to,
            // counts as the pin's.
            let pins_format = match (pinned_itag, other.seconds_itag.as_deref()) {
                (Some(pinned), Some(itag)) => pinned == itag,
                _ => true,
            };
            if self.seconds.is_none_or(|known| known <= 0) || (from == SecondsFrom::Stream && pins_format) {
                self.seconds = Some(seconds);
                self.seconds_from = Some(from);
                self.seconds_itag = other.seconds_itag.clone();
            }
        }
        self.loudness = self.loudness.max(other.loudness);
        if self.track_gain.is_some() {
            self.loudness = LoudnessState::Known;
        }
    }

    /// Fills only what these facts lack from `other`, the same video's facts kept elsewhere. A
    /// size already known stays, and the same size keeps a confirmation either side holds; a
    /// stream length still replaces a listed one. The loudness keeps the strongest state.
    pub fn fill_from(&mut self, other: &StreamFacts) {
        match (self.size, other.size) {
            (None, Some(_)) => {
                self.size = other.size;
                self.size_confirmed = other.size_confirmed;
            }
            (Some(known), Some(size)) if known == size => {
                self.size_confirmed |= other.size_confirmed;
            }
            _ => {}
        }
        if self.itag.is_none() {
            self.itag = other.itag.clone();
        }
        if self.ext.is_none() {
            self.ext = other.ext.clone();
        }
        if self.bit_rate.is_none() {
            self.bit_rate = other.bit_rate;
        }
        if self.track_gain.is_none() && other.track_gain.is_some() {
            self.track_gain = other.track_gain;
            self.track_peak = other.track_peak;
        }
        if let Some(seconds) = other.seconds.filter(|seconds| *seconds > 0) {
            let listed_here = self.seconds_from != Some(SecondsFrom::Stream);
            if self.seconds.is_none_or(|known| known <= 0)
                || (listed_here && other.seconds_from == Some(SecondsFrom::Stream))
            {
                self.seconds = Some(seconds);
                self.seconds_from = Some(other.seconds_from.unwrap_or(SecondsFrom::Listed));
                self.seconds_itag = other.seconds_itag.clone();
            }
        }
        self.loudness = self.loudness.max(other.loudness);
        if self.track_gain.is_some() {
            self.loudness = LoudnessState::Known;
        }
    }

    /// These facts with `seconds` as the video's listed length, when they hold no length yet and
    /// `seconds` is more than nothing.
    pub fn with_listed_seconds(mut self, seconds: Option<i32>) -> StreamFacts {
        if self.seconds.is_none_or(|known| known <= 0)
            && let Some(seconds) = seconds.filter(|seconds| *seconds > 0)
        {
            self.seconds = Some(seconds);
            self.seconds_from = Some(SecondsFrom::Listed);
            self.seconds_itag = None;
        }
        self
    }

    /// The suffix, content type and bit rate that match the served format, or None when neither
    /// the format nor the container is known. Format 140 is always AAC at 128 kbps in mp4;
    /// anything else takes its container's name and its measured bit rate, if any.
    pub fn declared(&self) -> Option<DeclaredStream> {
        let itag = self.itag.as_deref().map(str::trim).filter(|i| !i.is_empty());
        let bit_rate = self.bit_rate.filter(|rate| *rate > 0);
        match itag {
            Some("140") => Some(DeclaredStream {
                suffix: "m4a".into(),
                content_type: "audio/mp4".into(),
                bit_rate: Some(128),
            }),
            Some("251") => Some(DeclaredStream {
                suffix: "webm".into(),
                content_type: "audio/webm".into(),
                bit_rate,
            }),
            _ => {
                let ext = self
                    .ext
                    .as_deref()
                    .map(|e| e.trim().to_ascii_lowercase())
                    .filter(|e| !e.is_empty())?;
                let content_type = match ext.as_str() {
                    "m4a" | "mp4" | "aac" => "audio/mp4",
                    "webm" => "audio/webm",
                    "ogg" | "opus" => "audio/ogg",
                    "mp3" => "audio/mpeg",
                    _ => "application/octet-stream",
                };
                Some(DeclaredStream {
                    suffix: ext,
                    content_type: content_type.into(),
                    bit_rate,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(itag: Option<&str>, ext: Option<&str>, bit_rate: Option<i32>) -> StreamFacts {
        StreamFacts {
            size: Some(1),
            itag: itag.map(String::from),
            ext: ext.map(String::from),
            bit_rate,
            ..Default::default()
        }
    }

    #[test]
    fn format_140_is_declared_as_m4a_at_128() {
        let declared = facts(Some("140"), Some("m4a"), Some(129))
            .declared()
            .expect("known");
        assert_eq!(
            (
                declared.suffix.as_str(),
                declared.content_type.as_str(),
                declared.bit_rate
            ),
            ("m4a", "audio/mp4", Some(128))
        );
    }

    #[test]
    fn format_251_is_declared_as_webm_with_its_measured_rate_or_none() {
        let declared = facts(Some("251"), None, Some(160)).declared().expect("known");
        assert_eq!(
            (
                declared.suffix.as_str(),
                declared.content_type.as_str(),
                declared.bit_rate
            ),
            ("webm", "audio/webm", Some(160))
        );
        assert_eq!(
            facts(Some("251"), None, None).declared().expect("known").bit_rate,
            None
        );
    }

    #[test]
    fn another_format_takes_its_containers_name_and_nothing_known_declares_nothing() {
        let declared = facts(Some("139"), Some("M4A"), None).declared().expect("known");
        assert_eq!(
            (
                declared.suffix.as_str(),
                declared.content_type.as_str(),
                declared.bit_rate
            ),
            ("m4a", "audio/mp4", None)
        );
        assert_eq!(facts(Some("999"), None, Some(64)).declared(), None);
        assert_eq!(StreamFacts::default().declared(), None);
    }

    #[test]
    fn merging_fills_what_is_known_and_keeps_the_rest() {
        let mut known = facts(Some("140"), Some("m4a"), Some(129));
        known.merge(&StreamFacts {
            size: Some(6_755_585),
            ..Default::default()
        });
        assert_eq!(known.size, Some(6_755_585));
        assert_eq!(known.itag.as_deref(), Some("140"));
        assert!(StreamFacts::default().is_empty());
        assert!(!known.is_empty());
    }

    #[test]
    fn a_played_size_stays_confirmed_until_another_size_replaces_it() {
        let mut known = StreamFacts {
            size: Some(10),
            size_confirmed: true,
            ..Default::default()
        };
        // A lookup reporting the same size keeps the confirmation.
        known.merge(&StreamFacts {
            size: Some(10),
            ..Default::default()
        });
        assert!(known.size_confirmed);
        // A lookup reporting another size is only reported.
        known.merge(&StreamFacts {
            size: Some(12),
            ..Default::default()
        });
        assert_eq!((known.size, known.size_confirmed), (Some(12), false));
        // An answer without a size changes nothing about it.
        known.merge(&StreamFacts {
            itag: Some("140".into()),
            ..Default::default()
        });
        assert_eq!((known.size, known.size_confirmed), (Some(12), false));
    }

    fn stream(seconds: i32, itag: &str) -> StreamFacts {
        StreamFacts {
            seconds: Some(seconds),
            seconds_from: Some(SecondsFrom::Stream),
            seconds_itag: Some(itag.into()),
            ..Default::default()
        }
    }

    #[test]
    fn a_listed_length_fills_only_a_blank_and_never_with_nothing() {
        let listed = StreamFacts::default().with_listed_seconds(Some(465));
        assert_eq!(
            (
                listed.seconds,
                listed.seconds_from,
                listed.seconds_itag.as_deref()
            ),
            (Some(465), Some(SecondsFrom::Listed), None)
        );
        assert!(!listed.is_empty());
        assert_eq!(listed.clone().with_listed_seconds(Some(470)).seconds, Some(465));
        assert_eq!(
            stream(464, "251").with_listed_seconds(Some(465)).seconds,
            Some(464)
        );
        assert_eq!(
            StreamFacts::default().with_listed_seconds(Some(0)),
            StreamFacts::default()
        );
        assert_eq!(
            StreamFacts::default().with_listed_seconds(None),
            StreamFacts::default()
        );
    }

    #[test]
    fn a_stream_length_replaces_a_listed_one_and_another_formats_fills_only_a_blank() {
        let mut known = StreamFacts {
            itag: Some("140".into()),
            ..Default::default()
        }
        .with_listed_seconds(Some(466));
        // A listed length never replaces one known.
        known.merge(&StreamFacts::default().with_listed_seconds(Some(470)));
        assert_eq!(known.seconds, Some(466));
        // The pin's own format's stream replaces the listed length, and a later one the earlier.
        known.merge(&stream(465, "140"));
        assert_eq!(
            (known.seconds, known.seconds_from),
            (Some(465), Some(SecondsFrom::Stream))
        );
        known.merge(&stream(464, "140"));
        assert_eq!(known.seconds, Some(464));
        // Another format's stream fills only a blank.
        known.merge(&stream(470, "251"));
        assert_eq!(
            (known.seconds, known.seconds_itag.as_deref()),
            (Some(464), Some("140"))
        );
        let mut blank = StreamFacts {
            itag: Some("140".into()),
            ..Default::default()
        };
        blank.merge(&stream(470, "251"));
        assert_eq!(blank.seconds, Some(470));
        // The pin's format named apart from the facts' own.
        let mut named = stream(465, "140");
        named.merge_for(&stream(464, "251"), Some("251"));
        assert_eq!(named.seconds, Some(464));
        named.merge_for(&stream(0, "251"), Some("251"));
        assert_eq!(named.seconds, Some(464), "a length of nothing is never taken");
        // A listed length never replaces a stream's.
        named.merge(&StreamFacts::default().with_listed_seconds(Some(470)));
        assert_eq!(named.seconds, Some(464));
    }

    #[test]
    fn the_loudness_keeps_its_strongest_state_and_a_measured_gain_is_known() {
        assert!(LoudnessState::Known > LoudnessState::Failed);
        assert!(LoudnessState::Failed > LoudnessState::Queued);
        assert!(LoudnessState::Queued > LoudnessState::None);
        let mut known = StreamFacts {
            loudness: LoudnessState::Queued,
            ..Default::default()
        };
        assert!(!known.is_empty(), "a queued measurement is something known");
        known.merge(&StreamFacts::default());
        assert_eq!(known.loudness, LoudnessState::Queued);
        known.merge(&StreamFacts {
            loudness: LoudnessState::Failed,
            ..Default::default()
        });
        assert_eq!(known.loudness, LoudnessState::Failed);
        known.merge(&StreamFacts {
            loudness: LoudnessState::Queued,
            ..Default::default()
        });
        assert_eq!(known.loudness, LoudnessState::Failed);
        known.merge(&StreamFacts {
            track_gain: Some(-6.5),
            track_peak: Some(0.98),
            ..Default::default()
        });
        assert_eq!(known.loudness, LoudnessState::Known);
    }

    #[test]
    fn lengths_sources_and_loudness_states_are_written_by_their_words() {
        for state in [
            LoudnessState::None,
            LoudnessState::Queued,
            LoudnessState::Failed,
            LoudnessState::Known,
        ] {
            assert_eq!(LoudnessState::from_word(state.word()), Some(state));
            assert_eq!(
                serde_json::to_string(&state).unwrap(),
                format!("\"{}\"", state.word())
            );
        }
        assert_eq!(LoudnessState::from_word("loud"), None);
        for from in [SecondsFrom::Stream, SecondsFrom::Listed] {
            assert_eq!(SecondsFrom::from_word(from.word()), Some(from));
            assert_eq!(
                serde_json::to_string(&from).unwrap(),
                format!("\"{}\"", from.word())
            );
        }
        assert_eq!(SecondsFrom::from_word("guessed"), None);
    }

    #[test]
    fn filling_takes_only_what_is_missing_and_a_stream_length_over_a_listed_one() {
        let mut known = StreamFacts {
            size: Some(10),
            itag: Some("140".into()),
            ..Default::default()
        }
        .with_listed_seconds(Some(466));
        let other = StreamFacts {
            size: Some(12),
            size_confirmed: true,
            itag: Some("251".into()),
            ext: Some("webm".into()),
            bit_rate: Some(160),
            track_gain: Some(-6.5),
            track_peak: Some(0.98),
            loudness: LoudnessState::Known,
            ..stream(465, "251")
        };
        known.fill_from(&other);
        assert_eq!(
            (known.size, known.size_confirmed),
            (Some(10), false),
            "a known size stays"
        );
        assert_eq!(known.itag.as_deref(), Some("140"));
        assert_eq!((known.ext.as_deref(), known.bit_rate), (Some("webm"), Some(160)));
        assert_eq!(
            (known.track_gain, known.track_peak, known.loudness),
            (Some(-6.5), Some(0.98), LoudnessState::Known)
        );
        assert_eq!(
            (known.seconds, known.seconds_from),
            (Some(465), Some(SecondsFrom::Stream))
        );
        // A stream length known stays; the same size keeps a confirmation either side holds.
        known.fill_from(&stream(470, "140"));
        assert_eq!(known.seconds, Some(465));
        known.fill_from(&StreamFacts {
            size: Some(10),
            size_confirmed: true,
            ..Default::default()
        });
        assert!(known.size_confirmed);
    }
}
