use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Cursor, Read, Write};
#[cfg(not(unix))]
use std::io::{Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};

use arc_swap::ArcSwap;
use chrono::{DateTime, Timelike, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;

use super::open_music_graph_genres::{ArtistGenres, MOST_GENRE_ENTRIES, is_music_genre};
use crate::services::gate::{UNROOTED, UnrootedGuard, gated_fs};
use crate::services::state_file;

pub const GRAPH_FILENAME: &str = "octo-music-graph-v1.octograph";
pub const BUNDLED_GRAPH_FILE: &str = "data/music-graph/octo-music-graph-v1.octograph";
pub const BUNDLED_GRAPH_FILE_ENV: &str = "OCTO_MUSIC_GRAPH_FILE";
pub const GRAPH_HEADER_PEEK_BYTES: usize = 24;
pub const NOTE_DOWNLOAD_NOT_NEWER: &str = "The catalog at your update address is not newer than the built-in one, so the built-in one stays in use.";
pub const NOTE_CONFIG_DAMAGED: &str =
    "The catalog file in your config folder is damaged, so the built-in one is in use.";
pub const NOTE_CONFIG_OLDER: &str = "The catalog file in your config folder is older than the built-in one and is not used, so you can delete it.";
pub const NOTE_DOWNLOAD_NOT_NEWER_NAMED: &str = "The catalog at your update address is not newer than the one set in OCTO_MUSIC_GRAPH_FILE, so that one stays in use.";
pub const NOTE_DOWNLOAD_OLDER: &str =
    "The catalog at your update address is older than the one in use, so it is not kept.";
pub const NOTE_CONFIG_DAMAGED_NAMED: &str =
    "The catalog file in your config folder is damaged, so the one set in OCTO_MUSIC_GRAPH_FILE is in use.";
pub const NOTE_CONFIG_OLDER_NAMED: &str = "The catalog file in your config folder is older than the one set in OCTO_MUSIC_GRAPH_FILE and is not used, so you can delete it.";
pub const NOTE_NAMED_UNUSABLE: &str = "The catalog file set in OCTO_MUSIC_GRAPH_FILE is missing or damaged, so it is not used. Fix the path or clear the variable.";
pub const OVERLAY_FILENAME: &str = "open-music-graph-overlay.json";
pub const OVERLAY_MAX_ENTRIES: usize = 5_000;
pub const CACHE_MAX_ENTRIES: usize = 512;
pub const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;

const OCTOGRAPH_MAGIC: &[u8; 8] = b"OCTOGR01";
const OCTODELTA_MAGIC: &[u8; 8] = b"OCTODL01";
const HEADER_LEN: u64 = 160;
const SHA256_LEN: u64 = 32;
const ARTIST_ROW_LEN: u64 = 48;
const REC_ROW_LEN: u64 = 56;
const TAG_ROW_LEN: u64 = 32;
const MBID_ROW_LEN: u64 = 20;
const EDGE_ROW_LEN: u64 = 6;
const ID_ENTRY_LEN: u64 = 4;
const OVERLAY_BUCKET_MAX_HITS: usize = 50;
const MAX_DELTA_BYTES: usize = 64 * 1024 * 1024;
const MAX_U32_LIST_ITEMS: u32 = 65_536;

const ERR_READ_CATALOG: &str = "Could not read the catalog file on the server.";
const ERR_SAVE_CATALOG: &str = "Could not save the catalog file on the server.";
const ERR_CATALOG_TOO_LARGE: &str = "The catalog file is larger than the 512 MB limit.";
const ERR_CATALOG_CORRUPT: &str = "The catalog file failed its integrity check and was not installed.";
const ERR_UPDATE_TOO_LARGE: &str = "The catalog update is larger than the allowed limit.";
const ERR_UPDATE_BASE_MISMATCH: &str = "This catalog update does not match the catalog currently installed.";
const ERR_SAVE_OVERLAY: &str = "Could not save learned catalog updates on the server.";

enum StageError {
    TooLarge,
    Corrupt(String),
}

struct TempFileGuard {
    path: PathBuf,
    active: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = gated_fs::unrooted_remove_file(&self.path);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotEncoding {
    Auto,
    Raw,
    Gzip,
    Brotli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum GraphSource {
    BuiltIn,
    Named,
    ConfigFolder,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphTrackHit {
    pub artist: String,
    pub title: String,
    pub release: Option<String>,
    pub recording_mbid: Option<String>,
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotMeta {
    pub version: u32,
    pub flags: u32,
    pub built_unix_s: i64,
    pub artists: u32,
    pub recordings: u32,
    pub tags: u32,
    pub artist_edges: u64,
    pub recording_edges: u64,
    pub sha256: [u8; 32],
    pub sha256_prefix: String,
    pub size_bytes: u64,
    pub source: GraphSource,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenMusicGraphStatus {
    pub enabled: bool,
    pub mounted: bool,
    pub source: Option<GraphSource>,
    pub version: Option<u32>,
    pub built_unix_s: Option<i64>,
    pub artists: u32,
    pub recordings: u32,
    pub tags: u32,
    pub artist_edges: u64,
    pub recording_edges: u64,
    pub sha256_prefix: Option<String>,
    pub size_bytes: u64,
    pub overlay_entries: usize,
    pub schedule: String,
    pub quiet_start: u8,
    pub quiet_end: u8,
    pub source_url_configured: bool,
    pub last_updated_utc: Option<DateTime<Utc>>,
    pub next_scheduled_utc: Option<DateTime<Utc>>,
    pub updating: bool,
    pub last_error: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphDeltaPayload {
    #[serde(default)]
    pub pairs: Vec<DeltaPairEntry>,
    #[serde(default)]
    pub artists: Vec<DeltaArtistEntry>,
    #[serde(default)]
    pub tags: Vec<DeltaTagEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaPairEntry {
    pub seed_artist: String,
    pub seed_title: String,
    pub artist: String,
    pub title: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaArtistEntry {
    pub seed_artist: String,
    pub artist: String,
    pub title: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaTagEntry {
    pub tag: String,
    pub artist: String,
    pub title: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct OverlayFile {
    version: u32,
    #[serde(default)]
    pairs: BTreeMap<String, OverlayBucket>,
    #[serde(default)]
    artists: BTreeMap<String, OverlayBucket>,
    #[serde(default)]
    tags: BTreeMap<String, OverlayBucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OverlayBucket {
    updated_utc: DateTime<Utc>,
    hits: Vec<OverlayHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct OverlayHit {
    artist: String,
    title: String,
    score: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CacheKey {
    SongsLike {
        artist: String,
        title: String,
        rec_mbid: Option<[u8; 16]>,
        artist_mbid: Option<[u8; 16]>,
        limit: usize,
    },
    ArtistSongs {
        artist: String,
        artist_mbid: Option<[u8; 16]>,
        limit: usize,
    },
    TagSongs {
        tag: String,
        limit: usize,
    },
}

#[derive(Debug, Clone)]
struct CachedAnswer {
    hits: Vec<GraphTrackHit>,
    direct_song: bool,
}

struct BoundedCache {
    max_entries: usize,
    tick: u64,
    entries: HashMap<CacheKey, (u64, CachedAnswer)>,
}

impl BoundedCache {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            tick: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<CachedAnswer> {
        let next_tick = self.tick.wrapping_add(1);
        self.tick = next_tick;
        let entry = self.entries.get_mut(key)?;
        entry.0 = next_tick;
        Some(entry.1.clone())
    }

    fn insert(&mut self, key: CacheKey, value: CachedAnswer) {
        let next_tick = self.tick.wrapping_add(1);
        self.tick = next_tick;
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.0 = next_tick;
            existing.1 = value;
            return;
        }
        if self.entries.len() >= self.max_entries
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (used_tick, _))| *used_tick)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest_key);
        }
        self.entries.insert(key, (next_tick, value));
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.tick = 0;
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

struct RandomAccessFile {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    file: Mutex<File>,
    payload_len: u64,
    #[cfg(test)]
    reads: std::sync::atomic::AtomicUsize,
}

impl RandomAccessFile {
    fn new(file: File, payload_len: u64) -> Self {
        Self {
            #[cfg(unix)]
            file,
            #[cfg(not(unix))]
            file: Mutex::new(file),
            payload_len,
            #[cfg(test)]
            reads: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        #[cfg(test)]
        self.reads.fetch_add(1, AtomicOrdering::Relaxed);
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "offset overflow"))?;
        if end > self.payload_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read beyond graph payload",
            ));
        }
        #[cfg(unix)]
        {
            self.file.read_exact_at(buf, offset)
        }
        #[cfg(not(unix))]
        {
            let mut guard = self.file.lock();
            guard.seek(SeekFrom::Start(offset))?;
            guard.read_exact(buf)
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct GraphHeader {
    version: u32,
    flags: u32,
    built_unix_s: i64,
    artist_count: u32,
    rec_count: u32,
    tag_count: u32,
    artists_off: u64,
    artist_mbid_off: u64,
    artist_mbid_count: u64,
    artist_edges_off: u64,
    artist_edges_count: u64,
    artist_top_recs_off: u64,
    artist_top_recs_count: u64,
    recordings_off: u64,
    rec_mbid_off: u64,
    rec_mbid_count: u64,
    rec_edges_off: u64,
    rec_edges_count: u64,
    tags_off: u64,
    tag_artists_off: u64,
    tag_artists_count: u64,
    strings_off: u64,
    strings_len: u64,
}

#[derive(Debug, Clone, Copy)]
struct ArtistRow {
    hash: u64,
    name_off: u32,
    name_len: u16,
    sim_off: u32,
    sim_len: u16,
    top_recs_len: u16,
    top_recs_off: u32,
}

#[derive(Debug, Clone, Copy)]
struct RecordingRow {
    hash: u64,
    artist_id: u32,
    title_off: u32,
    title_len: u16,
    release_len: u16,
    release_off: u32,
    sim_off: u32,
    sim_len: u16,
    mbid: [u8; 16],
}

#[derive(Debug, Clone, Copy)]
struct TagRow {
    hash: u64,
    name_off: u32,
    name_len: u16,
    artists_off: u32,
    artists_len: u32,
}

struct MountedGraph {
    reader: RandomAccessFile,
    header: GraphHeader,
    meta: SnapshotMeta,
    artist_genres: OnceLock<ArtistGenres>,
}

impl MountedGraph {
    fn open_and_verify(path: &Path, source: GraphSource) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|err| {
            warn!("Could not open catalog file {}: {err}", path.display());
            ERR_READ_CATALOG.to_string()
        })?;
        let file_len = file
            .metadata()
            .map_err(|err| {
                warn!(
                    "Could not read catalog file metadata for {}: {err}",
                    path.display()
                );
                ERR_READ_CATALOG.to_string()
            })?
            .len();
        if file_len > MAX_SNAPSHOT_BYTES {
            warn!(
                "Catalog file {} is {file_len} bytes, exceeding limit {MAX_SNAPSHOT_BYTES}",
                path.display()
            );
            return Err(ERR_CATALOG_TOO_LARGE.to_string());
        }
        if file_len < HEADER_LEN + SHA256_LEN {
            warn!("Catalog file {} is too small ({file_len} bytes)", path.display());
            return Err(ERR_CATALOG_CORRUPT.to_string());
        }
        let payload_len = file_len - SHA256_LEN;

        let mut hdr_bytes = [0u8; HEADER_LEN as usize];
        file.read_exact(&mut hdr_bytes).map_err(|err| {
            warn!("Could not read catalog header from {}: {err}", path.display());
            ERR_CATALOG_CORRUPT.to_string()
        })?;
        let header = parse_and_validate_header(&hdr_bytes, payload_len).map_err(|detail| {
            warn!("Invalid catalog header in {}: {detail}", path.display());
            ERR_CATALOG_CORRUPT.to_string()
        })?;

        let mut hasher = Sha256::new();
        hasher.update(hdr_bytes);
        let mut remaining = payload_len - HEADER_LEN;
        let mut buf = vec![0u8; 64 * 1024];
        while remaining > 0 {
            let chunk_len = remaining.min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..chunk_len]).map_err(|err| {
                warn!("Could not read catalog body from {}: {err}", path.display());
                ERR_CATALOG_CORRUPT.to_string()
            })?;
            hasher.update(&buf[..chunk_len]);
            remaining -= chunk_len as u64;
        }
        let mut expected_sha = [0u8; 32];
        file.read_exact(&mut expected_sha).map_err(|err| {
            warn!("Could not read catalog checksum from {}: {err}", path.display());
            ERR_CATALOG_CORRUPT.to_string()
        })?;
        let actual_sha: [u8; 32] = hasher.finalize().into();
        if actual_sha != expected_sha {
            warn!("Catalog checksum mismatch for {}", path.display());
            return Err(ERR_CATALOG_CORRUPT.to_string());
        }

        let full_hex = hex::encode(actual_sha);
        let meta = SnapshotMeta {
            version: header.version,
            flags: header.flags,
            built_unix_s: header.built_unix_s,
            artists: header.artist_count,
            recordings: header.rec_count,
            tags: header.tag_count,
            artist_edges: header.artist_edges_count,
            recording_edges: header.rec_edges_count,
            sha256: actual_sha,
            sha256_prefix: full_hex[..16].to_string(),
            size_bytes: file_len,
            source,
        };

        Ok(Self {
            reader: RandomAccessFile::new(file, payload_len),
            header,
            meta,
            artist_genres: OnceLock::new(),
        })
    }

    /// Every artist's genres, read once; empty when a read fails or the lists are past
    /// [`MOST_GENRE_ENTRIES`].
    fn artist_genres(&self) -> &ArtistGenres {
        self.artist_genres
            .get_or_init(|| self.read_artist_genres().unwrap_or_default())
    }

    fn read_artist_genres(&self) -> Option<ArtistGenres> {
        let header = &self.header;
        if header.tag_artists_count > MOST_GENRE_ENTRIES {
            return None;
        }
        let mut listed = Vec::with_capacity(usize::try_from(header.tag_artists_count).ok()?);
        self.read_rows(
            header.tag_artists_off,
            header.tag_artists_count,
            ID_ENTRY_LEN,
            |raw| listed.push(le_u32(raw, 0)),
        )?;
        let mut genres = ArtistGenres::default();
        let mut genre = 0u32;
        self.read_rows(header.tags_off, u64::from(header.tag_count), TAG_ROW_LEN, |raw| {
            let start = le_u32(raw, 16) as usize;
            let end = start.saturating_add(le_u32(raw, 20) as usize);
            for artist in listed.get(start..end).unwrap_or_default() {
                genres.add(*artist, genre);
            }
            genre += 1;
        })?;
        Some(genres)
    }

    /// `artists`, the ones that belong to `genre` most first.
    fn by_genre_fit(&self, artists: Vec<u32>, genre: u32) -> Vec<ArtistRow> {
        let genres = self.artist_genres();
        let mut rows: Vec<(f64, ArtistRow)> = artists
            .into_iter()
            .filter_map(|artist| {
                let row = self.read_artist_row(artist)?;
                Some((genres.fit(artist, &self.artist_links(&row), genre), row))
            })
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        rows.into_iter().map(|(_, row)| row).collect()
    }

    fn artist_links(&self, row: &ArtistRow) -> Vec<(u32, u16)> {
        self.read_edges(
            self.header.artist_edges_off,
            self.header.artist_edges_count,
            row.sim_off,
            row.sim_len,
        )
    }

    fn read_string(&self, off: u32, len: u16) -> Option<String> {
        if len == 0 {
            return Some(String::new());
        }
        let rel_end = u64::from(off).checked_add(u64::from(len))?;
        if rel_end > self.header.strings_len {
            return None;
        }
        let abs = self.header.strings_off.checked_add(u64::from(off))?;
        let mut bytes = vec![0u8; usize::from(len)];
        self.reader.read_exact_at(abs, &mut bytes).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn read_u64_at(&self, offset: u64) -> Option<u64> {
        let mut buf = [0u8; 8];
        self.reader.read_exact_at(offset, &mut buf).ok()?;
        Some(u64::from_le_bytes(buf))
    }

    fn read_artist_row(&self, artist_id: u32) -> Option<ArtistRow> {
        if artist_id >= self.header.artist_count {
            return None;
        }
        let off = self
            .header
            .artists_off
            .checked_add(u64::from(artist_id).checked_mul(ARTIST_ROW_LEN)?)?;
        let mut raw = [0u8; ARTIST_ROW_LEN as usize];
        self.reader.read_exact_at(off, &mut raw).ok()?;
        Some(ArtistRow {
            hash: le_u64(&raw, 0),
            name_off: le_u32(&raw, 8),
            name_len: le_u16(&raw, 12),
            sim_off: le_u32(&raw, 20),
            sim_len: le_u16(&raw, 24),
            top_recs_len: le_u16(&raw, 26),
            top_recs_off: le_u32(&raw, 28),
        })
    }

    fn read_recording_row(&self, rec_id: u32) -> Option<RecordingRow> {
        if rec_id >= self.header.rec_count {
            return None;
        }
        let off = self
            .header
            .recordings_off
            .checked_add(u64::from(rec_id).checked_mul(REC_ROW_LEN)?)?;
        let mut raw = [0u8; REC_ROW_LEN as usize];
        self.reader.read_exact_at(off, &mut raw).ok()?;
        let mut mbid = [0u8; 16];
        mbid.copy_from_slice(&raw[36..52]);
        Some(RecordingRow {
            hash: le_u64(&raw, 0),
            artist_id: le_u32(&raw, 8),
            title_off: le_u32(&raw, 12),
            title_len: le_u16(&raw, 16),
            release_len: le_u16(&raw, 18),
            release_off: le_u32(&raw, 20),
            sim_off: le_u32(&raw, 28),
            sim_len: le_u16(&raw, 32),
            mbid,
        })
    }

    fn read_tag_row(&self, tag_id: u32) -> Option<TagRow> {
        if tag_id >= self.header.tag_count {
            return None;
        }
        let off = self
            .header
            .tags_off
            .checked_add(u64::from(tag_id).checked_mul(TAG_ROW_LEN)?)?;
        let mut raw = [0u8; TAG_ROW_LEN as usize];
        self.reader.read_exact_at(off, &mut raw).ok()?;
        Some(TagRow {
            hash: le_u64(&raw, 0),
            name_off: le_u32(&raw, 8),
            name_len: le_u16(&raw, 12),
            artists_off: le_u32(&raw, 16),
            artists_len: le_u32(&raw, 20),
        })
    }

    fn read_edges(&self, base_off: u64, max_edges: u64, start: u32, len: u16) -> Vec<(u32, u16)> {
        if len == 0 {
            return Vec::new();
        }
        let Some(end) = u64::from(start).checked_add(u64::from(len)) else {
            return Vec::new();
        };
        if end > max_edges {
            return Vec::new();
        }
        let Some(byte_off) = u64::from(start)
            .checked_mul(EDGE_ROW_LEN)
            .and_then(|rel| base_off.checked_add(rel))
        else {
            return Vec::new();
        };
        let byte_len = usize::from(len) * (EDGE_ROW_LEN as usize);
        let mut buf = vec![0u8; byte_len];
        if self.reader.read_exact_at(byte_off, &mut buf).is_err() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(usize::from(len));
        for chunk in buf.as_chunks::<{ EDGE_ROW_LEN as usize }>().0 {
            let neighbor = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let weight = u16::from_le_bytes([chunk[4], chunk[5]]);
            out.push((neighbor, weight));
        }
        out
    }

    fn read_u32_list(&self, base_off: u64, max_items: u64, start: u32, len: u32) -> Vec<u32> {
        let len = len.min(MAX_U32_LIST_ITEMS);
        if len == 0 {
            return Vec::new();
        }
        let Some(end) = u64::from(start).checked_add(u64::from(len)) else {
            return Vec::new();
        };
        if end > max_items {
            return Vec::new();
        }
        let Some(byte_off) = u64::from(start)
            .checked_mul(ID_ENTRY_LEN)
            .and_then(|rel| base_off.checked_add(rel))
        else {
            return Vec::new();
        };
        let byte_len = (len as usize).saturating_mul(ID_ENTRY_LEN as usize);
        let mut buf = vec![0u8; byte_len];
        if self.reader.read_exact_at(byte_off, &mut buf).is_err() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(len as usize);
        for chunk in buf.as_chunks::<{ ID_ENTRY_LEN as usize }>().0 {
            out.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        out
    }

    fn find_mbid(&self, table_off: u64, count: u64, target: &[u8; 16]) -> Option<u32> {
        if count == 0 || *target == [0u8; 16] {
            return None;
        }
        let mut lo = 0u64;
        let mut hi = count;
        let mut row = [0u8; MBID_ROW_LEN as usize];
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = table_off.checked_add(mid.checked_mul(MBID_ROW_LEN)?)?;
            self.reader.read_exact_at(off, &mut row).ok()?;
            match row[0..16].cmp(target) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => {
                    return Some(u32::from_le_bytes([row[16], row[17], row[18], row[19]]));
                }
            }
        }
        None
    }

    fn lower_bound_hash(&self, table_off: u64, count: u32, row_len: u64, target_hash: u64) -> Option<u32> {
        if count == 0 {
            return None;
        }
        let mut lo = 0u64;
        let mut hi = u64::from(count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = table_off.checked_add(mid.checked_mul(row_len)?)?;
            let mid_hash = self.read_u64_at(off)?;
            if mid_hash < target_hash {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo < u64::from(count) {
            Some(lo as u32)
        } else {
            None
        }
    }

    fn find_artist_by_norm(&self, artist_norm: &str) -> Option<(u32, ArtistRow)> {
        if artist_norm.is_empty() {
            return None;
        }
        let target_hash = fnv1a64(artist_norm);
        let start = self.lower_bound_hash(
            self.header.artists_off,
            self.header.artist_count,
            ARTIST_ROW_LEN,
            target_hash,
        )?;
        let mut idx = start;
        while idx < self.header.artist_count {
            let row = self.read_artist_row(idx)?;
            if row.hash != target_hash {
                break;
            }
            if let Some(name) = self.read_string(row.name_off, row.name_len)
                && norm_text(&name) == artist_norm
            {
                return Some((idx, row));
            }
            idx += 1;
        }
        None
    }

    fn find_artist(&self, artist_norm: &str, artist_mbid: Option<[u8; 16]>) -> Option<(u32, ArtistRow)> {
        if let Some(mbid) = artist_mbid
            && let Some(artist_id) =
                self.find_mbid(self.header.artist_mbid_off, self.header.artist_mbid_count, &mbid)
            && let Some(row) = self.read_artist_row(artist_id)
        {
            return Some((artist_id, row));
        }
        self.find_artist_by_norm(artist_norm)
    }

    fn find_recording_by_norm(&self, artist_norm: &str, title_norm: &str) -> Option<(u32, RecordingRow)> {
        if artist_norm.is_empty() || title_norm.is_empty() {
            return None;
        }
        let mut key = String::with_capacity(artist_norm.len() + 1 + title_norm.len());
        key.push_str(artist_norm);
        key.push('\0');
        key.push_str(title_norm);
        let target_hash = fnv1a64(&key);
        let start = self.lower_bound_hash(
            self.header.recordings_off,
            self.header.rec_count,
            REC_ROW_LEN,
            target_hash,
        )?;
        let mut idx = start;
        while idx < self.header.rec_count {
            let row = self.read_recording_row(idx)?;
            if row.hash != target_hash {
                break;
            }
            if let Some(title) = self.read_string(row.title_off, row.title_len)
                && norm_text(&title) == title_norm
                && let Some(artist_row) = self.read_artist_row(row.artist_id)
                && let Some(artist_name) = self.read_string(artist_row.name_off, artist_row.name_len)
                && norm_text(&artist_name) == artist_norm
            {
                return Some((idx, row));
            }
            idx += 1;
        }
        None
    }

    fn find_recording(
        &self,
        artist_norm: &str,
        title_norm: &str,
        rec_mbid: Option<[u8; 16]>,
    ) -> Option<(u32, RecordingRow)> {
        if let Some(mbid) = rec_mbid
            && let Some(rec_id) = self.find_mbid(self.header.rec_mbid_off, self.header.rec_mbid_count, &mbid)
            && let Some(row) = self.read_recording_row(rec_id)
        {
            return Some((rec_id, row));
        }
        self.find_recording_by_norm(artist_norm, title_norm)
    }

    fn find_tag(&self, tag_norm: &str) -> Option<(u32, TagRow)> {
        if tag_norm.is_empty() {
            return None;
        }
        let target_hash = fnv1a64(tag_norm);
        let start = self.lower_bound_hash(
            self.header.tags_off,
            self.header.tag_count,
            TAG_ROW_LEN,
            target_hash,
        )?;
        let mut idx = start;
        while idx < self.header.tag_count {
            let row = self.read_tag_row(idx)?;
            if row.hash != target_hash {
                break;
            }
            if let Some(name) = self.read_string(row.name_off, row.name_len)
                && norm_text(&name) == tag_norm
            {
                return Some((idx, row));
            }
            idx += 1;
        }
        None
    }

    fn recording_hit(&self, rec_id: u32, score: f64) -> Option<GraphTrackHit> {
        let row = self.read_recording_row(rec_id)?;
        let artist_row = self.read_artist_row(row.artist_id)?;
        let artist = self.read_string(artist_row.name_off, artist_row.name_len)?;
        let title = self.read_string(row.title_off, row.title_len)?;
        if artist.trim().is_empty() || title.trim().is_empty() {
            return None;
        }
        let release = self
            .read_string(row.release_off, row.release_len)
            .filter(|s| !s.trim().is_empty());
        Some(GraphTrackHit {
            artist,
            title,
            release,
            recording_mbid: format_uuid(&row.mbid),
            score: score.clamp(0.0, 1.0),
        })
    }

    fn artist_top_rec_ids(&self, row: &ArtistRow) -> Vec<u32> {
        self.read_u32_list(
            self.header.artist_top_recs_off,
            self.header.artist_top_recs_count,
            row.top_recs_off,
            u32::from(row.top_recs_len),
        )
    }

    fn similar_artist_tracks(
        &self,
        artist_row: &ArtistRow,
        limit: usize,
        scale: f64,
        out: &mut HashMap<(String, String), GraphTrackHit>,
        seed_exclude: Option<&(String, String)>,
    ) {
        let sim_artists = self.artist_links(artist_row);
        if sim_artists.is_empty() {
            return;
        }
        let mut artist_recs: Vec<(f64, Vec<u32>)> = Vec::with_capacity(sim_artists.len());
        let mut max_depth = 0usize;
        for (neighbor_artist_id, weight) in sim_artists {
            let Some(neighbor_row) = self.read_artist_row(neighbor_artist_id) else {
                continue;
            };
            let recs = self.artist_top_rec_ids(&neighbor_row);
            if recs.is_empty() {
                continue;
            }
            max_depth = max_depth.max(recs.len());
            let sim_score = (f64::from(weight) / 65535.0).clamp(0.0, 1.0);
            artist_recs.push((sim_score, recs));
        }
        let target_candidates = limit.saturating_mul(2).max(limit);
        for rank in 0..max_depth {
            if out.len() >= target_candidates {
                break;
            }
            let rank_decay = 1.0 / (1.0 + 0.15 * (rank as f64));
            for (sim_score, recs) in &artist_recs {
                let Some(&rec_id) = recs.get(rank) else {
                    continue;
                };
                let score = (sim_score * scale * rank_decay).clamp(0.0, 1.0);
                if let Some(hit) = self.recording_hit(rec_id, score) {
                    insert_candidate(out, hit, seed_exclude);
                }
            }
        }
    }

    /// The artists the graph's artist edges link to one, strongest first, each name with its
    /// weight from 0 to 1.
    fn similar_artist_names(
        &self,
        artist_norm: &str,
        artist_mbid: Option<[u8; 16]>,
        limit: usize,
    ) -> Vec<(String, f64)> {
        let Some((_, artist_row)) = self.find_artist(artist_norm, artist_mbid) else {
            return Vec::new();
        };
        let mut edges = self.artist_links(&artist_row);
        edges.sort_by_key(|edge| std::cmp::Reverse(edge.1));
        edges
            .into_iter()
            .filter_map(|(neighbor, weight)| {
                let row = self.read_artist_row(neighbor)?;
                let name = self.read_string(row.name_off, row.name_len)?;
                let weight = (f64::from(weight) / 65535.0).clamp(0.0, 1.0);
                (!name.trim().is_empty()).then_some((name, weight))
            })
            .take(limit)
            .collect()
    }
}

pub struct OpenMusicGraphStore {
    config_dir: PathBuf,
    graph_path: PathBuf,
    overlay_path: PathBuf,
    bundled_path: Option<PathBuf>,
    bundled_source: GraphSource,
    built_in_fallback: Option<PathBuf>,
    named_unusable: AtomicBool,
    notice: Mutex<Option<&'static str>>,
    _unrooted: UnrootedGuard<'static>,
    mounted: ArcSwap<Option<Arc<MountedGraph>>>,
    overlay: Mutex<OverlayFile>,
    cache: Mutex<BoundedCache>,
    generation: AtomicU64,
    install_lock: Mutex<()>,
}

impl OpenMusicGraphStore {
    pub fn new(config_dir: impl AsRef<Path>) -> Self {
        Self::with_bundled(config_dir, None)
    }

    /// The store over `config_dir`, with `bundled_path` as the graph the install carries: the
    /// newest of the two by build time is mounted where it lies, the config folder's on a tie,
    /// and a damaged one gives way to the other.
    pub fn with_bundled(config_dir: impl AsRef<Path>, bundled_path: Option<PathBuf>) -> Self {
        Self::with_bundled_as(config_dir, bundled_path, GraphSource::BuiltIn, None)
    }

    /// [`Self::with_bundled`], with `bundled_source` naming where the bundled graph came from:
    /// [`GraphSource::Named`] when an owner's `OCTO_MUSIC_GRAPH_FILE` picked it. When a named
    /// graph is missing or damaged, `built_in_fallback` takes its place as the built-in graph
    /// and the notice says so.
    pub fn with_bundled_as(
        config_dir: impl AsRef<Path>,
        bundled_path: Option<PathBuf>,
        bundled_source: GraphSource,
        built_in_fallback: Option<PathBuf>,
    ) -> Self {
        let config_dir = config_dir.as_ref().to_path_buf();
        let graph_path = crate::services::config_folder::at(&config_dir, GRAPH_FILENAME);
        let overlay_path = crate::services::config_folder::at(&config_dir, OVERLAY_FILENAME);
        let unrooted = UNROOTED.allow(&config_dir);
        let overlay = load_overlay(&overlay_path);
        let pick = open_newest_graph(
            &graph_path,
            bundled_path.as_deref(),
            bundled_source,
            built_in_fallback.as_deref(),
        );
        let notice = pick.notice();
        let named_unusable = pick.named_unusable;
        let mounted_graph = pick
            .opened
            .unwrap_or_else(|err| {
                warn!("Could not mount the open music graph: {err}");
                None
            })
            .map(|opened| Arc::new(opened.graph));
        Self {
            config_dir,
            graph_path,
            bundled_path,
            bundled_source,
            built_in_fallback,
            named_unusable: AtomicBool::new(named_unusable),
            notice: Mutex::new(notice),
            overlay_path,
            _unrooted: unrooted,
            mounted: ArcSwap::from_pointee(mounted_graph),
            overlay: Mutex::new(overlay),
            cache: Mutex::new(BoundedCache::new(CACHE_MAX_ENTRIES)),
            generation: AtomicU64::new(0),
            install_lock: Mutex::new(()),
        }
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn graph_path(&self) -> &Path {
        &self.graph_path
    }

    pub fn overlay_path(&self) -> &Path {
        &self.overlay_path
    }

    pub fn is_mounted(&self) -> bool {
        self.mounted.load().is_some()
    }

    pub fn has_data(&self) -> bool {
        self.is_mounted() || self.overlay_len() > 0
    }

    /// A plain note on why the graph in use is not the one an owner might expect (a missing or
    /// damaged named graph before anything else, then a damaged or older config-folder graph, or
    /// an update address with an older catalog), or none.
    pub fn notice(&self) -> Option<&'static str> {
        if self.named_file_unusable() {
            return Some(NOTE_NAMED_UNUSABLE);
        }
        *self.notice.lock()
    }

    /// True while the graph `OCTO_MUSIC_GRAPH_FILE` picked is missing or damaged, as of the last
    /// time the graphs on disk were read.
    pub fn named_file_unusable(&self) -> bool {
        self.named_unusable.load(AtomicOrdering::Acquire)
    }

    /// True when the graph in use was built at `built_unix_s`, whatever its source, so a
    /// download of a graph built then brings nothing new.
    pub fn has_graph_built_at(&self, built_unix_s: i64) -> bool {
        self.snapshot_meta()
            .is_some_and(|meta| meta.built_unix_s == built_unix_s)
    }

    /// True, with the notice set, when a graph built at `built_unix_s` is older than the graph
    /// in use, whatever its source, or no newer than a built-in or named one, so a download of
    /// it is not kept.
    pub fn decline_download_not_newer(&self, built_unix_s: i64) -> bool {
        let Some(meta) = self.snapshot_meta() else {
            return false;
        };
        let carried = meta.source != GraphSource::ConfigFolder;
        let declined = meta.built_unix_s > built_unix_s || (carried && meta.built_unix_s == built_unix_s);
        if declined {
            warn!(
                "The music graph at the update address is not newer than the one in use, so it is not kept"
            );
            *self.notice.lock() = Some(download_not_newer_note(meta.source));
        }
        declined
    }

    pub fn snapshot_meta(&self) -> Option<SnapshotMeta> {
        self.mounted.load().as_ref().as_ref().map(|g| g.meta.clone())
    }

    /// The mounted graph, held as it is now; None when no graph is mounted.
    pub fn view(&self) -> Option<GraphView> {
        self.mounted
            .load()
            .as_ref()
            .as_ref()
            .map(|graph| GraphView { graph: graph.clone() })
    }

    pub fn overlay_len(&self) -> usize {
        let overlay = self.overlay.lock();
        overlay_total_entries(&overlay)
    }

    pub fn cache_len(&self) -> usize {
        self.cache.lock().len()
    }

    fn invalidate_cache(&self) {
        self.generation.fetch_add(1, AtomicOrdering::AcqRel);
        self.cache.lock().clear();
    }

    fn insert_cache_if_current(&self, expected_generation: u64, key: CacheKey, answer: CachedAnswer) {
        let mut cache = self.cache.lock();
        if self.generation.load(AtomicOrdering::Acquire) == expected_generation {
            cache.insert(key, answer);
        }
    }

    /// Mounts the newest graph on disk again (see [`Self::with_bundled`]): true when it is not
    /// the one that was mounted, false when it is or when there is none.
    pub fn reload_from_disk(&self) -> Result<bool, String> {
        let _install_guard = self.install_lock.lock();
        let pick = self.open_newest_graph();
        self.named_unusable
            .store(pick.named_unusable, AtomicOrdering::Release);
        *self.notice.lock() = pick.notice();
        let Some(opened) = pick.opened? else {
            return Ok(false);
        };
        let graph = opened.graph;
        let changed = self
            .mounted
            .load()
            .as_ref()
            .as_ref()
            .is_none_or(|current| current.meta.sha256 != graph.meta.sha256);
        self.mounted.store(Arc::new(Some(Arc::new(graph))));
        self.invalidate_cache();
        Ok(changed)
    }

    fn open_newest_graph(&self) -> GraphPick {
        open_newest_graph(
            &self.graph_path,
            self.bundled_path.as_deref(),
            self.bundled_source,
            self.built_in_fallback.as_deref(),
        )
    }

    pub fn mount_readonly_path(&self, path: &Path) -> Result<SnapshotMeta, String> {
        let _install_guard = self.install_lock.lock();
        let graph = MountedGraph::open_and_verify(path, GraphSource::BuiltIn)?;
        let meta = graph.meta.clone();
        self.mounted.store(Arc::new(Some(Arc::new(graph))));
        self.invalidate_cache();
        Ok(meta)
    }

    pub fn install_snapshot_bytes(&self, bytes: &[u8]) -> Result<SnapshotMeta, String> {
        self.install_snapshot_bytes_or_reader(Cursor::new(bytes), SnapshotEncoding::Auto)
    }

    pub fn install_snapshot_from_file(
        &self,
        path: &Path,
        encoding: SnapshotEncoding,
    ) -> Result<SnapshotMeta, String> {
        let file = File::open(path).map_err(|err| {
            warn!("Could not open staged catalog file {}: {err}", path.display());
            ERR_READ_CATALOG.to_string()
        })?;
        self.install_snapshot_bytes_or_reader(file, encoding)
    }

    pub fn install_snapshot_bytes_or_reader<R: Read>(
        &self,
        mut reader: R,
        encoding: SnapshotEncoding,
    ) -> Result<SnapshotMeta, String> {
        let _install_guard = self.install_lock.lock();
        gated_fs::unrooted_create_dir_all(&self.config_dir).map_err(|err| {
            warn!(
                "Could not create config directory {}: {err}",
                self.config_dir.display()
            );
            ERR_SAVE_CATALOG.to_string()
        })?;

        let mut prefix = [0u8; 8];
        let mut prefix_len = 0usize;
        while prefix_len < prefix.len() {
            match reader.read(&mut prefix[prefix_len..]) {
                Ok(0) => break,
                Ok(n) => prefix_len += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    warn!("Could not read catalog stream: {err}");
                    return Err(ERR_READ_CATALOG.to_string());
                }
            }
        }
        if prefix_len == 0 {
            warn!("Catalog stream was empty");
            return Err(ERR_CATALOG_CORRUPT.to_string());
        }

        let detected = match encoding {
            SnapshotEncoding::Auto => {
                if prefix_len >= 8 && &prefix[..8] == OCTOGRAPH_MAGIC {
                    SnapshotEncoding::Raw
                } else if prefix_len >= 2 && prefix[0] == 0x1f && prefix[1] == 0x8b {
                    SnapshotEncoding::Gzip
                } else {
                    SnapshotEncoding::Brotli
                }
            }
            explicit => explicit,
        };

        let chained = Cursor::new(prefix[..prefix_len].to_vec()).chain(reader);
        let tmp_path = crate::services::config_folder::at(&self.config_dir, ".octo-music-graph.tmp");
        let mut tmp_guard = TempFileGuard::new(tmp_path.clone());
        let write_result = gated_fs::unrooted_sync::<Result<u64, StageError>, _>(&tmp_path, |p| {
            let mut out = File::create(p)?;
            let staged = match detected {
                SnapshotEncoding::Raw | SnapshotEncoding::Auto => {
                    stage_snapshot_stream(chained, &mut out, MAX_SNAPSHOT_BYTES, false)?
                }
                SnapshotEncoding::Gzip => {
                    let decoder = flate2::read::GzDecoder::new(chained);
                    stage_snapshot_stream(decoder, &mut out, MAX_SNAPSHOT_BYTES, true)?
                }
                SnapshotEncoding::Brotli => {
                    let decoder = brotli::Decompressor::new(chained, 64 * 1024);
                    stage_snapshot_stream(decoder, &mut out, MAX_SNAPSHOT_BYTES, true)?
                }
            };
            if staged.is_ok() {
                out.sync_all()?;
            }
            Ok(staged)
        });

        match write_result {
            Ok(Ok(_)) => {}
            Ok(Err(StageError::TooLarge)) => {
                warn!("Catalog exceeded 512 MB limit while unpacking");
                return Err(ERR_CATALOG_TOO_LARGE.to_string());
            }
            Ok(Err(StageError::Corrupt(detail))) => {
                warn!("Could not unpack catalog file: {detail}");
                return Err(ERR_CATALOG_CORRUPT.to_string());
            }
            Err(err) => {
                warn!("Could not stage catalog file {}: {err}", tmp_path.display());
                return Err(ERR_SAVE_CATALOG.to_string());
            }
        }

        let staged = MountedGraph::open_and_verify(&tmp_path, GraphSource::ConfigFolder)?.meta;
        if let Some(in_use) = self.snapshot_meta().filter(|meta| meta.sha256 == staged.sha256) {
            return Ok(in_use);
        }
        if self.decline_download_not_newer(staged.built_unix_s) {
            return self.snapshot_meta().ok_or_else(|| ERR_READ_CATALOG.to_string());
        }

        if let Err(err) = gated_fs::unrooted_rename(&tmp_path, &self.graph_path) {
            warn!(
                "Could not move catalog file {} into {}: {err}",
                tmp_path.display(),
                self.graph_path.display()
            );
            return Err(ERR_SAVE_CATALOG.to_string());
        }
        tmp_guard.disarm();
        sync_dir_best_effort(&self.config_dir);

        let pick = self.open_newest_graph();
        self.named_unusable
            .store(pick.named_unusable, AtomicOrdering::Release);
        let opened = pick.opened?.ok_or_else(|| ERR_READ_CATALOG.to_string())?;
        let source = opened.graph.meta.source;
        *self.notice.lock() = (source != GraphSource::ConfigFolder).then(|| download_not_newer_note(source));
        let graph = opened.graph;
        let meta = graph.meta.clone();
        self.mounted.store(Arc::new(Some(Arc::new(graph))));
        self.invalidate_cache();
        Ok(meta)
    }

    pub fn apply_delta_bytes(&self, bytes: &[u8]) -> Result<usize, String> {
        if bytes.len() < 8 + 32 + 4 + 32 {
            warn!("Catalog update patch is too small ({} bytes)", bytes.len());
            return Err(ERR_CATALOG_CORRUPT.to_string());
        }
        if bytes.len() > MAX_DELTA_BYTES {
            warn!("Catalog update patch exceeds limit ({} bytes)", bytes.len());
            return Err(ERR_UPDATE_TOO_LARGE.to_string());
        }
        if &bytes[0..8] != OCTODELTA_MAGIC {
            warn!("Catalog update patch has invalid header magic");
            return Err(ERR_CATALOG_CORRUPT.to_string());
        }
        let body_end = bytes.len() - 32;
        let expected_sha = &bytes[body_end..];
        let actual_sha: [u8; 32] = Sha256::digest(&bytes[..body_end]).into();
        if actual_sha.as_slice() != expected_sha {
            warn!("Catalog update patch checksum mismatch");
            return Err(ERR_CATALOG_CORRUPT.to_string());
        }

        let mut expected_base = [0u8; 32];
        expected_base.copy_from_slice(&bytes[8..40]);
        let payload_len = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]) as usize;
        if 44usize.checked_add(payload_len) != Some(body_end) {
            warn!("Catalog update patch length mismatch");
            return Err(ERR_CATALOG_CORRUPT.to_string());
        }

        let current_mounted = self.mounted.load();
        let Some(mounted) = current_mounted.as_ref() else {
            warn!("Catalog update patch rejected because no base catalog is installed");
            return Err(ERR_UPDATE_BASE_MISMATCH.to_string());
        };
        if mounted.meta.sha256 != expected_base {
            warn!("Catalog update patch base checksum does not match installed catalog");
            return Err(ERR_UPDATE_BASE_MISMATCH.to_string());
        }

        let payload: GraphDeltaPayload = serde_json::from_slice(&bytes[44..body_end]).map_err(|err| {
            warn!("Catalog update patch body could not be parsed: {err}");
            ERR_CATALOG_CORRUPT.to_string()
        })?;

        let now = utc_100ns(Utc::now());
        let mut applied = 0usize;
        let mut overlay = self.overlay.lock();
        let mut staged = overlay.clone();
        staged.version = 1;

        for entry in payload.pairs {
            if insert_pair_entry(
                &mut staged,
                &entry.seed_artist,
                &entry.seed_title,
                &entry.artist,
                &entry.title,
                entry.score,
                now,
            ) {
                applied += 1;
            }
        }
        for entry in payload.artists {
            if insert_artist_entry(
                &mut staged,
                &entry.seed_artist,
                &entry.artist,
                &entry.title,
                entry.score,
                now,
            ) {
                applied += 1;
            }
        }
        for entry in payload.tags {
            if insert_tag_entry(
                &mut staged,
                &entry.tag,
                &entry.artist,
                &entry.title,
                entry.score,
                now,
            ) {
                applied += 1;
            }
        }

        enforce_overlay_cap(&mut staged, OVERLAY_MAX_ENTRIES);
        persist_overlay(&self.overlay_path, &staged)?;
        *overlay = staged;
        drop(overlay);
        self.invalidate_cache();
        Ok(applied)
    }

    pub fn record_overlay_pair(
        &self,
        seed_artist: &str,
        seed_title: &str,
        related_artist: &str,
        related_title: &str,
        score: f64,
    ) -> Result<(), String> {
        let now = utc_100ns(Utc::now());
        let mut overlay = self.overlay.lock();
        let mut staged = overlay.clone();
        staged.version = 1;
        if !insert_pair_entry(
            &mut staged,
            seed_artist,
            seed_title,
            related_artist,
            related_title,
            score,
            now,
        ) {
            return Ok(());
        }
        enforce_overlay_cap(&mut staged, OVERLAY_MAX_ENTRIES);
        persist_overlay(&self.overlay_path, &staged)?;
        *overlay = staged;
        drop(overlay);
        self.invalidate_cache();
        Ok(())
    }

    pub fn record_overlay_tag(&self, tag: &str, artist: &str, title: &str, score: f64) -> Result<(), String> {
        let now = utc_100ns(Utc::now());
        let mut overlay = self.overlay.lock();
        let mut staged = overlay.clone();
        staged.version = 1;
        if !insert_tag_entry(&mut staged, tag, artist, title, score, now) {
            return Ok(());
        }
        enforce_overlay_cap(&mut staged, OVERLAY_MAX_ENTRIES);
        persist_overlay(&self.overlay_path, &staged)?;
        *overlay = staged;
        drop(overlay);
        self.invalidate_cache();
        Ok(())
    }

    pub fn songs_like(
        &self,
        artist: &str,
        title: &str,
        rec_mbid: Option<&str>,
        artist_mbid: Option<&str>,
        limit: usize,
    ) -> Vec<GraphTrackHit> {
        self.songs_like_detailed(artist, title, rec_mbid, artist_mbid, limit)
            .0
    }

    pub fn songs_like_detailed(
        &self,
        artist: &str,
        title: &str,
        rec_mbid: Option<&str>,
        artist_mbid: Option<&str>,
        limit: usize,
    ) -> (Vec<GraphTrackHit>, bool) {
        if limit == 0 {
            return (Vec::new(), false);
        }
        let artist_norm = norm_text(artist);
        let title_norm = norm_text(title);
        let parsed_rec_mbid = rec_mbid.and_then(parse_uuid);
        let parsed_artist_mbid = artist_mbid.and_then(parse_uuid);

        let cache_key = CacheKey::SongsLike {
            artist: artist_norm.clone(),
            title: title_norm.clone(),
            rec_mbid: parsed_rec_mbid,
            artist_mbid: parsed_artist_mbid,
            limit,
        };
        if let Some(cached) = self.cache.lock().get(&cache_key) {
            return (cached.hits, cached.direct_song);
        }
        let generation = self.generation.load(AtomicOrdering::Acquire);

        let seed_exclude = if !artist_norm.is_empty() && !title_norm.is_empty() {
            Some((artist_norm.clone(), title_norm.clone()))
        } else {
            None
        };

        let mut candidates: HashMap<(String, String), GraphTrackHit> = HashMap::new();
        let mut direct_song = false;

        if let Some(graph) = self.mounted.load().as_ref() {
            let mut resolved_artist_row: Option<ArtistRow> = None;
            if let Some((_, rec_row)) = graph.find_recording(&artist_norm, &title_norm, parsed_rec_mbid) {
                let edges = graph.read_edges(
                    graph.header.rec_edges_off,
                    graph.header.rec_edges_count,
                    rec_row.sim_off,
                    rec_row.sim_len,
                );
                for (neighbor_rec_id, weight) in edges {
                    let score = (f64::from(weight) / 65535.0).clamp(0.0, 1.0);
                    if let Some(hit) = graph.recording_hit(neighbor_rec_id, score)
                        && insert_candidate(&mut candidates, hit, seed_exclude.as_ref())
                    {
                        direct_song = true;
                    }
                }
                resolved_artist_row = graph.read_artist_row(rec_row.artist_id);
            }
            if resolved_artist_row.is_none() {
                resolved_artist_row = graph
                    .find_artist(&artist_norm, parsed_artist_mbid)
                    .map(|(_, row)| row);
            }
            if let Some(artist_row) = resolved_artist_row {
                graph.similar_artist_tracks(&artist_row, limit, 0.72, &mut candidates, seed_exclude.as_ref());
            }
        }

        if let Some(pair_key) = overlay_pair_key(&artist_norm, &title_norm) {
            let overlay = self.overlay.lock();
            if let Some(bucket) = overlay.pairs.get(&pair_key) {
                for entry in &bucket.hits {
                    let hit = GraphTrackHit {
                        artist: entry.artist.clone(),
                        title: entry.title.clone(),
                        release: None,
                        recording_mbid: None,
                        score: sanitize_score(entry.score),
                    };
                    if insert_candidate(&mut candidates, hit, seed_exclude.as_ref()) {
                        direct_song = true;
                    }
                }
            }
        }

        let hits = finalize_candidates(candidates, limit);
        self.insert_cache_if_current(
            generation,
            cache_key,
            CachedAnswer {
                hits: hits.clone(),
                direct_song,
            },
        );
        (hits, direct_song)
    }

    pub fn artist_songs(&self, artist: &str, artist_mbid: Option<&str>, limit: usize) -> Vec<GraphTrackHit> {
        if limit == 0 {
            return Vec::new();
        }
        let artist_norm = norm_text(artist);
        let parsed_artist_mbid = artist_mbid.and_then(parse_uuid);
        let cache_key = CacheKey::ArtistSongs {
            artist: artist_norm.clone(),
            artist_mbid: parsed_artist_mbid,
            limit,
        };
        if let Some(cached) = self.cache.lock().get(&cache_key) {
            return cached.hits;
        }
        let generation = self.generation.load(AtomicOrdering::Acquire);

        let mut candidates: HashMap<(String, String), GraphTrackHit> = HashMap::new();
        if let Some(graph) = self.mounted.load().as_ref()
            && let Some((_, artist_row)) = graph.find_artist(&artist_norm, parsed_artist_mbid)
        {
            graph.similar_artist_tracks(&artist_row, limit, 1.0, &mut candidates, None);
        }

        if !artist_norm.is_empty() {
            let overlay = self.overlay.lock();
            if let Some(bucket) = overlay.artists.get(&artist_norm) {
                for entry in &bucket.hits {
                    let hit = GraphTrackHit {
                        artist: entry.artist.clone(),
                        title: entry.title.clone(),
                        release: None,
                        recording_mbid: None,
                        score: sanitize_score(entry.score),
                    };
                    insert_candidate(&mut candidates, hit, None);
                }
            }
        }

        let hits = finalize_candidates(candidates, limit);
        self.insert_cache_if_current(
            generation,
            cache_key,
            CachedAnswer {
                hits: hits.clone(),
                direct_song: false,
            },
        );
        hits
    }

    /// The artists the mounted graph links to `artist` (found by `artist_mbid`, else by
    /// name), strongest first, at most `limit`, each with its weight from 0 to 1. Empty when no
    /// graph is mounted or the graph does not know the artist.
    pub fn similar_artists(
        &self,
        artist: &str,
        artist_mbid: Option<&str>,
        limit: usize,
    ) -> Vec<(String, f64)> {
        if limit == 0 {
            return Vec::new();
        }
        let mounted = self.mounted.load();
        let Some(graph) = mounted.as_ref() else {
            return Vec::new();
        };
        graph.similar_artist_names(&norm_text(artist), artist_mbid.and_then(parse_uuid), limit)
    }

    /// The artist's own songs, the most played first, at most `limit`.
    pub fn artist_top_songs(&self, artist: &str, limit: usize) -> Vec<GraphTrackHit> {
        let mounted = self.mounted.load();
        let Some(graph) = mounted.as_ref() else {
            return Vec::new();
        };
        let Some((_, row)) = graph.find_artist(&norm_text(artist), None) else {
            return Vec::new();
        };
        graph
            .artist_top_rec_ids(&row)
            .into_iter()
            .take(limit)
            .filter_map(|song| graph.recording_hit(song, 1.0))
            .collect()
    }

    /// The genres that fit the artist, best first, at most `limit`.
    pub fn artist_genres(&self, artist: &str, limit: usize) -> Vec<String> {
        let mounted = self.mounted.load();
        let Some(graph) = mounted.as_ref() else {
            return Vec::new();
        };
        let Some((id, row)) = graph.find_artist(&norm_text(artist), None) else {
            return Vec::new();
        };
        graph
            .artist_genres()
            .genres_of(id, &graph.artist_links(&row))
            .into_iter()
            .filter_map(|(genre, _)| {
                let row = graph.read_tag_row(genre)?;
                graph.read_string(row.name_off, row.name_len)
            })
            .filter(|name| is_music_genre(name))
            .take(limit)
            .collect()
    }

    pub fn tag_songs(&self, tag: &str, limit: usize) -> Vec<GraphTrackHit> {
        if limit == 0 {
            return Vec::new();
        }
        let tag_norm = norm_text(tag);
        if tag_norm.is_empty() {
            return Vec::new();
        }
        let cache_key = CacheKey::TagSongs {
            tag: tag_norm.clone(),
            limit,
        };
        if let Some(cached) = self.cache.lock().get(&cache_key) {
            return cached.hits;
        }
        let generation = self.generation.load(AtomicOrdering::Acquire);

        let mut candidates: HashMap<(String, String), GraphTrackHit> = HashMap::new();
        if let Some(graph) = self.mounted.load().as_ref()
            && let Some((tag_id, tag_row)) = graph.find_tag(&tag_norm)
        {
            let artist_cap = limit.saturating_mul(4).clamp(256, 4096) as u32;
            let artist_ids = graph.read_u32_list(
                graph.header.tag_artists_off,
                graph.header.tag_artists_count,
                tag_row.artists_off,
                tag_row.artists_len.min(artist_cap),
            );
            let mut per_artist: Vec<(usize, Vec<u32>)> = Vec::with_capacity(artist_ids.len());
            let mut max_depth = 0usize;
            for (artist_rank, artist_row) in graph.by_genre_fit(artist_ids, tag_id).into_iter().enumerate() {
                let recs = graph.artist_top_rec_ids(&artist_row);
                if recs.is_empty() {
                    continue;
                }
                max_depth = max_depth.max(recs.len());
                per_artist.push((artist_rank, recs));
            }
            let target_candidates = limit.saturating_mul(2).max(limit);
            for rec_rank in 0..max_depth {
                if candidates.len() >= target_candidates {
                    break;
                }
                for (artist_rank, recs) in &per_artist {
                    let Some(&rec_id) = recs.get(rec_rank) else {
                        continue;
                    };
                    let score = 1.0 / (1.0 + 0.08 * (*artist_rank as f64) + 0.18 * (rec_rank as f64));
                    if let Some(hit) = graph.recording_hit(rec_id, score) {
                        insert_candidate(&mut candidates, hit, None);
                    }
                }
            }
        }

        {
            let overlay = self.overlay.lock();
            if let Some(bucket) = overlay.tags.get(&tag_norm) {
                for entry in &bucket.hits {
                    let hit = GraphTrackHit {
                        artist: entry.artist.clone(),
                        title: entry.title.clone(),
                        release: None,
                        recording_mbid: None,
                        score: sanitize_score(entry.score),
                    };
                    insert_candidate(&mut candidates, hit, None);
                }
            }
        }

        let hits = finalize_candidates(candidates, limit);
        self.insert_cache_if_current(
            generation,
            cache_key,
            CachedAnswer {
                hits: hits.clone(),
                direct_song: false,
            },
        );
        hits
    }
}

/// Where the graph the install carries is: `OCTO_MUSIC_GRAPH_FILE` when set, else
/// [`BUNDLED_GRAPH_FILE`] beside the executable when it is there (the image and the Linux
/// tarballs), else none. A variable that names something other than a file is logged by name.
pub fn bundled_graph_file() -> Option<PathBuf> {
    let named = std::env::var(BUNDLED_GRAPH_FILE_ENV).ok();
    let found = resolve_bundled_graph_file(named.clone(), executable_dir().as_deref());
    if let Some(path) = found.as_ref().filter(|path| !path.is_file())
        && named.is_some()
    {
        warn!(
            "{BUNDLED_GRAPH_FILE_ENV} names {}, which is not a file, so it is not used",
            path.display()
        );
    }
    found
}

/// [`BUNDLED_GRAPH_FILE`] beside the executable when it is there, whatever
/// `OCTO_MUSIC_GRAPH_FILE` says: the built-in graph a missing or damaged named one gives way to.
pub fn built_in_graph_beside_binary() -> Option<PathBuf> {
    resolve_bundled_graph_file(None, executable_dir().as_deref())
}

fn executable_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// True for the notes about the update address, which only matter while one is set.
pub fn is_update_address_note(note: &str) -> bool {
    [
        NOTE_DOWNLOAD_NOT_NEWER,
        NOTE_DOWNLOAD_NOT_NEWER_NAMED,
        NOTE_DOWNLOAD_OLDER,
    ]
    .contains(&note)
}

fn download_not_newer_note(in_use: GraphSource) -> &'static str {
    match in_use {
        GraphSource::BuiltIn => NOTE_DOWNLOAD_NOT_NEWER,
        GraphSource::Named => NOTE_DOWNLOAD_NOT_NEWER_NAMED,
        GraphSource::ConfigFolder => NOTE_DOWNLOAD_OLDER,
    }
}

/// [`bundled_graph_file`] over explicit inputs.
pub fn resolve_bundled_graph_file(env: Option<String>, exe_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = env.filter(|value| !value.trim().is_empty()) {
        return Some(PathBuf::from(path.trim()));
    }
    exe_dir
        .map(|dir| dir.join(BUNDLED_GRAPH_FILE))
        .filter(|path| path.is_file())
}

/// The build time in a stream's first [`GRAPH_HEADER_PEEK_BYTES`], when it starts as an
/// uncompressed graph.
pub fn peek_built_unix_s(prefix: &[u8]) -> Option<i64> {
    (prefix.len() >= GRAPH_HEADER_PEEK_BYTES && prefix.starts_with(OCTOGRAPH_MAGIC))
        .then(|| le_i64(prefix, 16))
}

struct OpenedGraph {
    graph: MountedGraph,
    config_damaged: bool,
    config_built_unix_s: Option<i64>,
}

impl OpenedGraph {
    fn notice(&self) -> Option<&'static str> {
        let named = match self.graph.meta.source {
            GraphSource::ConfigFolder => return None,
            GraphSource::BuiltIn => false,
            GraphSource::Named => true,
        };
        if self.config_damaged {
            return Some(if named {
                NOTE_CONFIG_DAMAGED_NAMED
            } else {
                NOTE_CONFIG_DAMAGED
            });
        }
        let older = self
            .config_built_unix_s
            .is_some_and(|built| built < self.graph.meta.built_unix_s);
        older.then_some(if named {
            NOTE_CONFIG_OLDER_NAMED
        } else {
            NOTE_CONFIG_OLDER
        })
    }
}

struct GraphPick {
    opened: Result<Option<OpenedGraph>, String>,
    named_unusable: bool,
}

impl GraphPick {
    fn notice(&self) -> Option<&'static str> {
        if self.named_unusable {
            return Some(NOTE_NAMED_UNUSABLE);
        }
        self.opened
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .and_then(OpenedGraph::notice)
    }
}

fn header_built_unix_s(path: &Path) -> Option<i64> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if !(HEADER_LEN + SHA256_LEN..=MAX_SNAPSHOT_BYTES).contains(&file_len) {
        return None;
    }
    let mut hdr = [0u8; HEADER_LEN as usize];
    file.read_exact(&mut hdr).ok()?;
    parse_and_validate_header(&hdr, file_len - SHA256_LEN)
        .ok()
        .map(|header| header.built_unix_s)
}

type GraphCandidate<'a> = (&'a Path, GraphSource, Option<i64>);

fn graph_candidate(path: &Path, source: GraphSource) -> Option<GraphCandidate<'_>> {
    if !path.is_file() {
        return None;
    }
    let built = header_built_unix_s(path);
    if built.is_none() {
        warn!(
            "The music graph at {} is damaged; any other graph is tried first",
            path.display()
        );
    }
    Some((path, source, built))
}

fn newest_graph_first<'a>(
    config_path: &'a Path,
    bundled_path: Option<&'a Path>,
    bundled_source: GraphSource,
) -> Vec<GraphCandidate<'a>> {
    let mut found: Vec<GraphCandidate<'a>> = [
        (Some(config_path), GraphSource::ConfigFolder),
        (bundled_path, bundled_source),
    ]
    .into_iter()
    .filter_map(|(path, source)| path.and_then(|p| graph_candidate(p, source)))
    .collect();
    found.sort_by_key(|(_, _, built)| std::cmp::Reverse(*built));
    found
}

fn add_built_in_fallback<'a>(
    candidates: &mut Vec<GraphCandidate<'a>>,
    untried_from: usize,
    built_in_fallback: Option<&'a Path>,
) {
    if let Some(candidate) = built_in_fallback.and_then(|path| graph_candidate(path, GraphSource::BuiltIn)) {
        candidates.push(candidate);
        candidates[untried_from..].sort_by_key(|(_, _, built)| std::cmp::Reverse(*built));
    }
}

fn open_newest_graph<'a>(
    config_path: &'a Path,
    bundled_path: Option<&'a Path>,
    bundled_source: GraphSource,
    built_in_fallback: Option<&'a Path>,
) -> GraphPick {
    let mut candidates = newest_graph_first(config_path, bundled_path, bundled_source);
    let mut named_unusable = bundled_source == GraphSource::Named
        && !candidates
            .iter()
            .any(|(_, source, built)| *source == GraphSource::Named && built.is_some());
    if named_unusable {
        candidates.retain(|(_, source, _)| *source != GraphSource::Named);
        add_built_in_fallback(&mut candidates, 0, built_in_fallback);
    }
    let mut config_damaged = candidates
        .iter()
        .any(|(_, source, built)| *source == GraphSource::ConfigFolder && built.is_none());
    let config_built_unix_s = candidates
        .iter()
        .find_map(|(_, source, built)| (*source == GraphSource::ConfigFolder).then_some(*built).flatten());
    let mut first_err = None;
    let mut next = 0;
    while let Some(&(path, source, _)) = candidates.get(next) {
        next += 1;
        match MountedGraph::open_and_verify(path, source) {
            Ok(graph) => {
                return GraphPick {
                    opened: Ok(Some(OpenedGraph {
                        graph,
                        config_damaged,
                        config_built_unix_s,
                    })),
                    named_unusable,
                };
            }
            Err(err) => {
                warn!(
                    "Could not mount the music graph at {}: {err}; trying the next one",
                    path.display()
                );
                config_damaged |= source == GraphSource::ConfigFolder;
                if source == GraphSource::Named {
                    named_unusable = true;
                    add_built_in_fallback(&mut candidates, next, built_in_fallback);
                }
                first_err.get_or_insert(err);
            }
        }
    }
    GraphPick {
        opened: first_err.map_or(Ok(None), Err),
        named_unusable,
    }
}

pub fn fnv1a64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// The mounted graph, held for one radio so every id it reads comes from the same file.
#[derive(Clone)]
pub struct GraphView {
    graph: Arc<MountedGraph>,
}

/// Rows read per call while the graph's links are loaded: about 1 MB of recordings at a time.
const LINK_ROWS_PER_READ: u64 = 16_384;

impl GraphView {
    /// The SHA-256 of the graph file, which names the ids below.
    pub fn sha256(&self) -> [u8; 32] {
        self.graph.meta.sha256
    }

    /// The song's recording and that recording's artist: by MusicBrainz id, else by artist and
    /// title, else by main artist and title when it differs.
    pub fn recording(
        &self,
        artist: &str,
        main_artist: &str,
        title: &str,
        recording_mbid: Option<&str>,
    ) -> Option<(u32, u32)> {
        self.recording_by_norm(
            &norm_text(artist),
            &norm_text(main_artist),
            &norm_text(title),
            recording_mbid,
        )
    }

    /// [`Self::recording`] for names already through [`norm_text`].
    pub fn recording_by_norm(
        &self,
        artist_norm: &str,
        main_norm: &str,
        title_norm: &str,
        recording_mbid: Option<&str>,
    ) -> Option<(u32, u32)> {
        self.graph
            .find_recording(artist_norm, title_norm, recording_mbid.and_then(parse_uuid))
            .or_else(|| {
                (main_norm != artist_norm)
                    .then(|| self.graph.find_recording_by_norm(main_norm, title_norm))
                    .flatten()
            })
            .map(|(id, row)| (id, row.artist_id))
    }

    /// The artist the graph names `artist`.
    pub fn artist_id(&self, artist: &str) -> Option<u32> {
        self.artist_id_by_norm(&norm_text(artist))
    }

    /// [`Self::artist_id`] for a name already through [`norm_text`].
    pub fn artist_id_by_norm(&self, artist_norm: &str) -> Option<u32> {
        self.graph.find_artist_by_norm(artist_norm).map(|(id, _)| id)
    }

    /// Every song and artist link of the graph, read once into memory so a radio reads no file;
    /// None when a read fails.
    pub fn links(&self) -> Option<GraphLinks> {
        let graph = &self.graph;
        let header = &graph.header;
        let mut links = GraphLinks {
            sha256: self.sha256(),
            artist_start: Vec::with_capacity(header.artist_count as usize),
            artist_len: Vec::with_capacity(header.artist_count as usize),
            artist_to: Vec::new(),
            artist_weight: Vec::new(),
            recording_start: Vec::with_capacity(header.rec_count as usize),
            recording_len: Vec::with_capacity(header.rec_count as usize),
            recording_artist: Vec::with_capacity(header.rec_count as usize),
            recording_to: Vec::new(),
            recording_weight: Vec::new(),
        };
        graph.read_rows(
            header.artists_off,
            u64::from(header.artist_count),
            ARTIST_ROW_LEN,
            |raw| {
                links.artist_start.push(le_u32(raw, 20));
                links.artist_len.push(le_u16(raw, 24));
            },
        )?;
        graph.read_rows(
            header.recordings_off,
            u64::from(header.rec_count),
            REC_ROW_LEN,
            |raw| {
                links.recording_artist.push(le_u32(raw, 8));
                links.recording_start.push(le_u32(raw, 28));
                links.recording_len.push(le_u16(raw, 32));
            },
        )?;
        let (to, weight) = graph.read_edge_table(header.artist_edges_off, header.artist_edges_count)?;
        links.artist_to = to;
        links.artist_weight = weight;
        let (to, weight) = graph.read_edge_table(header.rec_edges_off, header.rec_edges_count)?;
        links.recording_to = to;
        links.recording_weight = weight;
        Some(links)
    }

    /// How many reads the graph file has had since it was mounted.
    #[cfg(test)]
    pub(crate) fn reads(&self) -> usize {
        self.graph.reader.reads.load(AtomicOrdering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn recording_names(&self, limit: u32) -> Vec<(String, String)> {
        (0..self.graph.header.rec_count.min(limit))
            .filter_map(|id| {
                let row = self.graph.read_recording_row(id)?;
                let artist = self.graph.read_artist_row(row.artist_id)?;
                Some((
                    self.graph.read_string(artist.name_off, artist.name_len)?,
                    self.graph.read_string(row.title_off, row.title_len)?,
                ))
            })
            .collect()
    }
}

impl MountedGraph {
    fn read_rows(&self, base: u64, count: u64, row_len: u64, mut each: impl FnMut(&[u8])) -> Option<()> {
        let mut done = 0u64;
        while done < count {
            let rows = (count - done).min(LINK_ROWS_PER_READ);
            let mut buf = vec![0u8; usize::try_from(rows * row_len).ok()?];
            self.reader
                .read_exact_at(base.checked_add(done * row_len)?, &mut buf)
                .ok()?;
            for raw in buf.chunks_exact(row_len as usize) {
                each(raw);
            }
            done += rows;
        }
        Some(())
    }

    fn read_edge_table(&self, base: u64, count: u64) -> Option<(Vec<u32>, Vec<u16>)> {
        let mut to = Vec::with_capacity(usize::try_from(count).ok()?);
        let mut weight = Vec::with_capacity(usize::try_from(count).ok()?);
        self.read_rows(base, count, EDGE_ROW_LEN, |raw| {
            to.push(le_u32(raw, 0));
            weight.push(le_u16(raw, 4));
        })?;
        Some((to, weight))
    }
}

/// The graph's song and artist links held in memory, for one graph file: about 32 MB for the
/// shipped graph, one copy for every listener.
pub struct GraphLinks {
    sha256: [u8; 32],
    artist_start: Vec<u32>,
    artist_len: Vec<u16>,
    artist_to: Vec<u32>,
    artist_weight: Vec<u16>,
    recording_start: Vec<u32>,
    recording_len: Vec<u16>,
    recording_artist: Vec<u32>,
    recording_to: Vec<u32>,
    recording_weight: Vec<u16>,
}

impl GraphLinks {
    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    /// The bytes the links hold.
    pub fn bytes(&self) -> usize {
        self.artist_start.capacity() * 4
            + self.artist_len.capacity() * 2
            + self.artist_to.capacity() * 4
            + self.artist_weight.capacity() * 2
            + self.recording_start.capacity() * 4
            + self.recording_len.capacity() * 2
            + self.recording_artist.capacity() * 4
            + self.recording_to.capacity() * 4
            + self.recording_weight.capacity() * 2
    }

    pub fn recording_artist(&self, recording: u32) -> Option<u32> {
        self.recording_artist.get(recording as usize).copied()
    }

    /// The recordings linked to one, each with its weight from 0 to 1.
    pub fn recording_links(&self, recording: u32) -> impl Iterator<Item = (u32, f32)> + '_ {
        let at = recording as usize;
        Self::span(
            &self.recording_to,
            &self.recording_weight,
            self.recording_start.get(at).copied(),
            self.recording_len.get(at).copied(),
        )
    }

    /// The artists linked to one, each with its weight from 0 to 1.
    pub fn artist_links(&self, artist: u32) -> impl Iterator<Item = (u32, f32)> + '_ {
        let at = artist as usize;
        Self::span(
            &self.artist_to,
            &self.artist_weight,
            self.artist_start.get(at).copied(),
            self.artist_len.get(at).copied(),
        )
    }

    fn span<'a>(
        to: &'a [u32],
        weight: &'a [u16],
        start: Option<u32>,
        len: Option<u16>,
    ) -> impl Iterator<Item = (u32, f32)> + 'a {
        let start = start.unwrap_or(0) as usize;
        let end = start.saturating_add(usize::from(len.unwrap_or(0)));
        let range = if end <= to.len() { start..end } else { 0..0 };
        to[range.clone()]
            .iter()
            .zip(&weight[range])
            .map(|(id, weight)| (*id, f32::from(*weight) / 65535.0))
    }
}

pub fn norm_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

pub fn parse_uuid(s: &str) -> Option<[u8; 16]> {
    let mut out = [0u8; 16];
    let mut idx = 0usize;
    let mut hi: Option<u8> = None;
    for b in s.bytes() {
        if b == b'-' {
            continue;
        }
        let v = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        if let Some(h) = hi.take() {
            if idx >= 16 {
                return None;
            }
            out[idx] = (h << 4) | v;
            idx += 1;
        } else {
            hi = Some(v);
        }
    }
    if idx == 16 && hi.is_none() {
        Some(out)
    } else {
        None
    }
}

pub fn encode_delta_v1(
    expected_base_sha256: &[u8; 32],
    payload: &GraphDeltaPayload,
) -> Result<Vec<u8>, String> {
    let json = serde_json::to_vec(payload).map_err(|err| {
        warn!("Could not encode catalog update patch: {err}");
        ERR_SAVE_OVERLAY.to_string()
    })?;
    let payload_len = u32::try_from(json.len()).map_err(|_| ERR_UPDATE_TOO_LARGE.to_string())?;
    let mut out = Vec::with_capacity(8 + 32 + 4 + json.len() + 32);
    out.extend_from_slice(OCTODELTA_MAGIC);
    out.extend_from_slice(expected_base_sha256);
    out.extend_from_slice(&payload_len.to_le_bytes());
    out.extend_from_slice(&json);
    let sha: [u8; 32] = Sha256::digest(&out).into();
    out.extend_from_slice(&sha);
    Ok(out)
}

pub fn utc_100ns(dt: DateTime<Utc>) -> DateTime<Utc> {
    let nanos = (dt.nanosecond() / 100) * 100;
    dt.with_nanosecond(nanos).unwrap_or(dt)
}

fn format_uuid(bytes: &[u8; 16]) -> Option<String> {
    if *bytes == [0u8; 16] {
        return None;
    }
    let encoded = hex::encode(bytes);
    Some(format!(
        "{}-{}-{}-{}-{}",
        &encoded[0..8],
        &encoded[8..12],
        &encoded[12..16],
        &encoded[16..20],
        &encoded[20..32]
    ))
}

fn le_u16(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([bytes[off], bytes[off + 1]])
}

fn le_u32(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

fn le_u64(bytes: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
        bytes[off + 4],
        bytes[off + 5],
        bytes[off + 6],
        bytes[off + 7],
    ])
}

fn le_i64(bytes: &[u8], off: usize) -> i64 {
    i64::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
        bytes[off + 4],
        bytes[off + 5],
        bytes[off + 6],
        bytes[off + 7],
    ])
}

fn parse_and_validate_header(
    hdr: &[u8; HEADER_LEN as usize],
    payload_len: u64,
) -> Result<GraphHeader, String> {
    if &hdr[0..8] != OCTOGRAPH_MAGIC {
        return Err("Graph snapshot has an invalid header magic.".to_string());
    }
    let version = le_u32(hdr, 8);
    if version != 1 {
        return Err(format!("Unsupported graph snapshot version {version}."));
    }
    let flags = le_u32(hdr, 12);
    let built_unix_s = le_i64(hdr, 16);
    let artist_count = le_u32(hdr, 24);
    let rec_count = le_u32(hdr, 28);
    let tag_count = le_u32(hdr, 32);

    let artists_off = le_u64(hdr, 40);
    let artist_mbid_off = le_u64(hdr, 48);
    let artist_mbid_count = le_u64(hdr, 56);
    let artist_edges_off = le_u64(hdr, 64);
    let artist_top_recs_off = le_u64(hdr, 72);
    let recordings_off = le_u64(hdr, 80);
    let rec_mbid_off = le_u64(hdr, 88);
    let rec_mbid_count = le_u64(hdr, 96);
    let rec_edges_off = le_u64(hdr, 104);
    let tags_off = le_u64(hdr, 112);
    let tag_artists_off = le_u64(hdr, 120);
    let strings_off = le_u64(hdr, 128);
    let strings_len = le_u64(hdr, 136);
    let manifest_off = le_u64(hdr, 144);
    let manifest_len = le_u64(hdr, 152);

    let checked_range =
        |start: u64, count: u64, row_len: u64, next_off: u64, label: &str| -> Result<(), String> {
            let byte_len = count
                .checked_mul(row_len)
                .ok_or_else(|| format!("Graph snapshot {label} byte length overflow."))?;
            let end = start
                .checked_add(byte_len)
                .ok_or_else(|| format!("Graph snapshot {label} offset overflow."))?;
            if end > next_off || next_off > payload_len {
                return Err(format!("Graph snapshot {label} section bounds are invalid."));
            }
            Ok(())
        };

    if artists_off < HEADER_LEN || artists_off > payload_len {
        return Err("Graph snapshot artists offset is out of bounds.".to_string());
    }
    checked_range(
        artists_off,
        u64::from(artist_count),
        ARTIST_ROW_LEN,
        artist_mbid_off,
        "artists",
    )?;
    checked_range(
        artist_mbid_off,
        artist_mbid_count,
        MBID_ROW_LEN,
        artist_edges_off,
        "artist_mbid",
    )?;

    if artist_edges_off > artist_top_recs_off || artist_top_recs_off > payload_len {
        return Err("Graph snapshot artist_edges bounds are invalid.".to_string());
    }
    let artist_edges_bytes = artist_top_recs_off - artist_edges_off;
    if !artist_edges_bytes.is_multiple_of(EDGE_ROW_LEN) {
        return Err("Graph snapshot artist_edges table is misaligned.".to_string());
    }
    let artist_edges_count = artist_edges_bytes / EDGE_ROW_LEN;

    if artist_top_recs_off > recordings_off || recordings_off > payload_len {
        return Err("Graph snapshot artist_top_recs bounds are invalid.".to_string());
    }
    let artist_top_recs_bytes = recordings_off - artist_top_recs_off;
    if !artist_top_recs_bytes.is_multiple_of(ID_ENTRY_LEN) {
        return Err("Graph snapshot artist_top_recs table is misaligned.".to_string());
    }
    let artist_top_recs_count = artist_top_recs_bytes / ID_ENTRY_LEN;

    checked_range(
        recordings_off,
        u64::from(rec_count),
        REC_ROW_LEN,
        rec_mbid_off,
        "recordings",
    )?;
    checked_range(
        rec_mbid_off,
        rec_mbid_count,
        MBID_ROW_LEN,
        rec_edges_off,
        "rec_mbid",
    )?;

    if rec_edges_off > tags_off || tags_off > payload_len {
        return Err("Graph snapshot rec_edges bounds are invalid.".to_string());
    }
    let rec_edges_bytes = tags_off - rec_edges_off;
    if !rec_edges_bytes.is_multiple_of(EDGE_ROW_LEN) {
        return Err("Graph snapshot rec_edges table is misaligned.".to_string());
    }
    let rec_edges_count = rec_edges_bytes / EDGE_ROW_LEN;

    checked_range(
        tags_off,
        u64::from(tag_count),
        TAG_ROW_LEN,
        tag_artists_off,
        "tags",
    )?;

    if tag_artists_off > strings_off || strings_off > payload_len {
        return Err("Graph snapshot tag_artists bounds are invalid.".to_string());
    }
    let tag_artists_bytes = strings_off - tag_artists_off;
    if !tag_artists_bytes.is_multiple_of(ID_ENTRY_LEN) {
        return Err("Graph snapshot tag_artists table is misaligned.".to_string());
    }
    let tag_artists_count = tag_artists_bytes / ID_ENTRY_LEN;

    checked_range(strings_off, strings_len, 1, manifest_off, "strings")?;
    checked_range(manifest_off, manifest_len, 1, payload_len, "manifest")?;

    Ok(GraphHeader {
        version,
        flags,
        built_unix_s,
        artist_count,
        rec_count,
        tag_count,
        artists_off,
        artist_mbid_off,
        artist_mbid_count,
        artist_edges_off,
        artist_edges_count,
        artist_top_recs_off,
        artist_top_recs_count,
        recordings_off,
        rec_mbid_off,
        rec_mbid_count,
        rec_edges_off,
        rec_edges_count,
        tags_off,
        tag_artists_off,
        tag_artists_count,
        strings_off,
        strings_len,
    })
}

fn stage_snapshot_stream<R: Read, W: Write>(
    mut reader: R,
    writer: &mut W,
    max_bytes: u64,
    is_compressed: bool,
) -> io::Result<Result<u64, StageError>> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if is_compressed => return Ok(Err(StageError::Corrupt(err.to_string()))),
            Err(err) => return Err(err),
        };
        let Some(next_total) = total.checked_add(n as u64) else {
            return Ok(Err(StageError::TooLarge));
        };
        total = next_total;
        if total > max_bytes {
            return Ok(Err(StageError::TooLarge));
        }
        writer.write_all(&buf[..n])?;
    }
    Ok(Ok(total))
}

#[cfg(unix)]
fn sync_dir_best_effort(dir: &Path) {
    if let Ok(folder) = File::open(dir) {
        let _ = folder.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir_best_effort(_dir: &Path) {}

fn sanitize_score(score: f64) -> f64 {
    if score.is_finite() {
        score.clamp(0.0, 1.0)
    } else {
        0.5
    }
}

fn overlay_pair_key(artist_norm: &str, title_norm: &str) -> Option<String> {
    if artist_norm.is_empty() || title_norm.is_empty() {
        return None;
    }
    Some(format!("{artist_norm}|{title_norm}"))
}

fn upsert_bucket_hit(bucket: &mut OverlayBucket, artist: &str, title: &str, score: f64, now: DateTime<Utc>) {
    let clean_artist = artist.trim();
    let clean_title = title.trim();
    if clean_artist.is_empty() || clean_title.is_empty() {
        return;
    }
    let key = (norm_text(clean_artist), norm_text(clean_title));
    let score = sanitize_score(score);
    if let Some(existing) = bucket
        .hits
        .iter_mut()
        .find(|hit| (norm_text(&hit.artist), norm_text(&hit.title)) == key)
    {
        if score > existing.score {
            existing.score = score;
        }
    } else {
        bucket.hits.push(OverlayHit {
            artist: clean_artist.to_string(),
            title: clean_title.to_string(),
            score,
        });
    }
    bucket.hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.artist.cmp(&b.artist))
            .then_with(|| a.title.cmp(&b.title))
    });
    bucket.hits.truncate(OVERLAY_BUCKET_MAX_HITS);
    bucket.updated_utc = now;
}

fn insert_pair_entry(
    overlay: &mut OverlayFile,
    seed_artist: &str,
    seed_title: &str,
    related_artist: &str,
    related_title: &str,
    score: f64,
    now: DateTime<Utc>,
) -> bool {
    let seed_artist_norm = norm_text(seed_artist);
    let seed_title_norm = norm_text(seed_title);
    let Some(key) = overlay_pair_key(&seed_artist_norm, &seed_title_norm) else {
        return false;
    };
    let rel_artist_norm = norm_text(related_artist);
    let rel_title_norm = norm_text(related_title);
    if rel_artist_norm.is_empty() || rel_title_norm.is_empty() {
        return false;
    }
    if rel_artist_norm == seed_artist_norm && rel_title_norm == seed_title_norm {
        return false;
    }
    let bucket = overlay.pairs.entry(key).or_insert_with(|| OverlayBucket {
        updated_utc: now,
        hits: Vec::new(),
    });
    upsert_bucket_hit(bucket, related_artist, related_title, score, now);
    true
}

fn insert_artist_entry(
    overlay: &mut OverlayFile,
    seed_artist: &str,
    artist: &str,
    title: &str,
    score: f64,
    now: DateTime<Utc>,
) -> bool {
    let key = norm_text(seed_artist);
    if key.is_empty() || norm_text(artist).is_empty() || norm_text(title).is_empty() {
        return false;
    }
    let bucket = overlay.artists.entry(key).or_insert_with(|| OverlayBucket {
        updated_utc: now,
        hits: Vec::new(),
    });
    upsert_bucket_hit(bucket, artist, title, score, now);
    true
}

fn insert_tag_entry(
    overlay: &mut OverlayFile,
    tag: &str,
    artist: &str,
    title: &str,
    score: f64,
    now: DateTime<Utc>,
) -> bool {
    let key = norm_text(tag);
    if key.is_empty() || norm_text(artist).is_empty() || norm_text(title).is_empty() {
        return false;
    }
    let bucket = overlay.tags.entry(key).or_insert_with(|| OverlayBucket {
        updated_utc: now,
        hits: Vec::new(),
    });
    upsert_bucket_hit(bucket, artist, title, score, now);
    true
}

fn overlay_total_entries(overlay: &OverlayFile) -> usize {
    overlay.pairs.len() + overlay.artists.len() + overlay.tags.len()
}

fn enforce_overlay_cap(overlay: &mut OverlayFile, max_entries: usize) {
    let total = overlay_total_entries(overlay);
    if total <= max_entries {
        return;
    }
    let to_remove = total - max_entries;
    let mut keys: Vec<(DateTime<Utc>, u8, String)> = Vec::with_capacity(total);
    for (k, v) in &overlay.pairs {
        keys.push((v.updated_utc, 0, k.clone()));
    }
    for (k, v) in &overlay.artists {
        keys.push((v.updated_utc, 1, k.clone()));
    }
    for (k, v) in &overlay.tags {
        keys.push((v.updated_utc, 2, k.clone()));
    }
    keys.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    for (_, kind, key) in keys.into_iter().take(to_remove) {
        match kind {
            0 => {
                overlay.pairs.remove(&key);
            }
            1 => {
                overlay.artists.remove(&key);
            }
            _ => {
                overlay.tags.remove(&key);
            }
        }
    }
}

fn load_overlay(path: &Path) -> OverlayFile {
    match state_file::read_text(path) {
        Ok(Some(text)) => match serde_json::from_str::<OverlayFile>(&text) {
            Ok(mut overlay) => {
                enforce_overlay_cap(&mut overlay, OVERLAY_MAX_ENTRIES);
                overlay
            }
            Err(err) => {
                warn!(
                    "Could not parse open music graph overlay {}: {err}",
                    path.display()
                );
                OverlayFile {
                    version: 1,
                    ..Default::default()
                }
            }
        },
        Ok(None) => OverlayFile {
            version: 1,
            ..Default::default()
        },
        Err(err) => {
            warn!(
                "Could not read open music graph overlay {}: {err}",
                path.display()
            );
            OverlayFile {
                version: 1,
                ..Default::default()
            }
        }
    }
}

fn persist_overlay(path: &Path, overlay: &OverlayFile) -> Result<(), String> {
    let json = serde_json::to_string(overlay).map_err(|err| {
        warn!("Could not encode learned catalog updates: {err}");
        ERR_SAVE_OVERLAY.to_string()
    })?;
    state_file::save_atomic(path, &json).map_err(|err| {
        warn!(
            "Could not save learned catalog updates to {}: {err}",
            path.display()
        );
        ERR_SAVE_OVERLAY.to_string()
    })
}

fn insert_candidate(
    map: &mut HashMap<(String, String), GraphTrackHit>,
    hit: GraphTrackHit,
    seed_exclude: Option<&(String, String)>,
) -> bool {
    let key = (norm_text(&hit.artist), norm_text(&hit.title));
    if key.0.is_empty() || key.1.is_empty() {
        return false;
    }
    if seed_exclude.is_some_and(|seed| seed == &key) {
        return false;
    }
    match map.get_mut(&key) {
        Some(existing) => {
            if hit.score > existing.score {
                existing.score = hit.score;
            }
            if existing.release.is_none() && hit.release.is_some() {
                existing.release = hit.release;
            }
            if existing.recording_mbid.is_none() && hit.recording_mbid.is_some() {
                existing.recording_mbid = hit.recording_mbid;
            }
        }
        None => {
            map.insert(key, hit);
        }
    }
    true
}

fn finalize_candidates(map: HashMap<(String, String), GraphTrackHit>, limit: usize) -> Vec<GraphTrackHit> {
    let mut list: Vec<(String, String, GraphTrackHit)> =
        map.into_iter().map(|((na, nt), hit)| (na, nt, hit)).collect();
    list.sort_by(|a, b| {
        b.2.score
            .partial_cmp(&a.2.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    list.into_iter().take(limit).map(|(_, _, hit)| hit).collect()
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) struct TestArtistSpec<'a> {
        pub(crate) name: &'a str,
        pub(crate) mbid: Option<&'a str>,
        pub(crate) era_year: u16,
        pub(crate) users: u32,
        pub(crate) similar: &'a [(&'a str, u16)],
    }

    pub(crate) struct TestRecordingSpec<'a> {
        pub(crate) artist: &'a str,
        pub(crate) title: &'a str,
        pub(crate) release: &'a str,
        pub(crate) mbid: Option<&'a str>,
        pub(crate) users: u32,
        pub(crate) similar: &'a [(&'a str, &'a str, u16)],
    }

    pub(crate) struct TestTagSpec<'a> {
        pub(crate) name: &'a str,
        pub(crate) artists: &'a [&'a str],
        pub(crate) total_masters: u32,
    }

    pub(crate) fn build_test_octograph_v1(
        built_unix_s: i64,
        artists: &[TestArtistSpec<'_>],
        recordings: &[TestRecordingSpec<'_>],
        tags: &[TestTagSpec<'_>],
    ) -> Vec<u8> {
        let mut artists_sorted: Vec<(u64, String, &TestArtistSpec<'_>)> = artists
            .iter()
            .map(|a| {
                let norm = norm_text(a.name);
                (fnv1a64(&norm), norm, a)
            })
            .collect();
        artists_sorted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut artist_norm_to_id: HashMap<String, u32> = HashMap::new();
        for (idx, (_, norm, _)) in artists_sorted.iter().enumerate() {
            artist_norm_to_id.insert(norm.clone(), idx as u32);
        }

        let mut recs_sorted: Vec<(u64, String, u32, &TestRecordingSpec<'_>)> = recordings
            .iter()
            .map(|r| {
                let artist_norm = norm_text(r.artist);
                let title_norm = norm_text(r.title);
                let artist_id = *artist_norm_to_id
                    .get(&artist_norm)
                    .expect("recording artist exists");
                let key = format!("{artist_norm}\0{title_norm}");
                (fnv1a64(&key), key, artist_id, r)
            })
            .collect();
        recs_sorted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut rec_key_to_id: HashMap<String, u32> = HashMap::new();
        for (idx, (_, key, _, _)) in recs_sorted.iter().enumerate() {
            rec_key_to_id.insert(key.clone(), idx as u32);
        }

        let mut artist_top_recs: Vec<Vec<(u32, u32)>> = vec![Vec::new(); artists_sorted.len()];
        for (rid, (_, _, aid, r)) in recs_sorted.iter().enumerate() {
            artist_top_recs[*aid as usize].push((r.users, rid as u32));
        }
        let artist_top_rec_ids: Vec<Vec<u32>> = artist_top_recs
            .into_iter()
            .map(|mut list| {
                list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                list.into_iter().map(|(_, rid)| rid).collect()
            })
            .collect();

        let mut tags_sorted: Vec<(u64, String, &TestTagSpec<'_>)> = tags
            .iter()
            .map(|t| {
                let norm = norm_text(t.name);
                (fnv1a64(&norm), norm, t)
            })
            .collect();
        tags_sorted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut string_pool: Vec<u8> = Vec::new();
        let mut intern = |s: &str| -> (u32, u16) {
            let off = string_pool.len() as u32;
            let bytes = s.as_bytes();
            let len = bytes.len().min(u16::MAX as usize);
            string_pool.extend_from_slice(&bytes[..len]);
            (off, len as u16)
        };

        let mut artist_rows: Vec<[u8; 48]> = Vec::with_capacity(artists_sorted.len());
        let mut artist_mbids: Vec<([u8; 16], u32)> = Vec::new();
        let mut packed_artist_edges: Vec<(u32, u16)> = Vec::new();
        let mut packed_artist_top_recs: Vec<u32> = Vec::new();

        for (aid, (h, _, spec)) in artists_sorted.iter().enumerate() {
            let (name_off, name_len) = intern(spec.name);
            let sim_off = packed_artist_edges.len() as u32;
            let mut edges_added = 0u16;
            for (sim_name, w) in spec.similar {
                if let Some(&neighbor_id) = artist_norm_to_id.get(&norm_text(sim_name)) {
                    packed_artist_edges.push((neighbor_id, *w));
                    edges_added += 1;
                }
            }
            let top_recs_off = packed_artist_top_recs.len() as u32;
            let top_recs_len = artist_top_rec_ids[aid].len() as u16;
            packed_artist_top_recs.extend_from_slice(&artist_top_rec_ids[aid]);
            let mbid = spec.mbid.and_then(parse_uuid).unwrap_or([0u8; 16]);
            if mbid != [0u8; 16] {
                artist_mbids.push((mbid, aid as u32));
            }
            let mut row = [0u8; 48];
            row[0..8].copy_from_slice(&h.to_le_bytes());
            row[8..12].copy_from_slice(&name_off.to_le_bytes());
            row[12..14].copy_from_slice(&name_len.to_le_bytes());
            row[14..16].copy_from_slice(&spec.era_year.to_le_bytes());
            row[16..20].copy_from_slice(&spec.users.to_le_bytes());
            row[20..24].copy_from_slice(&sim_off.to_le_bytes());
            row[24..26].copy_from_slice(&edges_added.to_le_bytes());
            row[26..28].copy_from_slice(&top_recs_len.to_le_bytes());
            row[28..32].copy_from_slice(&top_recs_off.to_le_bytes());
            row[32..48].copy_from_slice(&mbid);
            artist_rows.push(row);
        }
        artist_mbids.sort_by_key(|x| x.0);

        let mut rec_rows: Vec<[u8; 56]> = Vec::with_capacity(recs_sorted.len());
        let mut rec_mbids: Vec<([u8; 16], u32)> = Vec::new();
        let mut packed_rec_edges: Vec<(u32, u16)> = Vec::new();

        for (rid, (h, _, artist_id, spec)) in recs_sorted.iter().enumerate() {
            let (title_off, title_len) = intern(spec.title);
            let (release_off, release_len) = intern(spec.release);
            let sim_off = packed_rec_edges.len() as u32;
            let mut edges_added = 0u16;
            for (na, nt, w) in spec.similar {
                let key = format!("{}\0{}", norm_text(na), norm_text(nt));
                if let Some(&neighbor_id) = rec_key_to_id.get(&key) {
                    packed_rec_edges.push((neighbor_id, *w));
                    edges_added += 1;
                }
            }
            let mbid = spec.mbid.and_then(parse_uuid).unwrap_or([0u8; 16]);
            if mbid != [0u8; 16] {
                rec_mbids.push((mbid, rid as u32));
            }
            let mut row = [0u8; 56];
            row[0..8].copy_from_slice(&h.to_le_bytes());
            row[8..12].copy_from_slice(&artist_id.to_le_bytes());
            row[12..16].copy_from_slice(&title_off.to_le_bytes());
            row[16..18].copy_from_slice(&title_len.to_le_bytes());
            row[18..20].copy_from_slice(&release_len.to_le_bytes());
            row[20..24].copy_from_slice(&release_off.to_le_bytes());
            row[24..28].copy_from_slice(&spec.users.to_le_bytes());
            row[28..32].copy_from_slice(&sim_off.to_le_bytes());
            row[32..34].copy_from_slice(&edges_added.to_le_bytes());
            row[36..52].copy_from_slice(&mbid);
            rec_rows.push(row);
        }
        rec_mbids.sort_by_key(|x| x.0);

        let mut tag_rows: Vec<[u8; 32]> = Vec::with_capacity(tags_sorted.len());
        let mut packed_tag_artists: Vec<u32> = Vec::new();
        for (h, _, spec) in &tags_sorted {
            let (name_off, name_len) = intern(spec.name);
            let artists_off = packed_tag_artists.len() as u32;
            let mut count = 0u32;
            for artist_name in spec.artists {
                if let Some(&aid) = artist_norm_to_id.get(&norm_text(artist_name)) {
                    packed_tag_artists.push(aid);
                    count += 1;
                }
            }
            let mut row = [0u8; 32];
            row[0..8].copy_from_slice(&h.to_le_bytes());
            row[8..12].copy_from_slice(&name_off.to_le_bytes());
            row[12..14].copy_from_slice(&name_len.to_le_bytes());
            row[16..20].copy_from_slice(&artists_off.to_le_bytes());
            row[20..24].copy_from_slice(&count.to_le_bytes());
            row[24..28].copy_from_slice(&spec.total_masters.to_le_bytes());
            tag_rows.push(row);
        }

        let manifest = format!(
            "{{\"format\":\"octograph\",\"version\":1,\"builtUnixS\":{built_unix_s},\"artists\":{},\"recordings\":{},\"tags\":{}}}",
            artist_rows.len(),
            rec_rows.len(),
            tag_rows.len()
        );

        let artists_off = HEADER_LEN;
        let artist_mbid_off = artists_off + (artist_rows.len() as u64) * ARTIST_ROW_LEN;
        let artist_edges_off = artist_mbid_off + (artist_mbids.len() as u64) * MBID_ROW_LEN;
        let artist_top_recs_off = artist_edges_off + (packed_artist_edges.len() as u64) * EDGE_ROW_LEN;
        let recordings_off = artist_top_recs_off + (packed_artist_top_recs.len() as u64) * ID_ENTRY_LEN;
        let rec_mbid_off = recordings_off + (rec_rows.len() as u64) * REC_ROW_LEN;
        let rec_edges_off = rec_mbid_off + (rec_mbids.len() as u64) * MBID_ROW_LEN;
        let tags_off = rec_edges_off + (packed_rec_edges.len() as u64) * EDGE_ROW_LEN;
        let tag_artists_off = tags_off + (tag_rows.len() as u64) * TAG_ROW_LEN;
        let strings_off = tag_artists_off + (packed_tag_artists.len() as u64) * ID_ENTRY_LEN;
        let manifest_off = strings_off + (string_pool.len() as u64);

        let mut hdr = [0u8; HEADER_LEN as usize];
        hdr[0..8].copy_from_slice(OCTOGRAPH_MAGIC);
        hdr[8..12].copy_from_slice(&1u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&0u32.to_le_bytes());
        hdr[16..24].copy_from_slice(&built_unix_s.to_le_bytes());
        hdr[24..28].copy_from_slice(&(artist_rows.len() as u32).to_le_bytes());
        hdr[28..32].copy_from_slice(&(rec_rows.len() as u32).to_le_bytes());
        hdr[32..36].copy_from_slice(&(tag_rows.len() as u32).to_le_bytes());
        hdr[40..48].copy_from_slice(&artists_off.to_le_bytes());
        hdr[48..56].copy_from_slice(&artist_mbid_off.to_le_bytes());
        hdr[56..64].copy_from_slice(&(artist_mbids.len() as u64).to_le_bytes());
        hdr[64..72].copy_from_slice(&artist_edges_off.to_le_bytes());
        hdr[72..80].copy_from_slice(&artist_top_recs_off.to_le_bytes());
        hdr[80..88].copy_from_slice(&recordings_off.to_le_bytes());
        hdr[88..96].copy_from_slice(&rec_mbid_off.to_le_bytes());
        hdr[96..104].copy_from_slice(&(rec_mbids.len() as u64).to_le_bytes());
        hdr[104..112].copy_from_slice(&rec_edges_off.to_le_bytes());
        hdr[112..120].copy_from_slice(&tags_off.to_le_bytes());
        hdr[120..128].copy_from_slice(&tag_artists_off.to_le_bytes());
        hdr[128..136].copy_from_slice(&strings_off.to_le_bytes());
        hdr[136..144].copy_from_slice(&(string_pool.len() as u64).to_le_bytes());
        hdr[144..152].copy_from_slice(&manifest_off.to_le_bytes());
        hdr[152..160].copy_from_slice(&(manifest.len() as u64).to_le_bytes());

        let mut out = Vec::new();
        out.extend_from_slice(&hdr);
        for r in &artist_rows {
            out.extend_from_slice(r);
        }
        for (m, id) in &artist_mbids {
            out.extend_from_slice(m);
            out.extend_from_slice(&id.to_le_bytes());
        }
        for (n, w) in &packed_artist_edges {
            out.extend_from_slice(&n.to_le_bytes());
            out.extend_from_slice(&w.to_le_bytes());
        }
        for rid in &packed_artist_top_recs {
            out.extend_from_slice(&rid.to_le_bytes());
        }
        for r in &rec_rows {
            out.extend_from_slice(r);
        }
        for (m, id) in &rec_mbids {
            out.extend_from_slice(m);
            out.extend_from_slice(&id.to_le_bytes());
        }
        for (n, w) in &packed_rec_edges {
            out.extend_from_slice(&n.to_le_bytes());
            out.extend_from_slice(&w.to_le_bytes());
        }
        for r in &tag_rows {
            out.extend_from_slice(r);
        }
        for aid in &packed_tag_artists {
            out.extend_from_slice(&aid.to_le_bytes());
        }
        out.extend_from_slice(&string_pool);
        out.extend_from_slice(manifest.as_bytes());
        let sha: [u8; 32] = Sha256::digest(&out).into();
        out.extend_from_slice(&sha);
        out
    }

    pub(crate) fn sample_graph_bytes(built_unix_s: i64) -> Vec<u8> {
        build_test_octograph_v1(
            built_unix_s,
            &[
                TestArtistSpec {
                    name: "Massive Attack",
                    mbid: Some("10adbe5e-a2c0-4bf3-8249-2b4cbf6e6ca8"),
                    era_year: 1998,
                    users: 500,
                    similar: &[("Portishead", 60_000), ("Tricky", 48_000)],
                },
                TestArtistSpec {
                    name: "Portishead",
                    mbid: Some("8f6bd1e4-fbe1-4f50-aa9b-94c450ec0f11"),
                    era_year: 1994,
                    users: 450,
                    similar: &[("Massive Attack", 62_000), ("Tricky", 42_000)],
                },
                TestArtistSpec {
                    name: "Tricky",
                    mbid: None,
                    era_year: 1995,
                    users: 250,
                    similar: &[("Massive Attack", 50_000)],
                },
            ],
            &[
                TestRecordingSpec {
                    artist: "Massive Attack",
                    title: "Teardrop",
                    release: "Mezzanine",
                    mbid: Some("aaaaaaaa-1111-2222-3333-444444444444"),
                    users: 400,
                    similar: &[
                        ("Portishead", "Roads", 62_000),
                        ("Tricky", "Hell Is Round the Corner", 51_000),
                    ],
                },
                TestRecordingSpec {
                    artist: "Massive Attack",
                    title: "Angel",
                    release: "Mezzanine",
                    mbid: None,
                    users: 350,
                    similar: &[("Portishead", "Glory Box", 58_000)],
                },
                TestRecordingSpec {
                    artist: "Portishead",
                    title: "Roads",
                    release: "Dummy",
                    mbid: Some("bbbbbbbb-1111-2222-3333-444444444444"),
                    users: 380,
                    similar: &[("Massive Attack", "Teardrop", 61_000)],
                },
                TestRecordingSpec {
                    artist: "Portishead",
                    title: "Glory Box",
                    release: "Dummy",
                    mbid: None,
                    users: 420,
                    similar: &[("Massive Attack", "Angel", 55_000)],
                },
                TestRecordingSpec {
                    artist: "Tricky",
                    title: "Hell Is Round the Corner",
                    release: "Maxinquaye",
                    mbid: None,
                    users: 220,
                    similar: &[("Massive Attack", "Teardrop", 49_000)],
                },
            ],
            &[TestTagSpec {
                name: "Trip-Hop",
                artists: &["Massive Attack", "Portishead", "Tricky"],
                total_masters: 900,
            }],
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::test_support::*;
    use super::*;

    fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(raw).expect("gzip write");
        enc.finish().expect("gzip finish")
    }

    fn brotli_bytes(raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut writer = brotli::CompressorWriter::new(&mut out, 4096, 4, 22);
            writer.write_all(raw).expect("brotli write");
            writer.flush().expect("brotli flush");
        }
        out
    }

    #[test]
    fn norm_text_fnv1a64_and_parse_uuid_match_builder_contract() {
        assert_eq!(norm_text("  Massive Attack!  "), "massive attack");
        assert_eq!(norm_text("Trip-Hop / Electronic"), "trip hop electronic");
        assert_eq!(norm_text("..."), "");
        assert_eq!(fnv1a64("massive attack"), fnv1a64(&norm_text("Massive Attack")));
        assert_eq!(
            parse_uuid("10adbe5e-a2c0-4bf3-8249-2b4cbf6e6ca8"),
            Some([
                0x10, 0xad, 0xbe, 0x5e, 0xa2, 0xc0, 0x4b, 0xf3, 0x82, 0x49, 0x2b, 0x4c, 0xbf, 0x6e, 0x6c,
                0xa8
            ])
        );
        assert_eq!(parse_uuid("not-a-uuid"), None);
        assert_eq!(parse_uuid("10adbe5e"), None);
    }

    #[test]
    fn install_and_query_raw_gzip_and_brotli_snapshots() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = OpenMusicGraphStore::new(dir.path());
        assert!(!store.is_mounted());
        assert!(!store.has_data());

        let raw = sample_graph_bytes(1_765_000_000);
        let meta_raw = store.install_snapshot_bytes(&raw).expect("raw install");
        assert_eq!(meta_raw.version, 1);
        assert_eq!(meta_raw.artists, 3);
        assert_eq!(meta_raw.recordings, 5);
        assert_eq!(meta_raw.tags, 1);
        assert!(store.is_mounted());
        assert!(store.has_data());
        assert!(!dir.path().join(".octo-music-graph.tmp").exists());

        let (hits, direct) = store.songs_like_detailed("Massive Attack", "Teardrop", None, None, 10);
        assert!(direct);
        assert_eq!(hits[0].artist, "Portishead");
        assert_eq!(hits[0].title, "Roads");
        assert_eq!(hits[0].release.as_deref(), Some("Dummy"));
        assert_eq!(
            hits[0].recording_mbid.as_deref(),
            Some("bbbbbbbb-1111-2222-3333-444444444444")
        );
        assert!(
            !hits
                .iter()
                .any(|h| norm_text(&h.artist) == "massive attack" && norm_text(&h.title) == "teardrop")
        );

        let by_mbid = store.songs_like(
            "Unknown Name",
            "Unknown Title",
            Some("aaaaaaaa-1111-2222-3333-444444444444"),
            None,
            10,
        );
        assert_eq!(by_mbid[0].title, "Roads");

        let artist_hits = store.artist_songs("Massive Attack", None, 10);
        assert!(!artist_hits.is_empty());
        assert!(artist_hits.iter().any(|h| h.artist == "Portishead"));
        assert!(artist_hits.iter().any(|h| h.artist == "Tricky"));

        let tag_hits = store.tag_songs("trip-hop", 10);
        assert!(tag_hits.len() >= 3);
        assert!(tag_hits.iter().any(|h| h.artist == "Massive Attack"));
        assert!(tag_hits.iter().any(|h| h.artist == "Portishead"));

        let gz = gzip_bytes(&raw);
        let meta_gz = store.install_snapshot_bytes(&gz).expect("gzip install");
        assert_eq!(meta_gz.sha256, meta_raw.sha256);

        let br = brotli_bytes(&raw);
        let meta_br = store
            .install_snapshot_bytes_or_reader(Cursor::new(br), SnapshotEncoding::Brotli)
            .expect("brotli install");
        assert_eq!(meta_br.sha256, meta_raw.sha256);

        let reloaded = OpenMusicGraphStore::new(dir.path());
        assert!(reloaded.is_mounted());
        assert_eq!(reloaded.snapshot_meta().expect("meta").sha256, meta_raw.sha256);
    }

    #[test]
    fn hash_collision_scan_matches_exact_normalized_artist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = OpenMusicGraphStore::new(dir.path());
        let mut raw = sample_graph_bytes(1_765_000_000);
        let first_row_off = HEADER_LEN as usize;
        let second_row_off = (HEADER_LEN + ARTIST_ROW_LEN) as usize;
        let second_hash = le_u64(&raw, second_row_off);
        raw[first_row_off..first_row_off + 8].copy_from_slice(&second_hash.to_le_bytes());
        let body_end = raw.len() - 32;
        let sha: [u8; 32] = Sha256::digest(&raw[..body_end]).into();
        raw[body_end..].copy_from_slice(&sha);

        store.install_snapshot_bytes(&raw).expect("install");
        let mounted = store.mounted.load();
        let graph = mounted.as_ref().as_ref().expect("mounted");
        let row0 = graph.read_artist_row(0).expect("row0");
        let row1 = graph.read_artist_row(1).expect("row1");
        assert_eq!(row0.hash, row1.hash);
        let name1 = graph.read_string(row1.name_off, row1.name_len).expect("name1");
        let norm1 = norm_text(&name1);
        let found = graph.find_artist_by_norm(&norm1).expect("found past collision");
        assert_eq!(found.0, 1);
    }

    #[test]
    fn rejects_corrupt_snapshots_without_clobbering_live_graph() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = OpenMusicGraphStore::new(dir.path());
        let valid = sample_graph_bytes(1_765_000_000);
        let original_meta = store.install_snapshot_bytes(&valid).expect("valid install");

        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert!(store.install_snapshot_bytes(&bad_magic).is_err());

        let mut bad_sha = valid.clone();
        let last = bad_sha.len() - 1;
        bad_sha[last] ^= 0xff;
        assert!(store.install_snapshot_bytes(&bad_sha).is_err());

        let truncated = &valid[..100];
        assert!(store.install_snapshot_bytes(truncated).is_err());

        let mut bad_offset = valid.clone();
        bad_offset[40..48].copy_from_slice(&999_999_999u64.to_le_bytes());
        let body_end = bad_offset.len() - 32;
        let recomputed: [u8; 32] = Sha256::digest(&bad_offset[..body_end]).into();
        bad_offset[body_end..].copy_from_slice(&recomputed);
        assert!(store.install_snapshot_bytes(&bad_offset).is_err());

        assert!(!dir.path().join(".octo-music-graph.tmp").exists());
        assert_eq!(
            store.snapshot_meta().expect("still mounted").sha256,
            original_meta.sha256
        );
        assert!(
            !store
                .songs_like("Massive Attack", "Teardrop", None, None, 5)
                .is_empty()
        );
    }

    #[test]
    fn delta_v1_applies_on_matching_base_and_rejects_mismatch_or_corruption() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = OpenMusicGraphStore::new(dir.path());
        let raw = sample_graph_bytes(1_765_000_000);
        let meta = store.install_snapshot_bytes(&raw).expect("install");

        let payload = GraphDeltaPayload {
            pairs: vec![DeltaPairEntry {
                seed_artist: "Massive Attack".into(),
                seed_title: "Teardrop".into(),
                artist: "Boards of Canada".into(),
                title: "Roygbiv".into(),
                score: 0.99,
            }],
            artists: vec![DeltaArtistEntry {
                seed_artist: "Massive Attack".into(),
                artist: "DJ Shadow".into(),
                title: "Midnight in a Perfect World".into(),
                score: 0.98,
            }],
            tags: vec![DeltaTagEntry {
                tag: "trip-hop".into(),
                artist: "Morcheeba".into(),
                title: "The Sea".into(),
                score: 0.97,
            }],
        };

        let wrong_base = [0xabu8; 32];
        let mismatched = encode_delta_v1(&wrong_base, &payload).expect("encode");
        assert!(store.apply_delta_bytes(&mismatched).is_err());
        assert_eq!(store.overlay_len(), 0);

        let mut tampered = encode_delta_v1(&meta.sha256, &payload).expect("encode");
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(store.apply_delta_bytes(&tampered).is_err());
        assert_eq!(store.overlay_len(), 0);

        let valid_delta = encode_delta_v1(&meta.sha256, &payload).expect("encode");
        let applied = store.apply_delta_bytes(&valid_delta).expect("delta applies");
        assert_eq!(applied, 3);
        assert_eq!(store.overlay_len(), 3);

        let song_hits = store.songs_like("Massive Attack", "Teardrop", None, None, 10);
        assert_eq!(song_hits[0].artist, "Boards of Canada");
        assert_eq!(song_hits[0].title, "Roygbiv");

        let artist_hits = store.artist_songs("Massive Attack", None, 10);
        assert!(artist_hits.iter().any(|h| h.artist == "DJ Shadow"));

        let tag_hits = store.tag_songs("Trip-Hop", 10);
        assert!(tag_hits.iter().any(|h| h.artist == "Morcheeba"));

        let reloaded = OpenMusicGraphStore::new(dir.path());
        assert_eq!(reloaded.overlay_len(), 3);
        assert_eq!(
            reloaded.songs_like("Massive Attack", "Teardrop", None, None, 10)[0].artist,
            "Boards of Canada"
        );
    }

    #[test]
    fn overlay_persists_write_through_with_100ns_utc_and_enforces_5000_entry_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = OpenMusicGraphStore::new(dir.path());

        let ts = utc_100ns(Utc::now());
        assert_eq!(ts.nanosecond() % 100, 0);

        store
            .record_overlay_pair("Burial", "Archangel", "Four Tet", "Moth", 0.91)
            .expect("pair saved");
        store
            .record_overlay_tag("UK Garage", "Burial", "Archangel", 0.88)
            .expect("tag saved");
        assert!(store.has_data());
        assert_eq!(store.overlay_len(), 2);

        let raw_json = state_file::read_text(store.overlay_path())
            .expect("read overlay")
            .expect("overlay exists");
        let parsed: OverlayFile = serde_json::from_str(&raw_json).expect("valid overlay json");
        for bucket in parsed.pairs.values().chain(parsed.tags.values()) {
            assert_eq!(bucket.updated_utc.nanosecond() % 100, 0);
        }

        let raw = sample_graph_bytes(1_765_000_000);
        let meta = store.install_snapshot_bytes(&raw).expect("install");

        let mut pairs = Vec::with_capacity(OVERLAY_MAX_ENTRIES + 250);
        for i in 0..(OVERLAY_MAX_ENTRIES + 250) {
            pairs.push(DeltaPairEntry {
                seed_artist: format!("Artist {i}"),
                seed_title: format!("Song {i}"),
                artist: format!("Neighbor {i}"),
                title: format!("Track {i}"),
                score: 0.8,
            });
        }
        let delta = encode_delta_v1(
            &meta.sha256,
            &GraphDeltaPayload {
                pairs,
                artists: Vec::new(),
                tags: Vec::new(),
            },
        )
        .expect("encode bulk delta");
        store.apply_delta_bytes(&delta).expect("apply bulk delta");
        assert_eq!(store.overlay_len(), OVERLAY_MAX_ENTRIES);

        let reloaded = OpenMusicGraphStore::new(dir.path());
        assert_eq!(reloaded.overlay_len(), OVERLAY_MAX_ENTRIES);
    }

    #[test]
    fn concurrent_readers_survive_live_hotswap_without_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(OpenMusicGraphStore::new(dir.path()));
        let v1 = sample_graph_bytes(1_765_000_001);
        let v2 = sample_graph_bytes(1_765_000_002);
        store.install_snapshot_bytes(&v1).expect("initial install");

        let done = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..4 {
            let store = Arc::clone(&store);
            let done = Arc::clone(&done);
            readers.push(std::thread::spawn(move || {
                let mut queries = 0usize;
                while !done.load(AtomicOrdering::Acquire) || queries < 50 {
                    let hits = store.songs_like("Massive Attack", "Teardrop", None, None, 10);
                    assert!(!hits.is_empty());
                    let tag_hits = store.tag_songs("Trip-Hop", 10);
                    assert!(!tag_hits.is_empty());
                    queries += 1;
                }
            }));
        }

        for round in 0..6 {
            let payload = if round % 2 == 0 { &v2 } else { &v1 };
            store.install_snapshot_bytes(payload).expect("hotswap");
        }
        done.store(true, AtomicOrdering::Release);
        for handle in readers {
            handle.join().expect("reader finished cleanly");
        }
        assert!(store.cache_len() <= CACHE_MAX_ENTRIES);
    }

    const MOST_READS_PER_SONG: usize = 500;
    const MOST_READS_PER_ARTIST: usize = 400;
    const MOST_READS_PER_TAG: usize = 1_000;

    #[test]
    fn real_snapshot_v1_reads_and_coverage() {
        let real_path = Path::new("/srv/build/datasets/open-music-graph/octo-music-graph-v1.octograph");
        if !real_path.is_file() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let store = OpenMusicGraphStore::new(dir.path());
        let meta = store.mount_readonly_path(real_path).expect("mount real snapshot");
        assert_eq!(meta.version, 1);
        assert_eq!(meta.artists, 120_000);
        assert!(meta.recordings >= 202_000, "recordings={}", meta.recordings);
        assert!(meta.tags >= 700, "tags={}", meta.tags);

        let mounted = store.mounted.load();
        let graph = mounted.as_ref().as_ref().expect("mounted graph");

        let mut song_queries: Vec<(String, String)> = Vec::with_capacity(120);
        let rec_step = (graph.header.rec_count / 120).max(1);
        for i in 0..120u32 {
            let rid = (i * rec_step).min(graph.header.rec_count - 1);
            if let Some(rec) = graph.read_recording_row(rid)
                && let Some(artist) = graph.read_artist_row(rec.artist_id)
                && let Some(aname) = graph.read_string(artist.name_off, artist.name_len)
                && let Some(title) = graph.read_string(rec.title_off, rec.title_len)
            {
                song_queries.push((aname, title));
            }
        }

        let mut artist_queries: Vec<String> = Vec::with_capacity(40);
        let art_step = (graph.header.artist_count / 40).max(1);
        for i in 0..40u32 {
            let aid = (i * art_step).min(graph.header.artist_count - 1);
            if let Some(artist) = graph.read_artist_row(aid)
                && let Some(aname) = graph.read_string(artist.name_off, artist.name_len)
            {
                artist_queries.push(aname);
            }
        }

        let mut tag_queries: Vec<String> = Vec::with_capacity(40);
        let tag_step = (graph.header.tag_count / 40).max(1);
        for i in 0..40u32 {
            let tid = (i * tag_step).min(graph.header.tag_count - 1);
            if let Some(tag) = graph.read_tag_row(tid)
                && let Some(tname) = graph.read_string(tag.name_off, tag.name_len)
            {
                tag_queries.push(tname);
            }
        }

        drop(mounted);
        store.cache.lock().clear();

        let reads = || {
            let mounted = store.mounted.load();
            let graph = mounted.as_ref().as_ref().expect("mounted graph");
            graph.reader.reads.load(AtomicOrdering::Relaxed)
        };
        let mut non_empty = 0usize;
        let mut most_reads = [0usize; 3];
        let mut counted = |kind: usize, query: &dyn Fn() -> Vec<GraphTrackHit>| {
            let before = reads();
            non_empty += usize::from(!query().is_empty());
            most_reads[kind] = most_reads[kind].max(reads() - before);
        };
        for (artist, title) in &song_queries {
            counted(0, &|| store.songs_like(artist, title, None, None, 20));
        }
        for artist in &artist_queries {
            counted(1, &|| store.artist_songs(artist, None, 20));
        }
        for tag in &tag_queries {
            counted(2, &|| store.tag_songs(tag, 20));
        }
        assert_eq!(song_queries.len() + artist_queries.len() + tag_queries.len(), 200);
        assert!(non_empty >= 150, "non_empty={non_empty}");
        let [song, artist, tag] = most_reads;
        assert!(
            song <= MOST_READS_PER_SONG && artist <= MOST_READS_PER_ARTIST && tag <= MOST_READS_PER_TAG,
            "the dearest query read the graph file {song} times for a song, {artist} for an artist, {tag} for a tag"
        );
        assert!(store.cache_len() <= CACHE_MAX_ENTRIES);

        for i in 0..(CACHE_MAX_ENTRIES + 100) {
            let _ = store.tag_songs(&format!("nonexistent-tag-{i}"), 5);
        }
        assert!(store.cache_len() <= CACHE_MAX_ENTRIES);
    }

    #[test]
    fn crafted_tag_row_with_large_artists_len_is_bounded_without_oom() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = OpenMusicGraphStore::new(dir.path());
        let big_list: Vec<&str> = (0..70_000)
            .map(|i| match i % 3 {
                0 => "Massive Attack",
                1 => "Portishead",
                _ => "Tricky",
            })
            .collect();
        let raw = build_test_octograph_v1(
            1_765_000_000,
            &[
                TestArtistSpec {
                    name: "Massive Attack",
                    mbid: None,
                    era_year: 1998,
                    users: 500,
                    similar: &[("Portishead", 60_000)],
                },
                TestArtistSpec {
                    name: "Portishead",
                    mbid: None,
                    era_year: 1994,
                    users: 450,
                    similar: &[("Massive Attack", 62_000)],
                },
                TestArtistSpec {
                    name: "Tricky",
                    mbid: None,
                    era_year: 1995,
                    users: 250,
                    similar: &[("Massive Attack", 50_000)],
                },
            ],
            &[
                TestRecordingSpec {
                    artist: "Massive Attack",
                    title: "Teardrop",
                    release: "Mezzanine",
                    mbid: None,
                    users: 400,
                    similar: &[],
                },
                TestRecordingSpec {
                    artist: "Portishead",
                    title: "Roads",
                    release: "Dummy",
                    mbid: None,
                    users: 380,
                    similar: &[],
                },
                TestRecordingSpec {
                    artist: "Tricky",
                    title: "Hell Is Round the Corner",
                    release: "Maxinquaye",
                    mbid: None,
                    users: 220,
                    similar: &[],
                },
            ],
            &[TestTagSpec {
                name: "Trip-Hop",
                artists: &big_list,
                total_masters: 70_000,
            }],
        );

        store
            .install_snapshot_bytes(&raw)
            .expect("install large tag graph");
        let hits = store.tag_songs("Trip-Hop", 10);
        assert_eq!(hits.len(), 3);

        let mounted = store.mounted.load();
        let graph = mounted.as_ref().as_ref().expect("mounted");
        let (_, tag_row) = graph.find_tag("trip hop").expect("tag found");
        assert_eq!(tag_row.artists_len, 70_000);
        let direct_list = graph.read_u32_list(
            graph.header.tag_artists_off,
            graph.header.tag_artists_count,
            tag_row.artists_off,
            tag_row.artists_len,
        );
        assert_eq!(direct_list.len(), MAX_U32_LIST_ITEMS as usize);

        let mut forged = sample_graph_bytes(1_765_000_000);
        let tags_off = le_u64(&forged, 112) as usize;
        forged[tags_off + 20..tags_off + 24].copy_from_slice(&u32::MAX.to_le_bytes());
        let body_end = forged.len() - 32;
        let sha: [u8; 32] = Sha256::digest(&forged[..body_end]).into();
        forged[body_end..].copy_from_slice(&sha);
        drop(mounted);

        store
            .install_snapshot_bytes(&forged)
            .expect("forged graph mounts");
        let forged_hits = store.tag_songs("Trip-Hop", 10);
        assert!(forged_hits.is_empty());
    }

    #[test]
    fn overlay_mutations_do_not_commit_in_memory_when_persist_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = OpenMusicGraphStore::new(dir.path());
        let raw = sample_graph_bytes(1_765_000_000);
        let meta = store.install_snapshot_bytes(&raw).expect("install");

        std::fs::create_dir(store.overlay_path()).expect("block overlay path with directory");
        let gen_before = store.generation.load(AtomicOrdering::Acquire);

        let pair_err = store
            .record_overlay_pair("Burial", "Archangel", "Four Tet", "Moth", 0.91)
            .expect_err("persist should fail");
        assert_eq!(pair_err, ERR_SAVE_OVERLAY);
        assert_eq!(store.overlay_len(), 0);
        assert_eq!(store.generation.load(AtomicOrdering::Acquire), gen_before);

        let tag_err = store
            .record_overlay_tag("UK Garage", "Burial", "Archangel", 0.88)
            .expect_err("persist should fail");
        assert_eq!(tag_err, ERR_SAVE_OVERLAY);
        assert_eq!(store.overlay_len(), 0);
        assert_eq!(store.generation.load(AtomicOrdering::Acquire), gen_before);

        let delta = encode_delta_v1(
            &meta.sha256,
            &GraphDeltaPayload {
                pairs: vec![DeltaPairEntry {
                    seed_artist: "Massive Attack".into(),
                    seed_title: "Teardrop".into(),
                    artist: "Lamb".into(),
                    title: "Gorecki".into(),
                    score: 0.95,
                }],
                artists: Vec::new(),
                tags: Vec::new(),
            },
        )
        .expect("encode delta");
        let delta_err = store.apply_delta_bytes(&delta).expect_err("persist should fail");
        assert_eq!(delta_err, ERR_SAVE_OVERLAY);
        assert_eq!(store.overlay_len(), 0);
        assert_eq!(store.generation.load(AtomicOrdering::Acquire), gen_before);
    }

    #[test]
    fn generation_prevents_stale_cache_insertion_across_snapshot_swap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = OpenMusicGraphStore::new(dir.path());
        let v1 = sample_graph_bytes(1_765_000_001);
        let v2 = sample_graph_bytes(1_765_000_002);
        store.install_snapshot_bytes(&v1).expect("install v1");

        let stale_gen = store.generation.load(AtomicOrdering::Acquire);
        store.install_snapshot_bytes(&v2).expect("install v2");
        assert!(store.generation.load(AtomicOrdering::Acquire) > stale_gen);

        let key = CacheKey::TagSongs {
            tag: "stale-tag".to_string(),
            limit: 5,
        };
        store.insert_cache_if_current(
            stale_gen,
            key.clone(),
            CachedAnswer {
                hits: Vec::new(),
                direct_song: false,
            },
        );
        assert_eq!(store.cache_len(), 0);

        let current_gen = store.generation.load(AtomicOrdering::Acquire);
        store.insert_cache_if_current(
            current_gen,
            key,
            CachedAnswer {
                hits: Vec::new(),
                direct_song: false,
            },
        );
        assert_eq!(store.cache_len(), 1);
    }

    fn write_graph(path: &Path, built_unix_s: i64) {
        std::fs::write(path, sample_graph_bytes(built_unix_s)).expect("write graph");
    }

    #[test]
    fn the_built_in_graph_mounts_in_place_when_the_config_folder_has_none() {
        let config = tempfile::tempdir().expect("config dir");
        let image = tempfile::tempdir().expect("image dir");
        let bundled = image.path().join(GRAPH_FILENAME);
        write_graph(&bundled, 1_765_000_100);

        let store = OpenMusicGraphStore::with_bundled(config.path(), Some(bundled.clone()));
        let meta = store.snapshot_meta().expect("the built-in graph is mounted");
        assert_eq!(meta.source, GraphSource::BuiltIn);
        assert_eq!(meta.built_unix_s, 1_765_000_100);
        assert_eq!(store.notice(), None);
        assert!(store.has_data());
        assert_eq!(
            store.songs_like("Massive Attack", "Teardrop", None, None, 5)[0].title,
            "Roads"
        );
        assert_eq!(
            std::fs::read_dir(config.path()).expect("config dir").count(),
            0,
            "nothing is copied into the config folder"
        );
        assert_eq!(
            std::fs::read(&bundled).expect("still there"),
            sample_graph_bytes(1_765_000_100)
        );

        assert!(!OpenMusicGraphStore::with_bundled(config.path(), None).is_mounted());
        let missing = image.path().join("missing.octograph");
        assert!(!OpenMusicGraphStore::with_bundled(config.path(), Some(missing)).is_mounted());

        let raw = sample_graph_bytes(1_765_000_100);
        assert_eq!(
            peek_built_unix_s(&raw[..GRAPH_HEADER_PEEK_BYTES]),
            Some(1_765_000_100)
        );
        assert_eq!(peek_built_unix_s(&raw[..GRAPH_HEADER_PEEK_BYTES - 1]), None);
        assert_eq!(peek_built_unix_s(b"\x1f\x8b not a raw graph, gzip magic"), None);
    }

    #[test]
    fn the_newest_graph_wins_and_a_tie_keeps_the_config_folder_one() {
        let config = tempfile::tempdir().expect("config dir");
        let image = tempfile::tempdir().expect("image dir");
        let bundled = image.path().join(GRAPH_FILENAME);
        let local = config.path().join(GRAPH_FILENAME);
        write_graph(&bundled, 1_765_000_100);

        write_graph(&local, 1_765_000_200);
        let newer_local = OpenMusicGraphStore::with_bundled(config.path(), Some(bundled.clone()));
        let meta = newer_local.snapshot_meta().expect("mounted");
        assert_eq!(
            (meta.source, meta.built_unix_s),
            (GraphSource::ConfigFolder, 1_765_000_200)
        );
        assert!(
            !newer_local.decline_download_not_newer(1_765_000_200),
            "a config-folder graph may be replaced by one built at the same time"
        );
        assert_eq!(newer_local.notice(), None);
        assert!(
            newer_local.decline_download_not_newer(1_765_000_050),
            "an older download is declined over a config-folder graph too"
        );
        assert_eq!(newer_local.notice(), Some(NOTE_DOWNLOAD_OLDER));
        assert!(newer_local.has_graph_built_at(1_765_000_200));
        assert!(!newer_local.has_graph_built_at(1_765_000_100));

        write_graph(&local, 1_765_000_050);
        let store = OpenMusicGraphStore::with_bundled(config.path(), Some(bundled.clone()));
        let meta = store.snapshot_meta().expect("mounted");
        assert_eq!(
            (meta.source, meta.built_unix_s),
            (GraphSource::BuiltIn, 1_765_000_100)
        );
        assert_eq!(
            store.notice(),
            Some(NOTE_CONFIG_OLDER),
            "an older config graph is named as unused, not as damaged"
        );
        assert!(local.is_file(), "the older config graph is left where it is");

        write_graph(&local, 1_765_000_100);
        let tie = OpenMusicGraphStore::with_bundled(config.path(), Some(bundled.clone()));
        assert_eq!(
            tie.snapshot_meta().expect("mounted").source,
            GraphSource::ConfigFolder
        );
        assert_eq!(tie.notice(), None);

        write_graph(&local, 1_765_000_300);
        assert_eq!(store.reload_from_disk(), Ok(true));
        let meta = store.snapshot_meta().expect("mounted");
        assert_eq!(
            (meta.source, meta.built_unix_s),
            (GraphSource::ConfigFolder, 1_765_000_300)
        );
        assert_eq!(store.notice(), None);
        assert_eq!(
            store.reload_from_disk(),
            Ok(false),
            "the same graph again is no change"
        );

        let older = store
            .install_snapshot_bytes(&sample_graph_bytes(1_765_000_060))
            .expect("an older graph over a newer config graph is checked");
        assert_eq!(
            (older.source, older.built_unix_s),
            (GraphSource::ConfigFolder, 1_765_000_300),
            "an older download never replaces a newer config-folder graph"
        );
        assert_eq!(store.notice(), Some(NOTE_DOWNLOAD_OLDER));
        assert_eq!(
            std::fs::read(&local).expect("not overwritten"),
            sample_graph_bytes(1_765_000_300)
        );
        assert!(!config.path().join(".octo-music-graph.tmp").exists());

        std::fs::remove_file(&local).expect("remove the config graph");
        assert_eq!(store.reload_from_disk(), Ok(true));
        let discarded = store
            .install_snapshot_bytes(&sample_graph_bytes(1_765_000_070))
            .expect("an older graph over the built-in one is checked");
        assert_eq!(
            (discarded.source, discarded.built_unix_s),
            (GraphSource::BuiltIn, 1_765_000_100)
        );
        assert!(!local.exists(), "a download that is not newer is not written");
        assert!(!config.path().join(".octo-music-graph.tmp").exists());
        assert_eq!(store.notice(), Some(NOTE_DOWNLOAD_NOT_NEWER));

        let newer = store
            .install_snapshot_bytes(&sample_graph_bytes(1_765_000_400))
            .expect("a newer graph installs");
        assert_eq!(
            (newer.source, newer.built_unix_s),
            (GraphSource::ConfigFolder, 1_765_000_400)
        );
        assert_eq!(store.notice(), None);

        let generation = store.generation.load(AtomicOrdering::Acquire);
        let same = store
            .install_snapshot_bytes(&sample_graph_bytes(1_765_000_400))
            .expect("the same graph again");
        assert_eq!(
            (same.source, same.built_unix_s),
            (GraphSource::ConfigFolder, 1_765_000_400)
        );
        assert_eq!(
            store.generation.load(AtomicOrdering::Acquire),
            generation,
            "the same graph is not mounted again"
        );
        assert!(!config.path().join(".octo-music-graph.tmp").exists());
        assert_eq!(
            std::fs::read(&bundled).expect("untouched"),
            sample_graph_bytes(1_765_000_100)
        );
    }

    #[test]
    fn a_damaged_graph_gives_way_to_the_other_one_and_says_so() {
        let config = tempfile::tempdir().expect("config dir");
        let image = tempfile::tempdir().expect("image dir");
        let bundled = image.path().join(GRAPH_FILENAME);
        let local = config.path().join(GRAPH_FILENAME);
        write_graph(&bundled, 1_765_000_100);

        let mut bad_sum = sample_graph_bytes(1_765_000_900);
        let last = bad_sum.len() - 1;
        bad_sum[last] ^= 0xff;
        for damaged in [bad_sum, b"NOT A MUSIC GRAPH".to_vec(), Vec::new()] {
            std::fs::write(&local, &damaged).expect("write damaged graph");
            let store = OpenMusicGraphStore::with_bundled(config.path(), Some(bundled.clone()));
            let meta = store.snapshot_meta().expect("the built-in graph is mounted");
            assert_eq!(
                (meta.source, meta.built_unix_s),
                (GraphSource::BuiltIn, 1_765_000_100)
            );
            assert_eq!(store.notice(), Some(NOTE_CONFIG_DAMAGED));
            assert_eq!(store.reload_from_disk(), Ok(false));
            assert_eq!(store.notice(), Some(NOTE_CONFIG_DAMAGED));
            assert_eq!(std::fs::read(&local).expect("left as it was"), damaged);
        }

        let alone = OpenMusicGraphStore::with_bundled(config.path(), None);
        assert!(!alone.is_mounted());
        assert_eq!(alone.reload_from_disk(), Err(ERR_CATALOG_CORRUPT.to_string()));

        let mut bad_built_in = sample_graph_bytes(1_765_000_200);
        let last = bad_built_in.len() - 1;
        bad_built_in[last] ^= 0xff;
        std::fs::write(&bundled, &bad_built_in).expect("write damaged built-in graph");
        write_graph(&local, 1_765_000_050);
        let over_damaged = OpenMusicGraphStore::with_bundled(config.path(), Some(bundled.clone()));
        let meta = over_damaged.snapshot_meta().expect("the config graph is mounted");
        assert_eq!(
            (meta.source, meta.built_unix_s),
            (GraphSource::ConfigFolder, 1_765_000_050)
        );
        assert_eq!(over_damaged.notice(), None);

        std::fs::remove_file(&local).expect("remove the config graph");
        std::fs::write(&bundled, &sample_graph_bytes(1_765_000_100)[..200]).expect("truncate");
        let truncated = OpenMusicGraphStore::with_bundled(config.path(), Some(bundled));
        assert!(!truncated.is_mounted());
        assert_eq!(truncated.reload_from_disk(), Err(ERR_CATALOG_CORRUPT.to_string()));
    }

    #[test]
    fn the_built_in_graph_is_found_beside_the_binary_or_where_the_environment_says() {
        let exe = tempfile::tempdir().expect("exe dir");
        assert_eq!(resolve_bundled_graph_file(None, Some(exe.path())), None);
        let beside = exe.path().join(BUNDLED_GRAPH_FILE);
        std::fs::create_dir_all(beside.parent().expect("parent")).expect("data dir");
        write_graph(&beside, 1_765_000_100);
        assert_eq!(
            resolve_bundled_graph_file(None, Some(exe.path())),
            Some(beside.clone())
        );
        assert_eq!(
            resolve_bundled_graph_file(Some("  ".into()), Some(exe.path())),
            Some(beside.clone())
        );
        assert_eq!(
            resolve_bundled_graph_file(Some("/elsewhere/graph.octograph".into()), Some(exe.path())),
            Some(PathBuf::from("/elsewhere/graph.octograph"))
        );
        assert_eq!(resolve_bundled_graph_file(None, None), None);
        assert!(BUNDLED_GRAPH_FILE.ends_with(GRAPH_FILENAME));

        let config = tempfile::tempdir().expect("config dir");
        let named = OpenMusicGraphStore::with_bundled_as(
            config.path(),
            Some(beside.clone()),
            GraphSource::Named,
            None,
        );
        let meta = named.snapshot_meta().expect("the named graph is mounted");
        assert_eq!(
            (meta.source, meta.built_unix_s),
            (GraphSource::Named, 1_765_000_100)
        );
        assert_eq!(
            serde_json::to_value(GraphSource::Named).expect("serializes"),
            serde_json::json!("named")
        );
        assert!(
            named.decline_download_not_newer(1_765_000_050),
            "a named graph is kept over an older download, like the built-in one"
        );
        assert_eq!(named.notice(), Some(NOTE_DOWNLOAD_NOT_NEWER_NAMED));
    }

    #[test]
    fn a_missing_or_damaged_named_graph_gives_way_to_the_built_in_one_and_says_so() {
        let config = tempfile::tempdir().expect("config dir");
        let image = tempfile::tempdir().expect("image dir");
        let owner = tempfile::tempdir().expect("owner dir");
        let built_in = image.path().join(GRAPH_FILENAME);
        let named_path = owner.path().join("mine.octograph");
        let local = config.path().join(GRAPH_FILENAME);
        write_graph(&built_in, 1_765_000_100);
        let named_store = |fallback: Option<PathBuf>| {
            OpenMusicGraphStore::with_bundled_as(
                config.path(),
                Some(named_path.clone()),
                GraphSource::Named,
                fallback,
            )
        };

        write_graph(&named_path, 1_765_000_200);
        let good = named_store(Some(built_in.clone()));
        let meta = good.snapshot_meta().expect("the named graph is mounted");
        assert_eq!(
            (meta.source, meta.built_unix_s),
            (GraphSource::Named, 1_765_000_200),
            "a good named graph is used over the built-in one, even an older one"
        );
        assert_eq!(good.notice(), None);
        write_graph(&local, 1_765_000_150);
        assert_eq!(good.reload_from_disk(), Ok(false));
        assert_eq!(good.notice(), Some(NOTE_CONFIG_OLDER_NAMED));
        std::fs::write(&local, b"NOT A MUSIC GRAPH").expect("damage the config graph");
        assert_eq!(good.reload_from_disk(), Ok(false));
        assert_eq!(good.notice(), Some(NOTE_CONFIG_DAMAGED_NAMED));
        std::fs::remove_file(&local).expect("remove the config graph");

        let mut bad_sum = sample_graph_bytes(1_765_000_900);
        let last = bad_sum.len() - 1;
        bad_sum[last] ^= 0xff;
        for (label, damaged) in [
            ("missing", None),
            ("not a graph", Some(b"NOT A MUSIC GRAPH".to_vec())),
            ("failed checksum", Some(bad_sum)),
        ] {
            match &damaged {
                Some(bytes) => std::fs::write(&named_path, bytes).expect("write damaged named graph"),
                None => {
                    let _ = std::fs::remove_file(&named_path);
                }
            }

            let fell_back = named_store(Some(built_in.clone()));
            let meta = fell_back
                .snapshot_meta()
                .unwrap_or_else(|| panic!("{label}: the built-in graph is mounted"));
            assert_eq!(
                (meta.source, meta.built_unix_s),
                (GraphSource::BuiltIn, 1_765_000_100),
                "{label}"
            );
            assert_eq!(fell_back.notice(), Some(NOTE_NAMED_UNUSABLE), "{label}");
            assert_eq!(fell_back.reload_from_disk(), Ok(false), "{label}");
            assert_eq!(fell_back.notice(), Some(NOTE_NAMED_UNUSABLE), "{label}");
            assert!(
                fell_back.decline_download_not_newer(1_765_000_050),
                "{label}: an older download is declined"
            );
            assert_eq!(
                fell_back.notice(),
                Some(NOTE_NAMED_UNUSABLE),
                "{label}: a declined download keeps the note on the named file"
            );

            write_graph(&local, 1_765_000_300);
            assert_eq!(fell_back.reload_from_disk(), Ok(true), "{label}");
            assert_eq!(
                fell_back.snapshot_meta().expect("mounted").source,
                GraphSource::ConfigFolder,
                "{label}: a newer config graph still wins"
            );
            assert_eq!(fell_back.notice(), Some(NOTE_NAMED_UNUSABLE), "{label}");
            std::fs::remove_file(&local).expect("remove the config graph");

            let alone = named_store(None);
            assert!(!alone.is_mounted(), "{label}");
            assert_eq!(
                alone.notice(),
                Some(NOTE_NAMED_UNUSABLE),
                "{label}: the note shows with nothing mounted"
            );
            let _ = alone.reload_from_disk();
            assert_eq!(alone.notice(), Some(NOTE_NAMED_UNUSABLE), "{label}");
        }

        let unused_after_restart = named_store(Some(built_in.clone()));
        write_graph(&named_path, 1_765_000_200);
        assert_eq!(unused_after_restart.reload_from_disk(), Ok(true));
        let meta = unused_after_restart.snapshot_meta().expect("mounted");
        assert_eq!(
            (meta.source, meta.built_unix_s),
            (GraphSource::Named, 1_765_000_200),
            "a fixed named graph is picked up again"
        );
        assert_eq!(unused_after_restart.notice(), None);
        assert_eq!(
            std::fs::read(&built_in).expect("untouched"),
            sample_graph_bytes(1_765_000_100)
        );
    }
}
