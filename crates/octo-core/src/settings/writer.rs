//! [`SettingsFileWriter`]: reads and writes `settings.json` for the admin API, on top of
//! [`Node`] so numbers keep their text and the indented output stays byte for byte what
//! existing files hold.

use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use super::text::eq_ignore_case;
use crate::json::dom::Node;

/// A JSON object: properties in order, values as nodes.
pub type JsonObject = IndexMap<String, Node>;

/// Returned instead of writing when settings.json exists but cannot be parsed. Overwriting it
/// would replace everything the user had saved with whatever one form happened to send.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct SettingsFileCorruptError {
    pub path: PathBuf,
    pub message: String,
}

/// What a read-modify-write can fail with: a corrupt file it refuses to touch, or the disk.
#[derive(Debug, thiserror::Error)]
pub enum SettingsWriteError {
    #[error(transparent)]
    Corrupt(#[from] SettingsFileCorruptError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The version of settings.json when there is no file.
pub const MISSING_VERSION: &str = "missing";

/// A settings file's version: the first 16 hex characters of SHA-256 over its bytes, or
/// [`MISSING_VERSION`] with no file. A write made against one version is refused once the file
/// has another.
pub fn version_of(bytes: Option<&[u8]>) -> String {
    match bytes {
        Some(bytes) => hex::encode(Sha256::digest(bytes))[..16].to_string(),
        None => MISSING_VERSION.to_string(),
    }
}

/// settings.json as read: its bytes (None when there is no file) and their version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedFile {
    pub bytes: Option<Vec<u8>>,
    pub version: String,
}

/// What a write made against a version can fail with: the file has another version now (given
/// here), the file does not read and the write needs to read it, or the disk.
#[derive(Debug, thiserror::Error)]
pub enum VersionedWriteError {
    #[error("settings.json changed since it was read (now {version})")]
    Changed { version: String },
    #[error(transparent)]
    Corrupt(#[from] SettingsFileCorruptError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// What a versioned write with a caller-built object can fail with: either a versioned file
/// error, or a caller validation refusal.
#[derive(Debug)]
pub enum ReplaceWithError<E> {
    Write(VersionedWriteError),
    Build(E),
}

impl From<SettingsWriteError> for VersionedWriteError {
    fn from(e: SettingsWriteError) -> Self {
        match e {
            SettingsWriteError::Corrupt(e) => VersionedWriteError::Corrupt(e),
            SettingsWriteError::Io(e) => VersionedWriteError::Io(e),
        }
    }
}

/// Reads and writes the editable settings JSON file. Writes do a deep merge
/// on top of any existing content so partial updates from the admin UI never
/// blow away unrelated keys (e.g. saving the LastFm tab won't drop Soulseek
/// settings).
///
/// Parsing accepts comments and trailing commas, because the configuration provider that reads
/// this same file does, so a hand-annotated file is valid for Octo. Comments are dropped on the
/// next save. A file that cannot be parsed at all is refused rather than overwritten.
#[derive(Debug)]
pub struct SettingsFileWriter {
    path: PathBuf,
    // One lock serializes every read-modify-write, and the fixed temp file name needs it.
    lock: Mutex<()>,
}

impl SettingsFileWriter {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn file_path(&self) -> &Path {
        &self.path
    }

    /// The file's content for display. Missing, empty or unreadable all give `{}`: display-only
    /// readers get an empty object; writers go through `read_for_write`, which refuses instead.
    pub fn load(&self) -> JsonObject {
        let _guard = self.lock.lock();
        self.read_for_write().unwrap_or_default()
    }

    /// False only when the file exists, has content, and that content is not a JSON
    /// object. Missing and empty files are fine: there is simply nothing saved yet.
    pub fn is_readable(&self) -> bool {
        let _guard = self.lock.lock();
        !matches!(self.read_for_write(), Err(SettingsWriteError::Corrupt(_)))
    }

    /// Deep-merge `patch` into the existing file and write atomically (write to .tmp, then
    /// rename). Returns the merged result so the caller can echo it back to the UI without
    /// re-reading.
    ///
    /// `replace_objects` names "Section.Key" objects that are replaced whole rather than
    /// merged. A dictionary setting needs this, or a key the user removed would survive in the
    /// file forever.
    ///
    /// A patch key matches an existing key ignoring case and keeps the existing spelling, so a
    /// save can never leave two spellings of one key for the configuration reader to reject.
    pub fn merge(
        &self,
        patch: &JsonObject,
        replace_objects: &[&str],
    ) -> Result<JsonObject, SettingsWriteError> {
        self.merge_and_remove(patch, replace_objects, &[])
    }

    /// [`SettingsFileWriter::merge`], then remove each of `remove_paths` (`Section:Key` or
    /// `Section.Key`, ignoring case; a section left empty goes too), in one read and one write
    /// under the one lock.
    pub fn merge_and_remove(
        &self,
        patch: &JsonObject,
        replace_objects: &[&str],
        remove_paths: &[String],
    ) -> Result<JsonObject, SettingsWriteError> {
        let _guard = self.lock.lock();
        let mut current = self.read_for_write()?;

        for path in replace_objects {
            let Some((section, key)) = path.split_once('.') else {
                continue;
            };
            let patch_has_object = get_ignore_case(patch, section)
                .and_then(Node::as_object)
                .and_then(|s| get_ignore_case(s, key))
                .is_some_and(Node::is_object);
            if !patch_has_object {
                continue;
            }
            if let Some(Node::Object(current_section)) = get_ignore_case_mut(&mut current, section)
                && let Some(existing) = find_key(current_section, key)
            {
                current_section.shift_remove(&existing);
            }
        }

        deep_merge(&mut current, patch);
        for path in remove_paths {
            remove_path(&mut current, path);
        }
        canonical_sections(&mut current);
        self.write(&current)?;
        Ok(current)
    }

    /// Read the file, let `change` edit it, and write it back, all under the one lock. For a
    /// change a patch cannot say, such as removing one entry from a dictionary, without a form
    /// save landing between the read and the write. Nothing is written when `change` returns
    /// false, so a change with nothing to do does not make every settings reader reload.
    pub fn update(&self, change: impl FnOnce(&mut JsonObject) -> bool) -> Result<bool, SettingsWriteError> {
        let _guard = self.lock.lock();
        let mut current = self.read_for_write()?;
        if !change(&mut current) {
            return Ok(false);
        }
        self.write(&current)?;
        Ok(true)
    }

    /// Replace the whole file with `content`, under the one lock and with the atomic write
    /// `merge` uses.
    pub fn replace(&self, content: &JsonObject) -> std::io::Result<()> {
        let _guard = self.lock.lock();
        let mut content = content.clone();
        canonical_sections(&mut content);
        self.write(&content)
    }

    /// The file's bytes and their version, read under the one lock. No file reads as
    /// `bytes: None` with [`MISSING_VERSION`].
    pub fn read_versioned(&self) -> std::io::Result<VersionedFile> {
        let _guard = self.lock.lock();
        self.read_bytes()
    }

    /// Replace the whole file with `content` when its version is still `expected` (None: any
    /// version), checked and written under the one lock. The file is not parsed first, so a
    /// file that does not read can be replaced too. Returns the new version.
    pub fn replace_if(
        &self,
        expected: Option<&str>,
        content: &JsonObject,
    ) -> Result<String, VersionedWriteError> {
        match self.replace_if_with(expected, |_| {
            Ok::<JsonObject, std::convert::Infallible>(content.clone())
        }) {
            Ok((version, _)) => Ok(version),
            Err(ReplaceWithError::Write(e)) => Err(e),
            Err(ReplaceWithError::Build(never)) => match never {},
        }
    }

    /// Reads the file, checks `expected` (None: any version), lets `build` produce the new object
    /// from the locked [`VersionedFile`] snapshot, canonicalizes sections, and writes atomically,
    /// all under the single writer lock. Returns `(new_version, written_text)`.
    pub fn replace_if_with<E>(
        &self,
        expected: Option<&str>,
        build: impl FnOnce(&VersionedFile) -> Result<JsonObject, E>,
    ) -> Result<(String, String), ReplaceWithError<E>> {
        let _guard = self.lock.lock();
        let file = self
            .read_bytes()
            .map_err(|e| ReplaceWithError::Write(VersionedWriteError::Io(e)))?;
        check_version(&file, expected).map_err(ReplaceWithError::Write)?;
        let mut content = build(&file).map_err(ReplaceWithError::Build)?;
        canonical_sections(&mut content);
        let text = to_indented_json(&content);
        self.write_text(&text)
            .map_err(|e| ReplaceWithError::Write(VersionedWriteError::Io(e)))?;
        Ok((version_of(Some(text.as_bytes())), text))
    }

    /// Remove the `Section:Key` paths `pick` names, chosen from the file as it is now, when its
    /// version is still `expected` (None: any version), all under the one lock. A section left
    /// empty goes too. Nothing is written when nothing is removed. Returns the paths removed and
    /// the file's version after.
    pub fn remove_if(
        &self,
        expected: Option<&str>,
        pick: impl FnOnce(&JsonObject) -> Vec<String>,
    ) -> Result<(Vec<String>, String), VersionedWriteError> {
        let _guard = self.lock.lock();
        let file = self.read_bytes()?;
        check_version(&file, expected)?;
        let mut current = self.parse_file(file.bytes.as_deref())?;
        let removed: Vec<String> = pick(&current)
            .into_iter()
            .filter(|path| remove_path(&mut current, path))
            .collect();
        if removed.is_empty() {
            return Ok((removed, file.version));
        }
        canonical_sections(&mut current);
        let text = to_indented_json(&current);
        self.write_text(&text)?;
        Ok((removed, version_of(Some(text.as_bytes()))))
    }

    fn read_for_write(&self) -> Result<JsonObject, SettingsWriteError> {
        let file = self.read_bytes()?;
        self.parse_file(file.bytes.as_deref())
    }

    /// The file's bytes and version. Callers hold the lock.
    fn read_bytes(&self) -> std::io::Result<VersionedFile> {
        match std::fs::read(&self.path) {
            Ok(bytes) => Ok(VersionedFile {
                version: version_of(Some(bytes.as_slice())),
                bytes: Some(bytes),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(VersionedFile {
                bytes: None,
                version: MISSING_VERSION.to_string(),
            }),
            Err(e) => Err(e),
        }
    }

    /// The file's object: no file, or an empty one, is `{}`; text that is not a JSON object is
    /// refused.
    fn parse_file(&self, bytes: Option<&[u8]>) -> Result<JsonObject, SettingsWriteError> {
        let Some(bytes) = bytes else {
            return Ok(JsonObject::new());
        };
        // A BOM is dropped and invalid UTF-8 becomes U+FFFD.
        let text = String::from_utf8_lossy(bytes);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if text.trim().is_empty() {
            return Ok(JsonObject::new());
        }
        match Node::parse(text) {
            Ok(Node::Object(map)) => Ok(map),
            // Not JSON, or JSON that is not an object: refused alike.
            _ => Err(SettingsFileCorruptError {
                path: self.path.clone(),
                message: "settings.json is not valid JSON, so Octo will not write over it.".to_string(),
            }
            .into()),
        }
    }

    fn write(&self, content: &JsonObject) -> std::io::Result<()> {
        self.write_text(&to_indented_json(content))
    }

    fn write_text(&self, text: &str) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        // UTF-8 without a BOM and without a trailing newline. rename(2) is atomic on one
        // filesystem; there is no fsync.
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.path)
    }
}

/// The object as indented JSON, as settings.json is written.
pub fn to_indented_json(content: &JsonObject) -> String {
    // Node::Object owns its map; the clone is cheap next to the disk write.
    Node::Object(content.clone()).to_json_string(true)
}

/// The settings sections Octo reads, spelled as its classes are: every bound section, and the
/// two read raw (`Library:DownloadPath`, `YouTube:ShimUrl`).
fn known_sections() -> impl Iterator<Item = &'static str> {
    super::AppSettings::SECTIONS
        .into_iter()
        .chain(["Library", "YouTube"])
}

/// Every top-level key that names a known section in another case is written with the section's
/// own spelling, and two spellings of one section become one (the later one's keys winning, in
/// the place of the first). Left as `"lidarr"` beside `"Lidarr"`, the configuration reader
/// would refuse the file on reload as a duplicate key.
pub fn canonical_sections(doc: &mut JsonObject) {
    for canonical in known_sections() {
        let spellings: Vec<String> = doc
            .keys()
            .filter(|key| eq_ignore_case(key, canonical))
            .cloned()
            .collect();
        if spellings.is_empty() || (spellings.len() == 1 && spellings[0] == canonical) {
            continue;
        }
        let Some(first) = doc.get_index_of(&spellings[0]) else {
            continue;
        };
        let mut merged: Option<Node> = None;
        for spelling in &spellings {
            let Some(value) = doc.shift_remove(spelling) else {
                continue;
            };
            merged = Some(match (merged, value) {
                (Some(Node::Object(mut into)), Node::Object(from)) => {
                    deep_merge(&mut into, &from);
                    Node::Object(into)
                }
                (_, value) => value,
            });
        }
        if let Some(value) = merged {
            let at = first.min(doc.len());
            doc.shift_insert(at, canonical.to_string(), value);
        }
    }
}

fn find_key(map: &JsonObject, key: &str) -> Option<String> {
    if map.contains_key(key) {
        return Some(key.to_string());
    }
    map.keys().find(|k| eq_ignore_case(k, key)).cloned()
}

fn get_ignore_case<'a>(map: &'a JsonObject, key: &str) -> Option<&'a Node> {
    find_key(map, key).and_then(|k| map.get(&k))
}

fn get_ignore_case_mut<'a>(map: &'a mut JsonObject, key: &str) -> Option<&'a mut Node> {
    let k = find_key(map, key)?;
    map.get_mut(&k)
}

fn deep_merge(target: &mut JsonObject, patch: &JsonObject) {
    for (key, value) in patch {
        let existing = find_key(target, key);
        match (value, existing.as_deref().and_then(|k| target.get_mut(k))) {
            (Node::Object(patch_child), Some(Node::Object(target_child))) => {
                deep_merge(target_child, patch_child);
            }
            (_, Some(slot)) => {
                // Replace primitives, arrays, or null values wholesale, in place.
                *slot = value.clone();
            }
            (_, None) => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Refuses with the file's own version when it is not `expected`; None accepts any version.
fn check_version(file: &VersionedFile, expected: Option<&str>) -> Result<(), VersionedWriteError> {
    match expected {
        Some(expected) if expected != file.version => Err(VersionedWriteError::Changed {
            version: file.version.clone(),
        }),
        _ => Ok(()),
    }
}

/// Removes one two-level path (`Section:Key` or `Section.Key`, ignoring case). A section the
/// removal leaves empty is removed too. False when the file does not hold the path.
fn remove_path(doc: &mut JsonObject, path: &str) -> bool {
    let Some((section, key)) = path.split_once([':', '.']) else {
        return false;
    };
    let Some(section_key) = find_key(doc, section) else {
        return false;
    };
    let Some(Node::Object(values)) = doc.get_mut(&section_key) else {
        return false;
    };
    let Some(existing) = find_key(values, key) else {
        return false;
    };
    values.shift_remove(&existing);
    if values.is_empty() {
        doc.shift_remove(&section_key);
    }
    true
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
