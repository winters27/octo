//! Made for you: the picking behind New Releases, Rediscover and Deep Cuts. Everything here
//! reads one walk of a listener's library, as that listener sees it, so each song carries their
//! own playCount, played (last played), starred and userRating. Pure, so it is tested without a
//! server; the walk and the catalog calls live in the `octo` crate's
//! `services::library::generated_playlist_service` and `services::library::new_releases_builder`.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Months, NaiveDate, NaiveDateTime, TimeDelta, Utc};
use indexmap::IndexMap;

use super::generated_playlist_service::{SongNames, compare_ordinal, int_of, str_of};
use crate::common::SongIdentity;
use crate::common::dotnet::to_lower_invariant;
use crate::common::dotnet_random::DotnetRandom;
use crate::json::dom::Node;
use crate::metadata::deezer_metadata_service::{AlbumHit, AlbumTrack};
use crate::settings::ExplicitFilter;

pub const NEW_RELEASES_KIND: &str = "newReleases";
pub const REDISCOVER_KIND: &str = "rediscover";
pub const DEEP_CUTS_KIND: &str = "deepCuts";

/// Liked Songs: every song the listener hearted, newest first. Read from Navidrome whenever it
/// is opened, never drawn, so it is not one of [`KINDS`].
pub const LIKED_KIND: &str = "liked";

/// The three, in the order they are listed: newest first, then what is old to you.
pub const KINDS: [&str; 3] = [NEW_RELEASES_KIND, REDISCOVER_KIND, DEEP_CUTS_KIND];

pub const TRACK_COUNT: usize = 50;
pub const REDISCOVER_PER_ARTIST: i32 = 3;
pub const DEEP_CUTS_PER_ARTIST: i32 = 4;
pub const DEEP_CUT_ARTISTS: usize = 15;
pub const SONGS_PER_RELEASE: usize = 3;
const REDISCOVER_POOL: usize = 150;
const LOVED_PLAYS: i32 = 3;
const LOVED_RATING: i32 = 4;

pub fn name(kind: &str) -> &str {
    match kind {
        NEW_RELEASES_KIND => "New Releases",
        REDISCOVER_KIND => "Rediscover",
        DEEP_CUTS_KIND => "Deep Cuts",
        _ => kind,
    }
}

pub fn is_for_you(kind: &str) -> bool {
    KINDS.contains(&kind)
}

/// An artist of the library by how much the listener plays them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopArtist {
    pub key: String,
    pub name: String,
    pub plays: i32,
    pub hearts: i32,
    pub songs: i32,
}

impl TopArtist {
    pub fn new(key: &str, name: &str, plays: i32, hearts: i32, songs: i32) -> Self {
        Self {
            key: key.to_string(),
            name: name.to_string(),
            plays,
            hearts,
            songs,
        }
    }
}

/// The listener's most-played artists: plays summed per artist. Someone with no plays yet is
/// read by their hearts, then by how much of each artist they keep. "Various Artists" is
/// nobody's favorite artist.
pub fn top_artists(songs: &[Node], count: usize) -> Vec<TopArtist> {
    let various = SongIdentity::key("Various Artists");
    // Grouped in the order each artist is first seen.
    let mut groups: IndexMap<String, Vec<&Node>> = IndexMap::new();
    for song in songs {
        groups.entry(artist_key(song)).or_default().push(song);
    }
    let artists: Vec<TopArtist> = groups
        .into_iter()
        .map(|(key, group)| {
            // The name the group's songs use most, the first in ordinal order of equals.
            let mut names: IndexMap<&str, usize> = IndexMap::new();
            for name in group
                .iter()
                .map(|song| str_of(song, "artist").unwrap_or(""))
                .filter(|name| !name.is_empty())
            {
                *names.entry(name).or_default() += 1;
            }
            let mut ranked: Vec<(&str, usize)> = names.into_iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| compare_ordinal(a.0, b.0)));
            TopArtist {
                key,
                name: ranked
                    .first()
                    .map(|(name, _)| name.to_string())
                    .unwrap_or_default(),
                plays: group
                    .iter()
                    .fold(0i32, |sum, song| sum.wrapping_add(int_of(song, "playCount"))),
                hearts: group.iter().filter(|song| is_starred(song)).count() as i32,
                songs: group.len() as i32,
            }
        })
        .filter(|artist| !artist.name.is_empty() && SongIdentity::key(&artist.name) != various)
        .collect();
    // Only artists the listener played or hearted are theirs; an artist they never touched is
    // never one of "your artists", however few they have. Someone with no plays or hearts at
    // all gets the library's biggest artists, so a new listener still has lists.
    let theirs: Vec<TopArtist> = artists
        .iter()
        .filter(|artist| artist.plays > 0 || artist.hearts > 0)
        .cloned()
        .collect();
    let mut ranked = if theirs.is_empty() { artists } else { theirs };
    let by_plays = ranked.iter().any(|artist| artist.plays > 0 || artist.hearts > 0);
    ranked.sort_by(|a, b| {
        let first = if by_plays {
            b.plays
                .cmp(&a.plays)
                .then_with(|| b.hearts.cmp(&a.hearts))
                .then_with(|| b.songs.cmp(&a.songs))
        } else {
            b.songs.cmp(&a.songs)
        };
        first.then_with(|| compare_ordinal(&a.name, &b.name))
    });
    ranked.truncate(count);
    ranked
}

/// The songs of one walk by artist, worked out once so that the songs of many artists are found
/// without reading every song again. Positions are into the walk it was built from, which every
/// call that takes it must be given.
#[derive(Debug, Clone, Default)]
pub struct ArtistIndex {
    /// Each song's [`artist_key`], by position.
    keys: Vec<String>,
    /// The positions of each [`artist_key`]'s songs, in library order.
    by_key: HashMap<String, Vec<usize>>,
    /// The positions of the songs carrying each loose artist value, in library order, each once.
    by_value: HashMap<String, Vec<usize>>,
}

impl ArtistIndex {
    /// Every song of `songs` by its artist key and by the loose key of each artist value it
    /// carries: its `artist`, the first artist that credit names, and every name in its
    /// `artists`.
    pub fn new(songs: &[Node]) -> Self {
        let mut index = Self {
            keys: Vec::with_capacity(songs.len()),
            ..Self::default()
        };
        for (at, song) in songs.iter().enumerate() {
            let key = artist_key(song);
            index.by_key.entry(key.clone()).or_default().push(at);
            index.keys.push(key);
            let mut values: Vec<String> = Vec::new();
            if let Some(artist) = str_of(song, "artist").filter(|artist| !artist.is_empty()) {
                values.push(artist.to_string());
                values.push(SongIdentity::primary_artist(artist));
            }
            if let Some(Node::Array(artists)) = song.get("artists") {
                values.extend(
                    artists
                        .iter()
                        .filter_map(|artist| str_of(artist, "name"))
                        .map(str::to_string),
                );
            }
            for value in values {
                let loose = SongIdentity::loose_key(&value);
                if loose.is_empty() {
                    continue;
                }
                let positions = index.by_value.entry(loose).or_default();
                if positions.last() != Some(&at) {
                    positions.push(at);
                }
            }
        }
        index
    }

    /// How many songs the walk it was built from has.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The positions of the songs by any of `names`, matched loosely, in library order.
    fn positions_by_artists(&self, names: &[String]) -> Vec<usize> {
        let wanted: HashSet<String> = names
            .iter()
            .map(|name| SongIdentity::loose_key(name))
            .filter(|key| !key.is_empty())
            .collect();
        let mut positions: Vec<usize> = wanted
            .iter()
            .filter_map(|key| self.by_value.get(key))
            .flatten()
            .copied()
            .collect();
        positions.sort_unstable();
        positions.dedup();
        positions
    }
}

/// The library songs by any of `names`, matched by [`SongIdentity::loose_key`] on each artist
/// value a song carries: its `artist`, the first artist that credit names, and every name in
/// its `artists`. In library order.
pub fn songs_by_artists<'a>(songs: &'a [Node], names: &[String]) -> Vec<&'a Node> {
    songs_by_artists_in(songs, &ArtistIndex::new(songs), names)
}

/// [`songs_by_artists`] read from `index`, built from `songs`.
pub fn songs_by_artists_in<'a>(songs: &'a [Node], index: &ArtistIndex, names: &[String]) -> Vec<&'a Node> {
    debug_assert_eq!(index.len(), songs.len());
    index
        .positions_by_artists(names)
        .into_iter()
        .filter_map(|at| songs.get(at))
        .collect()
}

/// An artist mix's songs: a seeded draw of `count`, half the artist's own songs and half songs
/// by `similar` artists in the library, at most `max_per_artist` by any one of those. When one
/// half cannot fill its share the other fills the rest, and the shorter half is spread evenly
/// through the longer; with no similar artist's song in the library the mix is the artist's own
/// songs alone. The cap never applies to the artist themself. `artist` is the artist's key in
/// the walk ([`artist_key`]).
pub fn artist_mix(
    songs: &[Node],
    artist: &str,
    similar: &[String],
    count: usize,
    max_per_artist: i32,
    seed: i32,
) -> Vec<Node> {
    artist_mix_in(
        songs,
        &ArtistIndex::new(songs),
        artist,
        similar,
        count,
        max_per_artist,
        seed,
    )
}

/// The two seeded draws an artist mix takes its songs from: all the artist's own songs, and up
/// to `count` songs by `similar` artists, at most `max_per_artist` by any one of those. One copy
/// of each song across the two, and none the listener rated one star.
pub struct ArtistMixDraws {
    pub own: Vec<Node>,
    pub others: Vec<Node>,
}

/// [`ArtistMixDraws`] read from `index`, built from `songs`.
pub fn artist_mix_draws(
    songs: &[Node],
    index: &ArtistIndex,
    artist: &str,
    similar: &[String],
    count: usize,
    max_per_artist: i32,
    seed: i32,
) -> ArtistMixDraws {
    debug_assert_eq!(index.len(), songs.len());
    let own: Vec<&Node> = index
        .by_key
        .get(artist)
        .into_iter()
        .flatten()
        .filter_map(|at| songs.get(*at))
        .filter(|song| !one_starred(song))
        .collect();
    let own = draw(&own, own.len(), i32::MAX, seed);
    let names = SongNames::of(&own);
    let others: Vec<&Node> = index
        .positions_by_artists(similar)
        .into_iter()
        .filter(|at| index.keys.get(*at).is_some_and(|key| key != artist))
        .filter_map(|at| songs.get(at))
        .filter(|song| !one_starred(song) && !names.holds(song))
        .collect();
    let others = draw(&others, count, max_per_artist, seed.wrapping_add(1));
    ArtistMixDraws { own, others }
}

/// [`artist_mix`] read from `index`, built from `songs`.
pub fn artist_mix_in(
    songs: &[Node],
    index: &ArtistIndex,
    artist: &str,
    similar: &[String],
    count: usize,
    max_per_artist: i32,
    seed: i32,
) -> Vec<Node> {
    let ArtistMixDraws { own, others } =
        artist_mix_draws(songs, index, artist, similar, count, max_per_artist, seed);
    let own_share = if others.is_empty() {
        count
    } else {
        count.div_ceil(2)
    };
    let mut own_taken = own.len().min(own_share);
    let others_taken = others.len().min(count - own_taken);
    own_taken = own.len().min(count - others_taken);
    let own: Vec<Node> = own.into_iter().take(own_taken).collect();
    let others: Vec<Node> = others.into_iter().take(others_taken).collect();
    if own.len() >= others.len() {
        spread_evenly(own, others)
    } else {
        spread_evenly(others, own)
    }
}

/// `spread` placed evenly through `base`, each list keeping its order.
pub fn spread_evenly<T>(base: Vec<T>, spread: Vec<T>) -> Vec<T> {
    let total = base.len() + spread.len();
    let wanted = spread.len();
    let (mut base, mut spread) = (base.into_iter(), spread.into_iter());
    let mut out = Vec::with_capacity(total);
    for at in 0..total {
        let spread_here = (at + 1) * wanted / total > at * wanted / total;
        let next = if spread_here {
            spread.next().or_else(|| base.next())
        } else {
            base.next().or_else(|| spread.next())
        };
        out.extend(next);
    }
    out
}

/// The most of an artist's own songs a topped-up artist mix holds: one song in this many.
pub const TOP_UP_ARTIST_SHARE: usize = 3;

/// An artist mix Octo's own radio drew (`drawn`), topped up toward `count` from `draws`: first
/// the songs by similar artists it left out (at most `max_per_artist` by any one across the
/// mix), spread evenly through it, then the artist's own songs while they stay at most one in
/// [`TOP_UP_ARTIST_SHARE`], each between two other artists' songs and as far from the artist's
/// others as the mix allows. No song joins beside another copy of it. A mix that cannot place
/// one more apart stays short.
pub fn top_up_artist_mix(
    drawn: Vec<Node>,
    draws: &ArtistMixDraws,
    artist: &str,
    count: usize,
    max_per_artist: i32,
) -> Vec<Node> {
    let id = |song: &Node| str_of(song, "id").unwrap_or_default().to_string();
    let taken: HashSet<String> = drawn.iter().map(id).collect();
    let mut names = SongNames::of(&drawn);
    let most = usize::try_from(max_per_artist).unwrap_or(0);
    let mut per_artist: HashMap<String, usize> = HashMap::new();
    for song in &drawn {
        *per_artist.entry(artist_key(song)).or_insert(0) += 1;
    }
    let mut others: Vec<Node> = Vec::new();
    for song in &draws.others {
        if drawn.len() + others.len() >= count {
            break;
        }
        let held = per_artist.entry(artist_key(song)).or_insert(0);
        if taken.contains(&id(song)) || *held >= most || !names.take(song) {
            continue;
        }
        *held += 1;
        others.push(song.clone());
    }
    let mut own_count = drawn.iter().filter(|song| artist_key(song) == artist).count();
    let mut length = drawn.len() + others.len();
    let mut own: Vec<Node> = Vec::new();
    for song in &draws.own {
        if length >= count || (own_count + 1) * TOP_UP_ARTIST_SHARE > length + 1 {
            break;
        }
        if taken.contains(&id(song)) || !names.take(song) {
            continue;
        }
        own.push(song.clone());
        own_count += 1;
        length += 1;
    }
    let base = if others.is_empty() {
        drawn
    } else {
        spread_evenly(drawn, others)
    };
    place_apart(base, own, artist)
}

/// The fewest songs a topped-up artist mix stands on its own with.
pub const TOP_UP_FEWEST: usize = 10;

/// `mix` as it is from [`TOP_UP_FEWEST`] songs up; a shorter one filled to that many with the
/// artist's `own` songs, the shorter side spread evenly through the longer, and no song beside
/// another copy of it.
pub fn fill_short_artist_mix(mix: Vec<Node>, own: Vec<Node>, artist: &str) -> Vec<Node> {
    if mix.len() >= TOP_UP_FEWEST {
        return mix;
    }
    let others: Vec<Node> = mix
        .into_iter()
        .filter(|song| artist_key(song) != artist)
        .collect();
    let mut names = SongNames::of(&others);
    let wanted = TOP_UP_FEWEST.saturating_sub(others.len());
    let own: Vec<Node> = own
        .into_iter()
        .filter(|song| names.take(song))
        .take(wanted)
        .collect();
    if own.len() >= others.len() {
        spread_evenly(own, others)
    } else {
        spread_evenly(others, own)
    }
}

/// Each of `own` (the artist's songs) put into `mix` where neither neighbor is the artist and
/// the nearest of the artist's songs is farthest, the earliest such place on a tie; stops at
/// the first that has no such place.
fn place_apart(mut mix: Vec<Node>, own: Vec<Node>, artist: &str) -> Vec<Node> {
    for song in own {
        let mine: Vec<bool> = mix.iter().map(|other| artist_key(other) == artist).collect();
        let slots = mine.len();
        let mut ahead = vec![0usize; slots + 1];
        let mut next_own = None;
        for at in (0..=slots).rev() {
            if at < slots && mine[at] {
                next_own = Some(at);
            }
            ahead[at] = next_own.map_or(slots - at, |own_at| own_at - at);
        }
        let mut best: Option<(usize, usize)> = None;
        let mut last_own: Option<usize> = None;
        for at in 0..=slots {
            let free = !(at > 0 && mine[at - 1]) && !(at < slots && mine[at]);
            let back = last_own.map_or(at, |own_at| at - 1 - own_at);
            let room = back.min(ahead[at]);
            if free && best.is_none_or(|(most_room, _)| room > most_room) {
                best = Some((room, at));
            }
            if at < slots && mine[at] {
                last_own = Some(at);
            }
        }
        let Some((_, at)) = best else {
            break;
        };
        mix.insert(at, song);
    }
    mix
}

/// Played often, hearted, or rated 4 or more.
pub fn loved(song: &Node) -> bool {
    int_of(song, "playCount") >= LOVED_PLAYS || is_starred(song) || int_of(song, "userRating") >= LOVED_RATING
}

/// Rated one star: a song the listener never wants drawn for them.
pub fn one_starred(song: &Node) -> bool {
    int_of(song, "userRating") == 1
}

/// Songs the listener loved and has not played for `months`: the best loved first, then a
/// seeded draw from them so the list changes from day to day. A song with no last-played date
/// says nothing about when, so it is left out.
pub fn rediscover(songs: &[Node], now_utc: DateTime<Utc>, months: i32, seed: i32) -> Vec<Node> {
    let before = now_utc
        .checked_sub_months(Months::new(months.max(0) as u32))
        .unwrap_or(DateTime::<Utc>::MIN_UTC);
    let mut pool: Vec<&Node> = songs
        .iter()
        .filter(|song| loved(song) && played(song).is_some_and(|at| at < before))
        .collect();
    pool.sort_by(|a, b| {
        score(b)
            .partial_cmp(&score(a))
            .unwrap_or(Ordering::Equal)
            .then_with(|| compare_ordinal(str_of(a, "id").unwrap_or(""), str_of(b, "id").unwrap_or("")))
    });
    pool.truncate(REDISCOVER_POOL);
    draw(&pool, TRACK_COUNT, REDISCOVER_PER_ARTIST, seed)
}

/// Songs played at most once, from the listener's most-played artists, none of them in
/// Rediscover: the corners of artists they already like.
pub fn deep_cuts(
    songs: &[Node],
    artist_keys: &[String],
    excluded_ids: &HashSet<String>,
    seed: i32,
) -> Vec<Node> {
    let artists: HashSet<&str> = artist_keys.iter().map(String::as_str).collect();
    let mut pool: Vec<&Node> = songs
        .iter()
        .filter(|song| {
            artists.contains(artist_key(song).as_str())
                && int_of(song, "playCount") <= 1
                && str_of(song, "id").is_some_and(|id| !excluded_ids.contains(id))
        })
        .collect();
    pool.sort_by(|a, b| compare_ordinal(str_of(a, "id").unwrap_or(""), str_of(b, "id").unwrap_or("")));
    draw(&pool, TRACK_COUNT, DEEP_CUTS_PER_ARTIST, seed)
}

/// An artist's releases out in the last `weeks` weeks, newest first: albums, EPs and singles,
/// never compilations, never a date still to come, never one with no date.
pub fn recent_releases<'a>(
    releases: impl IntoIterator<Item = &'a AlbumHit>,
    today: NaiveDate,
    weeks: i32,
) -> Vec<AlbumHit> {
    let since = today - TimeDelta::days(7 * i64::from(weeks));
    let mut recent: Vec<(&AlbumHit, NaiveDate)> = releases
        .into_iter()
        .filter_map(|release| release_date(release).map(|date| (release, date)))
        .filter(|(release, date)| {
            *date >= since
                && *date <= today
                && matches!(
                    release.record_type.as_deref().map(to_lower_invariant).as_deref(),
                    Some("album" | "ep" | "single")
                )
        })
        .collect();
    recent.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| compare_ordinal(&a.0.title, &b.0.title))
    });
    recent.into_iter().map(|(release, _)| release.clone()).collect()
}

pub fn release_date(release: &AlbumHit) -> Option<NaiveDate> {
    let text = release.release_date.as_deref()?;
    let head: String = text.chars().take(10).collect();
    if head.chars().count() < 10 {
        return None;
    }
    NaiveDate::parse_from_str(&head, "%Y-%m-%d").ok()
}

/// The songs a release brings to New Releases: a single's or an EP's first few, an album's best
/// by the catalog's popularity, in album order when it gives none.
pub fn pick_tracks(record_type: Option<&str>, tracks: &[AlbumTrack]) -> Vec<AlbumTrack> {
    let mut in_order: Vec<&AlbumTrack> = tracks.iter().collect();
    in_order.sort_by(|a, b| {
        a.disc_number
            .unwrap_or(1)
            .cmp(&b.disc_number.unwrap_or(1))
            .then_with(|| {
                a.track_position
                    .unwrap_or(i32::MAX)
                    .cmp(&b.track_position.unwrap_or(i32::MAX))
            })
    });
    let is_album = record_type.map(to_lower_invariant).as_deref() == Some("album");
    if !is_album || in_order.iter().all(|track| track.rank.is_none()) {
        return in_order.into_iter().take(SONGS_PER_RELEASE).cloned().collect();
    }
    let mut best: Vec<(usize, &AlbumTrack)> = in_order.into_iter().enumerate().collect();
    best.sort_by(|a, b| {
        b.1.rank
            .unwrap_or(-1)
            .cmp(&a.1.rank.unwrap_or(-1))
            .then_with(|| a.0.cmp(&b.0))
    });
    best.truncate(SONGS_PER_RELEASE);
    best.sort_by_key(|(index, _)| *index);
    best.into_iter().map(|(_, track)| track.clone()).collect()
}

/// When the listener last played the song, from Navidrome's `played`.
pub fn played(song: &Node) -> Option<DateTime<Utc>> {
    parse_instant(str_of(song, "played")?)
}

/// An instant in UTC, read from the shapes Navidrome writes: an ISO 8601 instant with its zone,
/// or one without (the server's own time, which in the container is UTC).
fn parse_instant(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(at) = DateTime::parse_from_rfc3339(text.trim()) {
        return Some(at.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d",
    ] {
        if let Ok(at) = NaiveDateTime::parse_from_str(text.trim(), format) {
            return Some(at.and_utc());
        }
        if format == "%Y-%m-%d"
            && let Ok(day) = NaiveDate::parse_from_str(text.trim(), format)
        {
            return day.and_hms_opt(0, 0, 0).map(|at| at.and_utc());
        }
    }
    None
}

fn score(song: &Node) -> f64 {
    f64::from(int_of(song, "playCount"))
        + if is_starred(song) { 5.0 } else { 0.0 }
        + 2.0 * f64::from(int_of(song, "userRating"))
}

/// A seeded shuffle, never more than `max_per_artist` by one artist, and one copy of each song.
pub fn draw(pool: &[&Node], count: usize, max_per_artist: i32, seed: i32) -> Vec<Node> {
    let mut shuffled: Vec<&Node> = pool.to_vec();
    let mut random = DotnetRandom::new(seed);
    for i in (1..shuffled.len()).rev() {
        let j = random.next(i as i32 + 1) as usize;
        shuffled.swap(i, j);
    }
    let mut per_artist: HashMap<String, i32> = HashMap::new();
    let mut names = SongNames::default();
    let mut taken = Vec::new();
    for song in shuffled {
        if taken.len() >= count {
            break;
        }
        let artist = artist_key(song);
        let already = per_artist.get(&artist).copied().unwrap_or(0);
        if already >= max_per_artist || !names.take(song) {
            continue;
        }
        per_artist.insert(artist, already + 1);
        taken.push(song.clone());
    }
    taken
}

/// The listener's artist a song counts for: its artist id, else its artist's name.
pub fn artist_key(song: &Node) -> String {
    match str_of(song, "artistId") {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => SongIdentity::key(str_of(song, "artist").unwrap_or_default()),
    }
}

fn is_starred(song: &Node) -> bool {
    str_of(song, "starred").is_some_and(|text| !text.is_empty())
}

/// Whether the server's explicit filter lets an outside song in, as search and radio apply it.
pub fn explicit_allowed(explicit_content_lyrics: Option<i32>, filter: ExplicitFilter) -> bool {
    match filter {
        ExplicitFilter::CleanOnly => {
            crate::models::domain::explicit_status::clean_only_allows(explicit_content_lyrics)
        }
        ExplicitFilter::ExplicitOnly => explicit_content_lyrics != Some(3),
        _ => true,
    }
}

#[cfg(test)]
#[path = "for_you_lists_tests.rs"]
mod tests;
