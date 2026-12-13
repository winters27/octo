//! What one person's songs carry in a move: every mark and play a source holds for a song,
//! joined into one, and the plays rolled up onto albums and artists the way a live play counts.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use octo_store::Store;

use super::super::model::{AnnotationKind, SourceAnnotation, SourcePlayEvent};
use super::super::sources::dates;
use crate::services::user_data::{ItemType, UserAnnotation, UserDataService, format_utc};

/// Everything a source says one person did with a song.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SongMark {
    pub track_idx: usize,
    pub starred: bool,
    pub starred_utc: Option<String>,
    pub rating: i32,
    pub plays: i64,
    pub last_played: Option<String>,
    /// Songs with the same value share one play count at the source.
    pub shared_count: Option<String>,
}

#[derive(Default)]
struct Marks {
    marks: Vec<SongMark>,
    slots: HashMap<usize, usize>,
}

impl Marks {
    fn of(&mut self, track_idx: usize) -> &mut SongMark {
        let slot = *self.slots.entry(track_idx).or_insert_with(|| {
            self.marks.push(SongMark {
                track_idx,
                ..Default::default()
            });
            self.marks.len() - 1
        });
        &mut self.marks[slot]
    }
}

/// Joins the marks and the dated plays of each song. A source that gives both a count and dated
/// plays means the same plays twice, so the larger counts.
pub(super) fn song_marks<'a>(
    annotations: impl Iterator<Item = &'a SourceAnnotation>,
    events: impl Iterator<Item = &'a SourcePlayEvent>,
) -> Vec<SongMark> {
    let mut joined = Marks::default();
    for ann in annotations.filter(|ann| ann.kind == AnnotationKind::Song) {
        let mark = joined.of(ann.track_idx);
        mark.starred |= ann.starred;
        mark.starred_utc = earliest(mark.starred_utc.take(), ann.starred_utc.clone());
        mark.rating = mark.rating.max(ann.rating);
        mark.plays = mark.plays.saturating_add(ann.play_count.max(0));
        mark.last_played = mark.last_played.take().max(ann.last_played_utc.clone());
        mark.shared_count = mark.shared_count.take().or_else(|| ann.source_item_id.clone());
    }
    let mut seen: HashSet<(usize, &str)> = HashSet::new();
    let mut dated: HashMap<usize, i64> = HashMap::new();
    for event in events {
        if seen.insert((event.track_idx, event.played_utc.as_str())) {
            *dated.entry(event.track_idx).or_default() += 1;
            let mark = joined.of(event.track_idx);
            mark.last_played = mark.last_played.take().max(Some(event.played_utc.clone()));
        }
    }
    for (track_idx, plays) in dated {
        let mark = joined.of(track_idx);
        mark.plays = mark.plays.max(plays);
    }
    joined.marks
}

pub(super) fn earliest(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Days for favorites the source gives none for. They keep the order the source lists them in,
/// newest first and a second apart, and sit behind the ones it does date.
pub(super) struct FavoriteDays {
    next: DateTime<Utc>,
}

impl FavoriteDays {
    pub fn new<'a>(now: DateTime<Utc>, dated: impl Iterator<Item = &'a str>) -> Self {
        let oldest = dated.filter_map(dates::parse).min();
        Self {
            next: oldest.map_or(now, |day| now.min(day - Duration::seconds(1))),
        }
    }

    pub fn take(&mut self) -> String {
        let day = format_utc(self.next);
        self.next -= Duration::seconds(1);
        day
    }
}

/// The album and artists each song of the library sits under.
#[derive(Debug, Default)]
pub(super) struct SongPlaces {
    rows: Vec<SongPlace>,
    by_song: HashMap<String, usize>,
}

#[derive(Debug)]
struct SongPlace {
    song: String,
    album: Option<String>,
    artist: Option<String>,
    album_artist: Option<String>,
}

impl SongPlaces {
    pub async fn read(store: &Store) -> Result<Self, String> {
        let rows = store
            .read(|conn| {
                conn.prepare(
                    "SELECT s.id, al.id, NULLIF(s.artist_id, ''), NULLIF(s.album_artist_id, '')
                     FROM song s LEFT JOIN album al ON al.ak = s.album_fk",
                )?
                .query_map([], |row| {
                    Ok(SongPlace {
                        song: row.get(0)?,
                        album: row.get(1)?,
                        artist: row.get(2)?,
                        album_artist: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .map_err(|e| e.to_string())?;
        let by_song = rows
            .iter()
            .enumerate()
            .map(|(at, row)| (row.song.clone(), at))
            .collect();
        Ok(Self { rows, by_song })
    }

    fn of(&self, song: &str) -> Option<&SongPlace> {
        self.by_song.get(song).map(|&at| &self.rows[at])
    }

    pub fn album_of(&self, song: &str) -> Option<&str> {
        self.of(song)?.album.as_deref()
    }

    pub fn album_artist_of(&self, song: &str) -> Option<&str> {
        self.of(song)?.album_artist.as_deref()
    }
}

/// Gives the albums and artists of `songs` at least the plays their songs add up to, for a
/// person whose song counts were just brought over. Answers why it couldn't.
pub(super) async fn roll_up_plays(
    user_data: &UserDataService,
    places: &SongPlaces,
    user: &str,
    songs: &HashSet<String>,
) -> Result<(), String> {
    if songs.is_empty() {
        return Ok(());
    }
    let played = user_data
        .annotations_map(user, ItemType::Song)
        .await
        .map_err(|e| e.to_string())?;
    for (item_type, holder) in [
        (ItemType::Album, album_holding as Holder),
        (ItemType::Artist, artist_holding as Holder),
    ] {
        let sums = sums_by(places, songs, &played, holder);
        raise_counts(user_data, user, item_type, sums).await?;
    }
    Ok(())
}

type Holder = fn(&SongPlace) -> Option<&str>;
type Sums = HashMap<String, (i64, Option<String>)>;

fn album_holding(place: &SongPlace) -> Option<&str> {
    place.album.as_deref()
}

fn artist_holding(place: &SongPlace) -> Option<&str> {
    place.artist.as_deref()
}

/// The plays of every song under each album or artist one of `songs` is in.
fn sums_by(
    places: &SongPlaces,
    songs: &HashSet<String>,
    played: &HashMap<String, UserAnnotation>,
    holder: Holder,
) -> Sums {
    let touched: HashSet<&str> = songs
        .iter()
        .filter_map(|song| places.of(song))
        .filter_map(holder)
        .collect();
    let mut sums = Sums::new();
    for place in &places.rows {
        if let Some(id) = holder(place).filter(|id| touched.contains(id))
            && let Some(plays) = played.get(&place.song).filter(|ann| ann.play_count > 0)
        {
            let sum = sums.entry(id.to_string()).or_default();
            sum.0 = sum.0.saturating_add(plays.play_count);
            sum.1 = sum.1.take().max(plays.last_played_utc.clone());
        }
    }
    sums
}

async fn raise_counts(
    user_data: &UserDataService,
    user: &str,
    item_type: ItemType,
    sums: Sums,
) -> Result<(), String> {
    let held = user_data
        .annotations_map(user, item_type)
        .await
        .map_err(|e| e.to_string())?;
    let raised: Vec<UserAnnotation> = sums
        .into_iter()
        .map(|(id, (plays, last_played))| {
            let held = held.get(&id);
            UserAnnotation {
                item_id: id,
                starred: held.is_some_and(|held| held.starred),
                starred_utc: held.and_then(|held| held.starred_utc.clone()),
                rating: held.map_or(0, |held| held.rating),
                play_count: plays.max(held.map_or(0, |held| held.play_count)),
                last_played_utc: last_played.max(held.and_then(|held| held.last_played_utc.clone())),
            }
        })
        .collect();
    user_data
        .upsert_annotations_batch(user, item_type, &raised)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(track_idx: usize, played_utc: &str) -> SourcePlayEvent {
        SourcePlayEvent {
            username: None,
            track_idx,
            played_utc: played_utc.to_string(),
        }
    }

    #[test]
    fn dated_plays_count_once_and_never_on_top_of_the_count_that_holds_them() {
        let counted = SourceAnnotation {
            play_count: 5,
            ..Default::default()
        };
        let events = [
            event(0, "2024-01-01T00:00:00Z"),
            event(0, "2024-01-02T00:00:00Z"),
            event(1, "2024-01-03T00:00:00Z"),
            event(1, "2024-01-03T00:00:00Z"),
            event(1, "2024-01-04T00:00:00Z"),
        ];
        let marks = song_marks([&counted].into_iter(), events.iter());
        assert_eq!((marks[0].plays, marks[1].plays), (5, 2));
        assert_eq!(marks[0].last_played.as_deref(), Some("2024-01-02T00:00:00Z"));
        assert_eq!(marks[1].last_played.as_deref(), Some("2024-01-04T00:00:00Z"));
    }

    #[test]
    fn undated_favorites_keep_their_order_behind_the_dated_ones() {
        let now = dates::parse("2026-12-01T00:00:00Z").expect("a date");
        let mut alone = FavoriteDays::new(now, std::iter::empty());
        assert_eq!(
            [alone.take(), alone.take()],
            ["2026-12-01T00:00:00.000Z", "2026-11-30T23:59:59.000Z"]
        );
        let dated = ["2020-05-01T00:00:10Z", "2021-01-01T00:00:00Z"];
        let mut behind = FavoriteDays::new(now, dated.into_iter());
        assert_eq!(behind.take(), "2020-05-01T00:00:09.000Z");
    }
}
