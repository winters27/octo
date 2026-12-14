//! Looks up what a song, its album and its artists are called in their own language
//! (`octo_core::common::own_names` says which answers count).
//!
//! Who the artist is comes first, and only ever from an id: the recording the sound or the ISRC
//! names, the one recording of that very title and length whose artist goes by the catalog's
//! name, or the artist the catalog's own page belongs to. Two artists share a name often enough
//! ("Mayday") that a name alone says nothing. Then the names: the catalog's page for the very same
//! track and album as it reads at the artist's home, else the music database's.

use std::sync::Arc;
use std::time::Duration;

use octo_core::common::own_names::{
    Home, KnownArtist, RecordingNames, in_another_script, own_album, own_title,
};
use octo_core::common::{SingleFlight, SongIdentity, dotnet};
use octo_core::fingerprint::heart_gate::MusicBrainzFact;
use octo_core::fingerprint::heart_release::{self, CodeRecording};
use octo_core::fingerprint::music_brainz_client as pure;
use serde_json::Value;
use tracing::debug;

use super::deezer_metadata_service::{DeezerAsked, DeezerMetadataService};
use crate::services::fingerprint::MusicBrainzClient;
use crate::services::fingerprint::music_brainz_client::{IsrcLookup, Lane};
use crate::services::framework::MemoryCache;

/// A song as the catalog names it, and what tells it from every other.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamesAsk {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub isrc: Option<String>,
    pub seconds: Option<i32>,
    /// The recording the song's sound was found to be.
    pub recording_id: Option<String>,
    /// The catalog's albums of that name the song was listed on.
    pub album_ids: Vec<String>,
}

/// What a song, its album and its artists are called in their own language. A name that is not
/// known, or is no other than the catalog's, is none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OwnNames {
    pub title: Option<String>,
    pub album: Option<String>,
    /// Who the song is by, as the music database knows them.
    pub artists: Vec<KnownArtist>,
}

/// How a lookup ended.
#[derive(Debug, Clone, PartialEq)]
pub enum LookedUp {
    /// Everyone asked answered: these are the names, if any.
    Answered(OwnNames),
    /// Someone asked did not answer, and a name may be missing for it.
    NoAnswer,
}

/// The names of songs in their own language, asked of the catalog and the music database.
pub struct OwnNamesLookup {
    deezer: Arc<DeezerMetadataService>,
    music_brainz: Arc<MusicBrainzClient>,
    recordings: MemoryCache<Option<Arc<RecordingNames>>>,
    artists: MemoryCache<Option<KnownArtist>>,
    answers: MemoryCache<OwnNames>,
    asking: SingleFlight<String, LookedUp>,
    longest: Duration,
}

/// Whether everyone asked so far answered.
#[derive(Default)]
struct Heard {
    silence: bool,
}

impl Heard {
    fn music_brainz(&mut self, fact: MusicBrainzFact<Value>) -> Option<Value> {
        match fact {
            MusicBrainzFact::Known(doc) => Some(doc),
            MusicBrainzFact::NotKnown => None,
            MusicBrainzFact::Busy | MusicBrainzFact::GaveUp => {
                self.silence = true;
                None
            }
        }
    }

    fn catalog(&mut self, asked: DeezerAsked<Value>) -> Option<Value> {
        match asked {
            DeezerAsked::Answer(doc) => Some(doc),
            DeezerAsked::NoData => None,
            DeezerAsked::Busy => {
                self.silence = true;
                None
            }
        }
    }
}

/// A track's page in the catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TrackPage {
    id: String,
    title: String,
    artist_id: String,
    album_id: String,
    album: String,
}

impl TrackPage {
    fn read(doc: &Value) -> Option<TrackPage> {
        Some(TrackPage {
            id: id_of(doc)?,
            title: words(doc, "title")?,
            artist_id: doc.get("artist").and_then(id_of).unwrap_or_default(),
            album_id: doc.get("album").and_then(id_of).unwrap_or_default(),
            album: doc
                .get("album")
                .and_then(|album| words(album, "title"))
                .unwrap_or_default(),
        })
    }
}

impl OwnNamesLookup {
    const KEPT_FOR: Duration = Duration::from_secs(24 * 60 * 60);
    const KEPT: u64 = 1000;
    /// The longest one lookup may take, every question it asks included.
    const LONGEST: Duration = Duration::from_secs(45);
    /// The most artists of one title and length whose names are read.
    const NAMESAKES: usize = 3;
    /// How far two lengths of one recording may be apart, in seconds.
    const SAME_LENGTH: i32 = 3;

    pub fn new(deezer: Arc<DeezerMetadataService>, music_brainz: Arc<MusicBrainzClient>) -> Arc<Self> {
        Arc::new(OwnNamesLookup {
            deezer,
            music_brainz,
            recordings: MemoryCache::new(Self::KEPT),
            artists: MemoryCache::new(Self::KEPT),
            answers: MemoryCache::new(Self::KEPT),
            asking: SingleFlight::new(),
            longest: Self::LONGEST,
        })
    }

    /// The song's names in their own language. Callers asking the same song share one lookup,
    /// which goes on when one of them stops waiting; only a whole answer is kept.
    pub async fn look_up(self: &Arc<Self>, ask: NamesAsk) -> LookedUp {
        let key = cache_key(&ask);
        if let Some(kept) = self.answers.get(&key) {
            return LookedUp::Answered(kept);
        }
        let this = Arc::clone(self);
        let asked = key.clone();
        self.asking
            .run(
                key,
                move |_| async move {
                    let found = match tokio::time::timeout(this.longest, this.find(&ask)).await {
                        Ok(found) => found,
                        Err(_) => LookedUp::NoAnswer,
                    };
                    if let LookedUp::Answered(names) = &found {
                        this.answers.set(asked, names.clone(), 1, Self::KEPT_FOR);
                    }
                    Ok(found)
                },
                self.longest,
            )
            .await
            .unwrap_or_else(|e| {
                debug!("a lookup of a song's own names failed: {e}");
                LookedUp::NoAnswer
            })
    }

    async fn find(&self, ask: &NamesAsk) -> LookedUp {
        let mut heard = Heard::default();
        let recording = self.recording_of(ask, &mut heard).await;
        let track = match ask.isrc.as_deref().and_then(SongIdentity::normalize_isrc) {
            Some(code) => heard
                .catalog(self.deezer.page_in(&format!("track/isrc:{code}"), "en").await)
                .as_ref()
                .and_then(TrackPage::read),
            None => None,
        };
        let artists = match (&recording, &track) {
            (Some(recording), _) => recording.artists.clone(),
            (None, Some(track)) => self
                .artist_of_page(&track.artist_id, &mut heard)
                .await
                .filter(|artist| credits(&ask.artist, artist))
                .into_iter()
                .collect(),
            (None, None) => Vec::new(),
        };
        let mut names = OwnNames {
            artists,
            ..Default::default()
        };
        let home = names
            .artists
            .iter()
            .find(|artist| credits(&ask.artist, artist))
            .and_then(KnownArtist::home);
        if let Some(home) = &home {
            self.read_at_home(ask, track.as_ref(), home, &mut names, &mut heard)
                .await;
            if let Some(recording) = &recording {
                names.title = names
                    .title
                    .or_else(|| own_title(&ask.title, &recording.title, home));
                names.album = names
                    .album
                    .or_else(|| recording.own_album(&ask.album, home))
                    .or_else(|| recording.own_single(&ask.album, &ask.title, names.title.as_deref()?));
            }
        }
        if heard.silence {
            return LookedUp::NoAnswer;
        }
        LookedUp::Answered(names)
    }

    /// The catalog's pages of this very track and album as they read at the artist's home.
    async fn read_at_home(
        &self,
        ask: &NamesAsk,
        track: Option<&TrackPage>,
        home: &Home,
        names: &mut OwnNames,
        heard: &mut Heard,
    ) {
        let Some(language) = home.language else {
            return;
        };
        let wants_title = !in_another_script(&ask.title);
        let wants_album = !in_another_script(&ask.album) && !dotnet::is_blank(&ask.album);
        let on_this_album =
            |album: &str| wants_album && SongIdentity::key(album) == SongIdentity::key(&ask.album);
        if let Some(track) = track
            && (wants_title || on_this_album(&track.album))
            && let Some(theirs) = heard
                .catalog(
                    self.deezer
                        .page_in(&format!("track/{}", track.id), language)
                        .await,
                )
                .as_ref()
                .and_then(TrackPage::read)
                .filter(|theirs| theirs.id == track.id)
        {
            names.title = own_title(&ask.title, &theirs.title, home);
            if on_this_album(&track.album) && theirs.album_id == track.album_id {
                names.album = own_album(&ask.album, &theirs.album, home);
                return;
            }
        }
        if !wants_album {
            return;
        }
        let Some(id) = ask.album_ids.first() else {
            return;
        };
        let page = format!("album/{}", dotnet::escape_data_string(id));
        let listed = heard
            .catalog(self.deezer.page_in(&page, "en").await)
            .and_then(|doc| words(&doc, "title"));
        if listed.is_some_and(|title| on_this_album(&title)) {
            names.album = heard
                .catalog(self.deezer.page_in(&page, language).await)
                .and_then(|doc| words(&doc, "title"))
                .and_then(|title| own_album(&ask.album, &title, home));
        }
    }

    /// The music database's recording of the song, when its artist goes by the catalog's name.
    async fn recording_of(&self, ask: &NamesAsk, heard: &mut Heard) -> Option<Arc<RecordingNames>> {
        if let Some(id) = &ask.recording_id
            && let Some(found) = self.recording_names(id, heard).await
            && found.artists.iter().any(|artist| credits(&ask.artist, artist))
        {
            return Some(found);
        }
        if let Some(code) = &ask.isrc {
            let recordings = match self.music_brainz.isrc_recordings_for_heart(code).await {
                Ok(IsrcLookup::Found(doc)) => heart_release::read_code_recordings(&doc),
                Ok(IsrcLookup::NotKnown | IsrcLookup::Refused) => Vec::new(),
                Ok(IsrcLookup::Unanswered | IsrcLookup::GaveUp) | Err(_) => {
                    heard.silence = true;
                    Vec::new()
                }
            };
            if let Some(id) = coded_recording(&recordings, ask.seconds)
                && let Some(found) = self.recording_names(&id, heard).await
                && found.artists.iter().any(|artist| credits(&ask.artist, artist))
            {
                return Some(found);
            }
        }
        self.recording_by_title(ask, heard).await
    }

    /// For a song the catalog lists under its own title but its artist's other name (派對動物 by
    /// Mayday): the recording of that very title and length, when just one artist who goes by the
    /// catalog's name has one.
    async fn recording_by_title(&self, ask: &NamesAsk, heard: &mut Heard) -> Option<Arc<RecordingNames>> {
        let seconds = ask.seconds.filter(|seconds| *seconds > 0)?;
        if !in_another_script(&ask.title) || in_another_script(&ask.artist) {
            return None;
        }
        let question =
            pure::build_recording_search_url("", &SongIdentity::strip_features(&ask.title), seconds);
        let doc = heard.music_brainz(self.music_brainz.names_document(&question, Lane::Heart).await)?;
        let strict = SongIdentity::strict_titles();
        let mut asked: Vec<String> = Vec::new();
        let mut found: Vec<Arc<RecordingNames>> = Vec::new();
        for recording in heart_release::read_code_recordings(&doc) {
            let Some(lead) = recording
                .credits
                .first()
                .map(|artist| &artist.artist_id)
                .filter(|id| !id.is_empty())
                .cloned()
            else {
                continue;
            };
            if asked.len() >= Self::NAMESAKES
                || asked.contains(&lead)
                || !length_fits(&recording, seconds)
                || !SongIdentity::same_title(&ask.title, &recording.title, Some(&strict)).is_same()
            {
                continue;
            }
            asked.push(lead);
            if let Some(names) = self.recording_names(&recording.id, heard).await
                && names.artists.iter().any(|artist| credits(&ask.artist, artist))
            {
                found.push(names);
            }
        }
        (found.len() == 1).then(|| found.remove(0))
    }

    async fn recording_names(&self, id: &str, heard: &mut Heard) -> Option<Arc<RecordingNames>> {
        let question = RecordingNames::question(id)?;
        if let Some(kept) = self.recordings.get(&question) {
            return kept;
        }
        let fact = self.music_brainz.names_document(&question, Lane::Heart).await;
        let unanswered = matches!(fact, MusicBrainzFact::Busy | MusicBrainzFact::GaveUp);
        let names = heard
            .music_brainz(fact)
            .as_ref()
            .and_then(RecordingNames::read)
            .map(Arc::new);
        if !unanswered {
            self.recordings.set(question, names.clone(), 1, Self::KEPT_FOR);
        }
        names
    }

    /// The artist the catalog's artist page `id` belongs to, as the music database links it.
    async fn artist_of_page(&self, id: &str, heard: &mut Heard) -> Option<KnownArtist> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if let Some(kept) = self.artists.get(id) {
            return kept;
        }
        let was_silent = std::mem::take(&mut heard.silence);
        let found = self.ask_artist_of_page(id, heard).await;
        if !heard.silence {
            self.artists.set(id, found.clone(), 1, Self::KEPT_FOR);
        }
        heard.silence |= was_silent;
        found
    }

    async fn ask_artist_of_page(&self, id: &str, heard: &mut Heard) -> Option<KnownArtist> {
        let question = pure::url_lookup_url(&[format!("https://www.deezer.com/artist/{id}")])?;
        let page = heard.music_brainz(self.music_brainz.names_document(&question, Lane::Heart).await)?;
        let mut linked = page
            .get("relations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|relation| relation.get("ended").and_then(Value::as_bool) != Some(true))
            .filter_map(|relation| relation.get("artist"))
            .filter_map(|artist| words(artist, "id"))
            .filter(|artist| pure::is_mbid(artist));
        let (Some(artist), None) = (linked.next(), linked.next()) else {
            return None;
        };
        let question = format!("artist/{artist}?inc=aliases&fmt=json");
        let doc = heard.music_brainz(self.music_brainz.names_document(&question, Lane::Heart).await)?;
        KnownArtist::read(&doc, None)
    }
}

/// Whether a credit names this artist, alone or beside others.
fn credits(credit: &str, artist: &KnownArtist) -> bool {
    artist.goes_by(credit)
        || SongIdentity::parse_artists(credit)
            .names
            .iter()
            .any(|name| artist.goes_by(name))
}

/// The recording one code means for a song of this length: the one that runs as long, else the
/// only one there is when no length says otherwise.
fn coded_recording(recordings: &[CodeRecording], seconds: Option<i32>) -> Option<String> {
    let seconds = seconds.filter(|seconds| *seconds > 0);
    if let Some(id) = seconds.and_then(|seconds| heart_release::isrc_pick(recordings, seconds)) {
        return Some(id);
    }
    let [only] = recordings else {
        return None;
    };
    (seconds.is_none() || only.length_ms.is_none()).then(|| only.id.clone())
}

fn length_fits(recording: &CodeRecording, seconds: i32) -> bool {
    recording.length_ms.is_some_and(|ms| {
        (i64::from(ms) / 1000 - i64::from(seconds)).abs() <= i64::from(OwnNamesLookup::SAME_LENGTH)
    })
}

fn cache_key(ask: &NamesAsk) -> String {
    let mut album_ids: Vec<String> = ask
        .album_ids
        .iter()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    album_ids.sort();
    album_ids.dedup();
    let isrc = ask
        .isrc
        .as_deref()
        .and_then(SongIdentity::normalize_isrc)
        .unwrap_or_default();
    let recording_id = ask
        .recording_id
        .as_deref()
        .map(|id| dotnet::to_lower_invariant(id.trim()))
        .unwrap_or_default();
    format!(
        "{}|{}|{}|{}|{}|{}|{}",
        ask.title.trim(),
        ask.artist.trim(),
        ask.album.trim(),
        isrc,
        ask.seconds.unwrap_or(0),
        recording_id,
        album_ids.join(","),
    )
}

fn words(value: &Value, name: &str) -> Option<String> {
    value
        .get(name)
        .and_then(Value::as_str)
        .filter(|text| !dotnet::is_blank(text))
        .map(str::to_string)
}

fn id_of(value: &Value) -> Option<String> {
    value
        .get("id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .map(|id| id.to_string())
}

#[cfg(test)]
#[path = "own_names_tests.rs"]
pub(crate) mod tests;
