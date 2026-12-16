//! The import sentences Octo keeps on disk, as facts read back in the reader's language (PLAN
//! §4.14f F2, F3, F4): what a queued song is waiting for or what happened to it
//! ([`DetailKind`]), why a kept playlist is not the person's own ([`NoteKind`]), and why a list
//! is not the whole source ([`PartialKind`]). A kind that wraps someone else's words keeps their
//! English for English readers. Also every refusal a list link can meet ([`LinkRefusal`]).

use std::collections::BTreeMap;

use octo_core::family::facts::{FactKind, Facts};
use octo_core::i18n::Lang;
use octo_core::i18n::words::Words;
use octo_core::key;
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

/// A queued song's words on disk.
pub type DetailFacts = Facts<DetailKind>;

/// A kept playlist's note on disk.
pub type NoteFacts = Facts<NoteKind>;

/// Why a list is not the whole source, on disk.
pub type PartialFacts = Facts<PartialKind>;

/// Writes a stored sentence in its record, as `"<Text>": null` when there is none, so a file
/// Octo read writes back byte for byte.
pub(crate) fn null_when_none<K: FactKind, S: Serializer>(
    facts: &Option<Facts<K>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match facts {
        Some(facts) => facts.serialize(serializer),
        None => {
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry(K::TEXT, &Option::<String>::None)?;
            map.end()
        }
    }
}

/// The words of a song in the trickle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailKind {
    Checking,
    ReadingLibrary,
    WaitingForAnswer,
    SearchingByName,
    AlreadyInLibrary,
    Fetched { source: Option<String> },
    NoSource,
    LostTrack,
    CheckingAgain,
    GaveUp,
    Restarted,
    Skipped,
    Held(String),
    WaitingHold(String),
    Other(String),
}

impl FactKind for DetailKind {
    const TEXT: &'static str = "Detail";
    const KIND: &'static str = "DetailKind";
    const ARGS: &'static str = "DetailArgs";

    fn code(&self) -> &'static str {
        match self {
            DetailKind::Checking => "checking",
            DetailKind::ReadingLibrary => "reading_library",
            DetailKind::WaitingForAnswer => "waiting_for_answer",
            DetailKind::SearchingByName => "searching_by_name",
            DetailKind::AlreadyInLibrary => "already_in_library",
            DetailKind::Fetched { .. } => "fetched",
            DetailKind::NoSource => "no_source",
            DetailKind::LostTrack => "lost_track",
            DetailKind::CheckingAgain => "checking_again",
            DetailKind::GaveUp => "gave_up",
            DetailKind::Restarted => "restarted",
            DetailKind::Skipped => "skipped",
            DetailKind::Held(_) => "held",
            DetailKind::WaitingHold(_) => "waiting_hold",
            DetailKind::Other(_) => "other",
        }
    }

    fn args(&self) -> BTreeMap<String, String> {
        match self {
            DetailKind::Fetched { source: Some(source) } => {
                BTreeMap::from([("source".to_string(), source.clone())])
            }
            _ => BTreeMap::new(),
        }
    }

    fn read(code: &str, args: &BTreeMap<String, String>, english: Option<&str>) -> Option<DetailKind> {
        let kept = || english.unwrap_or_default().to_string();
        Some(match code {
            "checking" => DetailKind::Checking,
            "reading_library" => DetailKind::ReadingLibrary,
            "waiting_for_answer" => DetailKind::WaitingForAnswer,
            "searching_by_name" => DetailKind::SearchingByName,
            "already_in_library" => DetailKind::AlreadyInLibrary,
            "fetched" => DetailKind::Fetched {
                source: args.get("source").cloned(),
            },
            "no_source" => DetailKind::NoSource,
            "lost_track" => DetailKind::LostTrack,
            "checking_again" => DetailKind::CheckingAgain,
            "gave_up" => DetailKind::GaveUp,
            "restarted" => DetailKind::Restarted,
            "skipped" => DetailKind::Skipped,
            "held" => DetailKind::Held(kept()),
            "waiting_hold" => DetailKind::WaitingHold(kept()),
            "other" => DetailKind::Other(kept()),
            _ => return None,
        })
    }

    fn words(&self) -> Words {
        match self {
            DetailKind::Checking => Words::new(key!("imports.detail.checking")),
            DetailKind::ReadingLibrary => Words::new(key!("imports.detail.reading_library")),
            DetailKind::WaitingForAnswer => Words::new(key!("imports.detail.waiting_for_answer")),
            DetailKind::SearchingByName => Words::new(key!("imports.detail.searching_by_name")),
            DetailKind::AlreadyInLibrary => Words::new(key!("imports.detail.already_in_library")),
            DetailKind::Fetched { source: Some(source) } => {
                Words::new(key!("imports.detail.fetched_from")).arg("source", source)
            }
            DetailKind::Fetched { source: None } => Words::new(key!("imports.detail.fetched")),
            DetailKind::NoSource => Words::new(key!("imports.detail.no_source")),
            DetailKind::LostTrack => Words::new(key!("imports.detail.lost_track")),
            DetailKind::CheckingAgain => Words::new(key!("imports.detail.checking_again")),
            DetailKind::GaveUp => Words::new(key!("imports.detail.gave_up")),
            DetailKind::Restarted => Words::new(key!("imports.detail.restarted")),
            DetailKind::Skipped => Words::new(key!("imports.detail.skipped")),
            DetailKind::Held(_) => Words::new(key!("imports.detail.held")),
            DetailKind::WaitingHold(_) => Words::new(key!("imports.detail.waiting_hold")),
            DetailKind::Other(_) => Words::new(key!("imports.detail.other")),
        }
    }

    fn english(&self) -> String {
        match self {
            DetailKind::Held(text) | DetailKind::WaitingHold(text) | DetailKind::Other(text)
                if !text.trim().is_empty() =>
            {
                text.clone()
            }
            _ => self.words().render(Lang::En),
        }
    }
}

/// Why a kept playlist is not the person's own in Navidrome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteKind {
    /// Navidrome lists it under `admin` (Octo's admin account when not known) and would not
    /// give it to `owner`.
    NotGiven {
        admin: Option<String>,
        owner: String,
    },
    Other(String),
}

impl FactKind for NoteKind {
    const TEXT: &'static str = "PlaylistNote";
    const KIND: &'static str = "NoteKind";
    const ARGS: &'static str = "NoteArgs";

    fn code(&self) -> &'static str {
        match self {
            NoteKind::NotGiven { .. } => "not_given",
            NoteKind::Other(_) => "other",
        }
    }

    fn args(&self) -> BTreeMap<String, String> {
        match self {
            NoteKind::NotGiven { admin, owner } => {
                let mut args = BTreeMap::from([("owner".to_string(), owner.clone())]);
                if let Some(admin) = admin {
                    args.insert("admin".to_string(), admin.clone());
                }
                args
            }
            NoteKind::Other(_) => BTreeMap::new(),
        }
    }

    fn read(code: &str, args: &BTreeMap<String, String>, english: Option<&str>) -> Option<NoteKind> {
        match code {
            "not_given" => Some(NoteKind::NotGiven {
                admin: args.get("admin").cloned(),
                owner: args.get("owner")?.clone(),
            }),
            "other" => Some(NoteKind::Other(english.unwrap_or_default().to_string())),
            _ => None,
        }
    }

    fn words(&self) -> Words {
        match self {
            NoteKind::NotGiven {
                admin: Some(admin),
                owner,
            } => Words::new(key!("imports.note.not_given"))
                .arg("admin", admin)
                .arg("owner", owner),
            NoteKind::NotGiven { admin: None, owner } => {
                Words::new(key!("imports.note.not_given_octo_admin")).arg("owner", owner)
            }
            NoteKind::Other(_) => Words::new(key!("imports.note.other")),
        }
    }

    fn english(&self) -> String {
        match self {
            NoteKind::Other(text) if !text.trim().is_empty() => text.clone(),
            _ => self.words().render(Lang::En),
        }
    }
}

/// Why a Spotify link held fewer songs than its list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkShortfall {
    None,
    /// Spotify stopped answering after `total` songs of the list's.
    Stopped {
        total: usize,
    },
    /// Spotify showed a page of songs, and the list may have more.
    MayHaveMore,
    /// The list has `total` songs, more than Octo reads by a link.
    OverLimit {
        total: usize,
    },
}

/// Why a list is not the whole source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartialKind {
    /// What a Spotify link left out: `read` songs read, the shortfall, songs with no details
    /// any more, and the list maker's own files.
    SpotifyLink {
        read: usize,
        shortfall: LinkShortfall,
        gone: usize,
        unnamed: usize,
    },
    /// Spotify showed only `shown` songs, so the `held` read before were kept.
    KeptEarlier {
        shown: usize,
        held: usize,
    },
    /// A YouTube link read `read` of `total` songs, up to its limit when `capped`, with
    /// `skipped` videos it could not read.
    YouTube {
        read: usize,
        total: usize,
        capped: bool,
        skipped: usize,
    },
    /// The link no longer reads.
    LinkRefused(LinkRefusal),
    Other(String),
}

impl PartialKind {
    /// Every sentence, in order.
    pub fn sentences(&self) -> Vec<Words> {
        match self {
            PartialKind::SpotifyLink {
                read,
                shortfall,
                gone,
                unnamed,
            } => {
                let mut said = Vec::new();
                match shortfall {
                    LinkShortfall::None => {}
                    LinkShortfall::Stopped { total } => said.push(
                        Words::new(key!("imports.partial.spotify_stopped"))
                            .arg("read", *read)
                            .arg("total", *total),
                    ),
                    LinkShortfall::MayHaveMore => said
                        .push(Words::new(key!("imports.partial.spotify_may_have_more")).arg("read", *read)),
                    LinkShortfall::OverLimit { total } => said.push(
                        Words::new(key!("imports.partial.spotify_over_limit"))
                            .arg("total", *total)
                            .arg("limit", super::spotify_whole_list::MAX_SONGS),
                    ),
                }
                if *gone > 0 {
                    said.push(Words::plural(key!("imports.partial.spotify_gone"), *gone as u64));
                }
                if *unnamed > 0 {
                    said.push(Words::plural(
                        key!("imports.partial.spotify_unnamed"),
                        *unnamed as u64,
                    ));
                }
                said
            }
            PartialKind::KeptEarlier { shown, held } => vec![
                Words::new(key!("imports.partial.kept_earlier"))
                    .arg("shown", *shown)
                    .arg("held", *held),
            ],
            PartialKind::YouTube {
                read,
                total,
                capped,
                skipped,
            } => {
                let mut said = Vec::new();
                if *capped {
                    said.push(if *total > *read {
                        Words::new(key!("imports.partial.youtube_capped_of"))
                            .arg("read", *read)
                            .arg("total", *total)
                    } else {
                        Words::new(key!("imports.partial.youtube_capped")).arg("read", *read)
                    });
                }
                if *skipped > 0 {
                    said.push(Words::plural(
                        key!("imports.partial.youtube_skipped"),
                        *skipped as u64,
                    ));
                }
                said
            }
            PartialKind::LinkRefused(refusal) => vec![refusal.words()],
            PartialKind::Other(_) => vec![Words::new(key!("imports.partial.other"))],
        }
    }

    /// The whole note in `lang`.
    pub fn say(&self, lang: Lang) -> String {
        self.sentences()
            .iter()
            .map(|words| words.render(lang))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A list's partial note in `lang`: legacy text as it was written, the kept English for an
/// English reader, every sentence of the kind for anyone else.
pub fn partial_words(facts: &PartialFacts, lang: Lang) -> String {
    match facts {
        Facts::Kind(kind) if lang == Lang::En => kind.english(),
        Facts::Kind(kind) => kind.say(lang),
        Facts::Legacy(text) => text.clone(),
    }
}

fn number(args: &BTreeMap<String, String>, name: &str) -> Option<usize> {
    args.get(name)?.parse().ok()
}

impl FactKind for PartialKind {
    const TEXT: &'static str = "Partial";
    const KIND: &'static str = "PartialKind";
    const ARGS: &'static str = "PartialArgs";

    fn code(&self) -> &'static str {
        match self {
            PartialKind::SpotifyLink { .. } => "spotify_link",
            PartialKind::KeptEarlier { .. } => "kept_earlier",
            PartialKind::YouTube { .. } => "youtube",
            PartialKind::LinkRefused(_) => "link_refused",
            PartialKind::Other(_) => "other",
        }
    }

    fn args(&self) -> BTreeMap<String, String> {
        let pairs: Vec<(&str, String)> = match self {
            PartialKind::SpotifyLink {
                read,
                shortfall,
                gone,
                unnamed,
            } => {
                let (short, total) = match shortfall {
                    LinkShortfall::None => ("none", None),
                    LinkShortfall::Stopped { total } => ("stopped", Some(*total)),
                    LinkShortfall::MayHaveMore => ("may_have_more", None),
                    LinkShortfall::OverLimit { total } => ("over_limit", Some(*total)),
                };
                let mut pairs = vec![
                    ("read", read.to_string()),
                    ("shortfall", short.to_string()),
                    ("gone", gone.to_string()),
                    ("unnamed", unnamed.to_string()),
                ];
                if let Some(total) = total {
                    pairs.push(("total", total.to_string()));
                }
                pairs
            }
            PartialKind::KeptEarlier { shown, held } => {
                vec![("shown", shown.to_string()), ("held", held.to_string())]
            }
            PartialKind::YouTube {
                read,
                total,
                capped,
                skipped,
            } => vec![
                ("read", read.to_string()),
                ("total", total.to_string()),
                ("capped", capped.to_string()),
                ("skipped", skipped.to_string()),
            ],
            PartialKind::LinkRefused(refusal) => vec![("reason", refusal.code().to_string())],
            PartialKind::Other(_) => Vec::new(),
        };
        pairs
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect()
    }

    fn read(code: &str, args: &BTreeMap<String, String>, english: Option<&str>) -> Option<PartialKind> {
        Some(match code {
            "spotify_link" => PartialKind::SpotifyLink {
                read: number(args, "read")?,
                shortfall: match args.get("shortfall")?.as_str() {
                    "none" => LinkShortfall::None,
                    "stopped" => LinkShortfall::Stopped {
                        total: number(args, "total")?,
                    },
                    "may_have_more" => LinkShortfall::MayHaveMore,
                    "over_limit" => LinkShortfall::OverLimit {
                        total: number(args, "total")?,
                    },
                    _ => return None,
                },
                gone: number(args, "gone")?,
                unnamed: number(args, "unnamed")?,
            },
            "kept_earlier" => PartialKind::KeptEarlier {
                shown: number(args, "shown")?,
                held: number(args, "held")?,
            },
            "youtube" => PartialKind::YouTube {
                read: number(args, "read")?,
                total: number(args, "total")?,
                capped: args.get("capped")?.parse().ok()?,
                skipped: number(args, "skipped")?,
            },
            "link_refused" => PartialKind::LinkRefused(LinkRefusal::from_code(args.get("reason")?)?),
            "other" => PartialKind::Other(english.unwrap_or_default().to_string()),
            _ => return None,
        })
    }

    fn words(&self) -> Words {
        self.sentences()
            .into_iter()
            .next()
            .unwrap_or_else(|| Words::new(key!("imports.partial.other")))
    }

    fn english(&self) -> String {
        match self {
            PartialKind::Other(text) if !text.trim().is_empty() => text.clone(),
            _ => self.say(Lang::En),
        }
    }
}

/// Every refusal a list link can meet, Spotify's and YouTube's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkRefusal {
    NotALink,
    NotSpotify,
    SpotifyNoPublicPlaylist,
    SpotifyNoPublicAlbum,
    SpotifyStatus(u16),
    SpotifyPagePlaylist,
    SpotifyPageAlbum,
    NotYouTube,
    RadioMix,
    YouTubeOwnLists,
    ShimNotConfigured,
    TooSlow,
    ShimUnreachable,
    TooLarge,
    Dropped,
    Unreadable,
    Private,
    NoPublicPlaylist,
    ShimOutdated,
    Busy,
    ShimFailed,
    AnswerUnreadable,
    NoPlayableVideos,
}

/// The name a person runs YouTube's helper under.
const SHIM: &str = "yt-dlp-shim";

impl LinkRefusal {
    const ALL: [LinkRefusal; 22] = [
        LinkRefusal::NotALink,
        LinkRefusal::NotSpotify,
        LinkRefusal::SpotifyNoPublicPlaylist,
        LinkRefusal::SpotifyNoPublicAlbum,
        LinkRefusal::SpotifyPagePlaylist,
        LinkRefusal::SpotifyPageAlbum,
        LinkRefusal::NotYouTube,
        LinkRefusal::RadioMix,
        LinkRefusal::YouTubeOwnLists,
        LinkRefusal::ShimNotConfigured,
        LinkRefusal::TooSlow,
        LinkRefusal::ShimUnreachable,
        LinkRefusal::TooLarge,
        LinkRefusal::Dropped,
        LinkRefusal::Unreadable,
        LinkRefusal::Private,
        LinkRefusal::NoPublicPlaylist,
        LinkRefusal::ShimOutdated,
        LinkRefusal::Busy,
        LinkRefusal::ShimFailed,
        LinkRefusal::AnswerUnreadable,
        LinkRefusal::NoPlayableVideos,
    ];

    /// The words a person reads.
    pub fn words(self) -> Words {
        match self {
            LinkRefusal::NotALink => Words::new(key!("imports.link.not_a_link")),
            LinkRefusal::NotSpotify => Words::new(key!("imports.link.not_spotify")),
            LinkRefusal::SpotifyNoPublicPlaylist => {
                Words::new(key!("imports.link.spotify_no_public_playlist"))
            }
            LinkRefusal::SpotifyNoPublicAlbum => Words::new(key!("imports.link.spotify_no_public_album")),
            LinkRefusal::SpotifyStatus(status) => {
                Words::new(key!("imports.link.spotify_status")).arg("status", status.to_string())
            }
            LinkRefusal::SpotifyPagePlaylist => Words::new(key!("imports.link.spotify_page_playlist")),
            LinkRefusal::SpotifyPageAlbum => Words::new(key!("imports.link.spotify_page_album")),
            LinkRefusal::NotYouTube => Words::new(key!("imports.link.not_youtube")),
            LinkRefusal::RadioMix => Words::new(key!("imports.link.radio_mix")),
            LinkRefusal::YouTubeOwnLists => Words::new(key!("imports.link.youtube_own_lists")),
            LinkRefusal::ShimNotConfigured => Words::new(key!("imports.link.shim_not_configured")),
            LinkRefusal::TooSlow => Words::new(key!("imports.link.too_slow")),
            LinkRefusal::ShimUnreachable => {
                Words::new(key!("imports.link.shim_unreachable")).arg("shim", SHIM)
            }
            LinkRefusal::TooLarge => Words::new(key!("imports.link.too_large")),
            LinkRefusal::Dropped => Words::new(key!("imports.link.dropped")),
            LinkRefusal::Unreadable => Words::new(key!("imports.link.unreadable")),
            LinkRefusal::Private => Words::new(key!("imports.link.private")),
            LinkRefusal::NoPublicPlaylist => Words::new(key!("imports.link.no_public_playlist")),
            LinkRefusal::ShimOutdated => Words::new(key!("imports.link.shim_outdated")).arg("shim", SHIM),
            LinkRefusal::Busy => Words::new(key!("imports.link.busy")),
            LinkRefusal::ShimFailed => Words::new(key!("imports.link.shim_failed")),
            LinkRefusal::AnswerUnreadable => {
                Words::new(key!("imports.link.answer_unreadable")).arg("shim", SHIM)
            }
            LinkRefusal::NoPlayableVideos => Words::new(key!("imports.link.no_playable_videos")),
        }
    }

    /// Whether a list whose link meets this when read again keeps it as its note: the link went
    /// private or away, or cannot be read on this server.
    pub fn notes_on_list(self) -> bool {
        matches!(
            self,
            LinkRefusal::SpotifyNoPublicPlaylist
                | LinkRefusal::SpotifyNoPublicAlbum
                | LinkRefusal::YouTubeOwnLists
                | LinkRefusal::ShimNotConfigured
                | LinkRefusal::Private
                | LinkRefusal::NoPublicPlaylist
                | LinkRefusal::ShimOutdated
                | LinkRefusal::NoPlayableVideos
        )
    }

    /// The refusal whose words these are, when they are one.
    pub fn of_words(words: &Words) -> Option<LinkRefusal> {
        Self::ALL
            .into_iter()
            .find(|refusal| refusal.words().key() == words.key())
    }

    fn code(self) -> String {
        match self {
            LinkRefusal::SpotifyStatus(status) => format!("spotify_status_{status}"),
            other => other
                .words()
                .key()
                .as_str()
                .trim_start_matches("imports.link.")
                .to_string(),
        }
    }

    fn from_code(code: &str) -> Option<LinkRefusal> {
        if let Some(status) = code.strip_prefix("spotify_status_") {
            return status.parse().ok().map(LinkRefusal::SpotifyStatus);
        }
        Self::ALL.into_iter().find(|refusal| refusal.code() == code)
    }
}

impl std::fmt::Display for LinkRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.words().render(Lang::En))
    }
}

#[cfg(test)]
#[path = "import_facts_tests.rs"]
mod tests;
