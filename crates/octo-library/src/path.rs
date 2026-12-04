//! Paths inside a library: the bytes the filesystem gave, with `/` between names, relative to the
//! library's root and with no leading slash, as Navidrome keeps them.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A path relative to a library's root, or one name in it. Names that are not UTF-8 keep their bytes.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct LibPath(Vec<u8>);

impl LibPath {
    /// The library's root itself.
    pub fn root() -> LibPath {
        LibPath(Vec::new())
    }

    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> LibPath {
        LibPath(bytes.into())
    }

    pub fn from_text(text: &str) -> LibPath {
        LibPath(text.as_bytes().to_vec())
    }

    /// A name or relative path as the operating system gave it. Elsewhere than Unix the name is read as
    /// text and its backslashes become slashes.
    pub fn from_os(name: &OsStr) -> LibPath {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            LibPath(name.as_bytes().to_vec())
        }
        #[cfg(not(unix))]
        {
            LibPath(name.to_string_lossy().replace('\\', "/").into_bytes())
        }
    }

    pub fn to_os_string(&self) -> OsString {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(self.0.clone())
        }
        #[cfg(not(unix))]
        {
            OsString::from(String::from_utf8_lossy(&self.0).into_owned())
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    /// The path as text, when it is UTF-8.
    pub fn as_text(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    /// The path for people to read: bytes that are not UTF-8 show as replacement characters.
    pub fn display(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.0)
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    pub fn join(&self, name: &LibPath) -> LibPath {
        if self.is_root() {
            return name.clone();
        }
        if name.is_root() {
            return self.clone();
        }
        let mut bytes = self.0.clone();
        bytes.push(b'/');
        bytes.extend_from_slice(&name.0);
        LibPath(bytes)
    }

    /// The folder holding this path; the root has none.
    pub fn parent(&self) -> Option<LibPath> {
        if self.is_root() {
            return None;
        }
        Some(match self.0.iter().rposition(|b| *b == b'/') {
            Some(at) => LibPath(self.0[..at].to_vec()),
            None => LibPath::root(),
        })
    }

    /// The last name of the path.
    pub fn file_name(&self) -> &[u8] {
        match self.0.iter().rposition(|b| *b == b'/') {
            Some(at) => &self.0[at + 1..],
            None => &self.0,
        }
    }

    pub fn components(&self) -> impl Iterator<Item = &[u8]> {
        self.0.split(|b| *b == b'/').filter(|name| !name.is_empty())
    }

    /// Whether this path is `ancestor` or lies under it.
    pub fn starts_with(&self, ancestor: &LibPath) -> bool {
        ancestor.is_root()
            || self.0 == ancestor.0
            || (self.0.len() > ancestor.0.len()
                && self.0.starts_with(&ancestor.0)
                && self.0[ancestor.0.len()] == b'/')
    }

    /// This path relative to `ancestor`, when it lies under it.
    pub fn strip_prefix(&self, ancestor: &LibPath) -> Option<LibPath> {
        if ancestor.is_root() {
            return Some(self.clone());
        }
        if self.0 == ancestor.0 {
            return Some(LibPath::root());
        }
        if self.starts_with(ancestor) {
            return Some(LibPath(self.0[ancestor.0.len() + 1..].to_vec()));
        }
        None
    }

    /// Go's `path.Base`: the last name, `.` for an empty path, `/` for a path of only slashes.
    fn go_base(&self) -> &[u8] {
        if self.0.is_empty() {
            return b".";
        }
        let mut end = self.0.len();
        while end > 0 && self.0[end - 1] == b'/' {
            end -= 1;
        }
        if end == 0 {
            return b"/";
        }
        let trimmed = &self.0[..end];
        match trimmed.iter().rposition(|b| *b == b'/') {
            Some(at) => &trimmed[at + 1..],
            None => trimmed,
        }
    }

    /// Go's `path.Ext` of the last name: from its last dot, dot included; empty when it has none.
    pub fn go_ext(&self) -> &[u8] {
        ext_of(self.go_base())
    }

    /// Navidrome's `utils.BaseName`: the last name without its extension.
    pub fn go_base_name(&self) -> &[u8] {
        let base = self.go_base();
        &base[..base.len() - ext_of(base).len()]
    }
}

fn ext_of(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|b| *b == b'.') {
        Some(at) => &name[at..],
        None => &[],
    }
}

impl fmt::Debug for LibPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.display())
    }
}

/// A stored path that is not UTF-8: its bytes in base64.
#[derive(Serialize, Deserialize)]
struct RawPath {
    bytes: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredPath {
    Text(String),
    Raw(RawPath),
}

/// A UTF-8 path is stored as a string, any other as `{"bytes": "<base64>"}`.
impl Serialize for LibPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.as_text() {
            Some(text) => serializer.serialize_str(text),
            None => RawPath {
                bytes: STANDARD.encode(&self.0),
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for LibPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match StoredPath::deserialize(deserializer)? {
            StoredPath::Text(text) => Ok(LibPath::from_text(&text)),
            StoredPath::Raw(raw) => STANDARD
                .decode(raw.bytes)
                .map(LibPath)
                .map_err(serde::de::Error::custom),
        }
    }
}

#[cfg(test)]
#[path = "path_tests.rs"]
mod tests;
