//! The contributors of one requested song. A name match belongs only to that song, never
//! to every track of the same name or to the routing used to choose its audio.

use octo_core::common::{SongMatchOptions, SongRef};
use octo_core::soulseek::SoulseekRouting;

use super::*;

fn seconds(r: &SoulseekRouting) -> Option<i32> {
    r.duration.filter(|s| *s > 0).or(r.catalog_seconds)
}

fn edition(r: &SoulseekRouting) -> Option<i32> {
    if r.version.as_deref() == Some(explicit_status::CLEAN_WORD) {
        Some(explicit_status::CLEAN)
    } else {
        r.explicit_content
    }
}

fn song_key(id: &str, r: &SoulseekRouting) -> String {
    format!("credits|song|{id}|{:?}|{:?}", seconds(r), edition(r))
}

fn edition_matches(explicit: Option<i32>, status: Option<i32>) -> bool {
    match explicit {
        Some(explicit_status::CLEAN | explicit_status::EXPLICIT) => status == explicit,
        _ => status != Some(explicit_status::CLEAN),
    }
}

fn candidate(hit: &Value, explicit: Option<i32>) -> Option<(SongRef, DeezerRecording)> {
    if !edition_matches(explicit, catalog_explicit(hit).ok()?) {
        return None;
    }
    let title = hit.get("title")?.as_str()?;
    let artist = hit.get("artist")?.get("name")?.as_str()?;
    let duration = hit.get("duration")?.as_f64().filter(|s| *s > 0.0)?;
    let song = SongRef::new(title, artist).with_seconds(duration);
    Some((song, recording_of(hit)?))
}

fn matching_recording(meta: TrackMeta, want: &SongRef, explicit: Option<i32>) -> Option<DeezerRecording> {
    let record = meta.recording?;
    if !edition_matches(explicit, meta.recording_explicit_content) {
        return None;
    }
    let duration = meta.duration.filter(|s| *s > 0)?;
    let hit = SongRef::new(meta.title?, meta.artist_name?).with_seconds(f64::from(duration));
    let matched = SongIdentity::same(want, &hit, None);
    matched.is_same().then_some(record)
}

impl DeezerMetadataService {
    pub(crate) fn cached_song_credits(&self, id: &str, r: &SoulseekRouting) -> Option<Vec<String>> {
        if let Some(record) = r.credit_recording() {
            return self.cached_credits(&record);
        }
        match self.get_cached(&song_key(id, r)) {
            Some(Cached::SongCredits(names)) => Some(names),
            _ => None,
        }
    }

    pub(crate) async fn load_song_credits(&self, id: &str, r: &SoulseekRouting) {
        let generation = self.generation();
        if let Some(record) = r.credit_recording() {
            let by = if record.id.is_some() { "track ID" } else { "ISRC" };
            debug!(target: "artist_credits", song = %id, by, "known recording");
            self.load_credits(generation, &record).await;
            return;
        }

        let (Some(artist), Some(title), Some(length)) = (&r.artist, &r.title, seconds(r)) else {
            debug!(target: "artist_credits", song = %id, "missing names or length");
            return;
        };
        if self.searches_stand_in() || is_blank(artist) || is_blank(title) || length <= 0 {
            debug!(target: "artist_credits", song = %id, "stand-in catalog or incomplete song");
            return;
        }
        let want = SongRef::new(title, artist).with_seconds(f64::from(length));
        let key = song_key(id, r);
        let explicit = edition(r);
        // The track cache is keyed by the search terms, which can also find another version.
        if let Some(meta) = self.cached_track(artist, title)
            && let Some(record) = matching_recording(meta, &want, explicit)
        {
            debug!(target: "artist_credits", song = %id, "matched cached track");
            self.load_matched_credits(generation, key, &record).await;
            return;
        }

        let query = format!("{} {title}", SongIdentity::primary_artist(artist));
        let url = format!(
            "{}/search?q={}&limit={MATCH_CANDIDATES}",
            self.base(),
            escape_data_string(&query)
        );
        let answer = self.get_json(&url, true).await;
        if answer.transient || generation != self.generation() {
            debug!(target: "artist_credits", song = %id, "search unavailable or catalog changed");
            return;
        }
        let hits = answer.doc.as_ref().and_then(|doc| doc.get("data"));
        let (songs, records): (Vec<_>, Vec<_>) = hits
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|hit| candidate(hit, explicit))
            .unzip();
        let Some(at) = SongIdentity::pick_best(&want, &songs, &SongMatchOptions::default()) else {
            debug!(target: "artist_credits", song = %id, "no unambiguous search match");
            self.put(generation, key, Cached::SongCredits(Vec::new()), NEGATIVE_TTL);
            return;
        };
        debug!(target: "artist_credits", song = %id, "matched search result");
        self.load_matched_credits(generation, key, &records[at]).await;
    }

    async fn load_matched_credits(&self, generation: u64, key: String, record: &DeezerRecording) {
        if self.load_credits(generation, record).await {
            let names = self.cached_credits(record).unwrap_or_default();
            let ttl = if names.is_empty() {
                NEGATIVE_TTL
            } else {
                POSITIVE_TTL
            };
            self.put(generation, key, Cached::SongCredits(names), ttl);
        }
    }

    // The shared HTTP path already keeps contributors by both identifiers. Only a definitive
    // miss needs a separate, short-lived entry. Leave a busy catalog free to answer next time.
    async fn load_credits(&self, generation: u64, record: &DeezerRecording) -> bool {
        let key = match record.id {
            Some(id) if id > 0 && !apple_as_deezer::is_apple_number(id) => id.to_string(),
            None => {
                let Some(code) = record.isrc.as_deref().and_then(SongIdentity::normalize_isrc) else {
                    return false;
                };
                format!("isrc:{code}")
            }
            _ => return false,
        };
        let miss = format!("credits|miss|{key}|{:?}", record.isrc);
        if self.cached_credits(record).is_some() || self.get_cached(&miss).is_some() {
            debug!(target: "artist_credits", recording = %key, "reused detail lookup");
            return true;
        }
        let url = format!("{}/track/{key}", self.base());
        let answer = self.get_json(&url, true).await;
        if answer.transient {
            debug!(target: "artist_credits", recording = %key, "detail temporarily unavailable");
            return false;
        }
        if self.cached_credits(record).is_none() {
            debug!(target: "artist_credits", recording = %key, "no matching detail with contributors");
            self.put(generation, miss, Cached::SongCredits(Vec::new()), NEGATIVE_TTL);
        }
        true
    }
}
