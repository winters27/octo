//! The catalog clip check as Octo runs it: with no AcoustID answer for what played, the catalog
//! track's own 30 s Deezer clip is compared with the heard print, locally
//! (`octo_core::fingerprint::clip_check`).
//!
//! The Deezer track is the song's album at its disc and track, else its ISRC's track, else the
//! track search's, each used only when it is this song. Its clip is fetched at once (the URL is
//! signed and short-lived) over https from Deezer's CDN alone, redirects followed by hand, into a
//! scratch file, printed in one `fpcalc` place and deleted. A heard print that stops short of the
//! song is first made whole from the heard audio, and a "this song" from a video must come from a
//! channel that names the artist, or that MusicBrainz links to an artist with a recording of the
//! song. A held heart keeps both prints, so a resume never fetches twice.
//!
//! A proof that a video is another take of the song's own catalog track reads only the clip of the
//! track carrying the routing's ISRC ([`CatalogClip::isrc_clip`]), kept apart from the song's own
//! clip print, against the video's whole print ([`CatalogClip::whole_heard`]).

use std::sync::Arc;
use std::time::Duration;

use octo_core::common::SongIdentity;
use octo_core::fingerprint::acoust_id_client::AcoustIdOutcome;
use octo_core::fingerprint::clip_check::{self, EDGE_ITEMS, MIN_CHANGING_SHARE, MIN_ITEMS};
use octo_core::fingerprint::heart_gate::{ClipReading, HeardRecord, HeardRecording, HeardSource, WaitingFor};
use octo_core::fingerprint::verification::{core_title, length_fits};
use octo_core::soulseek::soulseek_metadata_service::SoulseekRouting;
use parking_lot::Mutex;
use reqwest::Url;
use tokio::io::AsyncWriteExt;
use tracing::{debug, info};

use crate::services::common::soulseek_hold_store::{HeldAcquisition, Holder, SoulseekHoldStore};
use crate::services::fingerprint::music_brainz_client::{Lane, Linked, MusicBrainzClient};
use crate::services::metadata::deezer_metadata_service::{DeezerAsked, DeezerMetadataService, DeezerTrack};
use crate::services::prefetch::heard_samples::{
    FpcalcClass, HeardSamples, ScratchFile, WholePrint, sample_id_of,
};
use crate::services::you_tube::YouTubeResolver;
use crate::services::you_tube::you_tube_resolver::{Failure, Lookup};

/// The most bytes a clip may take.
pub const MAX_CLIP_BYTES: u64 = 2 * 1024 * 1024;
/// The most redirects a clip's fetch follows.
pub const MAX_REDIRECTS: usize = 3;
/// How long one hop of a clip's fetch may take.
const CLIP_TIMEOUT: Duration = Duration::from_secs(20);
/// The seconds of the clip `fpcalc` prints.
const CLIP_SECONDS: i32 = 30;
/// How far short of the song a print may stop and still cover it.
const COVER_SLACK_SECONDS: f64 = 3.0;
/// The most artists a channel may be linked to and still be asked about: more is no one artist's
/// own channel, and nothing more is asked.
pub const MOST_LINKED_ARTISTS: usize = 3;
/// The AcoustID code of a fingerprint it could not read at all: the same print reads the same
/// every time it is sent.
pub const INVALID_PRINT_CODE: i64 = 3;

/// What a clip check may ask beyond the catalog and the shim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipAsk {
    /// MusicBrainz, for the artist a heard video's channel is linked to.
    pub music_brainz: bool,
}

impl Default for ClipAsk {
    fn default() -> Self {
        ClipAsk { music_brainz: true }
    }
}

/// What one clip check read, and what a replay of the same audio would read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipRead {
    pub reading: ClipReading,
    /// The MusicBrainz question a reading held for MusicBrainz waits on: its answer resumes the
    /// hold.
    pub question: Option<String>,
    /// The same video read again gives the same reading: a clip that could not tell, or another
    /// song or take, by a whole heard print; no catalog track or clip to read; or a channel guard
    /// whose every question was answered (or a shim too old to name the channel's links); each with
    /// AcoustID's own answer final ([`acoust_id_final`]) and the video known.
    pub final_check: bool,
    /// The YouTube video the check read: the heard video, or the one a copy fetched ahead was made
    /// from. None for a library or acquired file, or a copy from anywhere else.
    pub video: Option<String>,
    /// Whether the shim answers the channel's links ([`YouTubeResolver::answers_channels`]), as it
    /// stood once the check was read.
    pub shim_channels: bool,
}

/// Whether AcoustID's answer for the heard print cannot change by asking again: it answered, it is
/// off, or it could not read the print at all ([`INVALID_PRINT_CODE`]). A busy answer, or one no
/// length could be sent with, is not.
pub fn acoust_id_final(outcome: Option<&AcoustIdOutcome>) -> bool {
    matches!(
        outcome,
        Some(
            AcoustIdOutcome::Answered(_)
                | AcoustIdOutcome::Off
                | AcoustIdOutcome::Unreadable {
                    code: Some(INVALID_PRINT_CODE)
                }
        )
    )
}

/// A reading, the MusicBrainz question it holds on, and whether reading the same audio again
/// would give it again.
struct Settled {
    reading: ClipReading,
    question: Option<String>,
    settled: bool,
    /// Whether the shim names a channel's links, as read when the reading hung on it: the one
    /// answer both the reading and its note go by.
    shim_channels: Option<bool>,
}

impl Settled {
    /// A reading the same audio gives again.
    fn last(reading: ClipReading) -> Self {
        Settled {
            reading,
            question: None,
            settled: true,
            shim_channels: None,
        }
    }

    /// A reading something still to be learned could change.
    fn open(reading: ClipReading) -> Self {
        Settled {
            reading,
            question: None,
            settled: false,
            shim_channels: None,
        }
    }
}

/// The prints a clip check took, kept by a held heart so a resume never takes them twice: the
/// song's own clip, the whole print of the heard audio with the sample it was printed from (a
/// whole print of another sample is never slid over), and, in memory only, the clip of the
/// catalog track carrying the routing's own ISRC with that code, which [`CatalogClip::read`]
/// never reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipPrints {
    pub clip: Option<Vec<u32>>,
    pub whole_heard: Option<Vec<u32>>,
    /// The sample `whole_heard` was printed from ([`record_sample`]).
    pub whole_of: Option<String>,
    /// The code and the print of the ISRC clip ([`CatalogClip::isrc_clip`]).
    pub isrc_clip: Option<(String, Vec<u32>)>,
}

impl ClipPrints {
    /// The prints a held record keeps for `user`: the record's clip print and the holder's whole
    /// heard print, read only while the sample stored beside it is the sample of the record the
    /// holder carries ([`holder_whole`]).
    pub fn of_hold(record: &HeldAcquisition, user: &str) -> Self {
        let (whole_heard, whole_of) = record
            .holders
            .iter()
            .find(|holder| holder.user.trim().eq_ignore_ascii_case(user.trim()))
            .and_then(holder_whole)
            .unzip();
        ClipPrints {
            clip: record.clip_print.clone(),
            whole_heard,
            whole_of,
            isrc_clip: None,
        }
    }

    /// The whole heard print kept for `sample`; none when it was printed from another sample.
    pub fn whole_for(&self, sample: &str) -> Option<&[u32]> {
        self.whole_heard
            .as_deref()
            .filter(|_| self.whole_of.as_deref() == Some(sample))
    }

    /// Keeps `items` as the whole heard print of `sample`, in place of any other.
    pub fn keep_whole(&mut self, sample: &str, items: Vec<u32>) {
        self.whole_heard = Some(items);
        self.whole_of = Some(sample.to_string());
    }

    /// Saves what a check took into the hold `key`: the clip print on the record, and the whole
    /// heard print on `user`'s holder, with the sample it was printed from, only while that is the
    /// sample of the record the holder carries. A whole print of another sample, or a holder with
    /// no record, leaves the holder with no whole print; prints with no whole print leave the
    /// holder's as it is.
    pub fn save_to(&self, holds: &SoulseekHoldStore, key: &str, user: &str) {
        holds.update(key, |record| {
            if self.clip.is_some() {
                record.clip_print = self.clip.clone();
            }
            if self.whole_heard.is_some()
                && let Some(holder) = record
                    .holders
                    .iter_mut()
                    .find(|holder| holder.user.trim().eq_ignore_ascii_case(user.trim()))
            {
                let own = holder
                    .heard
                    .as_ref()
                    .map(record_sample)
                    .filter(|sample| self.whole_for(sample).is_some());
                holder.whole_heard_print = own.as_ref().and(self.whole_heard.clone());
                holder.whole_heard_of = own;
            }
        });
    }
}

/// Apple's clip host, for a song Apple's catalog answers where Deezer does not serve the server.
pub const APPLE_CLIP_HOST: &str = "audio-ssl.itunes.apple.com";

/// Whether a clip's URL may be fetched: https, from a host under Deezer's CDN, `dzcdn.net`, or
/// from Apple's clip host exactly.
pub fn clip_url_allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some_and(|host| {
            let host = host.to_ascii_lowercase();
            host.ends_with(".dzcdn.net") || host == APPLE_CLIP_HOST
        })
}

/// Whether a track carries a clip: Deezer leaves it empty where it does not serve the server.
fn has_clip(track: &DeezerTrack) -> bool {
    track
        .clip_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty())
}

/// Which hosts a clip may come from.
pub type ClipHosts = Arc<dyn Fn(&Url) -> bool + Send + Sync>;

/// What fetching a clip came to.
enum Fetched {
    Clip(ScratchFile),
    /// The CDN or the network did not answer.
    Busy,
    /// No usable clip: a refused URL, a refusal, an empty or oversized answer.
    Unusable,
}

/// The catalog clip runner.
pub struct CatalogClip {
    deezer: Arc<DeezerMetadataService>,
    samples: Arc<HeardSamples>,
    youtube: Arc<YouTubeResolver>,
    /// Asked which artist a heard video's channel is; without it, a channel must name the artist.
    music_brainz: Option<Arc<MusicBrainzClient>>,
    http: reqwest::Client,
    hosts: Mutex<ClipHosts>,
}

impl CatalogClip {
    pub fn new(
        deezer: Arc<DeezerMetadataService>,
        samples: Arc<HeardSamples>,
        youtube: Arc<YouTubeResolver>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(CLIP_TIMEOUT)
            .build()
            .unwrap_or_default();
        CatalogClip {
            deezer,
            samples,
            youtube,
            music_brainz: None,
            http,
            hosts: Mutex::new(Arc::new(clip_url_allowed)),
        }
    }

    /// The runner asking `music_brainz` which artist a heard video's channel is.
    pub fn with_music_brainz(mut self, music_brainz: Option<Arc<MusicBrainzClient>>) -> Self {
        self.music_brainz = music_brainz;
        self
    }

    /// Takes clips from the hosts `hosts` allows from now on, in place of Deezer's CDN.
    pub fn use_clip_hosts(&self, hosts: ClipHosts) {
        *self.hosts.lock() = hosts;
    }

    /// [`Self::read_with`]'s reading, asking what any check may ask, with no AcoustID answer.
    #[cfg(test)]
    pub(crate) async fn read(
        &self,
        routing: &SoulseekRouting,
        r: &HeardRecording,
        heard: &HeardRecord,
        prints: &mut ClipPrints,
        lengths: ClipLengths,
    ) -> ClipReading {
        self.read_with(routing, r, heard, prints, lengths, ClipAsk::default(), None)
            .await
            .reading
    }

    /// What the catalog's clip says of what `heard` played of the song `routing` is, whose R is
    /// `r` (R's MusicBrainz artist names count as the artist's). `prints` holds what an earlier
    /// check took and gets what this one takes. `lengths` names the heard audio's own length (how
    /// much of it a print must cover) and the gate's expectation (what a catalog track must run to
    /// be this song); neither is the routing's mint length. `ask` says whether MusicBrainz may be
    /// asked which artist the heard video's channel is, and `acoust_id` is AcoustID's own answer
    /// for the heard print: with the video, they say whether the check is final.
    #[allow(clippy::too_many_arguments)] // the song, its R, what played, its prints and the asks
    pub async fn read_with(
        &self,
        routing: &SoulseekRouting,
        r: &HeardRecording,
        heard: &HeardRecord,
        prints: &mut ClipPrints,
        lengths: ClipLengths,
        ask: ClipAsk,
        acoust_id: Option<&AcoustIdOutcome>,
    ) -> ClipRead {
        let video = self.video_of(heard);
        let Settled {
            reading,
            question,
            settled,
            shim_channels,
        } = self.settled(routing, r, heard, prints, lengths, ask).await;
        ClipRead {
            reading,
            question,
            final_check: settled && video.is_some() && acoust_id_final(acoust_id),
            video,
            shim_channels: shim_channels.unwrap_or_else(|| self.youtube.answers_channels()),
        }
    }

    /// The YouTube video `heard` plays: its own, or the one a copy fetched ahead was made from.
    fn video_of(&self, heard: &HeardRecord) -> Option<String> {
        match &heard.source {
            HeardSource::Video { id, .. } => Some(id.clone()),
            copy @ HeardSource::Copy { .. } => self.samples.copy_video(copy),
            HeardSource::Library { .. } | HeardSource::Acquired { .. } => None,
        }
    }

    /// The reading of [`Self::read_with`], and whether the same audio read again gives it again.
    async fn settled(
        &self,
        routing: &SoulseekRouting,
        r: &HeardRecording,
        heard: &HeardRecord,
        prints: &mut ClipPrints,
        lengths: ClipLengths,
        ask: ClipAsk,
    ) -> Settled {
        let song_seconds = lengths.heard.filter(|s| *s > 0);
        if prints.clip.is_none() {
            let track = match self.track(routing, r, lengths.expected).await {
                Ok(Some(track)) => track,
                Ok(None) => return Settled::last(ClipReading::NoClip),
                Err(busy) => return Settled::open(busy),
            };
            let Some(url) = track.clip_url.as_deref().filter(|url| !url.trim().is_empty()) else {
                return Settled::last(ClipReading::NoClip);
            };
            let file = match self.fetch(url).await {
                Fetched::Clip(file) => file,
                Fetched::Busy => return Settled::open(ClipReading::Busy(WaitingFor::Deezer)),
                // A refusal or a bad answer of the CDN may not be its next.
                Fetched::Unusable => return Settled::open(ClipReading::NoClip),
            };
            let printed = self
                .samples
                .raw_print(file.path(), CLIP_SECONDS, FpcalcClass::Heart)
                .await;
            // The clip's audio goes as soon as it is printed.
            drop(file);
            // fpcalc failing here says nothing of the clip: the heart holds, and the check runs
            // again on Octo's next start or the next play or heart of the song.
            let Some(items) = printed else {
                return Settled::open(ClipReading::Unprinted);
            };
            prints.clip = Some(items);
        }
        let clip = prints.clip.clone().unwrap_or_default();
        if !usable(&clip) {
            return Settled::last(ClipReading::NoClip);
        }
        // The heard audio's own length only: the clip's length is the catalog's.
        let (heard_items, whole) = match self.heard_print(heard, song_seconds, prints).await {
            Ok(found) => found,
            Err(reading) => return Settled::open(reading),
        };
        let check = clip_check::check(&clip, &heard_items);
        match check.reading {
            clip_check::ClipReading::ThisSong => self.channel_guard(routing, r, heard, lengths, ask).await,
            // A print that stops short of the song never says another song: the clip may lie
            // past it.
            clip_check::ClipReading::OtherSongOrTake if whole => {
                Settled::last(ClipReading::AnotherSongOrTake)
            }
            clip_check::ClipReading::OtherSongOrTake => Settled::open(ClipReading::Unclear),
            clip_check::ClipReading::Unclear if whole => Settled::last(ClipReading::Unclear),
            clip_check::ClipReading::Unclear => Settled::open(ClipReading::Unclear),
        }
    }

    /// The clip of the catalog track that carries `isrc`, the routing's own code: Deezer's track
    /// for the code when it carries that very code, else the routing's own album track at its own
    /// disc and position when it carries it, each only when its length and the expectation are both
    /// known and fit (the gate's expectation in `lengths`, else R's catalog length). Never a track
    /// found by its title, by its names, or on an album someone listened from. Printed once into
    /// `prints.isrc_clip` for that code, which [`Self::read`] never reads, and never into the
    /// song's own clip print. Ok(None) when no such track carries a usable clip; Err(Busy) when
    /// Deezer or its CDN did not answer; Err(Unprinted) when `fpcalc` could not print the clip.
    pub async fn isrc_clip(
        &self,
        routing: &SoulseekRouting,
        r: &HeardRecording,
        isrc: &str,
        lengths: ClipLengths,
        prints: &mut ClipPrints,
    ) -> Result<Option<Vec<u32>>, ClipReading> {
        let Some(code) = SongIdentity::normalize_isrc(isrc) else {
            return Ok(None);
        };
        if let Some((kept, items)) = &prints.isrc_clip
            && *kept == code
        {
            return Ok(usable(items).then(|| items.clone()));
        }
        let expected = lengths
            .expected
            .filter(|seconds| *seconds > 0)
            .or_else(|| r.catalog_seconds.and_then(|seconds| i32::try_from(seconds).ok()));
        let Some(track) = self.isrc_track(routing, &code, expected).await? else {
            return Ok(None);
        };
        let Some(url) = track.clip_url.as_deref().filter(|url| !url.trim().is_empty()) else {
            return Ok(None);
        };
        let file = match self.fetch(url).await {
            Fetched::Clip(file) => file,
            Fetched::Busy => return Err(ClipReading::Busy(WaitingFor::Deezer)),
            Fetched::Unusable => return Ok(None),
        };
        let printed = self
            .samples
            .raw_print(file.path(), CLIP_SECONDS, FpcalcClass::Heart)
            .await;
        // The clip's audio goes as soon as it is printed.
        drop(file);
        let Some(items) = printed else {
            return Err(ClipReading::Unprinted);
        };
        prints.isrc_clip = Some((code, items.clone()));
        Ok(usable(&items).then_some(items))
    }

    /// The heard items a clip slides over, and whether they cover the whole song, as
    /// [`Self::read`] takes them: the whole print `prints` keeps for this very sample, else the
    /// stored sample when it covers the song, else one print of the whole song from the heard
    /// audio itself, kept in `prints` with its sample.
    pub(crate) async fn whole_heard(
        &self,
        heard: &HeardRecord,
        song_seconds: Option<i32>,
        prints: &mut ClipPrints,
    ) -> Result<(Vec<u32>, bool), ClipReading> {
        self.heard_print(heard, song_seconds, prints).await
    }

    /// The catalog track [`Self::isrc_clip`] takes for the normalized `code`, with a clip: Deezer's
    /// track for the code, else the routing's own album track at its own place. Ok(None) when
    /// neither carries the code at a length that fits `expected`, or carries a clip.
    async fn isrc_track(
        &self,
        routing: &SoulseekRouting,
        code: &str,
        expected: Option<i32>,
    ) -> Result<Option<DeezerTrack>, ClipReading> {
        let busy = Err(ClipReading::Busy(WaitingFor::Deezer));
        let fits_code =
            |track: &DeezerTrack| carries_code(track, code) && fits_known(track, expected) && has_clip(track);
        match self.deezer.clip_track_by_isrc(code).await {
            DeezerAsked::Busy => return busy,
            DeezerAsked::Answer(track) if fits_code(&track) => return Ok(Some(track)),
            DeezerAsked::Answer(_) | DeezerAsked::NoData => {}
        }
        let Some((album, disc, position)) = own_album_place(routing) else {
            return Ok(None);
        };
        let tracks = match self.deezer.album_rows(&album, false).await {
            DeezerAsked::Busy => return busy,
            DeezerAsked::NoData => return Ok(None),
            DeezerAsked::Answer((_, tracks)) => tracks,
        };
        let Some(listed) = tracks
            .iter()
            .find(|t| t.disc.unwrap_or(1) == disc && t.position == Some(position))
        else {
            return Ok(None);
        };
        match self.deezer.clip_track(&listed.id).await {
            DeezerAsked::Busy => busy,
            DeezerAsked::Answer(track) if fits_code(&track) => Ok(Some(track)),
            _ => Ok(None),
        }
    }

    /// The Deezer track of this song: its album at its disc and track, then its ISRC, then the
    /// track search, the first that is this song ([`is_this_song`], by every name the song goes
    /// by, and the ISRC's track by its code, its length fitting `expected`, the gate's
    /// expectation, when both are known) and carries a clip (Deezer's own track has none where
    /// Deezer does not serve the server; the search is then answered from Apple, with Apple's
    /// clip). Ok(None) when none is; Err when Deezer did not answer.
    async fn track(
        &self,
        routing: &SoulseekRouting,
        r: &HeardRecording,
        expected: Option<i32>,
    ) -> Result<Option<DeezerTrack>, ClipReading> {
        let busy = Err(ClipReading::Busy(WaitingFor::Deezer));
        if let Some((album, disc, position)) = album_place(routing) {
            match self.deezer.album_rows(&album, false).await {
                DeezerAsked::Busy => return busy,
                DeezerAsked::NoData => {}
                DeezerAsked::Answer((_, tracks)) => {
                    let at = tracks
                        .iter()
                        .find(|t| t.disc.unwrap_or(1) == disc && t.position == Some(position));
                    if let Some(listed) = at {
                        match self.deezer.clip_track(&listed.id).await {
                            DeezerAsked::Busy => return busy,
                            DeezerAsked::Answer(track)
                                if is_this_song(&track, routing, r, None, expected) && has_clip(&track) =>
                            {
                                return Ok(Some(track));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if let Some(isrc) = routing.isrc.as_deref().filter(|isrc| !isrc.trim().is_empty()) {
            match self.deezer.clip_track_by_isrc(isrc).await {
                DeezerAsked::Busy => return busy,
                DeezerAsked::Answer(track)
                    if is_this_song(&track, routing, r, Some(isrc), expected) && has_clip(&track) =>
                {
                    return Ok(Some(track));
                }
                DeezerAsked::Answer(track) if is_this_song(&track, routing, r, Some(isrc), expected) => {
                    debug!("Deezer's track for {isrc} carries no clip here; the title search is asked")
                }
                DeezerAsked::Answer(track) => debug!(
                    "Deezer's track for {isrc} is '{} - {}', not this song; the title search is asked",
                    track.artist, track.title
                ),
                DeezerAsked::NoData => {}
            }
        }
        let (artist, title) = (
            routing.artist.clone().unwrap_or_default(),
            routing.title.clone().unwrap_or_default(),
        );
        match self.deezer.clip_track_search(&artist, &title).await {
            DeezerAsked::Busy => busy,
            DeezerAsked::Answer(track) if is_this_song(&track, routing, r, None, expected) => Ok(Some(track)),
            _ => Ok(None),
        }
    }

    /// Fetches a clip into a scratch file: https from the allowed hosts only, every redirect
    /// checked by hand (at most [`MAX_REDIRECTS`]), at most [`MAX_CLIP_BYTES`].
    async fn fetch(&self, url: &str) -> Fetched {
        let hosts = self.hosts.lock().clone();
        let Ok(mut url) = Url::parse(url) else {
            return Fetched::Unusable;
        };
        for _ in 0..=MAX_REDIRECTS {
            if !hosts(&url) {
                info!(
                    "A clip from {} is not taken: only https from the music catalogs' clip hosts is",
                    url.host_str().unwrap_or("")
                );
                return Fetched::Unusable;
            }
            let response = match self.http.get(url.clone()).send().await {
                Ok(response) => response,
                Err(_) => return Fetched::Busy,
            };
            let status = response.status();
            if status.is_redirection() {
                let next = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|location| url.join(location).ok());
                match next {
                    Some(next) => {
                        url = next;
                        continue;
                    }
                    None => return Fetched::Unusable,
                }
            }
            if status.as_u16() == 429 || status.is_server_error() {
                return Fetched::Busy;
            }
            if !status.is_success() {
                return Fetched::Unusable;
            }
            if response
                .content_length()
                .is_some_and(|length| length > MAX_CLIP_BYTES)
            {
                return Fetched::Unusable;
            }
            let Some(file) = self.samples.scratch(FpcalcClass::Heart, "mp3") else {
                return Fetched::Busy;
            };
            return match save(response, &file).await {
                Saved::Done => Fetched::Clip(file),
                Saved::TooBig | Saved::Empty => Fetched::Unusable,
                Saved::Failed => Fetched::Busy,
            };
        }
        Fetched::Unusable
    }

    /// The heard items to slide the clip over, and whether they cover the whole song: the whole
    /// print `prints` keeps for this very sample, else the stored sample when it covers the song,
    /// else a print of the whole song from the heard audio itself, kept in `prints` with its
    /// sample.
    async fn heard_print(
        &self,
        heard: &HeardRecord,
        song_seconds: Option<i32>,
        prints: &mut ClipPrints,
    ) -> Result<(Vec<u32>, bool), ClipReading> {
        let sample = record_sample(heard);
        if let Some(whole) = prints.whole_for(&sample) {
            return Ok((whole.to_vec(), true));
        }
        let stored = heard
            .sample_id
            .as_deref()
            .and_then(|id| self.samples.prints(id))
            .or_else(|| self.samples.prints(&sample_id_of(&heard.source)));
        if let Some(stored) = &stored {
            let covers = stored.reaches_end
                || song_seconds
                    .is_some_and(|song| stored.covered_seconds() + COVER_SLACK_SECONDS >= f64::from(song));
            if covers {
                return Ok((stored.raw.clone(), true));
            }
        }
        match self.samples.whole_song_print(heard).await {
            WholePrint::Ready(items, _) => {
                prints.keep_whole(&sample, items.clone());
                Ok((items, true))
            }
            WholePrint::Busy => Err(ClipReading::Busy(WaitingFor::Shim)),
            // fpcalc could not print the heard audio: the check runs again later, as for a clip.
            WholePrint::NotPrinted => Err(ClipReading::Unprinted),
            // The heard audio is gone: what is stored is all there is, and it cannot say
            // another song.
            WholePrint::Gone => match stored {
                Some(stored) => Ok((stored.raw, false)),
                None => Err(ClipReading::Unclear),
            },
        }
    }

    /// "This song" holds only when the heard video's channel is the song's artist's: a cover or
    /// karaoke upload can sound like the song. The channel is the artist's when its name, without
    /// " - Topic", names the artist (by every name [`clip_check::artist_names`] gives for the
    /// routing's artist and R), else when MusicBrainz relates one of its links (`ask` letting it
    /// be asked) to one of R's artists, or to an artist (at most [`MOST_LINKED_ARTISTS`]) with a
    /// recording of the song ([`MusicBrainzClient::artist_song`]: its title, within 3 s of the
    /// gate's expectation, R's codes not ruling it out). A library or acquired file has no channel
    /// to read and needs none. A copy fetched ahead is read by the channel of the YouTube video it
    /// was made from; one from any other source (a peer's upload can be a cover too) is unclear. A
    /// shim that does not answer, or one too old to answer fresh, holds for the shim; a busy
    /// MusicBrainz holds for MusicBrainz with its question; a video gone or refused is unclear.
    async fn channel_guard(
        &self,
        routing: &SoulseekRouting,
        r: &HeardRecording,
        heard: &HeardRecord,
        lengths: ClipLengths,
        ask: ClipAsk,
    ) -> Settled {
        let id = match &heard.source {
            HeardSource::Video { id, .. } => id.clone(),
            HeardSource::Library { .. } | HeardSource::Acquired { .. } => {
                return Settled::open(ClipReading::ThisSong);
            }
            copy @ HeardSource::Copy { .. } => match self.samples.copy_video(copy) {
                Some(id) => id,
                None => return Settled::open(ClipReading::Unclear),
            },
        };
        let artist = routing.artist.clone().unwrap_or_default();
        let names = clip_check::artist_names(&artist, &r.artist_names);
        let facts = match self.youtube.facts_fresh(&id).await {
            Lookup::Found(facts) => facts,
            Lookup::Failed(Failure::Busy | Failure::Unreachable | Failure::Other) => {
                return Settled::open(ClipReading::Busy(WaitingFor::Shim));
            }
            Lookup::Failed(Failure::Gone | Failure::Refused) | Lookup::None => {
                return Settled::open(ClipReading::Unclear);
            }
        };
        let Some(channel) = facts.channel else {
            return Settled::open(ClipReading::Unclear);
        };
        if clip_check::channel_names_artist(&channel, &names) {
            return Settled::open(ClipReading::ThisSong);
        }
        let music_brainz = self
            .music_brainz
            .as_ref()
            .filter(|_| ask.music_brainz && !facts.channel_links.is_empty());
        let Some(music_brainz) = music_brainz else {
            info!("The heard video's channel '{channel}' does not name {artist}: unclear");
            // A shim too old to name the channel's links answers the same next time; the note
            // goes by the same answer.
            let shim_channels = self.youtube.answers_channels();
            return Settled {
                settled: !shim_channels,
                shim_channels: Some(shim_channels),
                ..Settled::open(ClipReading::Unclear)
            };
        };
        let linked = match music_brainz
            .channel_artists(&facts.channel_links, Lane::Heart)
            .await
        {
            Linked::Answered(linked) => linked,
            Linked::Busy(question) => {
                return Settled {
                    question: Some(question),
                    ..Settled::open(ClipReading::Busy(WaitingFor::MusicBrainz))
                };
            }
            Linked::Unanswered => return Settled::open(ClipReading::Unclear),
        };
        if linked.is_empty() {
            info!(
                "The heard video's channel '{channel}' does not name {artist}, and MusicBrainz links it to nobody: unclear"
            );
            return Settled::last(ClipReading::Unclear);
        }
        if linked
            .iter()
            .any(|linked| r.artist_ids.iter().any(|id| id.eq_ignore_ascii_case(linked)))
        {
            info!("MusicBrainz links the heard video's channel '{channel}' to the song's artist");
            return Settled::open(ClipReading::ThisSong);
        }
        if linked.len() > MOST_LINKED_ARTISTS {
            info!(
                "MusicBrainz links the heard video's channel '{channel}' to {} artists: unclear",
                linked.len()
            );
            return Settled::last(ClipReading::Unclear);
        }
        let Some(seconds) = lengths.expected.filter(|seconds| *seconds > 0) else {
            return Settled::last(ClipReading::Unclear);
        };
        let title = routing
            .title
            .clone()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| r.title.clone());
        let mut unanswered = false;
        for linked in &linked {
            match music_brainz
                .artist_song(linked, &title, seconds, &r.isrcs, Lane::Heart)
                .await
            {
                Linked::Answered(true) => {
                    info!(
                        "MusicBrainz links the heard video's channel '{channel}' to the artist {linked}, who has this song"
                    );
                    return Settled::open(ClipReading::ThisSong);
                }
                Linked::Answered(false) => {}
                Linked::Busy(question) => {
                    return Settled {
                        question: Some(question),
                        ..Settled::open(ClipReading::Busy(WaitingFor::MusicBrainz))
                    };
                }
                Linked::Unanswered => unanswered = true,
            }
        }
        info!("The heard video's channel '{channel}' is linked to no artist with this song: unclear");
        Settled {
            settled: !unanswered,
            ..Settled::open(ClipReading::Unclear)
        }
    }
}

/// The album, disc and position the song was listed or played from: the most recently played
/// context, else the most recently listed, else the routing's own album.
fn album_place(routing: &SoulseekRouting) -> Option<(String, u32, u32)> {
    let context = routing
        .contexts
        .iter()
        .filter(|c| c.played_at.is_some())
        .max_by_key(|c| c.played_at)
        .or_else(|| routing.contexts.iter().max_by_key(|c| c.listed_at));
    let (album, disc, track) = match context {
        Some(c) => (Some(c.catalog_album_id.clone()), c.disc, c.track),
        None => (
            routing.external_album_id.clone(),
            routing.disc_number,
            routing.track,
        ),
    };
    let album = album.filter(|a| !a.trim().is_empty())?;
    let position = u32::try_from(track?).ok().filter(|p| *p > 0)?;
    let disc = disc
        .and_then(|d| u32::try_from(d).ok())
        .filter(|d| *d > 0)
        .unwrap_or(1);
    Some((album, disc, position))
}

/// The sample a heard record's prints are stored under: its own, else its source's.
pub fn record_sample(record: &HeardRecord) -> String {
    record
        .sample_id
        .clone()
        .unwrap_or_else(|| sample_id_of(&record.source))
}

/// A holder's whole heard print with its sample, only while the sample stored beside it is the
/// sample of the record the holder carries: a print stored with no sample, or with another, is
/// never read.
pub fn holder_whole(holder: &Holder) -> Option<(Vec<u32>, String)> {
    let sample = record_sample(holder.heard.as_ref()?);
    let print = holder.whole_heard_print.clone()?;
    (holder.whole_heard_of.as_deref() == Some(sample.as_str())).then_some((print, sample))
}

/// The routing's own album, disc and position: never an album someone listened from.
fn own_album_place(routing: &SoulseekRouting) -> Option<(String, u32, u32)> {
    let album = routing
        .external_album_id
        .clone()
        .filter(|album| !album.trim().is_empty())?;
    let position = routing
        .track
        .and_then(|track| u32::try_from(track).ok())
        .filter(|position| *position > 0)?;
    let disc = routing
        .disc_number
        .and_then(|disc| u32::try_from(disc).ok())
        .filter(|disc| *disc > 0)
        .unwrap_or(1);
    Some((album, disc, position))
}

/// Whether a Deezer track carries the normalized ISRC `code` as its own.
fn carries_code(track: &DeezerTrack, code: &str) -> bool {
    track
        .isrc
        .as_deref()
        .and_then(SongIdentity::normalize_isrc)
        .is_some_and(|own| own == code)
}

/// Whether a Deezer track's length and `expected` are both known and fit.
fn fits_known(track: &DeezerTrack, expected: Option<i32>) -> bool {
    matches!(
        (
            track.duration_seconds.filter(|seconds| *seconds > 0),
            expected.filter(|seconds| *seconds > 0),
        ),
        (Some(a), Some(b)) if length_fits(f64::from(a), f64::from(b))
    )
}

/// The lengths a clip check reads: the heard audio's own, and the gate's expectation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClipLengths {
    pub heard: Option<i32>,
    pub expected: Option<i32>,
}

/// Whether a Deezer track is this song. The track Deezer gives for the routing's ISRC `by_code`,
/// carrying that very code, is this song when its length and `expected` (the gate's expectation)
/// are both known and fit, whatever its names: a catalog may write the song in another script
/// than the request. Any other track is this song by the same core title, an artist by one of
/// the song's names ([`clip_check::artist_names`]: the routing's artist, its split names and R's
/// MusicBrainz names), and a length that fits `expected` when both are known.
pub fn is_this_song(
    track: &DeezerTrack,
    routing: &SoulseekRouting,
    r: &HeardRecording,
    by_code: Option<&str>,
    expected: Option<i32>,
) -> bool {
    let fits = match (
        track.duration_seconds.filter(|s| *s > 0),
        expected.filter(|s| *s > 0),
    ) {
        (Some(a), Some(b)) => Some(length_fits(f64::from(a), f64::from(b))),
        _ => None,
    };
    let carries_code = by_code
        .and_then(SongIdentity::normalize_isrc)
        .is_some_and(|code| {
            track
                .isrc
                .as_deref()
                .and_then(SongIdentity::normalize_isrc)
                .is_some_and(|own| own == code)
        });
    if carries_code && fits == Some(true) {
        return true;
    }
    let title = routing.title.as_deref().unwrap_or("");
    let core = core_title(title);
    if core.is_empty() || core_title(&track.title) != core {
        return false;
    }
    let names = clip_check::artist_names(routing.artist.as_deref().unwrap_or(""), &r.artist_names);
    if !names
        .iter()
        .any(|name| SongIdentity::same_artist_name(&track.artist, name))
    {
        return false;
    }
    fits.unwrap_or(true)
}

/// Whether a clip's print can be judged: long enough, and changing enough, once its edges go.
fn usable(clip: &[u32]) -> bool {
    let kept = clip
        .get(EDGE_ITEMS..clip.len().saturating_sub(EDGE_ITEMS))
        .unwrap_or(&[]);
    if kept.len() < MIN_ITEMS {
        return false;
    }
    let changed = kept.windows(2).filter(|pair| pair[0] != pair[1]).count();
    changed as f64 >= MIN_CHANGING_SHARE * (kept.len() - 1) as f64
}

enum Saved {
    Done,
    TooBig,
    Empty,
    Failed,
}

/// Writes a clip's body into its scratch file, giving up past [`MAX_CLIP_BYTES`].
async fn save(response: reqwest::Response, file: &ScratchFile) -> Saved {
    use futures::StreamExt;
    let Ok(mut out) = tokio::fs::File::create(file.path()).await else {
        return Saved::Failed;
    };
    let mut body = response.bytes_stream();
    let mut written = 0u64;
    while let Some(chunk) = body.next().await {
        let Ok(chunk) = chunk else {
            return Saved::Failed;
        };
        written += chunk.len() as u64;
        if written > MAX_CLIP_BYTES {
            return Saved::TooBig;
        }
        if !file.reserve(chunk.len() as u64) || out.write_all(&chunk).await.is_err() {
            return Saved::Failed;
        }
    }
    if out.flush().await.is_err() {
        return Saved::Failed;
    }
    if written == 0 { Saved::Empty } else { Saved::Done }
}

#[cfg(test)]
#[path = "catalog_clip_tests.rs"]
mod tests;
