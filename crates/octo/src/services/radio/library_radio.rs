//! Octo's own radio over a listener's library. From the seed, a walk of the smart radio graph's
//! song and artist links (two steps) scores only songs the library holds, joined by the songs the
//! listener plays together; a weighted draw then spaces them, with the seed's artist peppered in
//! and never back to back. Every pick is scored against the seed, so a long radio cannot drift,
//! and weak links never fill a short one. Each listener's library is indexed once and replaced
//! whole when it goes stale; the graph's links are held in memory once for every listener, so a
//! radio reads no file. Every structure here has a hard cap.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use indexmap::IndexMap;
use octo_core::common::SongIdentity;
use octo_core::json::dom::Node;
use octo_core::last_fm::last_fm_radio_recommendation_service::RadioRandom;
use octo_core::last_fm::radio_filler;
use octo_core::library::generated_playlist_service::{int_of, nullable_int_of, str_of};
use octo_core::models::domain::explicit_status::{self, CLEAN, CLEAN_WORD, EXPLICIT, EXPLICIT_WORD};
use octo_core::settings::{ExplicitFilter, SettingsStore};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::open_music_graph_store::{GraphLinks, GraphView, OpenMusicGraphStore, norm_text};
use crate::services::last_fm::LastFmRadioStateStore;
use crate::services::subsonic::SubsonicProxyService;

pub const MAX_INDEXED_SONGS: usize = 200_000;
pub const MAX_INDEX_BYTES: usize = 64 << 20;
pub const MAX_INDEXED_BYTES: usize = 192 << 20;
const _: () = assert!(MAX_INDEXED_BYTES >= 3 * MAX_INDEX_BYTES);
pub const MAX_INDEXES: usize = 32;
pub const INDEX_MAX_AGE: TimeDelta = TimeDelta::hours(6);
pub const INDEX_MIN_AGE: TimeDelta = TimeDelta::minutes(10);
pub const INDEX_IDLE: TimeDelta = TimeDelta::hours(24);
pub const FAILED_WALK_PAUSE: TimeDelta = TimeDelta::minutes(1);
pub const MAX_PAUSES: usize = 256;
pub const FIRST_BUILD_WAIT: Duration = Duration::from_millis(400);
pub const MIX_SLOT_WAIT: Duration = Duration::from_secs(30);
pub const DRAW_SCAN: usize = 2_000;
pub const MAX_RADIO_SONGS: usize = 500;
pub const WALK_PAGE: usize = 500;
pub const MAX_PLAYS_READ: usize = 2_000;
pub const TOGETHER_PER_SONG: usize = 20;
pub const SONG_RADIO_SEED_EVERY: usize = 7;
pub const ARTIST_RADIO_SEED_EVERY: usize = 5;
pub const SEED_ARTIST_CHOICES: usize = 10;
pub const MOST_PER_ARTIST: usize = 2;
pub const DISLIKED_AT: u32 = 3;

const PROFILE_SONGS: usize = 50;
const SECOND_STEP_RECORDINGS: usize = 200;
const SECOND_STEP_ARTISTS: usize = 100;
const STEERING_RECORDINGS: usize = 60;
const SECOND_STEP: f32 = 0.5;
const SONG_SECOND_STEP: f32 = 0.5;
const ARTIST_FIRST_STEP: f32 = 0.6;
const ARTIST_SECOND_STEP: f32 = 0.25;
const PLAYED_TOGETHER: f32 = 0.8;
const STEER: f32 = 0.5;
const ARTIST_SONG_DECAY: f32 = 0.35;
const WEAK_SHARE: f32 = 0.01;
const REACH: f64 = 0.5;
const PER_ARTIST_SHARE: usize = 12;
const HEARD_LATELY: TimeDelta = TimeDelta::days(8);
const MANY_PLAYS: u32 = 4;
const NUDGE: f32 = 0.9;
const HEARD_LATELY_FACTOR: f32 = 0.5;
const DISLIKED_ARTIST: f32 = 0.5;
const SEED_ARTIST_BASE: f32 = 0.2;
const SEED_ARTIST_PER_PLAY: f32 = 0.1;
const SESSION_GAP: TimeDelta = TimeDelta::minutes(30);
const TOGETHER_WINDOW: usize = 3;
const TOGETHER_MIN: f32 = 2.0;
const SPACING_BASE: f64 = 6.7;
const SPACING_PER_SONG: f64 = 1.0 / 6000.0;
const SPACING_MIN: usize = 8;
const SPACING_MAX: usize = 30;

/// One library song as the listener's library walk describes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IndexRow {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: Option<i32>,
    pub recording_mbid: Option<String>,
    pub plays: u32,
    pub last_played: Option<DateTime<Utc>>,
    pub starred: bool,
    pub rating: u8,
    pub explicit: Option<i32>,
}

impl IndexRow {
    /// The row of a song as a Subsonic answer describes it; None without an id.
    pub fn of_node(song: &Node) -> Option<IndexRow> {
        let id = str_of(song, "id").filter(|id| !id.is_empty())?;
        let text = |name: &str| str_of(song, name).unwrap_or("").to_string();
        Some(IndexRow {
            id: id.to_string(),
            title: text("title"),
            artist: text("artist"),
            album: Some(text("albumId"))
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| text("album")),
            duration: nullable_int_of(song, "duration"),
            recording_mbid: Some(text("musicBrainzId")).filter(|id| !id.is_empty()),
            plays: u32::try_from(int_of(song, "playCount")).unwrap_or(0),
            last_played: str_of(song, "played")
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.with_timezone(&Utc)),
            starred: str_of(song, "starred").is_some_and(|at| !at.is_empty()),
            rating: u8::try_from(int_of(song, "userRating")).unwrap_or(0),
            explicit: match str_of(song, "explicitStatus") {
                Some(EXPLICIT_WORD) => Some(EXPLICIT),
                Some(CLEAN_WORD) => Some(CLEAN),
                _ => None,
            },
        })
    }
}

/// Why a song is in a radio: the link that vouched for it most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PickWhy {
    SeedArtist,
    SongLink,
    SongLinkTwoSteps,
    ArtistLink,
    ArtistLinkTwoSteps,
    PlayedTogether,
}

impl PickWhy {
    pub fn name(self) -> &'static str {
        match self {
            PickWhy::SeedArtist => "seed artist",
            PickWhy::SongLink => "song link",
            PickWhy::SongLinkTwoSteps => "song link, two steps",
            PickWhy::ArtistLink => "artist link",
            PickWhy::ArtistLinkTwoSteps => "artist link, two steps",
            PickWhy::PlayedTogether => "played together",
        }
    }

    /// Whether the smart radio's graph vouched for the pick.
    pub fn is_graph_link(self) -> bool {
        matches!(
            self,
            PickWhy::SongLink | PickWhy::SongLinkTwoSteps | PickWhy::ArtistLink | PickWhy::ArtistLinkTwoSteps
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LibraryPick {
    pub id: String,
    pub why: PickWhy,
}

struct IndexedSong {
    id: Box<str>,
    artist: u32,
    album: u64,
    title: u64,
    recording: Option<u32>,
    graph_artist: Option<u32>,
    plays: u32,
    last_played: i64,
    filler: bool,
    explicit: Option<i32>,
}

/// A listener's library as radio reads it: each song's graph recording and artist, the songs by
/// graph recording, graph artist and artist name, the songs they play together, and the graph's
/// links in memory. Built whole, replaced whole.
pub struct LibraryIndex {
    songs: Vec<IndexedSong>,
    by_recording: HashMap<u32, Vec<u32>>,
    by_graph_artist: HashMap<u32, Vec<u32>>,
    by_artist: HashMap<u32, Vec<u32>>,
    artist_keys: HashMap<Box<str>, u32>,
    by_id: HashMap<u64, u32>,
    together: HashMap<u32, Vec<(u32, f32)>>,
    disliked: HashSet<u32>,
    left_out: HashSet<u64>,
    truncated: bool,
    heap_bytes: usize,
    links: Arc<GraphLinks>,
    library_version: u64,
    built: DateTime<Utc>,
}

#[cfg(test)]
thread_local! {
    static INDEX_FREED: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
impl Drop for LibraryIndex {
    fn drop(&mut self) {
        INDEX_FREED.with_borrow(|freed| {
            if let Some(freed) = freed {
                freed();
            }
        });
    }
}

/// The bytes the allocator hands out for a request of `bytes`: a 16-byte step past an 8-byte
/// header, at least 32 (glibc's chunk sizes on 64-bit).
fn chunk(bytes: usize) -> usize {
    if bytes == 0 {
        0
    } else {
        ((bytes + 8 + 15) & !15).max(32)
    }
}

/// The bytes a hash map's table holds at its capacity: a power of two of buckets with one
/// control byte each, plus the 16 trailing control bytes.
fn table_bytes<K, V>(map: &HashMap<K, V>) -> usize {
    if map.capacity() == 0 {
        return 0;
    }
    let buckets = (map.capacity() * 8).div_ceil(7).next_power_of_two();
    chunk(buckets * (size_of::<(K, V)>() + 1) + 16)
}

fn set_bytes<K>(set: &HashSet<K>) -> usize {
    if set.capacity() == 0 {
        return 0;
    }
    let buckets = (set.capacity() * 8).div_ceil(7).next_power_of_two();
    chunk(buckets * (size_of::<K>() + 1) + 16)
}

fn lists_bytes<T>(map: &HashMap<u32, Vec<T>>) -> usize {
    table_bytes(map)
        + map
            .values()
            .map(|list| chunk(list.capacity() * size_of::<T>()))
            .sum::<usize>()
}

/// What one radio asks for. `seed_song`: the library song it starts from (None for an outside
/// song, an artist radio or a mix). `seed_title`: the seed song's title, empty for an artist
/// radio or mix; with its recording id it finds in the graph a seed the index does not hold.
/// `exclude`: ids never picked. `most_per_artist`: 0 for the radio's own share.
pub struct LibraryAsk<'a> {
    pub seed_song: Option<&'a str>,
    pub seed_title: &'a str,
    pub seed_recording_mbid: Option<&'a str>,
    pub seed_artist: &'a str,
    pub count: usize,
    pub most_per_artist: usize,
    pub explicit: ExplicitFilter,
    pub exclude: &'a HashSet<String>,
    pub now: DateTime<Utc>,
}

/// A listener's play: the library song id and when.
pub type Play = (String, DateTime<Utc>);

/// One artist credit as a library walk spells it, read once per index build.
struct Credit {
    artist: u32,
    artist_norm: String,
    main: String,
}

fn hash64(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn artist_key(artist: &str) -> String {
    norm_text(&SongIdentity::primary_artist(artist))
}

/// A title as the index tells one song from another: its featured credits and the markers of one
/// recording ("2011 Remaster", "Album Version") left out, a live take kept apart. Empty for no
/// title.
fn song_name(title: &str) -> String {
    let plain = SongIdentity::strip_features(title);
    song_name_from(title, &plain, &norm_text(&plain))
}

/// [`song_name`] with the title already read: `plain` without its featured credits, and `norm`,
/// the `norm_text` of that. An ASCII title's letters and digits in `norm` are its
/// [`SongIdentity::key`] unless a sign in it stands for a word, so a big library's index reads
/// each title once. Only a title with a marker is read into its parts
/// ([`SongIdentity::recording_title_key`]), which keep the order a plain title has them in.
fn song_name_from(title: &str, plain: &str, norm: &str) -> String {
    let name = if plain.is_ascii() && !plain.contains(['&', '+']) && !norm.is_empty() {
        norm.replace(' ', "")
    } else {
        SongIdentity::key(plain)
    };
    let marked = SongIdentity::NEUTRAL_VERSIONS.iter().any(|marker| {
        let word = marker.split(' ').next().unwrap_or(marker);
        name.contains(word)
    });
    if marked {
        SongIdentity::recording_title_key(title)
    } else {
        name
    }
}

fn spacing(songs: usize) -> usize {
    ((SPACING_BASE + songs as f64 * SPACING_PER_SONG) as usize).clamp(SPACING_MIN, SPACING_MAX)
}

fn strongest(scores: &HashMap<u32, f32>, n: usize) -> Vec<(u32, f32)> {
    let mut list: Vec<(u32, f32)> = scores.iter().map(|(id, score)| (*id, *score)).collect();
    list.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    list.truncate(n);
    list
}

fn by_score(a: &(u32, f32, PickWhy), b: &(u32, f32, PickWhy)) -> std::cmp::Ordering {
    b.1.total_cmp(&a.1).then(a.0.cmp(&b.0))
}

fn explicit_allows(filter: ExplicitFilter, content: Option<i32>) -> bool {
    match filter {
        ExplicitFilter::CleanOnly => explicit_status::clean_only_allows(content),
        ExplicitFilter::ExplicitOnly => content != Some(CLEAN),
        ExplicitFilter::All => true,
    }
}

/// One of `choices` drawn by weight.
fn weighted_pick(choices: &[(u32, f32)], random: &mut dyn RadioRandom) -> Option<u32> {
    let total: f64 = choices.iter().map(|choice| f64::from(choice.1.max(0.0))).sum();
    if total <= 0.0 {
        return choices.first().map(|choice| choice.0);
    }
    let mut left = random.next_double() * total;
    for (song, weight) in choices {
        left -= f64::from(weight.max(0.0));
        if left <= 0.0 {
            return Some(*song);
        }
    }
    choices.last().map(|choice| choice.0)
}

/// Whether Octo's smart radio is on and counts for something.
pub fn graph_enabled(settings: &SettingsStore) -> bool {
    settings.current().radio_sources.open_music_graph_counts()
}

/// For each song, the songs played within [`TOGETHER_WINDOW`] of it in the same sitting at least
/// [`TOGETHER_MIN`] times: at most [`TOGETHER_PER_SONG`] each, the strongest first, scaled so the
/// strongest is 1. `plays`: oldest first.
fn played_together(plays: &[(u32, i64)]) -> HashMap<u32, Vec<(u32, f32)>> {
    let mut pairs: HashMap<(u32, u32), f32> = HashMap::new();
    let mut count_sitting = |sitting: &mut Vec<u32>| {
        sitting.dedup();
        for i in 0..sitting.len() {
            for j in i + 1..(i + 1 + TOGETHER_WINDOW).min(sitting.len()) {
                let (a, b) = (sitting[i], sitting[j]);
                if a != b {
                    *pairs.entry((a, b)).or_insert(0.0) += 1.0;
                    *pairs.entry((b, a)).or_insert(0.0) += 1.0;
                }
            }
        }
        sitting.clear();
    };
    let mut sitting: Vec<u32> = Vec::new();
    let mut last = i64::MIN;
    for (song, at) in plays {
        if at.saturating_sub(last) > SESSION_GAP.num_seconds() {
            count_sitting(&mut sitting);
        }
        last = *at;
        sitting.push(*song);
    }
    count_sitting(&mut sitting);
    let mut together: HashMap<u32, Vec<(u32, f32)>> = HashMap::new();
    for ((a, b), times) in pairs {
        if times >= TOGETHER_MIN {
            together.entry(a).or_default().push((b, times));
        }
    }
    for list in together.values_mut() {
        list.sort_by(|x, y| y.1.total_cmp(&x.1).then(x.0.cmp(&y.0)));
        list.truncate(TOGETHER_PER_SONG);
        let strongest = list.first().map_or(1.0, |x| x.1);
        for entry in list.iter_mut() {
            entry.1 = (entry.1 / strongest).sqrt();
        }
    }
    together
}

impl LibraryIndex {
    /// The index of `rows` against `graph` and its `links`: at most [`MAX_INDEXED_SONGS`] songs,
    /// one-star songs left out (an artist with [`DISLIKED_AT`] of them, or a third of their songs,
    /// waits behind others), and the songs the newest [`MAX_PLAYS_READ`] of `plays` (newest
    /// first) played together. Each artist name is looked up once. `truncated`: the rows are the
    /// first part of a bigger library. Every table is trimmed to what it holds.
    pub fn build(
        rows: Vec<IndexRow>,
        truncated: bool,
        plays: &[Play],
        graph: &GraphView,
        links: Arc<GraphLinks>,
        library_version: u64,
        now: DateTime<Utc>,
    ) -> LibraryIndex {
        let mut index = LibraryIndex {
            songs: Vec::with_capacity(rows.len().min(MAX_INDEXED_SONGS)),
            by_recording: HashMap::new(),
            by_graph_artist: HashMap::new(),
            by_artist: HashMap::new(),
            artist_keys: HashMap::new(),
            by_id: HashMap::with_capacity(rows.len().min(MAX_INDEXED_SONGS)),
            together: HashMap::new(),
            disliked: HashSet::new(),
            left_out: HashSet::new(),
            truncated: truncated || rows.len() > MAX_INDEXED_SONGS,
            heap_bytes: 0,
            links,
            library_version,
            built: now,
        };
        let mut credits: HashMap<String, Credit> = HashMap::new();
        let mut graph_artists: HashMap<u32, Option<u32>> = HashMap::new();
        let mut one_stars: HashMap<u32, u32> = HashMap::new();
        let mut song_counts: HashMap<u32, u32> = HashMap::new();
        for row in rows.into_iter().take(MAX_INDEXED_SONGS) {
            let id_hash = hash64(&row.id);
            if row.id.is_empty() || index.by_id.contains_key(&id_hash) {
                continue;
            }
            if !credits.contains_key(&row.artist) {
                let main = norm_text(&SongIdentity::primary_artist(&row.artist));
                let next = index.artist_keys.len() as u32;
                let artist = *index
                    .artist_keys
                    .entry(main.clone().into_boxed_str())
                    .or_insert(next);
                credits.insert(
                    row.artist.clone(),
                    Credit {
                        artist,
                        artist_norm: norm_text(&row.artist),
                        main,
                    },
                );
            }
            let credit = &credits[&row.artist];
            let (artist, key) = (credit.artist, credit.main.as_str());
            *song_counts.entry(artist).or_insert(0) += 1;
            if row.rating == 1 {
                *one_stars.entry(artist).or_insert(0) += 1;
                index.left_out.insert(id_hash);
                continue;
            }
            let plain = SongIdentity::strip_features(&row.title);
            let title = norm_text(&plain);
            let recording =
                graph.recording_by_norm(&credit.artist_norm, key, &title, row.recording_mbid.as_deref());
            let named = *graph_artists
                .entry(artist)
                .or_insert_with(|| graph.artist_id_by_norm(key));
            let graph_artist = named.or(recording.map(|(_, artist)| artist));
            let recording = recording.map(|(id, _)| id);
            let position = index.songs.len() as u32;
            index.by_id.insert(id_hash, position);
            if let Some(recording) = recording {
                index.by_recording.entry(recording).or_default().push(position);
            }
            if let Some(graph_artist) = graph_artist {
                index
                    .by_graph_artist
                    .entry(graph_artist)
                    .or_default()
                    .push(position);
            }
            index.by_artist.entry(artist).or_default().push(position);
            let loved = row.starred || row.rating >= 4;
            index.songs.push(IndexedSong {
                id: row.id.into_boxed_str(),
                artist,
                album: hash64(&format!("{key}\0{}", norm_text(&row.album))),
                title: hash64(&song_name_from(&row.title, &plain, &title)),
                recording,
                graph_artist,
                plays: if loved {
                    row.plays.max(MANY_PLAYS)
                } else {
                    row.plays
                },
                last_played: row.last_played.map_or(i64::MIN, |at| at.timestamp()),
                filler: radio_filler::is_filler(Some(&row.title), row.duration),
                explicit: row.explicit,
            });
        }
        index.disliked = one_stars
            .into_iter()
            .filter(|(artist, ones)| {
                *ones >= DISLIKED_AT || *ones * 3 >= song_counts.get(artist).copied().unwrap_or(0)
            })
            .map(|(artist, _)| artist)
            .collect();
        let songs = &index.songs;
        for list in index
            .by_graph_artist
            .values_mut()
            .chain(index.by_artist.values_mut())
        {
            list.sort_by(|a, b| {
                songs[*b as usize]
                    .plays
                    .cmp(&songs[*a as usize].plays)
                    .then(a.cmp(b))
            });
        }
        let mut known_plays: Vec<(u32, i64)> = plays
            .iter()
            .take(MAX_PLAYS_READ)
            .filter_map(|(id, at)| index.position(id).map(|song| (song, at.timestamp())))
            .collect();
        known_plays.sort_by_key(|play| play.1);
        index.together = played_together(&known_plays);
        index.trim();
        index
    }

    fn trim(&mut self) {
        self.songs.shrink_to_fit();
        for map in [
            &mut self.by_recording,
            &mut self.by_graph_artist,
            &mut self.by_artist,
        ] {
            map.values_mut().for_each(Vec::shrink_to_fit);
            map.shrink_to_fit();
        }
        self.together.values_mut().for_each(Vec::shrink_to_fit);
        self.together.shrink_to_fit();
        self.artist_keys.shrink_to_fit();
        self.by_id.shrink_to_fit();
        self.disliked.shrink_to_fit();
        self.left_out.shrink_to_fit();
        self.heap_bytes = chunk(self.songs.capacity() * size_of::<IndexedSong>())
            + self.songs.iter().map(|song| chunk(song.id.len())).sum::<usize>()
            + lists_bytes(&self.by_recording)
            + lists_bytes(&self.by_graph_artist)
            + lists_bytes(&self.by_artist)
            + lists_bytes(&self.together)
            + table_bytes(&self.artist_keys)
            + self.artist_keys.keys().map(|key| chunk(key.len())).sum::<usize>()
            + table_bytes(&self.by_id)
            + set_bytes(&self.disliked)
            + set_bytes(&self.left_out);
    }

    /// The bytes the index holds on the heap as the allocator counts them, the graph's shared
    /// links left out.
    pub fn heap_bytes(&self) -> usize {
        self.heap_bytes
    }

    /// The SHA-256 of the graph file the index names its songs by.
    pub fn graph_sha256(&self) -> [u8; 32] {
        self.links.sha256()
    }

    /// Whether the index holds only the first part of a bigger library.
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Whether `id` is a library song the index leaves out: one rated one star.
    pub fn left_out(&self, id: &str) -> bool {
        self.left_out.contains(&hash64(id))
    }

    pub fn len(&self) -> usize {
        self.songs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.songs.is_empty()
    }

    pub fn built(&self) -> DateTime<Utc> {
        self.built
    }

    pub fn contains(&self, id: &str) -> bool {
        self.position(id).is_some()
    }

    /// The library song this listener holds as `artist` and `title`, matched as the index
    /// keys them (main artist through `norm_text`, title through [`song_name`]); one-star songs
    /// are not held. Read from memory, so a radio can tell a library song without a search.
    pub fn find(&self, artist: &str, title: &str) -> Option<&str> {
        let artist = self.artist_keys.get(artist_key(artist).as_str())?;
        let title = hash64(&song_name(title));
        self.by_artist
            .get(artist)?
            .iter()
            .map(|song| &self.songs[*song as usize])
            .find(|song| song.title == title)
            .map(|song| &*song.id)
    }

    fn position(&self, id: &str) -> Option<u32> {
        self.by_id
            .get(&hash64(id))
            .copied()
            .filter(|song| &*self.songs[*song as usize].id == id)
    }

    /// How many songs the graph knows by recording, and by artist.
    pub fn known(&self) -> (usize, usize) {
        (
            self.songs.iter().filter(|song| song.recording.is_some()).count(),
            self.songs
                .iter()
                .filter(|song| song.graph_artist.is_some())
                .count(),
        )
    }

    /// How many songs have songs played with them, and how many such links there are.
    pub fn together_size(&self) -> (usize, usize) {
        (self.together.len(), self.together.values().map(Vec::len).sum())
    }

    /// Up to `ask.count` library songs like the seed, in play order, each with the link that
    /// vouched for it, one copy of each song and no copy of the seed. Fewer when the library holds
    /// fewer songs of the seed's kind: weak links never fill. It reads no file when the seed is in the index; `graph` is asked only for a
    /// seed the index does not hold.
    pub fn radio(
        &self,
        graph: Option<&GraphView>,
        ask: &LibraryAsk,
        random: &mut dyn RadioRandom,
    ) -> Vec<LibraryPick> {
        let count = ask.count.min(MAX_RADIO_SONGS);
        if count == 0 {
            return Vec::new();
        }
        let links = &self.links;
        let seed_artist = self
            .artist_keys
            .get(artist_key(ask.seed_artist).as_str())
            .copied();
        let seed_song = ask.seed_song.and_then(|id| self.position(id));
        let main_artist = SongIdentity::primary_artist(ask.seed_artist);
        let outside_seed = match (seed_song, graph) {
            (None, Some(graph)) if !ask.seed_title.is_empty() => graph.recording(
                ask.seed_artist,
                &main_artist,
                &SongIdentity::strip_features(ask.seed_title),
                ask.seed_recording_mbid,
            ),
            _ => None,
        };
        let seed_recording = seed_song
            .and_then(|song| self.songs[song as usize].recording)
            .or(outside_seed.map(|(id, _)| id));
        let seed_graph_artist = seed_song
            .and_then(|song| self.songs[song as usize].graph_artist)
            .or_else(|| {
                seed_artist.and_then(|artist| {
                    self.by_artist
                        .get(&artist)
                        .into_iter()
                        .flatten()
                        .find_map(|song| self.songs[*song as usize].graph_artist)
                })
            })
            .or(outside_seed.map(|(_, artist)| artist))
            .or_else(|| graph.and_then(|graph| graph.artist_id(&main_artist)));
        let profile: Vec<u32> = match seed_song {
            Some(song) => vec![song],
            None => seed_artist
                .and_then(|artist| self.by_artist.get(&artist))
                .map(|songs| songs.iter().take(PROFILE_SONGS).copied().collect())
                .unwrap_or_default(),
        };

        let mut first: HashMap<u32, f32> = HashMap::new();
        if let Some(recording) = seed_recording {
            for (next, weight) in links.recording_links(recording) {
                *first.entry(next).or_insert(0.0) += weight;
            }
        }
        let mut second: HashMap<u32, f32> = HashMap::new();
        for (next, weight) in strongest(&first, SECOND_STEP_RECORDINGS) {
            for (far, far_weight) in links.recording_links(next) {
                if Some(far) != seed_recording {
                    *second.entry(far).or_insert(0.0) += weight * far_weight * SECOND_STEP;
                }
            }
        }
        let mut anchors: HashMap<u32, f32> = HashMap::new();
        if let Some(artist) = seed_graph_artist {
            anchors.insert(artist, 1.0);
        }
        for (recording, weight) in strongest(&first, STEERING_RECORDINGS) {
            if let Some(artist) = links.recording_artist(recording) {
                *anchors.entry(artist).or_insert(0.0) += weight * STEER;
            }
        }
        let mut near: HashMap<u32, f32> = HashMap::new();
        for (artist, weight) in &anchors {
            for (next, link) in links.artist_links(*artist) {
                *near.entry(next).or_insert(0.0) += weight * link;
            }
        }
        let mut far: HashMap<u32, f32> = HashMap::new();
        for (artist, weight) in strongest(&near, SECOND_STEP_ARTISTS) {
            for (next, link) in links.artist_links(artist) {
                *far.entry(next).or_insert(0.0) += weight * link * SECOND_STEP;
            }
        }

        let mut scores: HashMap<u32, (f32, f32, PickWhy)> = HashMap::new();
        let mut vouch = |song: u32, score: f32, why: PickWhy| {
            if score <= 0.0 {
                return;
            }
            let entry = scores.entry(song).or_insert((0.0, 0.0, why));
            entry.0 += score;
            if score > entry.1 {
                entry.1 = score;
                entry.2 = why;
            }
        };
        for (links, scale, why) in [
            (&first, 1.0, PickWhy::SongLink),
            (&second, SONG_SECOND_STEP, PickWhy::SongLinkTwoSteps),
        ] {
            for (recording, weight) in links {
                for song in self.by_recording.get(recording).into_iter().flatten() {
                    vouch(*song, weight * scale, why);
                }
            }
        }
        for (links, scale, why) in [
            (&near, ARTIST_FIRST_STEP, PickWhy::ArtistLink),
            (&far, ARTIST_SECOND_STEP, PickWhy::ArtistLinkTwoSteps),
        ] {
            for (artist, weight) in links {
                if Some(*artist) == seed_graph_artist {
                    continue;
                }
                for (rank, song) in self.by_graph_artist.get(artist).into_iter().flatten().enumerate() {
                    vouch(
                        *song,
                        weight * scale / (1.0 + ARTIST_SONG_DECAY * rank as f32),
                        why,
                    );
                }
            }
        }
        for song in &profile {
            for (other, weight) in self.together.get(song).into_iter().flatten() {
                vouch(*other, weight * PLAYED_TOGETHER, PickWhy::PlayedTogether);
            }
        }

        let playable = |song: u32| {
            let entry = &self.songs[song as usize];
            Some(song) != seed_song
                && !entry.filler
                && explicit_allows(ask.explicit, entry.explicit)
                && !ask.exclude.contains(entry.id.as_ref())
        };
        let now = ask.now.timestamp();
        let heard_after = (ask.now - HEARD_LATELY).timestamp();
        let mut pool: Vec<(u32, f32, PickWhy)> = Vec::new();
        let mut spare: Vec<(u32, f32, PickWhy)> = Vec::new();
        for (song, (mut score, _, why)) in scores {
            let entry = &self.songs[song as usize];
            if Some(entry.artist) == seed_artist || !playable(song) {
                continue;
            }
            if entry.plays > MANY_PLAYS {
                score *= NUDGE;
            }
            score *= 1.0 + (1.0 + entry.plays as f32).ln();
            if self.disliked.contains(&entry.artist) {
                score *= DISLIKED_ARTIST;
            }
            if entry.last_played >= heard_after && entry.last_played <= now {
                spare.push((song, score * HEARD_LATELY_FACTOR, why));
            } else {
                pool.push((song, score, why));
            }
        }
        pool.sort_by(by_score);
        spare.sort_by(by_score);
        let best = pool
            .first()
            .map_or(0.0, |x| x.1)
            .max(spare.first().map_or(0.0, |x| x.1));
        pool.retain(|x| x.1 >= best * WEAK_SHARE);
        spare.retain(|x| x.1 >= best * WEAK_SHARE);

        let mut own: Vec<(u32, f32)> = seed_artist
            .and_then(|artist| self.by_artist.get(&artist))
            .into_iter()
            .flatten()
            .filter(|song| playable(**song))
            .map(|song| {
                let entry = &self.songs[*song as usize];
                let linked = entry
                    .recording
                    .and_then(|r| first.get(&r))
                    .copied()
                    .unwrap_or(0.0);
                (
                    *song,
                    linked + SEED_ARTIST_BASE * (1.0 + SEED_ARTIST_PER_PLAY * entry.plays as f32),
                )
            })
            .collect();
        own.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let every = if seed_song.is_some() || !ask.seed_title.is_empty() {
            SONG_RADIO_SEED_EVERY
        } else {
            ARTIST_RADIO_SEED_EVERY
        };

        let gap = spacing(self.songs.len());
        let most_per_artist = if ask.most_per_artist > 0 {
            ask.most_per_artist
        } else {
            MOST_PER_ARTIST.max(count.div_ceil(PER_ARTIST_SHARE))
        };
        let mut total: f64 = pool.iter().map(|x| f64::from(x.1)).sum();
        let mut pooled: HashMap<u32, usize> = HashMap::new();
        for candidate in &pool {
            *pooled.entry(self.songs[candidate.0 as usize].artist).or_insert(0) += 1;
        }
        let mut full_in_pool = 0usize;
        let mut played: Vec<u32> = seed_song.into_iter().collect();
        let mut taken: HashSet<u32> = HashSet::new();
        let untitled = hash64("");
        let name_of = |song: u32| {
            let entry = &self.songs[song as usize];
            (entry.title != untitled).then_some((entry.artist, entry.title))
        };
        let seed_title = hash64(&song_name(ask.seed_title));
        let mut names: HashSet<(u32, u64)> = seed_song.and_then(name_of).into_iter().collect();
        names.extend(
            seed_artist
                .filter(|_| seed_title != untitled)
                .map(|artist| (artist, seed_title)),
        );
        let used = |song: u32, taken: &HashSet<u32>, names: &HashSet<(u32, u64)>| {
            taken.contains(&song) || name_of(song).is_some_and(|name| names.contains(&name))
        };
        let mut per_artist: HashMap<u32, usize> = HashMap::new();
        let full = |song: u32, per_artist: &HashMap<u32, usize>| {
            per_artist
                .get(&self.songs[song as usize].artist)
                .is_some_and(|drawn| *drawn >= most_per_artist)
        };
        let mut picks: Vec<LibraryPick> = Vec::with_capacity(count);
        let mut tries = 0usize;
        while picks.len() < count && tries < count * 40 {
            tries += 1;
            let last_artist = played.last().map(|song| self.songs[*song as usize].artist);
            if (picks.len() + 1).is_multiple_of(every) && last_artist != seed_artist {
                let fresh: Vec<(u32, f32)> = own
                    .iter()
                    .filter(|(song, _)| !used(*song, &taken, &names))
                    .take(SEED_ARTIST_CHOICES)
                    .copied()
                    .collect();
                let away: Vec<(u32, f32)> = fresh
                    .iter()
                    .filter(|(song, _)| {
                        let album = self.songs[*song as usize].album;
                        !played
                            .iter()
                            .rev()
                            .take(gap)
                            .any(|other| self.songs[*other as usize].album == album)
                    })
                    .copied()
                    .collect();
                let choices = if away.is_empty() { &fresh } else { &away };
                if let Some(song) = weighted_pick(choices, random) {
                    taken.insert(song);
                    names.extend(name_of(song));
                    played.push(song);
                    picks.push(LibraryPick {
                        id: self.songs[song as usize].id.to_string(),
                        why: PickWhy::SeedArtist,
                    });
                    continue;
                }
            }
            if pool.is_empty() && spare.is_empty() {
                break;
            }
            let mut chosen = None;
            if !pool.is_empty() {
                let threshold = random.next_double() * total * REACH;
                let mut start = 0;
                let mut sum = f64::from(pool[0].1);
                while start + 1 < pool.len() && sum < threshold {
                    start += 1;
                    sum += f64::from(pool[start].1);
                }
                for step in 0..pool.len().min(DRAW_SCAN) {
                    let candidate = pool[(start + step) % pool.len()];
                    if !used(candidate.0, &taken, &names)
                        && !full(candidate.0, &per_artist)
                        && !self.too_soon(candidate.0, &played, gap, random)
                    {
                        chosen = Some(candidate);
                        break;
                    }
                }
            }
            if chosen.is_none() {
                chosen = pool
                    .iter()
                    .chain(spare.iter())
                    .find(|c| {
                        !used(c.0, &taken, &names)
                            && !full(c.0, &per_artist)
                            && Some(self.songs[c.0 as usize].artist) != last_artist
                    })
                    .copied();
            }
            let Some((song, _, why)) = chosen else {
                break;
            };
            taken.insert(song);
            names.extend(name_of(song));
            played.push(song);
            let artist = self.songs[song as usize].artist;
            let drawn = per_artist.entry(artist).or_insert(0);
            *drawn += 1;
            if *drawn == most_per_artist {
                full_in_pool += pooled.get(&artist).copied().unwrap_or(0);
                if full_in_pool * 2 > pool.len() {
                    pool.retain(|c| !full(c.0, &per_artist));
                    spare.retain(|c| !full(c.0, &per_artist));
                    total = pool.iter().map(|x| f64::from(x.1)).sum();
                    full_in_pool = 0;
                }
            }
            picks.push(LibraryPick {
                id: self.songs[song as usize].id.to_string(),
                why,
            });
        }
        picks
    }

    /// Whether `song` would come too soon after the same album or title (`gap` to twice that
    /// picks back) or the same artist (half as far), the distance drawn fresh each time.
    fn too_soon(&self, song: u32, played: &[u32], gap: usize, random: &mut dyn RadioRandom) -> bool {
        let entry = &self.songs[song as usize];
        let far = (gap + (random.next_double() * gap as f64) as usize).min(played.len());
        if played[played.len() - far..].iter().any(|other| {
            let other = &self.songs[*other as usize];
            other.album == entry.album || other.title == entry.title
        }) {
            return true;
        }
        let half = gap / 2;
        let near = (half + (random.next_double() * (half + 1) as f64) as usize).min(played.len());
        played[played.len() - near..]
            .iter()
            .any(|other| self.songs[*other as usize].artist == entry.artist)
    }
}

/// The library's change count, which moves when a scan writes.
pub type LibraryVersion = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Who builds an index: a radio's own walk may make room by dropping the least recently used
/// indexes; a mix refresh only replaces the listener's own or fills free room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builder {
    Radio,
    Mix,
}

struct Kept {
    listener: String,
    index: Arc<LibraryIndex>,
    used: DateTime<Utc>,
}

/// Why a listener's walk left no index: it failed, or it read no song with the library at this
/// version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalkEnd {
    Failed,
    Empty(u64),
}

/// A listener whose last walk left no index, waiting out [`FAILED_WALK_PAUSE`] before the next.
struct Pause {
    listener: String,
    since: DateTime<Utc>,
    end: WalkEnd,
}

/// The listeners' library indexes: at most [`MAX_INDEXES`] holding at most [`MAX_INDEXED_BYTES`]
/// together, the least recently used dropped first, none kept past [`INDEX_IDLE`] unused or once
/// another graph is mounted, all let go while the smart radio is off, and one index built at a
/// time for everyone. The graph's links live as long as an index uses them.
pub struct LibraryRadio {
    graph: Arc<OpenMusicGraphStore>,
    settings: Arc<SettingsStore>,
    indexes: Mutex<Vec<Kept>>,
    building: Arc<Semaphore>,
    links: Mutex<Weak<GraphLinks>>,
    plays: OnceLock<Arc<LastFmRadioStateStore>>,
    library_version: OnceLock<LibraryVersion>,
    walks: AtomicUsize,
    /// The listeners whose last walk left no index: at most [`MAX_PAUSES`], each for
    /// [`FAILED_WALK_PAUSE`].
    pauses: Mutex<Vec<Pause>>,
    byte_budget: usize,
    first_build_wait: Duration,
}

/// The one build slot; freed when dropped, however the build ends.
pub struct BuildSlot {
    _permit: OwnedSemaphorePermit,
}

/// A library walk's songs, and whether it stopped at a cap before the library ran out.
pub struct Walked {
    pub rows: Vec<IndexRow>,
    pub truncated: bool,
}

impl LibraryRadio {
    pub fn new(graph: Arc<OpenMusicGraphStore>, settings: Arc<SettingsStore>) -> Self {
        LibraryRadio {
            graph,
            settings,
            indexes: Mutex::new(Vec::new()),
            building: Arc::new(Semaphore::new(1)),
            links: Mutex::new(Weak::new()),
            plays: OnceLock::new(),
            library_version: OnceLock::new(),
            walks: AtomicUsize::new(0),
            pauses: Mutex::new(Vec::new()),
            byte_budget: MAX_INDEXED_BYTES,
            first_build_wait: FIRST_BUILD_WAIT,
        }
    }

    /// The radio with its kept indexes held to `bytes` together.
    pub fn with_byte_budget(mut self, bytes: usize) -> Self {
        self.byte_budget = bytes;
        self
    }

    /// The radio waiting up to `wait` for a listener's first index before the blend answers.
    pub fn with_first_build_wait(mut self, wait: Duration) -> Self {
        self.first_build_wait = wait;
        self
    }

    /// Drops every index unused for [`INDEX_IDLE`] or of a graph no longer mounted, and every
    /// index while the smart radio is off; and every pause that is over.
    pub fn sweep(&self, now: DateTime<Utc>) {
        self.pauses
            .lock()
            .retain(|pause| now - pause.since < FAILED_WALK_PAUSE);
        let on = self.graph().is_some();
        let mut indexes = self.indexes.lock();
        let mut gone = self.prune(&mut indexes, now);
        if !on {
            gone.append(&mut indexes);
        }
        drop(indexes);
        drop(gone);
    }

    /// Reads each listener's recent plays from `plays`, for the songs they play together.
    pub fn use_plays(&self, plays: Arc<LastFmRadioStateStore>) {
        let _ = self.plays.set(plays);
    }

    /// Rebuilds an index (no sooner than [`INDEX_MIN_AGE`]) once `version` moves.
    pub fn follow_library(&self, version: LibraryVersion) {
        let _ = self.library_version.set(version);
    }

    /// The mounted graph, when Octo's smart radio is on and counts for something.
    pub fn graph(&self) -> Option<GraphView> {
        graph_enabled(&self.settings).then(|| self.graph.view()).flatten()
    }

    /// [`Self::graph`], when it is the one `index` names its songs by: another file's ids mean
    /// other songs. Taken after the index, since a new graph can be mounted while one is built.
    pub fn graph_of(&self, index: &LibraryIndex) -> Option<GraphView> {
        self.graph()
            .filter(|graph| graph.sha256() == index.graph_sha256())
    }

    /// The artists Octo's smart radio links to `artist`, strongest first; none while it is off.
    pub fn similar_artist_names(&self, artist: &str, limit: usize) -> Vec<String> {
        if !graph_enabled(&self.settings) {
            return Vec::new();
        }
        self.graph
            .similar_artists(artist, None, limit)
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    /// The library's change count now; read before a walk, so a scan during it marks the index
    /// stale.
    pub fn library_version(&self) -> u64 {
        self.library_version.get().map_or(0, |version| version())
    }

    /// Takes out the indexes unused for [`INDEX_IDLE`] and the ones of a graph no longer mounted,
    /// for the caller to drop once it has let the lock go: freeing a big index takes a while.
    #[must_use]
    fn prune(&self, indexes: &mut Vec<Kept>, now: DateTime<Utc>) -> Vec<Kept> {
        let mounted = self.graph.view().map(|view| view.sha256());
        indexes
            .extract_if(.., |kept| {
                now - kept.used > INDEX_IDLE || Some(kept.index.links.sha256()) != mounted
            })
            .collect()
    }

    /// The listener's index when the smart radio is on, marked used at `now`.
    pub fn index(&self, listener: &str, now: DateTime<Utc>) -> Option<Arc<LibraryIndex>> {
        self.find_index(listener, now, true)
    }

    /// [`Self::index`] with its last use left as it was, for a mix: only radio keeps an index
    /// from going idle.
    pub fn index_unused(&self, listener: &str, now: DateTime<Utc>) -> Option<Arc<LibraryIndex>> {
        self.find_index(listener, now, false)
    }

    fn find_index(&self, listener: &str, now: DateTime<Utc>, using: bool) -> Option<Arc<LibraryIndex>> {
        let on = self.graph().is_some();
        let mut indexes = self.indexes.lock();
        let gone = self.prune(&mut indexes, now);
        let index = indexes
            .iter_mut()
            .find(|kept| on && kept.listener.eq_ignore_ascii_case(listener))
            .map(|kept| {
                if using {
                    kept.used = now;
                }
                kept.index.clone()
            });
        drop(indexes);
        drop(gone);
        index
    }

    /// The listener's index; for a listener with none yet, the one the running build installs, if
    /// it is done within the first build wait ([`FIRST_BUILD_WAIT`]).
    pub async fn index_soon(&self, listener: &str) -> Option<Arc<LibraryIndex>> {
        if let Some(index) = self.index(listener, Utc::now()) {
            return Some(index);
        }
        drop(tokio::time::timeout(self.first_build_wait, self.building.acquire()).await);
        self.index(listener, Utc::now())
    }

    #[cfg(test)]
    pub(crate) fn graph_store(&self) -> &Arc<OpenMusicGraphStore> {
        &self.graph
    }

    #[cfg(test)]
    pub(crate) fn last_used(&self, listener: &str) -> Option<DateTime<Utc>> {
        self.indexes
            .lock()
            .iter()
            .find(|kept| kept.listener.eq_ignore_ascii_case(listener))
            .map(|kept| kept.used)
    }

    /// Whether the smart radio is on and the listener's index is missing, older than
    /// [`INDEX_MAX_AGE`], or older than [`INDEX_MIN_AGE`] with the library changed since.
    pub fn stale(&self, listener: &str, now: DateTime<Utc>) -> bool {
        let on = self.graph().is_some();
        let version = self.library_version();
        let mut indexes = self.indexes.lock();
        let gone = self.prune(&mut indexes, now);
        let old = indexes
            .iter()
            .find(|kept| kept.listener.eq_ignore_ascii_case(listener))
            .is_none_or(|kept| {
                let age = now - kept.index.built;
                age > INDEX_MAX_AGE || (kept.index.library_version != version && age > INDEX_MIN_AGE)
            });
        drop(indexes);
        drop(gone);
        on && old
    }

    /// Whether a radio for `seed_song` should start a fresh walk: the index is [`Self::stale`],
    /// or it is older than [`INDEX_MIN_AGE`] and lacks the seed, a song newer than it. A seed it
    /// leaves out (one star), or one past the songs a capped walk read, never starts a walk.
    pub fn needs_rebuild(&self, listener: &str, seed_song: Option<&str>, now: DateTime<Utc>) -> bool {
        if self.stale(listener, now) {
            return true;
        }
        seed_song.is_some_and(|id| {
            self.index(listener, now).is_some_and(|index| {
                !index.contains(id)
                    && !index.left_out(id)
                    && !index.truncated()
                    && now - index.built > INDEX_MIN_AGE
            })
        })
    }

    /// How many library walks have started since the server started.
    pub fn walks_started(&self) -> usize {
        self.walks.load(Ordering::Relaxed)
    }

    /// The build slot, unless an index is being built already.
    pub fn begin_build(&self) -> Option<BuildSlot> {
        self.building
            .clone()
            .try_acquire_owned()
            .ok()
            .map(|permit| BuildSlot { _permit: permit })
    }

    /// Puts the listener's new index in place of their old one. A radio's index then drops the
    /// least recently used others until at most [`MAX_INDEXES`] hold at most the byte budget
    /// ([`MAX_INDEXED_BYTES`]); a mix's index replaces theirs or takes free room only when it fits
    /// without dropping another listener's, and otherwise leaves their old one in place. A mix's
    /// index is no use of it: it keeps their old one's last use, and one no radio has ever used
    /// goes after [`INDEX_MAX_AGE`], when it would be stale anyway. True when it was kept.
    pub fn install(
        &self,
        listener: &str,
        index: Arc<LibraryIndex>,
        now: DateTime<Utc>,
        builder: Builder,
    ) -> bool {
        let mut indexes = self.indexes.lock();
        let mut gone = self.prune(&mut indexes, now);
        let mine = |kept: &Kept| kept.listener.eq_ignore_ascii_case(listener);
        let others = indexes.iter().filter(|kept| !mine(kept));
        let (count, bytes) = others.fold((1, index.heap_bytes()), |(count, bytes), kept| {
            (count + 1, bytes + kept.index.heap_bytes())
        });
        if builder == Builder::Mix && (count > MAX_INDEXES || bytes > self.byte_budget) {
            drop(indexes);
            drop(gone);
            return false;
        }
        let old: Vec<Kept> = indexes.extract_if(.., |kept| mine(kept)).collect();
        let used = match builder {
            Builder::Radio => now,
            Builder::Mix => old
                .first()
                .map_or(now - (INDEX_IDLE - INDEX_MAX_AGE), |old| old.used),
        };
        gone.extend(old);
        indexes.sort_by_key(|kept| std::cmp::Reverse(kept.used));
        indexes.insert(
            0,
            Kept {
                listener: listener.to_string(),
                index,
                used,
            },
        );
        while indexes.len() > 1
            && (indexes.len() > MAX_INDEXES || Self::bytes_of(&indexes) > self.byte_budget)
        {
            gone.extend(indexes.pop());
        }
        drop(indexes);
        drop(gone);
        true
    }

    fn bytes_of(indexes: &[Kept]) -> usize {
        indexes.iter().map(|kept| kept.index.heap_bytes()).sum()
    }

    pub fn len(&self) -> usize {
        self.indexes.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.indexes.lock().is_empty()
    }

    /// The bytes every kept index holds together, the shared links left out.
    pub fn bytes_held(&self) -> usize {
        Self::bytes_of(&self.indexes.lock())
    }

    /// Whether the listener's library may be walked now: not within [`FAILED_WALK_PAUSE`] of a
    /// walk of theirs that failed or read no song, unless the library that had none has changed
    /// since.
    fn may_walk(&self, listener: &str, now: DateTime<Utc>) -> bool {
        let version = self.library_version();
        !self.pauses.lock().iter().any(|pause| {
            pause.listener.eq_ignore_ascii_case(listener)
                && now - pause.since < FAILED_WALK_PAUSE
                && match pause.end {
                    WalkEnd::Failed => true,
                    WalkEnd::Empty(then) => then == version,
                }
        })
    }

    /// Keeps the listener's next walk off for [`FAILED_WALK_PAUSE`]; past [`MAX_PAUSES`] the
    /// oldest pause ends early.
    fn pause(&self, listener: &str, end: WalkEnd, now: DateTime<Utc>) {
        let mut pauses = self.pauses.lock();
        pauses.retain(|pause| {
            now - pause.since < FAILED_WALK_PAUSE && !pause.listener.eq_ignore_ascii_case(listener)
        });
        if pauses.len() >= MAX_PAUSES {
            pauses.remove(0);
        }
        pauses.push(Pause {
            listener: listener.to_string(),
            since: now,
            end,
        });
    }

    /// Starts a walk of the listener's library, a page at a time, that installs a fresh index; None
    /// when an index is being built already, and for a minute after a walk of theirs that failed or
    /// read no song ([`FAILED_WALK_PAUSE`]). The build slot is taken before this returns, so
    /// [`Self::index_soon`] waits for the walk. A walk that fails part way keeps the index they have.
    pub fn rebuild(
        self: &Arc<Self>,
        listener: &str,
        proxy: &SubsonicProxyService,
        auth: &IndexMap<String, String>,
    ) -> Option<JoinHandle<()>> {
        if !self.may_walk(listener, Utc::now()) {
            return None;
        }
        let slot = self.begin_build()?;
        let (radio, listener, proxy, auth) =
            (self.clone(), listener.to_string(), proxy.clone(), auth.clone());
        Some(tokio::spawn(async move {
            radio.walk_and_install(&listener, &proxy, &auth).await;
            drop(slot);
        }))
    }

    async fn walk_and_install(
        &self,
        listener: &str,
        proxy: &SubsonicProxyService,
        auth: &IndexMap<String, String>,
    ) {
        self.walks.fetch_add(1, Ordering::Relaxed);
        let version = self.library_version();
        let Some(walked) = walk_capped(proxy, auth, MAX_INDEXED_SONGS).await else {
            debug!("Library radio: the library walk for {listener} did not finish, so the index stays");
            self.pause(listener, WalkEnd::Failed, Utc::now());
            return;
        };
        if walked.rows.is_empty() {
            debug!("Library radio: the library walk for {listener} read no songs, so no index is kept");
            self.pause(listener, WalkEnd::Empty(version), Utc::now());
            return;
        }
        if self
            .build_and_install(listener, walked, version, Builder::Radio)
            .await
            .is_none()
        {
            debug!("Library radio: no index was made for {listener}");
            self.pause(listener, WalkEnd::Failed, Utc::now());
        }
    }

    /// The listener's index from `rows`, a whole library a mix refresh walked with the library at
    /// `version` (read before that walk); kept for their radio only if it fits without dropping
    /// another listener's. Waits up to `wait` for a running build, and not past `cancel`. None
    /// without a graph or a song, or when the wait ran out.
    pub async fn index_rows(
        &self,
        listener: &str,
        rows: Vec<IndexRow>,
        version: u64,
        cancel: &CancellationToken,
        wait: Duration,
    ) -> Option<Arc<LibraryIndex>> {
        let _permit = tokio::select! {
            permit = tokio::time::timeout(wait, self.building.acquire()) => permit.ok()?.ok()?,
            () = cancel.cancelled() => return None,
        };
        let walked = Walked {
            rows,
            truncated: false,
        };
        self.build_and_install(listener, walked, version, Builder::Mix)
            .await
    }

    /// The listener's new index, installed. None without a graph, and for a walk that read no
    /// song: Octo's own library answers with none until it has its database, and an empty index
    /// kept for that would hold their radio back long after.
    async fn build_and_install(
        &self,
        listener: &str,
        walked: Walked,
        version: u64,
        builder: Builder,
    ) -> Option<Arc<LibraryIndex>> {
        if walked.rows.is_empty() {
            return None;
        }
        let view = self.graph()?;
        let held = self
            .links
            .lock()
            .upgrade()
            .filter(|links| links.sha256() == view.sha256());
        let plays: Vec<Play> = self
            .plays
            .get()
            .map(|store| {
                store
                    .get_user(listener)
                    .plays
                    .into_iter()
                    .filter(|play| play.is_local && !play.song_id.is_empty())
                    .take(MAX_PLAYS_READ)
                    .map(|play| (play.song_id, play.played_at_utc))
                    .collect()
            })
            .unwrap_or_default();
        let started = std::time::Instant::now();
        let built = tokio::task::spawn_blocking(move || {
            let links = match held {
                Some(links) => links,
                None => Arc::new(view.links()?),
            };
            Some(Arc::new(LibraryIndex::build(
                walked.rows,
                walked.truncated,
                &plays,
                &view,
                links,
                version,
                Utc::now(),
            )))
        })
        .await
        .ok()
        .flatten()?;
        *self.links.lock() = Arc::downgrade(&built.links);
        let (by_recording, by_artist) = built.known();
        let kept = self.install(listener, built.clone(), Utc::now(), builder);
        info!(
            "Library radio: indexed {} songs for {listener} ({by_recording} by song, {by_artist} by artist) in {} ms{}",
            built.len(),
            started.elapsed().as_millis(),
            if kept { "" } else { ", used for this refresh only" }
        );
        Some(built)
    }
}

/// Every song of the listener's library as they see it, [`WALK_PAGE`] at a time, up to
/// `max_songs`, reading at most twice that many rows; None when an answer could not be
/// read. A page of nothing but songs already read ends the walk: the server has no more pages to
/// give. A page that only starts with some is a library that gained a song while it was read.
pub async fn walk_capped(
    proxy: &SubsonicProxyService,
    auth: &IndexMap<String, String>,
    max_songs: usize,
) -> Option<Walked> {
    let mut rows: Vec<IndexRow> = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    let mut offset = 0usize;
    let mut truncated = false;
    loop {
        let mut parameters = auth.clone();
        parameters.shift_remove("id");
        parameters.shift_remove("musicFolderId");
        parameters.insert("query".into(), "\"\"".into());
        parameters.insert("songCount".into(), WALK_PAGE.to_string());
        parameters.insert("songOffset".into(), offset.to_string());
        parameters.insert("albumCount".into(), "0".into());
        parameters.insert("artistCount".into(), "0".into());
        parameters.insert("f".into(), "json".into());
        let answer = proxy.relay_safe("rest/search3", &parameters).await?;
        let page = read_page(&answer.body)?;
        if !page.is_empty() && page.iter().all(|row| seen.contains(&hash64(&row.id))) {
            warn!("Library radio: the library repeated a page at song {offset}, so the walk stops there");
            break;
        }
        let full = page.len() >= WALK_PAGE;
        offset += page.len();
        for row in page {
            if seen.insert(hash64(&row.id)) {
                rows.push(row);
            }
        }
        if !full {
            break;
        }
        if rows.len() >= max_songs || offset >= 2 * max_songs {
            info!(
                "Library radio read the first {} songs of a bigger library",
                rows.len().min(max_songs)
            );
            truncated = true;
            break;
        }
    }
    rows.truncate(max_songs);
    Some(Walked { rows, truncated })
}

/// One search3 page's songs; None when the answer is not a readable success.
pub fn read_page(body: &[u8]) -> Option<Vec<IndexRow>> {
    let document: Value = serde_json::from_slice(body).ok()?;
    let response = document.get("subsonic-response")?;
    if response.get("status").and_then(Value::as_str) != Some("ok") {
        return None;
    }
    let Some(songs) = response
        .get("searchResult3")
        .and_then(|search| search.get("song"))
    else {
        return Some(Vec::new());
    };
    Some(
        songs
            .as_array()?
            .iter()
            .filter_map(|song| Node::parse(&song.to_string()).ok())
            .filter_map(|song| IndexRow::of_node(&song))
            .collect(),
    )
}

#[cfg(test)]
#[path = "library_radio_tests.rs"]
mod tests;
