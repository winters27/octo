//! Fix match: release candidates from MusicBrainz for an album, and the `match` run that writes
//! one release's names.

use std::collections::HashMap;

use octo_core::tagging::ReleaseDetails;
use serde_json::{Value, json};

use super::errors::{ManageError, octo_code};
use super::inspect::{album_key, album_songs, read_failed, song_by_id, visible_libs};
use super::merge::{MatchPlan, MatchTrack, Plan};
use super::run_store::RunKind;
use super::runs::StartRun;
use super::service::ManageService;
use crate::services::accounts::Principal;
use crate::services::fingerprint::MusicBrainzClient;

pub const MUSIC_BRAINZ_BUSY: &str = "MusicBrainz is busy. Try again in a moment.";
pub const RELEASE_NOT_FOUND: &str = "That release was not found.";
/// How many of an album's songs a match run covers.
pub const MATCH_SONGS: i64 = 500;

/// The album and album artist the lookup searches by, and the album's present song ids.
struct AlbumFor {
    album: String,
    album_artist: String,
    songs: Vec<String>,
}

impl ManageService {
    async fn album_for(&self, principal: &Principal, id: &str, kind: &str) -> Result<AlbumFor, ManageError> {
        let store = self.library()?;
        let libs = visible_libs(principal);
        let (id, album) = (id.trim().to_string(), kind == "album");
        let found = store
            .read(move |conn| {
                let ak = if album {
                    album_key(conn, &id)?
                } else {
                    song_by_id(conn, &id, &libs)?.and_then(|song| song.album_fk)
                };
                let Some(ak) = ak else {
                    return Ok(None);
                };
                let (name, artist): (String, String) = conn.query_row(
                    "SELECT name, album_artist FROM album WHERE ak = ?1",
                    [ak],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let songs = album_songs(conn, ak, &libs, MATCH_SONGS)?;
                Ok(Some(AlbumFor {
                    album: name,
                    album_artist: artist,
                    songs: songs.into_iter().map(|song| song.id).collect(),
                }))
            })
            .await
            .map_err(read_failed)?;
        found
            .filter(|album| !album.songs.is_empty())
            .ok_or_else(|| ManageError::new(70, octo_code::NOT_FOUND, super::inspect::ALBUM_NOT_FOUND))
    }

    /// `manageLookup`: release candidates for the album of `id`.
    pub async fn lookup_releases(
        &self,
        principal: &Principal,
        music_brainz: &MusicBrainzClient,
        id: &str,
        kind: &str,
    ) -> Result<Vec<Value>, ManageError> {
        let album = self.album_for(principal, id, kind).await?;
        let doc = music_brainz
            .search_releases(&album.album_artist, &album.album)
            .await
            .map_err(|_| ManageError::new(0, octo_code::LOOKUP_BUSY, MUSIC_BRAINZ_BUSY))?;
        Ok(doc.as_ref().map(candidates_of).unwrap_or_default())
    }

    /// `manageApplyMatch`: one `match` run over the album's present songs with release
    /// `release_id`'s names.
    pub async fn apply_match(
        &self,
        principal: &Principal,
        by: &str,
        music_brainz: &MusicBrainzClient,
        id: &str,
        kind: &str,
        release_id: &str,
    ) -> Result<String, ManageError> {
        let album = self.album_for(principal, id, kind).await?;
        let release = music_brainz
            .lookup_release(release_id.trim())
            .await
            .map_err(|_| ManageError::new(0, octo_code::LOOKUP_BUSY, MUSIC_BRAINZ_BUSY))?
            .ok_or_else(|| ManageError::new(70, octo_code::NOT_FOUND, RELEASE_NOT_FOUND))?;
        let plan = Plan::Match(match_plan(&release));
        self.start_run(StartRun {
            kind: RunKind::Match,
            label: format!("Match to {}", release.title.as_deref().unwrap_or(&album.album)),
            by: by.to_string(),
            run_id: None,
            set: serde_json::to_value(&plan).unwrap_or(Value::Null),
            songs: album.songs,
            stamps: HashMap::new(),
        })
        .await
    }
}

/// The plan a `match` run writes from one release.
pub fn match_plan(release: &ReleaseDetails) -> MatchPlan {
    let date = release.date.clone().unwrap_or_default();
    let original = release
        .group_first_release_date
        .clone()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| date.clone());
    MatchPlan {
        release_id: release.release_id.clone(),
        album: release.title.clone().unwrap_or_default(),
        album_artist: release.album_artist.clone().unwrap_or_default(),
        year: date.get(..4).and_then(|year| year.parse().ok()),
        original_date: original,
        label: release.label.clone().unwrap_or_default(),
        tracks: release
            .tracks
            .iter()
            .filter_map(|track| {
                Some(MatchTrack {
                    disc: i64::from(track.disc_number.max(1)),
                    track: i64::from(track.position?),
                    title: track.title.clone()?,
                })
            })
            .collect(),
    }
}

/// `{releaseId, title, artist, date, country, trackCount, disambiguation}` for each release of a
/// MusicBrainz release search answer, in its order.
pub fn candidates_of(doc: &Value) -> Vec<Value> {
    let Some(releases) = doc.get("releases").and_then(Value::as_array) else {
        return Vec::new();
    };
    releases
        .iter()
        .filter_map(|release| {
            let id = release.get("id")?.as_str()?;
            let artist = release
                .get("artist-credit")
                .and_then(Value::as_array)
                .map(|credits| {
                    credits
                        .iter()
                        .map(|credit| {
                            let name = credit.get("name").and_then(Value::as_str).unwrap_or("");
                            let join = credit.get("joinphrase").and_then(Value::as_str).unwrap_or("");
                            format!("{name}{join}")
                        })
                        .collect::<String>()
                })
                .unwrap_or_default();
            let text = |key: &str| release.get(key).and_then(Value::as_str).unwrap_or("").to_string();
            Some(json!({
                "releaseId": id,
                "title": text("title"),
                "artist": artist,
                "date": text("date"),
                "country": text("country"),
                "trackCount": release.get("track-count").and_then(Value::as_i64).unwrap_or(0),
                "disambiguation": text("disambiguation"),
            }))
        })
        .collect()
}
