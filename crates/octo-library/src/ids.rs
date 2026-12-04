//! Navidrome's ids, computed as Navidrome computes them: its hash and base62 encoding, folder, album,
//! artist and track persistent ids with the legacy formulas, and random track ids.

use std::collections::{BTreeMap, VecDeque};

use md5::{Digest, Md5};

use crate::path::LibPath;
use crate::rules::LibraryRules;

/// Base62 digits in the order Go's `big.Int.Text(62)` writes them.
const ALPHABET: &[u8; 62] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

/// The length of every id: 16 bytes in base62, padded with leading zeros.
pub const ID_LEN: usize = 22;

/// What Navidrome's hash writes after each part (a zero-width space).
const PART_END: &[u8] = "\u{200b}".as_bytes();

/// Navidrome's default library; legacy ids carry no library number for it.
pub const DEFAULT_LIBRARY_ID: i64 = 1;

pub const UNKNOWN_ARTIST: &str = "[Unknown Artist]";
pub const UNKNOWN_ALBUM: &str = "[Unknown Album]";
pub const VARIOUS_ARTISTS: &str = "Various Artists";

/// How many taken ids a mint skips before it gives up.
pub const MAX_REROLLS: usize = 64;

/// 16 bytes as a 22-character base62 id, as Navidrome's `id.Encode`.
pub fn encode(bytes: [u8; 16]) -> String {
    let mut value = u128::from_be_bytes(bytes);
    let mut digits = [b'0'; ID_LEN];
    let mut at = ID_LEN;
    while value > 0 {
        at -= 1;
        digits[at] = ALPHABET[(value % 62) as usize];
        value /= 62;
    }
    digits.iter().map(|digit| char::from(*digit)).collect()
}

/// Whether `id` has the shape of every Navidrome and Octo id: 22 letters and digits.
pub fn is_id_shape(id: &str) -> bool {
    id.len() == ID_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Navidrome's `id.NewHash`: md5 over each part followed by a zero-width space, encoded.
pub fn new_hash(parts: &[&[u8]]) -> String {
    let mut hasher = Md5::new();
    for part in parts {
        hasher.update(part);
        hasher.update(PART_END);
    }
    encode(finish(hasher))
}

fn md5_of(data: &[u8]) -> [u8; 16] {
    let mut hasher = Md5::new();
    hasher.update(data);
    finish(hasher)
}

fn finish(hasher: Md5) -> [u8; 16] {
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest);
    bytes
}

/// Navidrome's `id.NewTagID`: the id of a tag value such as a genre.
pub fn tag_id(name: &str, value: &str) -> String {
    new_hash(&[go_lower(name).as_bytes(), go_lower(value).as_bytes()])
}

/// Navidrome's `model.FolderID`, from the folder's path inside Navidrome's library (the root's prefix
/// included).
pub fn folder_id(navidrome_library_id: i64, navidrome_path: &LibPath) -> String {
    let bytes = navidrome_path.as_bytes();
    let relative = bytes.strip_prefix(b"/").unwrap_or(bytes);
    let mut key = format!("{navidrome_library_id}:").into_bytes();
    key.extend(go_clean(relative));
    new_hash(&[&key])
}

/// Navidrome's artist id: the hash of the hash of the cleared, lowercased name.
pub fn artist_id(name: &str) -> String {
    let inner = new_hash(&[clear(&go_lower(name)).as_bytes()]);
    new_hash(&[inner.as_bytes()])
}

/// Go's `strings.ToLower`: each character's simple lowercase mapping (so `İ` becomes `i`, where
/// Rust's full mapping would add a combining dot).
pub fn go_lower(text: &str) -> String {
    text.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

/// Navidrome's `str.Clear`: typographic quotes, primes and dashes as their ASCII forms.
pub fn clear(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201b}' | '\u{2032}' => '\'',
            '\u{ff02}' | '\u{3003}' | '\u{2ee}' | '\u{5f2}' | '\u{1cd3}' | '\u{2033}' | '\u{2036}'
            | '\u{2f6}' | '\u{2ba}' | '\u{201c}' | '\u{201d}' | '\u{2dd}' | '\u{201f}' => '"',
            '\u{2010}' | '\u{2013}' | '\u{2014}' | '\u{2212}' | '\u{2015}' => '-',
            other => other,
        })
        .collect()
}

/// Go's `strconv.ParseBool`, true answers only; anything it refuses reads false.
pub fn go_parse_bool(text: &str) -> bool {
    matches!(text, "1" | "t" | "T" | "TRUE" | "true" | "True")
}

/// Go's `path.Clean`.
pub fn go_clean(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return b".".to_vec();
    }
    let rooted = path[0] == b'/';
    let mut names: Vec<&[u8]> = Vec::new();
    for name in path.split(|b| *b == b'/') {
        match name {
            b"" | b"." => {}
            b".." => {
                if names.last().is_some_and(|last| *last != b"..") {
                    names.pop();
                } else if !rooted {
                    names.push(name);
                }
            }
            _ => names.push(name),
        }
    }
    let mut out = Vec::new();
    if rooted {
        out.push(b'/');
    }
    out.extend(names.join(&b'/'));
    if out.is_empty() {
        out.push(b'.');
    }
    out
}

/// Go's `filepath.Dir` on Linux: the cleaned path up to its last slash, `.` when it has none.
pub fn go_dir(path: &[u8]) -> Vec<u8> {
    match path.iter().rposition(|b| *b == b'/') {
        Some(at) => go_clean(&path[..=at]),
        None => go_clean(b""),
    }
}

/// A file's tags by Navidrome's tag names, first value only (Navidrome's `Metadata.String`).
pub trait TagLookup {
    fn first(&self, name: &str) -> &str;
}

impl TagLookup for BTreeMap<String, String> {
    fn first(&self, name: &str) -> &str {
        self.get(name).map(String::as_str).unwrap_or("")
    }
}

impl TagLookup for BTreeMap<String, Vec<String>> {
    fn first(&self, name: &str) -> &str {
        self.get(name)
            .and_then(|values| values.first())
            .map(String::as_str)
            .unwrap_or("")
    }
}

/// What a persistent id is computed from.
#[derive(Clone, Copy)]
pub struct PidInput<'a> {
    /// Navidrome's library id (1 in Octo mode).
    pub library_id: i64,
    /// The file's path inside Navidrome's library, the root's prefix included.
    pub path: &'a LibPath,
    /// The song's title as derived (the file's base name when it has no title tag).
    pub title: &'a str,
    /// The derived album artist name.
    pub album_artist: &'a str,
    /// The release date the derivation's date mapping chose (its third date).
    pub release_date: &'a str,
    pub tags: &'a dyn TagLookup,
}

/// The track persistent id under `rules`.
pub fn track_pid(input: &PidInput<'_>, rules: &LibraryRules) -> String {
    compute_pid(
        input,
        &rules.track,
        &rules.album,
        true,
        rules.group_album_releases,
    )
}

/// The album id under `rules`.
pub fn album_id(input: &PidInput<'_>, rules: &LibraryRules) -> String {
    compute_pid(
        input,
        &rules.album,
        &rules.album,
        true,
        rules.group_album_releases,
    )
}

/// Navidrome's `computePID`: the first `|`-field with any non-empty `,`-attribute gives the values,
/// joined by backslashes, the library id in front when asked, hashed.
pub fn compute_pid(
    input: &PidInput<'_>,
    spec: &str,
    album_spec: &str,
    prepend_library: bool,
    group_album_releases: bool,
) -> String {
    match spec {
        "track_legacy" => return legacy_track_id(input, prepend_library),
        "album_legacy" => return legacy_album_id(input, prepend_library, group_album_releases),
        _ => {}
    }
    let mut pid: Vec<u8> = Vec::new();
    for field in spec.split('|') {
        let values: Vec<Vec<u8>> = field
            .split(',')
            .map(|attr| {
                pid_attr(
                    input,
                    attr,
                    spec,
                    album_spec,
                    prepend_library,
                    group_album_releases,
                )
            })
            .collect();
        if values.iter().any(|value| !value.is_empty()) {
            pid = values.join(&b'\\');
            break;
        }
    }
    if prepend_library {
        let mut with_library = format!("{}\\", input.library_id).into_bytes();
        with_library.extend(pid);
        pid = with_library;
    }
    new_hash(&[&pid])
}

fn pid_attr(
    input: &PidInput<'_>,
    attr: &str,
    spec: &str,
    album_spec: &str,
    prepend_library: bool,
    group_album_releases: bool,
) -> Vec<u8> {
    let attr = go_lower(attr.trim());
    match attr.as_str() {
        "albumid" => {
            if spec == album_spec {
                Vec::new()
            } else {
                compute_pid(
                    input,
                    album_spec,
                    album_spec,
                    prepend_library,
                    group_album_releases,
                )
                .into_bytes()
            }
        }
        "folder" => go_dir(input.path.as_bytes()),
        "albumartistid" => new_hash(&[clear(&go_lower(input.album_artist)).as_bytes()]).into_bytes(),
        "title" => input.title.as_bytes().to_vec(),
        "album" => clear(&go_lower(input.tags.first("album"))).into_bytes(),
        other => input.tags.first(other).as_bytes().to_vec(),
    }
}

/// Navidrome's `legacyTrackID`: md5 of the path, the library number in front outside library 1.
pub fn legacy_track_id(input: &PidInput<'_>, prepend_library: bool) -> String {
    let mut key = Vec::new();
    if prepend_library && input.library_id != DEFAULT_LIBRARY_ID {
        key.extend(format!("{}\\", input.library_id).into_bytes());
    }
    key.extend_from_slice(input.path.as_bytes());
    encode(md5_of(&key))
}

/// Navidrome's `legacyAlbumID`: md5 of the lowercased album artist and album, the release date after
/// them unless releases are grouped, the library number in front outside library 1.
pub fn legacy_album_id(input: &PidInput<'_>, prepend_library: bool, group_album_releases: bool) -> String {
    let compilation = go_parse_bool(input.tags.first("compilation"));
    let artist = [
        input.tags.first("albumartist"),
        if compilation { VARIOUS_ARTISTS } else { "" },
        input.tags.first("artist"),
        UNKNOWN_ARTIST,
    ]
    .into_iter()
    .find(|name| !name.is_empty())
    .unwrap_or("");
    let album = Some(input.tags.first("album"))
        .filter(|name| !name.is_empty())
        .unwrap_or(UNKNOWN_ALBUM);
    let mut album_path = go_lower(&format!("{artist}\\{album}"));
    if !group_album_releases && !input.release_date.is_empty() {
        album_path = format!("{album_path}\\{}", input.release_date);
    }
    if prepend_library && input.library_id != DEFAULT_LIBRARY_ID {
        album_path = format!("{}\\{album_path}", input.library_id);
    }
    encode(md5_of(album_path.as_bytes()))
}

/// Where new random ids come from.
pub trait IdSource: Send {
    fn next_bytes(&mut self) -> [u8; 16];
}

/// The operating system's random numbers, as Navidrome's `id.NewRandom`.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsRandom;

impl IdSource for OsRandom {
    fn next_bytes(&mut self) -> [u8; 16] {
        rand::random()
    }
}

/// Ids given in order, for tests that need a mint to meet taken ids.
#[derive(Debug, Default)]
pub struct ScriptedIds(VecDeque<[u8; 16]>);

impl ScriptedIds {
    pub fn new(ids: impl IntoIterator<Item = [u8; 16]>) -> ScriptedIds {
        ScriptedIds(ids.into_iter().collect())
    }

    pub fn remaining(&self) -> usize {
        self.0.len()
    }
}

impl IdSource for ScriptedIds {
    fn next_bytes(&mut self) -> [u8; 16] {
        self.0.pop_front().expect("the scripted ids ran out")
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum MintError<E> {
    #[error("no free id after {0} tries")]
    Exhausted(usize),
    #[error("checking an id failed: {0}")]
    Check(E),
}

/// A new random id that `taken` does not hold, drawing again for each one it holds, at most
/// [`MAX_REROLLS`] times.
pub fn mint_id<E>(
    source: &mut dyn IdSource,
    mut taken: impl FnMut(&str) -> Result<bool, E>,
) -> Result<String, MintError<E>> {
    for _ in 0..MAX_REROLLS {
        let id = encode(source.next_bytes());
        if !taken(&id).map_err(MintError::Check)? {
            return Ok(id);
        }
    }
    Err(MintError::Exhausted(MAX_REROLLS))
}

#[cfg(test)]
#[path = "ids_tests.rs"]
mod tests;
