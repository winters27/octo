//! Single-pass in-memory `FastTrackMatcher` for universal migrations (< 1s for 50,000 tracks).
//!
//! Loads `library.db` in one sequential SQLite read, builds 6 compact hash lookup tables, and
//! runs a 4-pass cascading matcher:
//! 1. Exact Path / Suffix Path / Basename + Duration (+/- 2s)
//! 2. Exact ISRC or MusicBrainz Recording/Track ID (with version-gap guard & lossless tie-break)
//! 3. Normalized `(artist, title)` via `SongIdentity::match_key` + `romanized_key` + duration
//! 4. Bounded fuzzy Jaro-Winkler + token Jaccard scoring -> `FuzzyHigh` (>= 0.92), `Ambiguous`
//!    (0.76..0.92, top 3 candidates), or `Unmatched` (< 0.76).

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use octo_core::common::romanize::romanized_key;
use octo_core::common::song_identity::SongIdentity;
use octo_core::common::version_gap::{self, Against};
use octo_store::Store;

use super::model::{MatchCandidate, MatchSummary, MatchTier, SourceKind, SourceTrack, TrackMatch};
use super::normalizer::{clean_streaming_title, normalize_file_path, path_basename, path_without_extension};

const ARTIST_TOKEN_CAP: usize = 2_000;

#[derive(Debug, Clone)]
pub struct IndexedSong {
    pub id: String,
    pub library_id: i64,
    pub rel_path: String,
    pub rel_path_norm: String,
    pub title: String,
    pub title_clean: String,
    pub artist: String,
    pub album: String,
    pub suffix: String,
    pub bit_rate: i32,
    pub duration_secs: i32,
    pub isrcs: Vec<String>,
    pub mbz_recording_id: Option<String>,
    pub mbz_release_track_id: Option<String>,
}

impl IndexedSong {
    fn is_lossless(&self) -> bool {
        matches!(
            self.suffix.to_ascii_lowercase().as_str(),
            "flac" | "alac" | "wav" | "aiff" | "aif" | "wv" | "ape" | "dsf" | "dff"
        )
    }

    fn quality_rank(&self) -> (u8, i32) {
        (u8::from(self.is_lossless()), self.bit_rate)
    }
}

/// Compact read-only RAM index over `library.db` for sub-second migration matching.
#[derive(Debug, Default)]
pub struct MigrationLibraryIndex {
    pub rows: Vec<IndexedSong>,
    by_id: HashMap<String, u32>,
    by_rel_path: HashMap<String, Vec<u32>>,
    by_stem: HashMap<String, Vec<u32>>,
    by_basename: HashMap<String, Vec<u32>>,
    by_isrc: HashMap<String, Vec<u32>>,
    by_mbz_id: HashMap<String, Vec<u32>>,
    by_norm_key: HashMap<String, Vec<u32>>,
    by_title_key: HashMap<String, Vec<u32>>,
    by_artist_token: HashMap<String, Vec<u32>>,
}

impl MigrationLibraryIndex {
    /// Builds the RAM index in one sequential read over `library.db` (all libraries, excluding
    /// `outside_root = 1` files).
    pub async fn load_from_store(store: &Store) -> Result<Self, String> {
        Self::load_from_store_scoped(store, None).await
    }

    /// Builds the RAM index restricted to `allowed_libraries` (when `Some`), always excluding
    /// missing (`rel_path IS NULL`) and `outside_root != 0` files.
    pub async fn load_from_store_scoped(
        store: &Store,
        allowed_libraries: Option<&[i64]>,
    ) -> Result<Self, String> {
        let allowed_set: Option<HashSet<i64>> = allowed_libraries.map(|libs| libs.iter().copied().collect());
        if let Some(ref set) = allowed_set
            && set.is_empty()
        {
            return Ok(Self::default());
        }
        let rows = store
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT s.id, s.lib, COALESCE(s.rel_path, s.last_rel_path),
                            s.title, s.artist, s.album, s.suffix, s.bit_rate,
                            CAST(ROUND(s.duration) AS INTEGER),
                            s.tags, s.mbz_recording_id, s.mbz_release_track_id
                     FROM song s
                     WHERE s.rel_path IS NOT NULL AND s.outside_root = 0",
                )?;
                let mapped = stmt.query_map([], |r| {
                    let lib_id: i64 = r.get(1)?;
                    let rel_path = match r.get_ref(2)? {
                        rusqlite::types::ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                        rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                        _ => String::new(),
                    };
                    let title: String = r.get(3)?;
                    let artist: String = r.get(4)?;
                    let album: String = r.get(5)?;
                    let suffix: String = r.get(6)?;
                    let bit_rate: i32 = r.get(7)?;
                    let duration_secs: i32 = r.get::<_, Option<i32>>(8)?.unwrap_or(0).max(0);
                    let tags_json: String = r.get(9)?;
                    let mbz_recording_id: Option<String> = r.get(10)?;
                    let mbz_release_track_id: Option<String> = r.get(11)?;
                    let isrcs = extract_isrcs_from_tags_json(&tags_json);
                    Ok(IndexedSong {
                        id: r.get(0)?,
                        library_id: lib_id,
                        rel_path_norm: normalize_file_path(&rel_path),
                        rel_path,
                        title_clean: clean_streaming_title(&title),
                        title,
                        artist,
                        album,
                        suffix,
                        bit_rate,
                        duration_secs,
                        isrcs,
                        mbz_recording_id: mbz_recording_id.filter(|s| !s.trim().is_empty()),
                        mbz_release_track_id: mbz_release_track_id.filter(|s| !s.trim().is_empty()),
                    })
                })?;
                let mut out = Vec::new();
                for item in mapped {
                    let song = item?;
                    if allowed_set
                        .as_ref()
                        .is_none_or(|set| set.contains(&song.library_id))
                    {
                        out.push(song);
                    }
                }
                Ok(out)
            })
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self::from_rows(rows))
    }

    pub fn contains_song_id(&self, song_id: &str) -> bool {
        self.by_id.contains_key(song_id)
    }

    pub fn library_id_of(&self, song_id: &str) -> Option<i64> {
        self.by_id
            .get(song_id)
            .and_then(|&slot| self.rows.get(slot as usize))
            .map(|r| r.library_id)
    }

    /// Builds the RAM index directly from preloaded rows (fast in tests and callers).
    pub fn from_rows(rows: Vec<IndexedSong>) -> Self {
        let mut idx = Self {
            rows,
            ..Self::default()
        };
        for (i, row) in idx.rows.iter().enumerate() {
            let slot = i as u32;
            idx.by_id.insert(row.id.clone(), slot);
            if !row.rel_path_norm.is_empty() {
                idx.by_rel_path
                    .entry(row.rel_path_norm.clone())
                    .or_default()
                    .push(slot);
                let stem = path_without_extension(&row.rel_path_norm);
                if !stem.is_empty() {
                    idx.by_stem.entry(stem.to_string()).or_default().push(slot);
                }
                let base = path_basename(&row.rel_path_norm);
                if !base.is_empty() {
                    idx.by_basename.entry(base.to_string()).or_default().push(slot);
                }
            }
            for isrc in SongIdentity::isrcs(&row.isrcs) {
                if is_valid_isrc(&isrc) {
                    idx.by_isrc.entry(isrc).or_default().push(slot);
                }
            }
            if let Some(mbz) = &row.mbz_recording_id {
                idx.by_mbz_id
                    .entry(mbz.trim().to_ascii_lowercase())
                    .or_default()
                    .push(slot);
            }
            if let Some(mbz) = &row.mbz_release_track_id {
                idx.by_mbz_id
                    .entry(mbz.trim().to_ascii_lowercase())
                    .or_default()
                    .push(slot);
            }

            let mk = SongIdentity::match_key(&row.artist, &row.title);
            if !mk.is_empty() {
                idx.by_norm_key.entry(mk).or_default().push(slot);
            }
            let mk_clean = SongIdentity::match_key(&row.artist, &row.title_clean);
            if !mk_clean.is_empty() {
                idx.by_norm_key.entry(mk_clean).or_default().push(slot);
            }

            let title_parsed = SongIdentity::parse_title(&row.title_clean, Some(&row.artist));
            if !title_parsed.keyed.is_empty() {
                idx.by_title_key
                    .entry(title_parsed.keyed.clone())
                    .or_default()
                    .push(slot);
                let rom = romanized_key(&title_parsed.keyed);
                if !rom.is_empty() && rom != title_parsed.keyed {
                    idx.by_title_key.entry(rom).or_default().push(slot);
                }
            }

            for tok in artist_tokens(&row.artist) {
                let bucket = idx.by_artist_token.entry(tok).or_default();
                if bucket.len() < ARTIST_TOKEN_CAP {
                    bucket.push(slot);
                }
            }
        }
        idx
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Runs the 4-pass cascading matcher over every track in `tracks`, returning per-track match
    /// decisions and an aggregate `MatchSummary` with elapsed milliseconds.
    pub fn match_all(
        &self,
        tracks: &[SourceTrack],
        source_kind: SourceKind,
        source_roots: &[String],
        prefix_override: Option<(&str, &str)>,
    ) -> (Vec<TrackMatch>, MatchSummary) {
        let start = Instant::now();
        let norm_roots: Vec<String> = source_roots
            .iter()
            .map(|r| {
                let mut n = normalize_file_path(r);
                if !n.is_empty() && !n.ends_with('/') {
                    n.push('/');
                }
                n
            })
            .filter(|r| !r.is_empty())
            .collect();

        let learned_prefix = self.learn_common_prefix(tracks);
        let mut results = Vec::with_capacity(tracks.len());
        let mut summary = MatchSummary {
            total: tracks.len(),
            ..MatchSummary::default()
        };

        for tr in tracks {
            let m = self.match_one(
                tr,
                source_kind,
                &norm_roots,
                learned_prefix.as_deref(),
                prefix_override,
            );
            match m.tier {
                MatchTier::ExactFile => summary.exact_file += 1,
                MatchTier::ExactId => summary.exact_id += 1,
                MatchTier::ExactMeta => summary.exact_meta += 1,
                MatchTier::FuzzyHigh => summary.fuzzy_high += 1,
                MatchTier::Ambiguous => summary.ambiguous += 1,
                MatchTier::Unmatched => summary.unmatched += 1,
            }
            results.push(m);
        }

        summary.matched_total =
            summary.exact_file + summary.exact_id + summary.exact_meta + summary.fuzzy_high;
        summary.match_pct = if summary.total > 0 {
            ((summary.matched_total as f32 / summary.total as f32) * 1000.0).round() / 10.0
        } else {
            0.0
        };
        summary.elapsed_ms = start.elapsed().as_millis() as u64;
        (results, summary)
    }

    fn learn_common_prefix(&self, tracks: &[SourceTrack]) -> Option<String> {
        let with_paths: Vec<&str> = tracks
            .iter()
            .filter_map(|t| t.file_path.as_deref().filter(|s| !s.trim().is_empty()))
            .collect();
        if with_paths.is_empty() {
            return None;
        }
        let step = (with_paths.len() / 200).max(1);
        let mut prefix_votes: HashMap<String, usize> = HashMap::new();
        for raw_path in with_paths.iter().step_by(step).take(200) {
            let norm = normalize_file_path(raw_path);
            let base = path_basename(&norm);
            if let Some(slots) = self.by_basename.get(base) {
                for &slot in slots {
                    let row = &self.rows[slot as usize];
                    if norm.ends_with(&row.rel_path_norm) && norm.len() > row.rel_path_norm.len() {
                        let pfx = &norm[..norm.len() - row.rel_path_norm.len()];
                        if pfx.ends_with('/') {
                            *prefix_votes.entry(pfx.to_string()).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        prefix_votes
            .into_iter()
            .filter(|(_, count)| *count >= 2)
            .max_by_key(|(_, count)| *count)
            .map(|(pfx, _)| pfx)
    }

    fn match_one(
        &self,
        tr: &SourceTrack,
        source_kind: SourceKind,
        norm_roots: &[String],
        learned_prefix: Option<&str>,
        prefix_override: Option<(&str, &str)>,
    ) -> TrackMatch {
        if self.rows.is_empty() {
            return TrackMatch {
                track_idx: tr.local_idx,
                tier: MatchTier::Unmatched,
                matched_song_id: None,
                score: 0.0,
                candidates: Vec::new(),
            };
        }

        // Pass 1: Exact Path / Suffix Path / Basename + Duration (+/- 2s)
        if let Some(raw_path) = tr.file_path.as_deref().filter(|s| !s.trim().is_empty())
            && let Some(slot) = self.pass1_file(raw_path, tr, norm_roots, learned_prefix, prefix_override)
        {
            return TrackMatch {
                track_idx: tr.local_idx,
                tier: MatchTier::ExactFile,
                matched_song_id: Some(self.rows[slot as usize].id.clone()),
                score: 1.0,
                candidates: Vec::new(),
            };
        }

        let clean_title = clean_streaming_title(&tr.title);

        // Pass 2: Exact ISRC or MusicBrainz ID (guarded by version_gap)
        if let Some(slot) = self.pass2_ids(tr, &clean_title) {
            return TrackMatch {
                track_idx: tr.local_idx,
                tier: MatchTier::ExactId,
                matched_song_id: Some(self.rows[slot as usize].id.clone()),
                score: 0.99,
                candidates: Vec::new(),
            };
        }

        // Pass 3: Normalized (artist, title) + version agreement + duration tolerance
        if let Some(slot) = self.pass3_meta(tr, &clean_title, source_kind) {
            return TrackMatch {
                track_idx: tr.local_idx,
                tier: MatchTier::ExactMeta,
                matched_song_id: Some(self.rows[slot as usize].id.clone()),
                score: 0.96,
                candidates: Vec::new(),
            };
        }

        // Pass 4: Bounded fuzzy scoring
        self.pass4_fuzzy(tr, &clean_title)
    }

    fn pass1_file(
        &self,
        raw_path: &str,
        tr: &SourceTrack,
        norm_roots: &[String],
        learned_prefix: Option<&str>,
        prefix_override: Option<(&str, &str)>,
    ) -> Option<u32> {
        let duration_secs = tr.duration_secs;
        let mut norm = normalize_file_path(raw_path);
        if let Some((from, to)) = prefix_override {
            let nf = normalize_file_path(from);
            let nt = normalize_file_path(to);
            if !nf.is_empty() && norm.starts_with(&nf) {
                let tail = &norm[nf.len()..];
                if tail.is_empty() || tail.starts_with('/') || nf.ends_with('/') {
                    norm = format!("{}{}", nt.trim_end_matches('/'), tail)
                        .trim_start_matches('/')
                        .to_string();
                }
            }
        }
        if let Some(slots) = self.by_rel_path.get(&norm) {
            return best_slot(&self.rows, slots, duration_secs);
        }
        if let Some(pfx) = learned_prefix
            && let Some(stripped) = norm.strip_prefix(pfx)
            && let Some(slots) = self.by_rel_path.get(stripped)
        {
            return best_slot(&self.rows, slots, duration_secs);
        }
        for root in norm_roots {
            if let Some(stripped) = norm.strip_prefix(root.as_str())
                && let Some(slots) = self.by_rel_path.get(stripped)
            {
                return best_slot(&self.rows, slots, duration_secs);
            }
        }
        let norm_stem = path_without_extension(&norm);
        if !norm_stem.is_empty()
            && let Some(slots) = self.by_stem.get(norm_stem)
        {
            return best_slot(&self.rows, slots, duration_secs);
        }
        if let Some(pfx) = learned_prefix
            && let Some(stripped) = norm.strip_prefix(pfx)
        {
            let stem = path_without_extension(stripped);
            if !stem.is_empty()
                && let Some(slots) = self.by_stem.get(stem)
            {
                return best_slot(&self.rows, slots, duration_secs);
            }
        }
        for root in norm_roots {
            if let Some(stripped) = norm.strip_prefix(root.as_str()) {
                let stem = path_without_extension(stripped);
                if !stem.is_empty()
                    && let Some(slots) = self.by_stem.get(stem)
                {
                    return best_slot(&self.rows, slots, duration_secs);
                }
            }
        }
        let base = path_basename(&norm);
        if let Some(slots) = self.by_basename.get(base) {
            // Require duration within +/- 2s AND either matching parent folder OR metadata agreement.
            let parent = norm.rsplit('/').nth(1);
            let want_artist = tr.artist.trim().to_lowercase();
            let want_title = clean_streaming_title(&tr.title).to_lowercase();
            let filtered: Vec<u32> = slots
                .iter()
                .copied()
                .filter(|&slot| {
                    let row = &self.rows[slot as usize];
                    let dur_ok = match duration_secs {
                        Some(d) if d > 0 && row.duration_secs > 0 => (row.duration_secs - d).abs() <= 2,
                        _ => false,
                    };
                    if !dur_ok {
                        return false;
                    }
                    let folder_ok = parent
                        .is_some_and(|p| !p.is_empty() && row.rel_path_norm.rsplit('/').nth(1) == Some(p));
                    if folder_ok {
                        return true;
                    }
                    let artist_ok = !want_artist.is_empty()
                        && blended_similarity(&want_artist, &row.artist.to_lowercase()) >= 0.70;
                    let title_ok = !want_title.is_empty()
                        && blended_similarity(&want_title, &row.title_clean.to_lowercase()) >= 0.70;
                    artist_ok && title_ok
                })
                .collect();
            if !filtered.is_empty() {
                return best_slot(&self.rows, &filtered, duration_secs);
            }
        }
        None
    }

    fn pass2_ids(&self, tr: &SourceTrack, clean_title: &str) -> Option<u32> {
        let mut slots = Vec::new();
        for isrc in SongIdentity::isrcs(tr.isrc.iter()) {
            if is_valid_isrc(&isrc)
                && let Some(hit) = self.by_isrc.get(&isrc)
            {
                slots.extend_from_slice(hit);
            }
        }
        if let Some(mbz) = tr.mbz_recording_id.as_deref()
            && let Some(hit) = self.by_mbz_id.get(&mbz.trim().to_ascii_lowercase())
        {
            slots.extend_from_slice(hit);
        }
        if slots.is_empty() {
            return None;
        }
        let want_title = clean_title.to_lowercase();
        let want_artist = tr.artist.trim().to_lowercase();
        let valid: Vec<u32> = slots
            .into_iter()
            .filter(|&slot| {
                let row = &self.rows[slot as usize];
                if !clean_title.is_empty()
                    && version_gap::other_version(clean_title, &row.title_clean, Against::Title)
                {
                    return false;
                }
                // Guard against recycled/corrupt ISRCs pointing at a completely unrelated recording.
                if !want_title.is_empty() && !want_artist.is_empty() {
                    let t_sim = unicode_or_rom_sim(&want_title, &row.title_clean.to_lowercase());
                    let a_sim = unicode_or_rom_sim(&want_artist, &row.artist.to_lowercase());
                    if t_sim < 0.35 && a_sim < 0.35 {
                        return false;
                    }
                }
                true
            })
            .collect();
        best_slot(&self.rows, &valid, tr.duration_secs)
    }

    fn pass3_meta(&self, tr: &SourceTrack, clean_title: &str, source_kind: SourceKind) -> Option<u32> {
        if clean_title.is_empty() || tr.artist.trim().is_empty() {
            return None;
        }
        let mk = SongIdentity::match_key(&tr.artist, clean_title);
        let slots = self.by_norm_key.get(&mk)?;
        let dur_tol = if source_kind == SourceKind::YoutubeMusic {
            8
        } else {
            5
        };
        let valid: Vec<u32> = slots
            .iter()
            .copied()
            .filter(|&slot| {
                let row = &self.rows[slot as usize];
                if version_gap::other_version(clean_title, &row.title_clean, Against::Title) {
                    return false;
                }
                match tr.duration_secs {
                    Some(d) if d > 0 && row.duration_secs > 0 => (row.duration_secs - d).abs() <= dur_tol,
                    _ => true,
                }
            })
            .collect();
        if valid.is_empty() {
            return None;
        }
        // Tie-break by album name match, then lossless/bitrate.
        let want_album = tr.album.as_deref().unwrap_or("").trim().to_ascii_lowercase();
        valid.into_iter().max_by_key(|&slot| {
            let row = &self.rows[slot as usize];
            let album_match =
                u8::from(!want_album.is_empty() && row.album.trim().to_ascii_lowercase() == want_album);
            (album_match, row.quality_rank())
        })
    }

    fn pass4_fuzzy(&self, tr: &SourceTrack, clean_title: &str) -> TrackMatch {
        if clean_title.is_empty() {
            return TrackMatch {
                track_idx: tr.local_idx,
                tier: MatchTier::Unmatched,
                matched_song_id: None,
                score: 0.0,
                candidates: Vec::new(),
            };
        }
        let mut pool = HashSet::new();
        let parsed = SongIdentity::parse_title(clean_title, Some(&tr.artist));
        if let Some(slots) = self.by_title_key.get(&parsed.keyed) {
            pool.extend(slots.iter().copied());
        }
        let rom = romanized_key(&parsed.keyed);
        if !rom.is_empty()
            && let Some(slots) = self.by_title_key.get(&rom)
        {
            pool.extend(slots.iter().copied());
        }
        for tok in artist_tokens(&tr.artist) {
            if let Some(slots) = self.by_artist_token.get(&tok) {
                pool.extend(slots.iter().copied());
            }
        }
        if pool.is_empty() {
            return TrackMatch {
                track_idx: tr.local_idx,
                tier: MatchTier::Unmatched,
                matched_song_id: None,
                score: 0.0,
                candidates: Vec::new(),
            };
        }

        let want_title = clean_title.to_lowercase();
        let want_artist = tr.artist.trim().to_lowercase();
        let want_album = tr.album.as_deref().unwrap_or("").trim().to_lowercase();

        let mut scored: Vec<(u32, f32)> = Vec::new();
        for slot in pool {
            let row = &self.rows[slot as usize];
            if version_gap::other_version(clean_title, &row.title_clean, Against::Title) {
                continue;
            }
            let title_sim = unicode_or_rom_sim(&want_title, &row.title_clean.to_lowercase());
            if title_sim < 0.55 {
                continue;
            }
            let artist_sim = if want_artist.is_empty() {
                0.5
            } else {
                unicode_or_rom_sim(&want_artist, &row.artist.to_lowercase())
            };
            if artist_sim < 0.45 {
                continue;
            }
            let dur_sim = match tr.duration_secs {
                Some(d) if d > 0 && row.duration_secs > 0 => {
                    let diff = (row.duration_secs - d).abs();
                    if diff <= 3 {
                        1.0
                    } else if diff <= 8 {
                        0.75
                    } else if diff <= 15 {
                        0.4
                    } else {
                        0.0
                    }
                }
                _ => 0.75,
            };
            let album_sim = if want_album.is_empty() || row.album.is_empty() {
                0.7
            } else {
                unicode_or_rom_sim(&want_album, &row.album.to_lowercase())
            };
            let score = 0.45 * title_sim + 0.35 * artist_sim + 0.12 * dur_sim + 0.08 * album_sim;
            if score >= 0.76 {
                scored.push((slot, score));
            }
        }

        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    self.rows[b.0 as usize]
                        .quality_rank()
                        .cmp(&self.rows[a.0 as usize].quality_rank())
                })
        });

        let Some(&(best_slot_idx, best_score)) = scored.first() else {
            return TrackMatch {
                track_idx: tr.local_idx,
                tier: MatchTier::Unmatched,
                matched_song_id: None,
                score: 0.0,
                candidates: Vec::new(),
            };
        };

        if best_score >= 0.92 {
            TrackMatch {
                track_idx: tr.local_idx,
                tier: MatchTier::FuzzyHigh,
                matched_song_id: Some(self.rows[best_slot_idx as usize].id.clone()),
                score: best_score,
                candidates: Vec::new(),
            }
        } else {
            let candidates = scored
                .into_iter()
                .take(3)
                .map(|(slot, s)| {
                    let r = &self.rows[slot as usize];
                    MatchCandidate {
                        song_id: r.id.clone(),
                        title: r.title.clone(),
                        artist: r.artist.clone(),
                        album: r.album.clone(),
                        suffix: r.suffix.clone(),
                        duration_secs: r.duration_secs,
                        score: (s * 100.0).round() / 100.0,
                    }
                })
                .collect();
            TrackMatch {
                track_idx: tr.local_idx,
                tier: MatchTier::Ambiguous,
                matched_song_id: None,
                score: best_score,
                candidates,
            }
        }
    }
}

fn best_slot(rows: &[IndexedSong], slots: &[u32], want_dur: Option<i32>) -> Option<u32> {
    slots.iter().copied().max_by_key(|&slot| {
        let r = &rows[slot as usize];
        let dur_close = match want_dur {
            Some(d) if d > 0 && r.duration_secs > 0 => -(r.duration_secs - d).abs().min(600),
            _ => 0,
        };
        (dur_close / 4, r.quality_rank())
    })
}

pub(crate) fn extract_isrcs_from_tags_json(raw: &str) -> Vec<String> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in ["isrc", "ISRC"] {
        if let Some(vals) = map.get(key).and_then(|v| v.as_array()) {
            for v in vals {
                if let Some(s) = v.as_str()
                    && !s.trim().is_empty()
                {
                    out.push(s.trim().to_string());
                }
            }
        }
    }
    out
}

fn artist_tokens(artist: &str) -> Vec<String> {
    artist
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|tok| tok.len() >= 3 && !matches!(*tok, "the" | "and" | "feat" | "with"))
        .map(str::to_string)
        .collect()
}

fn blended_similarity(a: &str, b: &str) -> f32 {
    if a == b {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let jw = jaro_winkler(a, b);
    let jac = token_jaccard(a, b);
    0.6 * jw + 0.4 * jac
}

fn token_jaccard(a: &str, b: &str) -> f32 {
    let sa: HashSet<&str> = a
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let sb: HashSet<&str> = b
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count() as f32;
    let union = sa.union(&sb).count() as f32;
    inter / union
}

fn jaro_winkler(a: &str, b: &str) -> f32 {
    let ca: Vec<char> = a.chars().collect();
    let cb: Vec<char> = b.chars().collect();
    let la = ca.len();
    let lb = cb.len();
    if la == 0 || lb == 0 {
        return 0.0;
    }
    let match_dist = (la.max(lb) / 2).saturating_sub(1);
    let mut a_matched = vec![false; la];
    let mut b_matched = vec![false; lb];
    let mut matches = 0usize;

    for i in 0..la {
        let start = i.saturating_sub(match_dist);
        let end = (i + match_dist + 1).min(lb);
        for j in start..end {
            if !b_matched[j] && ca[i] == cb[j] {
                a_matched[i] = true;
                b_matched[j] = true;
                matches += 1;
                break;
            }
        }
    }
    if matches == 0 {
        return 0.0;
    }
    let mut k = 0usize;
    let mut transpositions = 0usize;
    for i in 0..la {
        if a_matched[i] {
            while !b_matched[k] {
                k += 1;
            }
            if ca[i] != cb[k] {
                transpositions += 1;
            }
            k += 1;
        }
    }
    let m = matches as f32;
    let jaro = (m / la as f32 + m / lb as f32 + (m - (transpositions as f32 / 2.0)) / m) / 3.0;
    let prefix = ca
        .iter()
        .zip(cb.iter())
        .take(4)
        .take_while(|(x, y)| x == y)
        .count() as f32;
    (jaro + prefix * 0.1 * (1.0 - jaro)).min(1.0)
}

fn is_valid_isrc(isrc: &str) -> bool {
    let b = isrc.as_bytes();
    if b.len() != 12 {
        return false;
    }
    if !b[0].is_ascii_alphabetic() || !b[1].is_ascii_alphabetic() {
        return false;
    }
    if !b[2..5].iter().all(|c| c.is_ascii_alphanumeric()) || !b[5..12].iter().all(|c| c.is_ascii_digit()) {
        return false;
    }
    // Reject placeholder/all-zero serial numbers like XX0000000000 or US0000000000.
    let tail = &isrc[5..12];
    if tail == "0000000" || tail.bytes().all(|c| c == tail.as_bytes()[0]) {
        return false;
    }
    true
}

fn unicode_or_rom_sim(a: &str, b: &str) -> f32 {
    let raw = blended_similarity(a, b);
    let ra = romanized_key(a);
    let rb = romanized_key(b);
    if !ra.is_empty() && !rb.is_empty() {
        raw.max(blended_similarity(&ra, &rb))
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_library() -> MigrationLibraryIndex {
        MigrationLibraryIndex::from_rows(vec![
            IndexedSong {
                id: "s-flac".to_string(),
                library_id: 1,
                rel_path: "Radiohead/Kid A/01 Everything In Its Right Place.flac".to_string(),
                rel_path_norm: "radiohead/kid a/01 everything in its right place.flac".to_string(),
                title: "Everything In Its Right Place".to_string(),
                title_clean: "Everything In Its Right Place".to_string(),
                artist: "Radiohead".to_string(),
                album: "Kid A".to_string(),
                suffix: "flac".to_string(),
                bit_rate: 950,
                duration_secs: 251,
                isrcs: vec!["GBAYE0000816".to_string()],
                mbz_recording_id: Some("rec-1111".to_string()),
                mbz_release_track_id: None,
            },
            IndexedSong {
                id: "s-daft".to_string(),
                library_id: 1,
                rel_path: "Daft Punk/Discovery/09 Something About Us.flac".to_string(),
                rel_path_norm: "daft punk/discovery/09 something about us.flac".to_string(),
                title: "Something About Us".to_string(),
                title_clean: "Something About Us".to_string(),
                artist: "Daft Punk".to_string(),
                album: "Discovery".to_string(),
                suffix: "flac".to_string(),
                bit_rate: 1020,
                duration_secs: 232,
                isrcs: vec!["GBDUW0000067".to_string()],
                mbz_recording_id: None,
                mbz_release_track_id: None,
            },
        ])
    }

    #[test]
    fn four_pass_matcher_handles_cross_os_path_isrc_youtube_noise_and_version_guard() {
        let lib = sample_library();
        let tracks = vec![
            // Pass 1: Windows Plex path -> Linux Octo relative path
            SourceTrack {
                local_idx: 0,
                file_path: Some(
                    r"D:\Music\Radiohead\Kid A\01 Everything In Its Right Place.flac".to_string(),
                ),
                title: "Wrong Tag".to_string(),
                artist: "Unknown".to_string(),
                duration_secs: Some(251),
                ..Default::default()
            },
            // Pass 2: ISRC exact match
            SourceTrack {
                local_idx: 1,
                isrc: Some("gb-duw-00-00067".to_string()),
                title: "Something About Us".to_string(),
                artist: "Daft Punk".to_string(),
                ..Default::default()
            },
            // Pass 3: YouTube noisy title matches clean FLAC
            SourceTrack {
                local_idx: 2,
                title: "Something About Us (Official Music Video) [4K]".to_string(),
                artist: "Daft Punk".to_string(),
                duration_secs: Some(235),
                ..Default::default()
            },
            // Version guard: Live/Remix MUST NOT falsely match studio track!
            SourceTrack {
                local_idx: 3,
                isrc: Some("GBDUW0000067".to_string()),
                title: "Something About Us (Live at Coachella Remix)".to_string(),
                artist: "Daft Punk".to_string(),
                duration_secs: Some(232),
                ..Default::default()
            },
        ];

        let (matches, summary) = lib.match_all(
            &tracks,
            SourceKind::YoutubeMusic,
            &["D:\\Music".to_string()],
            None,
        );
        assert_eq!(matches[0].tier, MatchTier::ExactFile);
        assert_eq!(matches[0].matched_song_id.as_deref(), Some("s-flac"));
        assert_eq!(matches[1].tier, MatchTier::ExactId);
        assert_eq!(matches[1].matched_song_id.as_deref(), Some("s-daft"));
        assert_eq!(matches[2].tier, MatchTier::ExactMeta);
        assert_eq!(matches[2].matched_song_id.as_deref(), Some("s-daft"));
        assert_eq!(matches[3].tier, MatchTier::Unmatched);
        assert_eq!(summary.matched_total, 3);
        assert_eq!(summary.unmatched, 1);
    }

    #[test]
    fn matcher_rejects_false_basename_collisions_and_placeholder_isrcs() {
        let lib = MigrationLibraryIndex::from_rows(vec![IndexedSong {
            id: "s-intro".to_string(),
            library_id: 1,
            rel_path: "Artist A/Album A/01 Intro.flac".to_string(),
            rel_path_norm: "artist a/album a/01 intro.flac".to_string(),
            title: "Intro".to_string(),
            title_clean: "Intro".to_string(),
            artist: "Artist A".to_string(),
            album: "Album A".to_string(),
            suffix: "flac".to_string(),
            bit_rate: 900,
            duration_secs: 60,
            isrcs: vec!["XX0000000000".to_string(), "GBAYE0000816".to_string()],
            mbz_recording_id: None,
            mbz_release_track_id: None,
        }]);
        let tracks = vec![
            // Different folder + different duration must NOT false-match single basename slot.
            SourceTrack {
                local_idx: 0,
                file_path: Some("/other/Artist B/Album B/01 Intro.flac".to_string()),
                title: "Different Track".to_string(),
                artist: "Artist B".to_string(),
                duration_secs: Some(185),
                ..Default::default()
            },
            // Placeholder all-zero ISRC must be rejected.
            SourceTrack {
                local_idx: 1,
                isrc: Some("XX0000000000".to_string()),
                title: "Completely Other".to_string(),
                artist: "Nobody".to_string(),
                ..Default::default()
            },
            // Unrelated title + artist sharing a corrupted ISRC must be rejected.
            SourceTrack {
                local_idx: 2,
                isrc: Some("GBAYE0000816".to_string()),
                title: "Quantum Symphony".to_string(),
                artist: "Zebra Orchestra".to_string(),
                ..Default::default()
            },
        ];
        let (matches, _) = lib.match_all(&tracks, SourceKind::PlaylistFiles, &[], None);
        assert_eq!(matches[0].tier, MatchTier::Unmatched);
        assert_eq!(matches[1].tier, MatchTier::Unmatched);
        assert_eq!(matches[2].tier, MatchTier::Unmatched);
    }
}

#[cfg(test)]
#[path = "item_stars_tests.rs"]
mod item_stars_tests;
