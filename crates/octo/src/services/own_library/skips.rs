//! Which names a pass indexes: Navidrome's eight ignored folders and its dot entries,
//! its `.ndignore` and `.nomedia` files (go-gitignore's pattern rules, ported), its audio, image
//! and playlist extensions per version, and Octo's own folders. The watcher's filter is
//! Navidrome's `isIgnoredPath` with Octo's folders added.

use std::sync::{Arc, LazyLock};

use octo_library::LibPath;
use octo_library::rules::{NavidromeSettings, NavidromeVersion, RULE_TABLES, table_for};
use regex::Regex;

use super::seam::{RootSeam, is_not_found};
use super::seam_types::{SeamError, SlotClass};

/// Navidrome's `ignoredDirs` (`scanner/walk_dir_tree.go`), matched ignoring case.
pub const IGNORED_DIRS: [&str; 8] = [
    "$RECYCLE.BIN",
    "#snapshot",
    "@Recycle",
    "@eaDir",
    "@Recently-Snapshot",
    ".git",
    ".streams",
    "lost+found",
];

/// Octo's folders that are never library content, at any depth: the family pool and the
/// download staging folder.
pub const OCTO_FOLDERS: [&str; 2] = [
    octo_core::settings::family::FAMILY_FOLDER,
    crate::services::soulseek::soulseek_download_service::INCOMING_FOLDER_NAME,
];

pub const NDIGNORE: &str = ".ndignore";
pub const NOMEDIA: &str = ".nomedia";
/// The most of an `.ndignore` read.
pub const NDIGNORE_CAP: usize = 64 * 1024;

/// What `IsAudioFile` answers inside the Navidrome 0.64.2 image: its `mime_types.yaml` audio
/// types (the image has no system mime database).
pub const AUDIO_0_64_2: &[&str] = octo_core::common::layout::AUDIO_EXTENSION_NAMES.split_at(21).0;

/// 0.65.0 adds `webm`.
pub const AUDIO_0_65_0: &[&str] = &octo_core::common::layout::AUDIO_EXTENSION_NAMES;

/// `IsImageFile`: `mime_types.yaml` images plus Go's built-in `avif` and `svg`.
pub const IMAGES: &[&str] = &[
    "gif", "jpg", "jpeg", "webp", "png", "bmp", "jxl", "heic", "heif", "avif", "svg",
];

pub const PLAYLISTS: &[&str] = &["m3u", "m3u8", "nsp"];

/// Sidecar lyric files beside a song, read before its tags.
pub const LYRICS: &[&str] = &["lrc", "txt"];

/// The audio table of a Navidrome version: the table of the rule set that version uses (below
/// the floor, the oldest).
pub fn audio_table(version: Option<NavidromeVersion>) -> &'static [&'static str] {
    let table_version = table_for(version)
        .table()
        .map_or(RULE_TABLES[0].version, |table| table.version);
    if table_version >= NavidromeVersion::new(0, 65, 0) {
        AUDIO_0_65_0
    } else {
        AUDIO_0_64_2
    }
}

fn eq_fold(a: &[u8], b: &str) -> bool {
    match std::str::from_utf8(a) {
        Ok(text) if b.is_ascii() => text.eq_ignore_ascii_case(b),
        Ok(text) => text.to_lowercase() == b.to_lowercase(),
        Err(_) => false,
    }
}

/// Navidrome's `isDotEntry`: exactly one leading dot (`..foo` and `...And Justice` are not).
pub fn is_dot_entry(name: &[u8]) -> bool {
    name != b"." && name.starts_with(b".") && !name.starts_with(b"..")
}

fn has_ext(name: &LibPath, table: &[&str]) -> bool {
    let ext = name.go_ext();
    let Some(ext) = ext.strip_prefix(b".") else {
        return false;
    };
    table
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known.as_bytes()))
}

/// The skip rules of one root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkipRules {
    pub ignore_dot_folders: bool,
    pub follow_symlinks: bool,
    pub respect_no_media: bool,
    pub audio: &'static [&'static str],
    /// The trash folder relative to the root, when it lies inside the root.
    pub trash: Option<LibPath>,
    /// Whether listings add watches (Octo mode with `Watch` on).
    pub watch: bool,
}

impl SkipRules {
    pub fn new(
        settings: &NavidromeSettings,
        version: Option<NavidromeVersion>,
        trash: Option<LibPath>,
        watch: bool,
    ) -> SkipRules {
        SkipRules {
            ignore_dot_folders: settings.ignore_dot_folders,
            follow_symlinks: settings.follow_symlinks,
            respect_no_media: settings.respect_no_media,
            audio: audio_table(version),
            trash,
            watch,
        }
    }

    pub fn is_audio(&self, name: &LibPath) -> bool {
        has_ext(name, self.audio)
    }

    pub fn is_image(&self, name: &LibPath) -> bool {
        has_ext(name, IMAGES)
    }

    pub fn is_playlist(&self, name: &LibPath) -> bool {
        has_ext(name, PLAYLISTS)
    }

    pub fn is_lyrics(&self, name: &LibPath) -> bool {
        has_ext(name, LYRICS)
    }

    fn is_octo_folder(&self, rel: &LibPath, name: &[u8]) -> bool {
        OCTO_FOLDERS.iter().any(|folder| folder.as_bytes() == name)
            || self.trash.as_ref().is_some_and(|trash| rel == trash)
    }

    /// Navidrome's `isIgnoredEntry` plus Octo's folders, for one entry of a listing.
    pub fn skip_entry(&self, rel: &LibPath, is_dir: bool) -> bool {
        let name = rel.file_name();
        if IGNORED_DIRS.iter().any(|dir| eq_fold(name, dir)) {
            return true;
        }
        if is_dir && self.is_octo_folder(rel, name) {
            return true;
        }
        if is_dot_entry(name) {
            return !is_dir || self.ignore_dot_folders;
        }
        false
    }

    /// Whether any folder on the way to `rel` (not `rel` itself) is skipped.
    pub fn under_skipped_folder(&self, rel: &LibPath) -> bool {
        let mut at = rel.parent();
        while let Some(dir) = at {
            if dir.is_root() {
                break;
            }
            if self.skip_entry(&dir, true) {
                return true;
            }
            at = dir.parent();
        }
        false
    }

    /// Navidrome's `isIgnoredPath` (the watcher's filter) plus Octo's folders: anything under an
    /// ignored or Octo folder is dropped; audio, playlist and image names pass unless they are
    /// dot entries; `.DS_Store` is dropped; any other name is taken as a folder.
    pub fn watcher_ignores(&self, rel: &LibPath) -> bool {
        let mut at = rel.parent();
        while let Some(dir) = at {
            if dir.is_root() {
                break;
            }
            let name = dir.file_name();
            if IGNORED_DIRS.iter().any(|ignored| eq_fold(name, ignored)) || self.is_octo_folder(&dir, name) {
                return true;
            }
            at = dir.parent();
        }
        let name = rel.file_name();
        if self.is_audio(rel) || self.is_playlist(rel) || self.is_image(rel) {
            return is_dot_entry(name);
        }
        if name == b".DS_Store" {
            return true;
        }
        self.skip_entry(rel, true)
    }
}

/// One go-gitignore pattern.
#[derive(Clone, Debug)]
pub struct IgnorePattern {
    pub regex: Regex,
    pub negate: bool,
}

/// go-gitignore `getPatternFromLine` (v0.0.0-20210923224102-525f6e181f06), line for line.
pub fn pattern_from_line(line: &str) -> Option<IgnorePattern> {
    let line = line.trim_end_matches('\r');
    if line.starts_with('#') {
        return None;
    }
    let mut line = line.trim_matches(' ').to_owned();
    if line.is_empty() {
        return None;
    }
    let mut negate = false;
    if line.starts_with('!') {
        negate = true;
        line.remove(0);
    }
    if line.starts_with("\\#") || line.starts_with("\\!") {
        line.remove(0);
    }
    static LEADING_DIR_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"([^/+])/.*\*\.").expect("constant"));
    if LEADING_DIR_RE.is_match(&line) && !line.starts_with('/') {
        line.insert(0, '/');
    }
    line = line.replace('.', r"\.");
    const MAGIC_STAR: &str = "#$~";
    if line.starts_with("/**/") {
        line.remove(0);
    }
    line = line.replace("/**/", "(/|/.+/)");
    line = line.replace("**/", &format!("(|.{MAGIC_STAR}/)"));
    line = line.replace("/**", &format!("(|/.{MAGIC_STAR})"));
    line = line.replace(r"\*", &format!(r"\{MAGIC_STAR}"));
    line = line.replace('*', "([^/]*)");
    line = line.replace('?', r"\?");
    line = line.replace(MAGIC_STAR, "*");
    let mut expr = if line.ends_with('/') {
        format!("{line}(|.*)$")
    } else {
        format!("{line}(|/.*)$")
    };
    expr = match expr.strip_prefix('/') {
        Some(rest) => format!("^(|/){rest}"),
        None => format!("^(|.*/){expr}"),
    };
    Regex::new(&expr)
        .ok()
        .map(|regex| IgnorePattern { regex, negate })
}

/// The lines of an `.ndignore`: trimmed, comments and blanks skipped; an empty file ignores
/// everything below its folder.
pub fn ndignore_lines(text: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(text);
    let lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    if lines.is_empty() {
        vec!["**/*".to_owned()]
    } else {
        lines
    }
}

/// The patterns in force for one folder: its ancestors' and its own (Navidrome's
/// `IgnoreChecker` stack). Matched against paths relative to the root; the root itself is
/// never ignored.
#[derive(Clone, Debug, Default)]
pub struct IgnoreStack {
    parent: Option<Arc<IgnoreStack>>,
    patterns: Vec<IgnorePattern>,
}

impl IgnoreStack {
    pub fn root() -> Arc<IgnoreStack> {
        Arc::new(IgnoreStack::default())
    }

    /// The stack with a folder's lines pushed; unchanged when there are none.
    pub fn push(self: &Arc<IgnoreStack>, lines: &[String]) -> Arc<IgnoreStack> {
        let patterns: Vec<IgnorePattern> = lines.iter().filter_map(|l| pattern_from_line(l)).collect();
        if lines.is_empty() {
            return Arc::clone(self);
        }
        Arc::new(IgnoreStack {
            parent: Some(Arc::clone(self)),
            patterns,
        })
    }

    fn all(&self) -> Vec<&IgnorePattern> {
        let mut chain = Vec::new();
        let mut at = Some(self);
        while let Some(stack) = at {
            chain.push(stack);
            at = stack.parent.as_deref();
        }
        chain
            .into_iter()
            .rev()
            .flat_map(|stack| stack.patterns.iter())
            .collect()
    }

    /// go-gitignore's `MatchesPath`: the last matching pattern decides.
    pub fn should_ignore(&self, rel: &LibPath) -> bool {
        if rel.is_root() || (self.parent.is_none() && self.patterns.is_empty()) {
            return false;
        }
        let text = rel.display();
        let mut ignored = false;
        for pattern in self.all() {
            if pattern.regex.is_match(&text) {
                if !pattern.negate {
                    ignored = true;
                } else if ignored {
                    ignored = false;
                }
            }
        }
        ignored
    }
}

/// The lines a folder's `.ndignore` and `.nomedia` add, read through the seam; `.nomedia` only
/// with `RespectNoMedia`.
pub async fn folder_lines(
    seam: &RootSeam,
    rules: &SkipRules,
    class: SlotClass,
    dir: &LibPath,
    has_ndignore: Option<bool>,
    has_nomedia: Option<bool>,
) -> Result<Vec<String>, SeamError> {
    let mut lines = Vec::new();
    let ndignore = dir.join(&LibPath::from_text(NDIGNORE));
    let present = match has_ndignore {
        Some(known) => known,
        None => exists(seam, class, &ndignore).await?,
    };
    if present {
        match seam.read_small(class, &ndignore, NDIGNORE_CAP).await {
            Ok(text) => lines.extend(ndignore_lines(&text)),
            Err(error) if is_not_found(&error) => {}
            Err(SeamError::Io(error)) => {
                tracing::warn!("own library: {} not read: {error}", ndignore.display());
            }
            Err(error) => return Err(error),
        }
    }
    if rules.respect_no_media {
        let nomedia = dir.join(&LibPath::from_text(NOMEDIA));
        let present = match has_nomedia {
            Some(known) => known,
            None => exists(seam, class, &nomedia).await?,
        };
        if present {
            lines.push("**/*".to_owned());
        }
    }
    Ok(lines)
}

async fn exists(seam: &RootSeam, class: SlotClass, path: &LibPath) -> Result<bool, SeamError> {
    match seam.stat(class, path).await {
        Ok(_) => Ok(true),
        Err(error) if is_not_found(&error) => Ok(false),
        Err(SeamError::Io(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Navidrome's `PushParents`: the stack for a folder from its ancestors' files, or `None` when
/// the folder or an ancestor is skipped or ignored.
pub async fn stack_for(
    seam: &RootSeam,
    rules: &SkipRules,
    class: SlotClass,
    dir: &LibPath,
) -> Result<Option<Arc<IgnoreStack>>, SeamError> {
    if !dir.is_root() && (rules.skip_entry(dir, true) || rules.under_skipped_folder(dir)) {
        return Ok(None);
    }
    let mut chain = Vec::new();
    let mut at = dir.parent();
    while let Some(parent) = at {
        chain.push(parent.clone());
        if parent.is_root() {
            break;
        }
        at = parent.parent();
    }
    chain.reverse();
    let mut stack = IgnoreStack::root();
    for folder in &chain {
        let lines = folder_lines(seam, rules, class, folder, None, None).await?;
        stack = stack.push(&lines);
    }
    let mut check = Some(dir.clone());
    while let Some(path) = check {
        if path.is_root() {
            break;
        }
        if stack.should_ignore(&path) {
            return Ok(None);
        }
        check = path.parent();
    }
    Ok(Some(stack))
}

/// Whether a pass would index the file at `path`: not under a skipped or ignored folder, not a
/// skipped name, an audio extension of the version, not matched by an `.ndignore` or `.nomedia`
/// of its folders (read through the seam on `class` slots).
pub async fn is_indexed(
    seam: &RootSeam,
    rules: &SkipRules,
    class: SlotClass,
    path: &LibPath,
) -> Result<bool, SeamError> {
    if path.is_root() || rules.skip_entry(path, false) || !rules.is_audio(path) {
        return Ok(false);
    }
    let parent = path.parent().unwrap_or_else(LibPath::root);
    let Some(stack) = stack_for(seam, rules, class, &parent).await? else {
        return Ok(false);
    };
    let own = folder_lines(seam, rules, class, &parent, None, None).await?;
    Ok(!stack.push(&own).should_ignore(path))
}

#[cfg(test)]
#[path = "skips_tests.rs"]
mod tests;
