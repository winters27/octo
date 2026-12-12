//! `download` of an album, artist, playlist or folder id in Octo mode: one zip of its songs, the
//! way Navidrome's archiver (`core/archiver.go`) builds it. The zip is written while it streams:
//! stored entries with data descriptors, one source file open at a time, and nothing held in
//! memory but the chunk in flight. Entry names follow Navidrome's layout (album folders, `Disc NN`
//! folders, numbered playlist files and an `.m3u`), cleaned so no name can climb out of the folder
//! it is unpacked into, and made unique.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use chrono::{Datelike, Timelike, Utc};
use futures::StreamExt;
use futures::stream::BoxStream;
use octo_library::LibPath;
use octo_store::Store;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Row, params};
use tracing::warn;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;
use zip::write::{SimpleFileOptions, StreamWriter};
use zip::{CompressionMethod, ZipWriter};

use crate::services::accounts::Principal;
use crate::services::own_library::id_authority::{self, IdKind};

use super::idle_cutoff::{DOWNLOAD_IDLE, IdleCutoff, IdleLimits};
use super::query::{CoverTarget, LibraryQuery, LibraryScope, QueryError, join_lib_path};
use super::response::{self, RenderedReply, WireFormat};
use super::transcode::{self, TranscodeFormat};
use super::{LibraryServer, cover, map_query_error, map_user_data_error, media, param_non_empty, parse_i64};

/// Edge in pixels of the cover put in a zip, as Navidrome's archiver sizes it.
const COVER_SIZE: i32 = 500;
/// The longest a cleaned name may be, in bytes, before its extension.
const MAX_NAME_BYTES: usize = 200;
/// Files this large or larger need the zip64 sizes in their entry.
const ZIP64_LIMIT: u64 = 0xFFFF_FFFF;
/// Zips one server builds at once, for everyone together.
pub(super) const MAX_ZIPS: usize = 4;
/// Zips one person may have building at once.
pub(super) const MAX_ZIPS_PER_PERSON: usize = 2;
/// The most songs one zip may hold; its plan is in memory while it streams.
pub(super) const MAX_ZIP_SONGS: usize = 20_000;

/// The zips a server is building, counted per person (lowercased user name).
#[derive(Debug, Clone, Default)]
pub(super) struct ZipSlots(Arc<Mutex<HashMap<String, usize>>>);

/// Why no zip can start now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ZipsBusy {
    Everyone,
    Person,
}

/// One zip's place among those being built; it frees when the zip ends or is let go.
#[derive(Debug)]
pub(super) struct ZipSlot {
    slots: ZipSlots,
    person: String,
}

impl ZipSlots {
    pub(super) fn take(&self, person: &str) -> Result<ZipSlot, ZipsBusy> {
        let person = person.to_lowercase();
        let mut building = self.0.lock();
        if building.get(&person).copied().unwrap_or(0) >= MAX_ZIPS_PER_PERSON {
            return Err(ZipsBusy::Person);
        }
        if building.values().sum::<usize>() >= MAX_ZIPS {
            return Err(ZipsBusy::Everyone);
        }
        *building.entry(person.clone()).or_insert(0) += 1;
        Ok(ZipSlot {
            slots: self.clone(),
            person,
        })
    }

    #[cfg(test)]
    pub(super) fn building(&self) -> usize {
        self.0.lock().values().sum()
    }
}

impl Drop for ZipSlot {
    fn drop(&mut self) {
        let mut building = self.slots.0.lock();
        if let Some(count) = building.get_mut(&self.person) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                building.remove(&self.person);
            }
        }
    }
}

/// One library song as the zip needs it.
#[derive(Debug, Clone)]
pub(super) struct SongFile {
    pub(super) album_key: i64,
    pub(super) album_id: String,
    pub(super) album: String,
    pub(super) disc: i64,
    pub(super) title: String,
    pub(super) artist: String,
    pub(super) suffix: String,
    pub(super) bit_rate: i64,
    pub(super) duration: f64,
    pub(super) rel: LibPath,
    pub(super) path: PathBuf,
    pub(super) updated_ms: i64,
    pub(super) year: i64,
    pub(super) album_type: String,
    pub(super) catalog: String,
}

/// What the caller asked the files to be: `None` keeps every file as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ask {
    pub(super) format: Option<TranscodeFormat>,
    pub(super) bit_rate: i32,
}

/// Where a cover comes from.
#[derive(Debug, Clone)]
pub(super) enum CoverLookup {
    Id(String),
    Target(CoverTarget),
}

/// Where an entry's bytes come from.
#[derive(Debug, Clone)]
pub(super) enum Source {
    File {
        path: PathBuf,
        convert: Option<(TranscodeFormat, i32)>,
    },
    Text(Bytes),
    Cover {
        lookup: CoverLookup,
        dir: String,
    },
}

#[derive(Debug, Clone)]
pub(super) struct Entry {
    pub(super) name: String,
    pub(super) modified_ms: i64,
    pub(super) source: Source,
}

/// The zip's name (without `.zip`) and its entries in order.
#[derive(Debug, Default)]
pub(super) struct Plan {
    pub(super) title: String,
    pub(super) entries: Vec<Entry>,
    pub(super) names: Names,
}

/// The names taken in one zip, compared without case so it unpacks the same on every system.
#[derive(Debug, Default)]
pub(super) struct Names(HashSet<String>);

impl Names {
    /// `wanted`, or `wanted` with ` (2)`, ` (3)` and on before its extension when that is taken.
    pub(super) fn claim(&mut self, wanted: String) -> String {
        if self.0.insert(wanted.to_lowercase()) {
            return wanted;
        }
        let (dir, file) = match wanted.rsplit_once('/') {
            Some((dir, file)) => (format!("{dir}/"), file.to_string()),
            None => (String::new(), wanted.clone()),
        };
        let (stem, ext) = split_extension(&file);
        let mut n = 2u32;
        loop {
            let candidate = format!("{dir}{stem} ({n}){ext}");
            if self.0.insert(candidate.to_lowercase()) {
                return candidate;
            }
            n += 1;
        }
    }
}

/// `file` as its stem and its extension with the dot; a leading dot is part of the stem.
fn split_extension(file: &str) -> (&str, &str) {
    match file.rfind('.') {
        Some(at) if at > 0 => file.split_at(at),
        _ => (file, ""),
    }
}

/// One name for a zip entry: the characters Navidrome's `SanitizeFilename` replaces become `_`,
/// control characters too, and a name that is empty, only dots, or `..` becomes `fallback`, so
/// no entry can name a folder above the one it is unpacked into.
pub(super) fn clean_component(raw: &str, fallback: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cap_bytes(mapped.trim(), MAX_NAME_BYTES).trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// A file name cleaned like [`clean_component`], its extension kept when the stem is capped.
pub(super) fn clean_file_name(raw: &str, fallback: &str) -> String {
    let (stem, ext) = split_extension(raw);
    let ext = clean_component(ext.trim_start_matches('.'), "");
    let stem = clean_component(stem, fallback);
    if ext.is_empty() {
        stem
    } else {
        format!("{stem}.{ext}")
    }
}

fn cap_bytes(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The `format` and `bitrate` a `download` asks for, as Navidrome reads them (`maxBitRate` too,
/// for clients that send the stream name). An empty, `raw` or unknown format keeps the files.
pub(super) fn ask_of(params: &[(String, String)]) -> Ask {
    let format = param_non_empty(params, "format")
        .filter(|f| !f.trim().eq_ignore_ascii_case("raw"))
        .and_then(TranscodeFormat::parse);
    let bit_rate = parse_i64(params, "bitrate")
        .filter(|&v| v > 0)
        .or_else(|| parse_i64(params, "maxBitRate"))
        .and_then(|v| i32::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(0);
    Ask { format, bit_rate }
}

/// What one song is converted to, or `None` when the file already is what was asked.
pub(super) fn conversion(ask: Ask, suffix: &str, bit_rate: i64) -> Option<(TranscodeFormat, i32)> {
    let format = ask.format?;
    let within_rate = ask.bit_rate == 0 || (bit_rate > 0 && bit_rate <= i64::from(ask.bit_rate));
    if format.matches_suffix(suffix) && within_rate {
        return None;
    }
    let kbps = if format == TranscodeFormat::Flac {
        0
    } else if ask.bit_rate > 0 {
        ask.bit_rate.clamp(32, 320)
    } else {
        format.default_kbps()
    };
    Some((format, kbps))
}

/// The song's own file name, with the new extension when it is converted.
fn song_file_name(song: &SongFile, convert: Option<(TranscodeFormat, i32)>) -> String {
    let base = String::from_utf8_lossy(song.rel.file_name()).into_owned();
    let raw = match convert {
        Some((format, _)) => format!("{}.{}", split_extension(&base).0, format.name()),
        None => base,
    };
    clean_file_name(&raw, "track")
}

/// A value that tells clashing albums apart, tried in Navidrome's order (album version is not
/// kept by Octo; record label neither).
type Disambiguator = fn(&SongFile) -> String;

const DISAMBIGUATORS: [Disambiguator; 5] = [
    |s| {
        if s.year > 0 {
            s.year.to_string()
        } else {
            String::new()
        }
    },
    |s| s.album_type.clone(),
    |s| s.catalog.clone(),
    |s| s.album_id.chars().take(6).collect(),
    |s| s.album_id.clone(),
];

/// The zip folder of each album (by album key), from the first song of each: albums whose names
/// clean to the same folder get ` [value]` from the first disambiguator that tells them all apart.
pub(super) fn album_folders(firsts: &[&SongFile]) -> HashMap<i64, String> {
    let mut by_name: BTreeMap<String, Vec<&SongFile>> = BTreeMap::new();
    for song in firsts {
        by_name
            .entry(clean_component(&song.album, "Unknown Album"))
            .or_default()
            .push(song);
    }
    let mut folders = HashMap::with_capacity(firsts.len());
    for (name, group) in by_name {
        if let [only] = group.as_slice() {
            folders.insert(only.album_key, name);
            continue;
        }
        'fields: for field in DISAMBIGUATORS {
            let mut seen = HashMap::with_capacity(group.len());
            for song in &group {
                let value = clean_component(&field(song), "");
                if seen.insert(value, song.album_key).is_some() {
                    continue 'fields;
                }
            }
            for (value, key) in seen {
                let folder = if value.is_empty() {
                    name.clone()
                } else {
                    format!("{name} [{value}]")
                };
                folders.insert(key, folder);
            }
            break;
        }
    }
    folders
}

/// Album and artist zips: each album's songs in a folder (with `Disc NN` folders when it has more
/// than one disc), the album's cover after its songs, and `root_cover` last at the top.
pub(super) fn album_plan(title: &str, songs: &[SongFile], ask: Ask, root_cover: Option<CoverLookup>) -> Plan {
    let mut order: Vec<i64> = Vec::new();
    let mut albums: HashMap<i64, Vec<&SongFile>> = HashMap::new();
    for song in songs {
        let group = albums.entry(song.album_key).or_default();
        if group.is_empty() {
            order.push(song.album_key);
        }
        group.push(song);
    }
    let firsts: Vec<&SongFile> = order
        .iter()
        .filter_map(|key| albums.get(key).and_then(|g| g.first().copied()))
        .collect();
    let folders = album_folders(&firsts);
    let mut plan = Plan {
        title: title.to_string(),
        ..Plan::default()
    };
    for key in &order {
        let Some(group) = albums.get(key) else { continue };
        let folder = folders
            .get(key)
            .cloned()
            .unwrap_or_else(|| "Unknown Album".to_string());
        let discs: HashSet<i64> = group.iter().map(|s| s.disc).collect();
        let multi_disc = discs.len() > 1;
        for song in group {
            let convert = conversion(ask, &song.suffix, song.bit_rate);
            let file = song_file_name(song, convert);
            let name = if multi_disc {
                format!("{folder}/Disc {:02}/{file}", song.disc)
            } else {
                format!("{folder}/{file}")
            };
            plan.entries.push(Entry {
                name: plan.names.claim(name),
                modified_ms: song.updated_ms,
                source: Source::File {
                    path: song.path.clone(),
                    convert,
                },
            });
        }
        if let Some(first) = group.first()
            && !first.album_id.is_empty()
        {
            plan.entries.push(Entry {
                name: String::new(),
                modified_ms: Utc::now().timestamp_millis(),
                source: Source::Cover {
                    lookup: CoverLookup::Id(format!("al-{}", first.album_id)),
                    dir: folder,
                },
            });
        }
    }
    if let Some(lookup) = root_cover {
        plan.entries.push(Entry {
            name: String::new(),
            modified_ms: Utc::now().timestamp_millis(),
            source: Source::Cover {
                lookup,
                dir: String::new(),
            },
        });
    }
    plan
}

/// A playlist zip: `NN - Artist - Title.ext` in playlist order, then `<name>.m3u` listing them.
pub(super) fn playlist_plan(title: &str, songs: &[SongFile], ask: Ask) -> Plan {
    let mut plan = Plan {
        title: title.to_string(),
        ..Plan::default()
    };
    let list_name = clean_component(title, "Playlist");
    let mut m3u = format!("#EXTM3U\n#PLAYLIST:{list_name}\n");
    for (index, song) in songs.iter().enumerate() {
        let convert = conversion(ask, &song.suffix, song.bit_rate);
        let ext = match convert {
            Some((format, _)) => format.name().to_string(),
            None => song.suffix.clone(),
        };
        let raw = format!(
            "{:02} - {} - {}.{ext}",
            index + 1,
            clean_component(&song.artist, "Unknown Artist"),
            clean_component(&song.title, "Unknown Title"),
        );
        let name = plan.names.claim(clean_file_name(&raw, "track"));
        m3u.push_str(&format!(
            "#EXTINF:{:.0},{} - {}\n{name}\n",
            song.duration, song.artist, song.title
        ));
        plan.entries.push(Entry {
            name,
            modified_ms: song.updated_ms,
            source: Source::File {
                path: song.path.clone(),
                convert,
            },
        });
    }
    if let Some(first) = songs.first() {
        let name = plan.names.claim(format!("{list_name}.m3u"));
        plan.entries.push(Entry {
            name,
            modified_ms: first.updated_ms,
            source: Source::Text(Bytes::from(m3u)),
        });
    }
    plan
}

/// One picture file kept beside a folder's songs.
#[derive(Debug, Clone)]
pub(super) struct FolderImage {
    pub(super) rel: LibPath,
    pub(super) path: PathBuf,
}

/// A folder zip: the folder as it is on disk under its own name, songs then pictures.
pub(super) fn folder_plan(
    title: &str,
    folder_rel: &LibPath,
    songs: &[SongFile],
    images: &[FolderImage],
    ask: Ask,
) -> Plan {
    let mut plan = Plan {
        title: title.to_string(),
        ..Plan::default()
    };
    let top = clean_component(title, "Folder");
    let under = |rel: &LibPath| -> Option<Vec<String>> {
        let inner = rel.strip_prefix(folder_rel)?;
        let parts: Vec<String> = inner
            .components()
            .map(|c| clean_component(&String::from_utf8_lossy(c), "_"))
            .collect();
        (!parts.is_empty()).then_some(parts)
    };
    for song in songs {
        let Some(mut parts) = under(&song.rel) else {
            continue;
        };
        let convert = conversion(ask, &song.suffix, song.bit_rate);
        if let Some(last) = parts.last_mut() {
            *last = song_file_name(song, convert);
        }
        plan.entries.push(Entry {
            name: plan.names.claim(format!("{top}/{}", parts.join("/"))),
            modified_ms: song.updated_ms,
            source: Source::File {
                path: song.path.clone(),
                convert,
            },
        });
    }
    for image in images {
        let Some(parts) = under(&image.rel) else { continue };
        plan.entries.push(Entry {
            name: plan.names.claim(format!("{top}/{}", parts.join("/"))),
            modified_ms: Utc::now().timestamp_millis(),
            source: Source::File {
                path: image.path.clone(),
                convert: None,
            },
        });
    }
    plan
}

/// `Content-Disposition` for a download named `filename`, as Navidrome's
/// `ContentDispositionAttachment` writes it: an ASCII `filename` and, for any other name, a
/// percent-encoded UTF-8 `filename*` that clients prefer.
pub(super) fn attachment_header(filename: &str) -> String {
    let cleaned: String = filename
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .collect();
    let (stem, ext) = split_extension(&cleaned);
    let join = |stem: &str| -> String {
        let stem = cap_bytes(stem.trim(), 255 - ext.len().min(16));
        let stem = if stem.is_empty() { "download" } else { stem };
        let whole = format!("{stem}{ext}");
        let whole = whole.trim_end_matches([' ', '.']);
        if whole.is_empty() {
            "download".to_string()
        } else {
            whole.to_string()
        }
    };
    let ascii_stem: String = stem
        .nfd()
        .filter(|&c| !is_combining_mark(c))
        .filter_map(|c| match c {
            ',' => Some('_'),
            ' '..='~' => Some(c),
            _ => None,
        })
        .collect();
    let name = join(stem);
    let mut value = format!("attachment; filename=\"{}\"", join(&ascii_stem));
    if !name.is_ascii() {
        value.push_str("; filename*=utf-8''");
        for byte in name.bytes() {
            if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
                value.push(char::from(byte));
            } else {
                value.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    value
}

fn zip_time(ms: i64) -> zip::DateTime {
    chrono::DateTime::<Utc>::from_timestamp_millis(ms)
        .and_then(|at| {
            zip::DateTime::from_date_and_time(
                u16::try_from(at.year()).ok()?,
                u8::try_from(at.month()).ok()?,
                u8::try_from(at.day()).ok()?,
                u8::try_from(at.hour()).ok()?,
                u8::try_from(at.minute()).ok()?,
                u8::try_from(at.second()).ok()?,
            )
            .ok()
        })
        .unwrap_or_default()
}

fn cover_extension(content_type: &str) -> Option<&'static str> {
    match content_type.split(';').next().unwrap_or("").trim() {
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

/// The bytes the zip writer has written and the body has not sent yet.
#[derive(Clone, Default)]
struct Pending(Arc<Mutex<Vec<u8>>>);

impl Write for Pending {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The zip as a pull stream: each poll writes until there are bytes to send, so the archive is
/// built only as fast as the client takes it and stops with it.
struct ZipStream {
    zip: Option<ZipWriter<StreamWriter<Pending>>>,
    pending: Pending,
    entries: std::vec::IntoIter<Entry>,
    current: Option<BoxStream<'static, std::io::Result<Bytes>>>,
    names: Names,
    covers: LibraryQuery,
    scope: LibraryScope,
    stopped: bool,
    _slot: ZipSlot,
}

fn zip_error(error: zip::result::ZipError) -> std::io::Error {
    std::io::Error::other(error)
}

impl ZipStream {
    fn new(plan: Plan, covers: LibraryQuery, scope: LibraryScope, slot: ZipSlot) -> Self {
        let pending = Pending::default();
        Self {
            zip: Some(ZipWriter::new_stream(pending.clone())),
            pending,
            entries: plan.entries.into_iter(),
            current: None,
            names: plan.names,
            covers,
            scope,
            stopped: false,
            _slot: slot,
        }
    }

    fn take(&self) -> Bytes {
        Bytes::from(std::mem::take(&mut *self.pending.0.lock()))
    }

    fn zip(&mut self) -> std::io::Result<&mut ZipWriter<StreamWriter<Pending>>> {
        self.zip
            .as_mut()
            .ok_or_else(|| std::io::Error::other("the zip is already finished"))
    }

    fn start(&mut self, name: &str, modified_ms: i64, large: bool) -> std::io::Result<()> {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(zip_time(modified_ms))
            .unix_permissions(0o644)
            .large_file(large);
        self.zip()?.start_file(name, options).map_err(zip_error)
    }

    async fn next_chunk(&mut self) -> std::io::Result<Option<Bytes>> {
        loop {
            let ready = self.take();
            if !ready.is_empty() {
                return Ok(Some(ready));
            }
            if let Some(current) = self.current.as_mut() {
                match current.next().await {
                    Some(chunk) => {
                        let chunk = chunk?;
                        self.zip()?.write_all(&chunk)?;
                    }
                    None => self.current = None,
                }
                continue;
            }
            if self.zip.is_none() {
                return Ok(None);
            }
            let next = if self.stopped { None } else { self.entries.next() };
            match next {
                Some(entry) => self.open(entry).await?,
                None => {
                    if let Some(zip) = self.zip.take() {
                        zip.finish().map_err(zip_error)?;
                    }
                }
            }
        }
    }

    async fn open(&mut self, entry: Entry) -> std::io::Result<()> {
        match entry.source {
            Source::File { path, convert: None } => match media::open_guarded_stream(&path).await {
                Ok((stream, length)) => {
                    self.start(&entry.name, entry.modified_ms, length >= ZIP64_LIMIT)?;
                    self.current = Some(stream);
                }
                Err(e) => warn!("zip download left out '{}': {e}", path.display()),
            },
            Source::File {
                path,
                convert: Some((format, kbps)),
            } => match transcode::stream_transcoded(&path, format, kbps, 0, false).await {
                Ok(converted) => {
                    self.start(&entry.name, entry.modified_ms, false)?;
                    let body = converted.into_body().into_data_stream();
                    self.current = Some(body.map(|c| c.map_err(std::io::Error::other)).boxed());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    warn!("zip download ends early: every transcode slot is busy");
                    self.stopped = true;
                }
                Err(e) => warn!("zip download left out '{}': {e}", path.display()),
            },
            Source::Text(text) => {
                self.start(&entry.name, entry.modified_ms, false)?;
                self.zip()?.write_all(&text)?;
            }
            Source::Cover { lookup, dir } => {
                let target = match lookup {
                    CoverLookup::Target(target) => Some(target),
                    CoverLookup::Id(id) => self
                        .covers
                        .resolve_cover_target(id, self.scope.clone())
                        .await
                        .ok()
                        .flatten(),
                };
                let Some(target) = target else { return Ok(()) };
                let Some(art) = cover::extract_cover(target, Some(COVER_SIZE)).await else {
                    return Ok(());
                };
                let Some(ext) = cover_extension(&art.content_type) else {
                    return Ok(());
                };
                let wanted = if dir.is_empty() {
                    format!("folder.{ext}")
                } else {
                    format!("{dir}/folder.{ext}")
                };
                let name = self.names.claim(wanted);
                self.start(&name, entry.modified_ms, false)?;
                self.zip()?.write_all(&art.bytes)?;
            }
        }
        Ok(())
    }
}

/// The streaming body of `plan`'s zip, holding `slot` until it ends. A reader that stops reading
/// for `idle` loses the zip and everything it holds (the source file, ffmpeg and its transcode
/// slot, the zip's place).
pub(super) fn zip_body(
    plan: Plan,
    covers: LibraryQuery,
    scope: LibraryScope,
    slot: ZipSlot,
    idle: IdleLimits,
) -> Body {
    let state = ZipStream::new(plan, covers, scope, slot);
    let stream = futures::stream::unfold(Some(state), |state| async move {
        let mut state = state?;
        match state.next_chunk().await {
            Ok(Some(chunk)) => Some((Ok(chunk), Some(state))),
            Ok(None) => None,
            Err(error) => {
                warn!("zip download stopped: {error}");
                Some((Err(error), None))
            }
        }
    });
    Body::from_stream(IdleCutoff::new(stream.boxed(), idle))
}

fn zip_response(title: &str, body: Body) -> Response {
    let mut reply = Response::new(body);
    *reply.status_mut() = StatusCode::OK;
    let out = reply.headers_mut();
    out.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    if let Ok(value) = HeaderValue::from_str(&attachment_header(&format!("{title}.zip"))) {
        out.insert(header::CONTENT_DISPOSITION, value);
    }
    reply
}

const SONG_COLS: &str = "COALESCE(s.album_fk, 0), COALESCE(a.id, s.album_id), \
    COALESCE(a.name, s.album), s.disc_number, s.title, s.artist, s.suffix, s.bit_rate, \
    s.duration, l.root, s.rel_path, s.updated_utc, \
    CASE WHEN s.release_year > 0 THEN s.release_year ELSE s.year END, s.mbz_album_type, s.catalog_num";
const SONG_FROM: &str = "FROM song s JOIN library l ON l.lib = s.lib LEFT JOIN album a ON a.ak = s.album_fk";
const PRESENT: &str = "s.missing_since IS NULL AND s.outside_root = 0 AND s.rel_path IS NOT NULL";
const FOLDER_TREE: &str = "WITH RECURSIVE tree(fk) AS (
         SELECT ?1
         UNION
         SELECT f.fk FROM folder f JOIN tree t ON f.parent_fk = t.fk WHERE f.missing_since IS NULL
     )";

fn root_path(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(LibPath::from_bytes(bytes).to_os_string())
}

fn read_song(row: &Row<'_>) -> rusqlite::Result<SongFile> {
    let root = root_path(row.get(9)?);
    let rel = LibPath::from_bytes(row.get::<_, Vec<u8>>(10)?);
    Ok(SongFile {
        album_key: row.get(0)?,
        album_id: row.get(1)?,
        album: row.get(2)?,
        disc: row.get(3)?,
        title: row.get(4)?,
        artist: row.get(5)?,
        suffix: row.get(6)?,
        bit_rate: row.get(7)?,
        duration: row.get(8)?,
        path: join_lib_path(&root, &rel),
        rel,
        updated_ms: row.get(11)?,
        year: row.get(12)?,
        album_type: row.get(13)?,
        catalog: row.get(14)?,
    })
}

/// A path whose names are all plain names, so the file it joins to stays under its root.
fn plain_path(rel: &LibPath) -> bool {
    !rel.is_root() && rel.components().all(|c| c != b"." && c != b"..")
}

/// The rows of `sql`, at most `cap` of them: the rest are never read.
fn songs<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    args: P,
    cap: usize,
) -> rusqlite::Result<Vec<SongFile>> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map(args, read_song)?;
    let mut out = Vec::new();
    for row in rows {
        if out.len() >= cap {
            break;
        }
        let song = row?;
        if plain_path(&song.rel) {
            out.push(song);
        }
    }
    Ok(out)
}

/// `scope` as a predicate on `<alias>.lib`, or `None` when it sees no library.
fn lib_clause(scope: &LibraryScope, alias: &str) -> Option<String> {
    match scope {
        LibraryScope::All => Some("1 = 1".to_string()),
        LibraryScope::Only(ids) if ids.is_empty() => None,
        LibraryScope::Only(ids) => {
            let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
            Some(format!("{alias}.lib IN ({list})"))
        }
    }
}

/// What a library id names, with the songs of it the caller may see.
#[derive(Debug)]
pub(super) enum Found {
    Album {
        name: String,
        songs: Vec<SongFile>,
    },
    Artist {
        live_id: String,
        name: String,
        songs: Vec<SongFile>,
    },
    Folder {
        name: String,
        rel: LibPath,
        songs: Vec<SongFile>,
        images: Vec<FolderImage>,
    },
}

impl Found {
    pub(super) fn song_count(&self) -> usize {
        match self {
            Found::Album { songs, .. } | Found::Artist { songs, .. } | Found::Folder { songs, .. } => {
                songs.len()
            }
        }
    }
}

fn find_album(conn: &Connection, id: &str, s_lib: &str, cap: usize) -> rusqlite::Result<Option<Found>> {
    let Some(album) = id_authority::resolve(conn, IdKind::Album, id)? else {
        return Ok(None);
    };
    let name: Option<String> = conn
        .query_row(
            "SELECT name FROM album WHERE ak = ?1 AND missing_since IS NULL",
            [album.key],
            |row| row.get(0),
        )
        .optional()?;
    let Some(name) = name else { return Ok(None) };
    let sql = format!(
        "SELECT {SONG_COLS} {SONG_FROM}
         WHERE s.album_fk = ?1 AND {PRESENT} AND {s_lib}
         ORDER BY s.disc_number, s.track_number, LOWER(s.title), s.sk"
    );
    let songs = songs(conn, &sql, [album.key], cap)?;
    Ok((!songs.is_empty()).then_some(Found::Album { name, songs }))
}

/// Navidrome zips an artist's songs by album-artist credit, so co-album-artists count too.
fn find_artist(conn: &Connection, id: &str, s_lib: &str, cap: usize) -> rusqlite::Result<Option<Found>> {
    let Some(artist) = id_authority::resolve(conn, IdKind::Artist, id)? else {
        return Ok(None);
    };
    let name: Option<String> = conn
        .query_row(
            "SELECT name FROM artist WHERE rk = ?1 AND missing_since IS NULL",
            [artist.key],
            |row| row.get(0),
        )
        .optional()?;
    let Some(name) = name else { return Ok(None) };
    let sql = format!(
        "SELECT {SONG_COLS} {SONG_FROM}
         WHERE (EXISTS (SELECT 1 FROM song_artist sa
                        WHERE sa.sk = s.sk AND sa.rk = ?1 AND sa.role = 'albumartist')
                OR s.album_artist_id = ?2)
           AND {PRESENT} AND {s_lib}
         ORDER BY LOWER(COALESCE(NULLIF(s.order_album_name, ''), s.album)), s.album_fk,
                  s.disc_number, s.track_number, LOWER(s.title), s.sk"
    );
    let songs = songs(conn, &sql, params![artist.key, artist.live_id], cap)?;
    Ok((!songs.is_empty()).then_some(Found::Artist {
        live_id: artist.live_id,
        name,
        songs,
    }))
}

fn find_folder(
    conn: &Connection,
    id: &str,
    f_lib: &str,
    s_lib: &str,
    cap: usize,
) -> rusqlite::Result<Option<Found>> {
    let row: Option<(i64, Vec<u8>, String, Vec<u8>)> = conn
        .query_row(
            &format!(
                "SELECT f.fk, f.rel_path, l.name, l.root
                 FROM folder f JOIN library l ON l.lib = f.lib
                 WHERE f.id = ?1 AND f.missing_since IS NULL AND {f_lib}"
            ),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((fk, rel, library_name, root)) = row else {
        return Ok(None);
    };
    let rel = LibPath::from_bytes(rel);
    let name = if rel.is_root() {
        library_name
    } else {
        String::from_utf8_lossy(rel.file_name()).into_owned()
    };
    let sql = format!(
        "{FOLDER_TREE}
         SELECT {SONG_COLS} {SONG_FROM}
         WHERE s.folder_fk IN (SELECT fk FROM tree) AND {PRESENT} AND {s_lib}
         ORDER BY s.rel_path"
    );
    let songs = songs(conn, &sql, [fk], cap)?;
    if songs.is_empty() {
        return Ok(None);
    }
    let root = root_path(root);
    let mut statement = conn.prepare(&format!(
        "{FOLDER_TREE}
         SELECT f.rel_path, f.images FROM folder f
         WHERE f.fk IN (SELECT fk FROM tree) AND f.missing_since IS NULL
         ORDER BY f.rel_path"
    ))?;
    let folders = statement.query_map([fk], |row| {
        Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut images = Vec::new();
    for folder in folders {
        let (folder_rel, listed) = folder?;
        let folder_rel = LibPath::from_bytes(folder_rel);
        let names: Vec<String> = serde_json::from_str(&listed).unwrap_or_default();
        for image in names {
            if images.len() >= cap {
                break;
            }
            let image_rel = folder_rel.join(&LibPath::from_text(&image));
            let one_name = !image.contains(['/', '\\']);
            if one_name && plain_path(&image_rel) {
                images.push(FolderImage {
                    path: join_lib_path(&root, &image_rel),
                    rel: image_rel,
                });
            }
        }
    }
    Ok(Some(Found::Folder {
        name,
        rel,
        songs,
        images,
    }))
}

/// The album, artist or folder `id` names, when the caller sees at least one song of it. One that
/// shows no song is answered as an id that names nothing, so a library's contents stay private.
/// At most `limit + 1` songs are read, so a zip over the limit is known without loading it all.
pub(super) async fn find_in_library(
    store: &Store,
    id: String,
    scope: &LibraryScope,
    limit: usize,
) -> Result<Option<Found>, QueryError> {
    let (Some(s_lib), Some(f_lib)) = (lib_clause(scope, "s"), lib_clause(scope, "f")) else {
        return Ok(None);
    };
    let cap = limit.saturating_add(1);
    Ok(store
        .read(move |conn| {
            if let Some(found) = find_album(conn, &id, &s_lib, cap)? {
                return Ok(Some(found));
            }
            if let Some(found) = find_artist(conn, &id, &s_lib, cap)? {
                return Ok(Some(found));
            }
            find_folder(conn, &id, &f_lib, &s_lib, cap)
        })
        .await?)
}

/// The library songs among `ids` (live song ids), in that order, duplicates kept, at most
/// `limit + 1` of them.
async fn songs_by_ids(
    store: &Store,
    ids: Vec<String>,
    scope: &LibraryScope,
    limit: usize,
) -> Result<Vec<SongFile>, QueryError> {
    let Some(s_lib) = lib_clause(scope, "s") else {
        return Ok(Vec::new());
    };
    let cap = limit.saturating_add(1);
    Ok(store
        .read(move |conn| {
            let sql = format!("SELECT {SONG_COLS} {SONG_FROM} WHERE s.id = ?1 AND {PRESENT} AND {s_lib}");
            let mut out = Vec::new();
            for id in ids {
                if out.len() >= cap {
                    break;
                }
                out.extend(songs(conn, &sql, [&id], 1)?);
            }
            Ok(out)
        })
        .await?)
}

fn nothing_found(fmt: &WireFormat) -> Response {
    response::error(fmt, 70, "Nothing to download was found for this id").into_response()
}

/// `n` with a comma between each group of three digits.
fn with_commas(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The answer for a zip of more than `limit` songs.
pub(super) fn too_many_songs(fmt: &WireFormat, limit: usize) -> RenderedReply {
    response::error(
        fmt,
        0,
        &format!(
            "This has more than {} songs, too many for one download. Download it in parts, such \
             as one album or folder at a time.",
            with_commas(limit)
        ),
    )
}

/// The answer when no zip can start now: `429 Too Many Requests`, try again in a minute.
fn zips_busy(fmt: &WireFormat, busy: ZipsBusy) -> Response {
    let words = match busy {
        ZipsBusy::Everyone => {
            format!("Octo is already building {MAX_ZIPS} downloads, try again in a minute.")
        }
        ZipsBusy::Person => format!(
            "You already have {MAX_ZIPS_PER_PERSON} downloads being built, try again when one \
             of them finishes."
        ),
    };
    let mut reply = response::error(fmt, 0, &words).into_response();
    *reply.status_mut() = StatusCode::TOO_MANY_REQUESTS;
    reply
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    reply
}

impl LibraryServer {
    /// `download` of an id that names no song: an album, artist, folder or playlist as a zip.
    pub(super) async fn serve_zip_download(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        id: &str,
        is_head: bool,
        fmt: &WireFormat,
    ) -> Response {
        let Some(store) = self.own_library.live_store() else {
            return nothing_found(fmt);
        };
        let ask = ask_of(params);
        let plan = match find_in_library(&store, id.to_string(), scope, MAX_ZIP_SONGS).await {
            Ok(Some(found)) if found.song_count() > MAX_ZIP_SONGS => {
                return too_many_songs(fmt, MAX_ZIP_SONGS).into_response();
            }
            Ok(Some(found)) => self.library_plan(found, ask, scope).await,
            Ok(None) => match self
                .playlist_zip_plan(principal, scope, &store, id, ask, fmt)
                .await
            {
                Ok(Some(plan)) => plan,
                Ok(None) => return nothing_found(fmt),
                Err(reply) => return reply.into_response(),
            },
            Err(e) => return map_query_error(fmt, e).into_response(),
        };
        let title = plan.title.clone();
        if is_head {
            let unknown_length = futures::stream::empty::<Result<Bytes, std::io::Error>>();
            return zip_response(&title, Body::from_stream(unknown_length));
        }
        let slot = match self.zip_slots.take(principal.username().unwrap_or("")) {
            Ok(slot) => slot,
            Err(busy) => return zips_busy(fmt, busy),
        };
        let body = zip_body(plan, LibraryQuery::new(store), scope.clone(), slot, DOWNLOAD_IDLE);
        zip_response(&title, body)
    }

    async fn library_plan(&self, found: Found, ask: Ask, scope: &LibraryScope) -> Plan {
        match found {
            Found::Album { name, songs } => album_plan(&name, &songs, ask, None),
            Found::Artist { live_id, name, songs } => {
                let picture = self.uploaded_artist_picture(&live_id, scope).await;
                let root = picture.unwrap_or_else(|| CoverLookup::Id(format!("ar-{live_id}")));
                album_plan(&name, &songs, ask, Some(root))
            }
            Found::Folder {
                name,
                rel,
                songs,
                images,
            } => folder_plan(&name, &rel, &songs, &images, ask),
        }
    }

    /// The picture uploaded for artist `live_id` in the Admin, when there is one.
    async fn uploaded_artist_picture(&self, live_id: &str, scope: &LibraryScope) -> Option<CoverLookup> {
        use crate::services::manage::artist_images;
        let dir = self.artist_images.get()?;
        if !artist_images::valid_id(live_id) {
            return None;
        }
        self.artist_in_scope(live_id, scope).await?;
        let file = format!("{live_id}.jpg");
        if !tokio::fs::try_exists(dir.join(&file)).await.unwrap_or(false) {
            return None;
        }
        Some(CoverLookup::Target(CoverTarget {
            audio_path: None,
            folder_dir: Some(dir.clone()),
            folder_images: vec![file],
            folder_indexed: true,
            prefer_embedded: false,
        }))
    }

    /// The zip of playlist `id`, read with the same rights as `getPlaylist`. `Ok(None)` when no
    /// playlist has the id or none of its songs is a library file the caller may see.
    async fn playlist_zip_plan(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        store: &Store,
        id: &str,
        ask: Ask,
        fmt: &WireFormat,
    ) -> Result<Option<Plan>, RenderedReply> {
        let playlist = match self.user_data.get_playlist(id).await {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(None),
            Err(e) => return Err(map_user_data_error(fmt, e)),
        };
        let allowed = playlist.public
            || principal.is_admin()
            || principal
                .username()
                .is_some_and(|u| u.eq_ignore_ascii_case(&playlist.owner));
        if !allowed {
            return Err(response::error(
                fmt,
                50,
                "User is not authorized for the given operation",
            ));
        }
        let (_, listed) = self
            .hydrate_playlist(&playlist, principal, scope)
            .await
            .map_err(|e| map_query_error(fmt, e))?;
        let ids = listed.into_iter().map(|song| song.id).collect();
        let songs = songs_by_ids(store, ids, scope, MAX_ZIP_SONGS)
            .await
            .map_err(|e| map_query_error(fmt, e))?;
        if songs.len() > MAX_ZIP_SONGS {
            return Err(too_many_songs(fmt, MAX_ZIP_SONGS));
        }
        if songs.is_empty() {
            return Err(response::error(
                fmt,
                70,
                "This playlist has no songs from the library to download",
            ));
        }
        Ok(Some(playlist_plan(&playlist.name, &songs, ask)))
    }
}
