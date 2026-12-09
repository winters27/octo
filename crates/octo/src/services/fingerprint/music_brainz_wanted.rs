//! The MusicBrainz questions Wanted asks: artists by name for the watch picker, an artist's id as
//! MusicBrainz has it now (a merged artist answers under its new id, because the client follows
//! the 301), every album and EP an artist is credited on, one release group by id, and the track
//! counts of a release group's releases. Each answer is Found, NotKnown (a 404, or an id
//! MusicBrainz does not take) or Busy (a 503, a timeout, a refusal or an unreadable body: ask again
//! later, change nothing).

use std::time::Duration;

use octo_core::fingerprint::music_brainz_client as pure;
use serde_json::Value;

use super::{Asked, Cached, Lane, MusicBrainzClient, MusicBrainzError};

/// The most release groups one artist's browse reads.
pub const MOST_GROUPS: usize = 500;
const PAGE: usize = 100;
/// How long a release group's track counts are kept in the client's cache.
pub const TRACKS_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MbAnswer<T> {
    Found(T),
    NotKnown,
    Busy,
}

impl<T> MbAnswer<T> {
    fn of(asked: Result<Asked, MusicBrainzError>, read: impl FnOnce(&Value) -> Option<T>) -> MbAnswer<T> {
        match asked {
            Ok(Asked::Answer(doc)) => read(&doc).map_or(MbAnswer::Busy, MbAnswer::Found),
            Ok(Asked::NotKnown) => MbAnswer::NotKnown,
            Ok(Asked::Refused | Asked::Busy { .. } | Asked::GaveUp) | Err(_) => MbAnswer::Busy,
        }
    }
}

/// One artist the watch picker offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtistChoice {
    pub mbid: String,
    pub name: String,
    pub disambiguation: String,
    pub country: String,
    pub kind: String,
}

/// An artist as MusicBrainz names it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtistNow {
    pub mbid: String,
    pub name: String,
}

/// One release group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupFact {
    pub id: String,
    pub title: String,
    /// `first-release-date`: "2026-12-08", "2026-12", "2026" or empty.
    pub date: String,
    pub primary_type: String,
    pub secondary_types: Vec<String>,
    /// The MBID of the first artist credited.
    pub first_artist: String,
    /// The first artist's name as credited, which store searches use.
    pub first_name: String,
    /// The whole credit as printed ("Beyonce feat. JAY-Z").
    pub credit: String,
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn read_choices(doc: &Value) -> Option<Vec<ArtistChoice>> {
    let artists = doc.get("artists")?.as_array()?;
    Some(
        artists
            .iter()
            .filter_map(|artist| {
                let mbid = text(artist, "id");
                let name = text(artist, "name");
                (pure::is_mbid(&mbid) && !name.is_empty()).then(|| ArtistChoice {
                    mbid,
                    name,
                    disambiguation: text(artist, "disambiguation"),
                    country: text(artist, "country"),
                    kind: text(artist, "type"),
                })
            })
            .collect(),
    )
}

fn read_artist_now(doc: &Value) -> Option<ArtistNow> {
    let mbid = text(doc, "id");
    pure::is_mbid(&mbid).then(|| ArtistNow {
        mbid,
        name: text(doc, "name"),
    })
}

/// One release group from a browse page or a lookup.
pub fn read_group(group: &Value) -> Option<GroupFact> {
    let id = text(group, "id");
    let title = text(group, "title");
    if !pure::is_mbid(&id) || title.is_empty() {
        return None;
    }
    let credits = group.get("artist-credit").and_then(Value::as_array);
    let first_artist = credits
        .and_then(|c| c.first())
        .and_then(|c| c.get("artist"))
        .map(|a| text(a, "id"))
        .unwrap_or_default();
    let first_name = credits
        .and_then(|c| c.first())
        .map(|c| text(c, "name"))
        .unwrap_or_default();
    let credit = credits
        .map(|c| {
            c.iter()
                .map(|part| {
                    format!(
                        "{}{}",
                        text(part, "name"),
                        part.get("joinphrase").and_then(Value::as_str).unwrap_or("")
                    )
                })
                .collect::<String>()
        })
        .unwrap_or_default();
    let secondary_types = group
        .get("secondary-types")
        .and_then(Value::as_array)
        .map(|types| {
            types
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Some(GroupFact {
        id,
        title,
        date: text(group, "first-release-date"),
        primary_type: text(group, "primary-type"),
        secondary_types,
        first_artist,
        first_name,
        credit,
    })
}

/// Each release's track count (the sum of its media's `track-count`), smallest first, each count
/// once. A release that lists no tracks is left out, so an empty list means no count is known.
pub fn read_track_counts(doc: &Value) -> Option<Vec<i32>> {
    let releases = doc.get("releases")?.as_array()?;
    let mut counts: Vec<i32> = releases
        .iter()
        .filter_map(|release| {
            let media = release.get("media")?.as_array()?;
            let total: i64 = media
                .iter()
                .filter_map(|medium| medium.get("track-count").and_then(Value::as_i64))
                .sum();
            i32::try_from(total).ok().filter(|n| *n > 0)
        })
        .collect();
    counts.sort_unstable();
    counts.dedup();
    Some(counts)
}

fn kept_counts(kept: &Value) -> Option<Vec<i32>> {
    let counts: Vec<i32> = kept
        .as_array()?
        .iter()
        .filter_map(Value::as_i64)
        .filter_map(|n| i32::try_from(n).ok())
        .collect();
    (!counts.is_empty()).then_some(counts)
}

impl MusicBrainzClient {
    /// Artists named `name` (or with it as an alias), for a person picking one to watch. The
    /// question carries the typed name only.
    pub async fn wanted_find_artists(&self, name: &str) -> MbAnswer<Vec<ArtistChoice>> {
        if name.trim().is_empty() {
            return MbAnswer::Found(Vec::new());
        }
        let question = pure::artists_named_url(name);
        MbAnswer::of(
            self.ask_on(&question, "watch artist search", Lane::Foreground)
                .await,
            read_choices,
        )
    }

    /// The artist `mbid` as MusicBrainz has it now; a merged artist answers with its new id.
    pub async fn wanted_artist_now(&self, mbid: &str, lane: Lane) -> MbAnswer<ArtistNow> {
        if !pure::is_mbid(mbid) {
            return MbAnswer::NotKnown;
        }
        let Some(question) = pure::artist_lookup_url(mbid) else {
            return MbAnswer::NotKnown;
        };
        MbAnswer::of(
            self.ask_on(&question, "watched artist", lane).await,
            read_artist_now,
        )
    }

    /// Every album and EP (with their secondary types) `artist_mbid` is credited on, up to
    /// [`MOST_GROUPS`]. A page that comes back busy makes the whole browse busy, so a partial list
    /// is never taken as everything.
    pub async fn wanted_release_groups(&self, artist_mbid: &str, lane: Lane) -> MbAnswer<Vec<GroupFact>> {
        if !pure::is_mbid(artist_mbid) {
            return MbAnswer::NotKnown;
        }
        let mut groups = Vec::new();
        let mut offset = 0;
        while offset < MOST_GROUPS {
            let question = format!(
                "release-group?artist={artist_mbid}&type=album%7Cep&inc=artist-credits&limit={PAGE}&offset={offset}&fmt=json"
            );
            let page = MbAnswer::of(
                self.ask_on(&question, "watched artist releases", lane).await,
                |doc| {
                    let total = doc
                        .get("release-group-count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let read: Vec<GroupFact> = doc
                        .get("release-groups")?
                        .as_array()?
                        .iter()
                        .filter_map(read_group)
                        .collect();
                    let listed = doc
                        .get("release-groups")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    Some((read, listed, total))
                },
            );
            match page {
                MbAnswer::Found((read, listed, total)) => {
                    groups.extend(read);
                    offset += listed;
                    if listed < PAGE || offset >= total {
                        break;
                    }
                }
                MbAnswer::NotKnown if offset == 0 => return MbAnswer::NotKnown,
                MbAnswer::NotKnown | MbAnswer::Busy => return MbAnswer::Busy,
            }
        }
        MbAnswer::Found(groups)
    }

    /// One release group by id; a merged group answers with its new id.
    pub async fn wanted_release_group(&self, rg_mbid: &str, lane: Lane) -> MbAnswer<GroupFact> {
        if !pure::is_mbid(rg_mbid) {
            return MbAnswer::NotKnown;
        }
        let question = format!("release-group/{rg_mbid}?inc=artist-credits&fmt=json");
        MbAnswer::of(self.ask_on(&question, "release group", lane).await, read_group)
    }

    /// The track counts of the releases in group `rg_mbid` (see [`read_track_counts`]): one browse
    /// of the group's releases with their media, through the shared gate and pace. A non-empty
    /// answer is kept for [`TRACKS_KEPT`]; an empty one is asked again next time.
    pub async fn wanted_group_track_counts(&self, rg_mbid: &str, lane: Lane) -> MbAnswer<Vec<i32>> {
        if !pure::is_mbid(rg_mbid) {
            return MbAnswer::NotKnown;
        }
        let key = format!("wanted-tracks|{rg_mbid}");
        if let Some(Cached::Json(kept)) = self.cache.get(&key)
            && let Some(counts) = kept_counts(&kept)
        {
            return MbAnswer::Found(counts);
        }
        let question = format!("release?release-group={rg_mbid}&inc=media&limit=100&fmt=json");
        let answer = MbAnswer::of(
            self.ask_on(&question, "release track counts", lane).await,
            read_track_counts,
        );
        if let MbAnswer::Found(counts) = &answer
            && !counts.is_empty()
        {
            self.cache
                .set(key, Cached::Json(Value::from(counts.clone())), 1, TRACKS_KEPT);
        }
        answer
    }
}

#[cfg(test)]
#[path = "music_brainz_wanted_tests.rs"]
mod tests;
