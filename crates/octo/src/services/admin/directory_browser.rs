//! The folder picker behind the dashboard's download folder setting.

use std::path::Path;
use std::sync::Arc;

use octo_core::common::dotnet::compare_ordinal_ignore_case;
use octo_core::common::layout::is_audio_extension;
use serde::Serialize;
use tracing::debug;

use crate::services::gate::gated_fs::{self, EntryKind, GatedFsError, PassSet, RootMatch};
use crate::services::gate::{Exit, GateCancel, LoopOutcome, PlacementGate, Target, TargetSet, Unlocked};

/// One directory offered to the picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowseEntry {
    pub name: String,
    pub path: String,
    pub writable: bool,
}

/// A directory listing: where we are, where up is, and what is here.
/// `audio_files` counts audio files directly in this folder. It exists because listing
/// directories alone makes a flat library: thousands of loose tracks and a handful of album
/// folders: look almost empty, giving no way to tell the right folder from a stray one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowseResult {
    pub path: String,
    pub parent: Option<String>,
    pub separator: String,
    pub writable: bool,
    pub exists: bool,
    pub entries: Vec<BrowseEntry>,
    pub truncated: bool,
    pub audio_files: i32,
}

/// Lists directories so the admin UI can pick a download folder instead of the user
/// typing one from memory and discovering later that downloads landed somewhere
/// Navidrome never scans.
///
/// This browses Octo's OWN view of the filesystem, which under Docker is the
/// container's mount namespace, not the host's drives. That is the useful view: what
/// matters is where Octo can write, not where the host thinks the files are.
///
/// Directories only, never file names. Choosing a library folder does not need them,
/// and leaving them out keeps the amount this endpoint can disclose to the minimum
/// the feature actually requires.
///
/// Unix paths only: Octo never runs on Windows.
#[derive(Debug, Default)]
pub struct DirectoryBrowser;

/// Extensions counted as music: see [`octo_core::common::layout::AUDIO_EXTENSIONS`].
const SEPARATOR: &str = "/";

impl DirectoryBrowser {
    /// A pathological directory must not hang the UI or the response.
    pub const MAX_ENTRIES: usize = 1000;

    pub fn new() -> Self {
        DirectoryBrowser
    }

    pub fn browse(&self, path: Option<&str>) -> BrowseResult {
        // No path means "start somewhere sensible": the root.
        let Some(path) = path.filter(|p| !p.trim().is_empty()) else {
            return self.listing("/");
        };

        // Canonicalise before anything else so what we list is exactly what we
        // report back, and a caller cannot describe one directory and be shown
        // another via `..` segments.
        match get_full_path(path.trim()) {
            Some(full) => self.listing(&full),
            None => {
                debug!("browse: rejected path {path}: Null character in path.");
                BrowseResult {
                    path: path.to_string(),
                    parent: None,
                    separator: SEPARATOR.to_string(),
                    writable: false,
                    exists: false,
                    entries: Vec::new(),
                    truncated: false,
                    audio_files: 0,
                }
            }
        }
    }

    fn listing(&self, full: &str) -> BrowseResult {
        let result = |writable, exists, entries, truncated, audio_files| BrowseResult {
            path: full.to_string(),
            parent: parent_of(full),
            separator: SEPARATOR.to_string(),
            writable,
            exists,
            entries,
            truncated,
            audio_files,
        };
        if !Path::new(full).is_dir() {
            return result(false, false, Vec::new(), false, 0);
        }

        let mut entries = Vec::new();
        let mut truncated = false;
        let mut audio_files = 0;
        // One pass over the directory yields both the subfolders and the audio
        // count. Counting is free here because the enumeration is already
        // happening; doing it per subfolder instead would cost a round trip
        // each, and on a cloud mount that is seconds per folder.
        let listed = (|| -> std::io::Result<()> {
            for item in std::fs::read_dir(full)? {
                let name = item?.file_name().to_string_lossy().into_owned();
                let item = join(full, &name);
                if Path::new(&item).is_dir() {
                    if entries.len() >= Self::MAX_ENTRIES {
                        truncated = true;
                        continue;
                    }
                    let writable = is_writable(&item);
                    entries.push(BrowseEntry {
                        name,
                        path: item,
                        writable,
                    });
                } else if is_audio_extension(get_extension(&item)) {
                    audio_files += 1;
                }
            }
            Ok(())
        })();
        if let Err(e) = listed {
            debug!("browse: cannot enumerate {full}: {e}");
            return result(false, true, Vec::new(), false, 0);
        }

        entries.sort_by(|a, b| compare_ordinal_ignore_case(&a.name, &b.name));
        result(is_writable(full), true, entries, truncated, audio_files)
    }

    /// Lists `path` and probes writability through `gate`'s outer loop whenever `path` or any
    /// listed child lies under a gated root, so a probe never writes on a bare mount point.
    pub async fn browse_gated(
        &self,
        unlocked: &mut Unlocked,
        gate: &Arc<PlacementGate>,
        path: Option<&str>,
    ) -> BrowseResult {
        let Some(path) = path.filter(|p| !p.trim().is_empty()) else {
            return self.listing_gated(unlocked, gate, "/").await;
        };
        match get_full_path(path.trim()) {
            Some(full) => self.listing_gated(unlocked, gate, &full).await,
            None => {
                debug!("browse: rejected path {path}: Null character in path.");
                BrowseResult {
                    path: path.to_string(),
                    parent: None,
                    separator: SEPARATOR.to_string(),
                    writable: false,
                    exists: false,
                    entries: Vec::new(),
                    truncated: false,
                    audio_files: 0,
                }
            }
        }
    }

    async fn listing_gated(
        &self,
        unlocked: &mut Unlocked,
        gate: &Arc<PlacementGate>,
        full: &str,
    ) -> BrowseResult {
        let make = |writable, exists, entries, truncated, audio_files| BrowseResult {
            path: full.to_string(),
            parent: parent_of(full),
            separator: SEPARATOR.to_string(),
            writable,
            exists,
            entries,
            truncated,
            audio_files,
        };

        let root_target = gate.root_of(Path::new(full));
        if let Some(target) = root_target {
            return self.listing_under_root(unlocked, gate, full, target).await;
        }

        // `full` lies outside every gated root. List its entries off the runtime thread and probe
        // only entries outside every gated root there; any child that lands under a gated root
        // (such as `/music` when browsing `/`) is probed separately through that root's outer loop.
        let full_owned = full.to_string();
        let listed = tokio::task::spawn_blocking(move || {
            if !Path::new(&full_owned).is_dir() {
                return Ok(None);
            }
            let mut entries = Vec::new();
            let mut truncated = false;
            let mut audio_files = 0;
            for item in std::fs::read_dir(&full_owned)? {
                let name = item?.file_name().to_string_lossy().into_owned();
                let item_path = join(&full_owned, &name);
                if Path::new(&item_path).is_dir() {
                    if entries.len() >= Self::MAX_ENTRIES {
                        truncated = true;
                        continue;
                    }
                    entries.push(BrowseEntry {
                        name,
                        path: item_path,
                        writable: false,
                    });
                } else if is_audio_extension(get_extension(&item_path)) {
                    audio_files += 1;
                }
            }
            entries.sort_by(|a, b| compare_ordinal_ignore_case(&a.name, &b.name));
            Ok::<_, std::io::Error>(Some((entries, truncated, audio_files)))
        })
        .await;

        let (mut entries, truncated, audio_files) = match listed {
            Ok(Ok(Some(parts))) => parts,
            Ok(Ok(None)) => return make(false, false, Vec::new(), false, 0),
            Ok(Err(e)) => {
                debug!("browse: cannot enumerate {full}: {e}");
                return make(false, true, Vec::new(), false, 0);
            }
            Err(_) => return make(false, true, Vec::new(), false, 0),
        };

        let writable = probe_unrooted_async(full.to_string()).await;
        probe_child_entries(unlocked, gate, &mut entries).await;
        make(writable, true, entries, truncated, audio_files)
    }

    async fn listing_under_root(
        &self,
        unlocked: &mut Unlocked,
        gate: &Arc<PlacementGate>,
        full: &str,
        target: Target,
    ) -> BrowseResult {
        let make = |writable, exists, entries, truncated, audio_files| BrowseResult {
            path: full.to_string(),
            parent: parent_of(full),
            separator: SEPARATOR.to_string(),
            writable,
            exists,
            entries,
            truncated,
            audio_files,
        };

        let full_owned = full.to_string();
        let outcome = gate
            .outer_loop(
                unlocked,
                TargetSet::single(target),
                &GateCancel::none(),
                &mut (),
                move |_locks, passes, ()| {
                    let full_owned = full_owned.clone();
                    let child = passes.for_child();
                    Box::pin(async move {
                        let res = gated_fs::run_blocking(move || {
                            if !gated_fs::is_dir(&child, &full_owned)? {
                                return Ok(None);
                            }
                            let dir_entries = gated_fs::read_dir(&child, &full_owned)?;
                            let mut entries = Vec::new();
                            let mut truncated = false;
                            let mut audio_files = 0;
                            let mut deferred_targets = Vec::new();

                            for item in dir_entries {
                                let name = item.name.to_string_lossy().into_owned();
                                let item_path = join(&full_owned, &name);
                                let item_target = match child.roots().match_path(Path::new(&item_path)) {
                                    RootMatch::Under { target: t, .. } => Some(t),
                                    _ => None,
                                };
                                let is_dir = match item.kind {
                                    Some(EntryKind::Dir) => true,
                                    Some(EntryKind::File) => false,
                                    _ if item_target == Some(target) => gated_fs::is_dir(&child, &item_path)?,
                                    _ => Path::new(&item_path).is_dir(),
                                };
                                if is_dir {
                                    if entries.len() >= Self::MAX_ENTRIES {
                                        truncated = true;
                                        continue;
                                    }
                                    let writable = if item_target == Some(target) {
                                        probe_with_pass(&item_path, &child)?
                                    } else {
                                        deferred_targets.push(entries.len());
                                        false
                                    };
                                    entries.push(BrowseEntry {
                                        name,
                                        path: item_path,
                                        writable,
                                    });
                                } else if is_audio_extension(get_extension(&item_path)) {
                                    audio_files += 1;
                                }
                            }
                            let writable = probe_with_pass(&full_owned, &child)?;
                            Ok(Some((
                                writable,
                                entries,
                                truncated,
                                audio_files,
                                deferred_targets,
                            )))
                        })
                        .await;
                        match res {
                            Ok(val) => Ok(val),
                            Err(err) => Err(Exit::from(err)),
                        }
                    })
                },
            )
            .await;

        let (writable, mut entries, truncated, audio_files, deferred_indices) = match outcome {
            LoopOutcome::Done(Some(parts)) => parts,
            LoopOutcome::Done(None) => return make(false, false, Vec::new(), false, 0),
            LoopOutcome::GateClosed(_)
            | LoopOutcome::GateCancelled
            | LoopOutcome::TakenBack
            | LoopOutcome::JudgedError(_) => {
                // Target is closed or unreadable: refuse any write probe and return an empty,
                // non-writable listing rather than hanging the folder picker.
                return make(false, true, Vec::new(), false, 0);
            }
        };

        if !deferred_indices.is_empty() {
            let mut deferred: Vec<BrowseEntry> =
                deferred_indices.iter().map(|&idx| entries[idx].clone()).collect();
            probe_child_entries(unlocked, gate, &mut deferred).await;
            for (idx, probed) in deferred_indices.into_iter().zip(deferred) {
                entries[idx].writable = probed.writable;
            }
        }
        entries.sort_by(|a, b| compare_ordinal_ignore_case(&a.name, &b.name));
        make(writable, true, entries, truncated, audio_files)
    }
}

/// The full form of a Unix path: a relative path is taken from the working directory; `.`,
/// `..` (never above the root) and repeated separators are removed; a trailing separator is
/// kept. None for a path holding a NUL.
fn get_full_path(path: &str) -> Option<String> {
    if path.contains('\0') {
        return None;
    }
    let combined = if path.starts_with('/') {
        path.to_string()
    } else {
        let cwd = std::env::current_dir().ok()?.to_string_lossy().into_owned();
        join(&cwd, path)
    };
    let trailing = combined.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    let segments: Vec<&str> = combined.split('/').collect();
    let last = segments.len() - 1;
    let mut ended_on_dot = false;
    for (i, segment) in segments.iter().enumerate() {
        match *segment {
            "" => {}
            "." => ended_on_dot = i == last,
            ".." => {
                parts.pop();
                ended_on_dot = i == last;
            }
            s => parts.push(s),
        }
    }
    let mut full = format!("/{}", parts.join("/"));
    if trailing && !ended_on_dot && full != "/" {
        full.push('/');
    }
    Some(full)
}

/// The parent of a full path: the path without its last segment (a trailing separator counts as
/// an empty last segment), None at the root.
fn parent_of(full: &str) -> Option<String> {
    if full == "/" {
        return None;
    }
    let cut = full.rfind('/')?;
    let parent = full[..cut].trim_end_matches('/');
    Some(if parent.is_empty() {
        "/".to_string()
    } else {
        parent.to_string()
    })
}

/// The two parts joined with one separator between them.
fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// The file's extension: from the last dot of the file name, "" when there is none or it ends the
/// name. A name that is all extension (".flac") is all extension.
fn get_extension(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rfind('.') {
        Some(i) if i + 1 < name.len() => &name[i..],
        _ => "",
    }
}

fn probe_unrooted(dir: &str) -> bool {
    let probe = Path::new(dir).join(format!(".octo-write-probe-{}", uuid::Uuid::new_v4().simple()));
    let _guard = gated_fs::UNROOTED.allow(&probe);
    if gated_fs::unrooted_write(&probe, b"").is_ok() {
        let _ = gated_fs::unrooted_remove_file(&probe);
        true
    } else {
        false
    }
}

async fn probe_unrooted_async(dir: String) -> bool {
    tokio::task::spawn_blocking(move || probe_unrooted(&dir))
        .await
        .unwrap_or(false)
}

fn probe_with_pass(dir: &str, passes: &PassSet) -> Result<bool, GatedFsError> {
    let probe = Path::new(dir).join(format!(".octo-write-probe-{}", uuid::Uuid::new_v4().simple()));
    match gated_fs::create_new(passes, &probe) {
        Ok((file, made)) => {
            drop(file);
            let _ = gated_fs::undo_create(&made);
            Ok(true)
        }
        Err(GatedFsError::Stale(target)) => Err(GatedFsError::Stale(target)),
        Err(GatedFsError::NeedsGate(target)) => Err(GatedFsError::NeedsGate(target)),
        Err(GatedFsError::RootFile(err)) if err.is_lost_disk() => Err(GatedFsError::RootFile(err)),
        Err(_) => Ok(false),
    }
}

async fn probe_child_entries(
    unlocked: &mut Unlocked,
    gate: &Arc<PlacementGate>,
    entries: &mut [BrowseEntry],
) {
    let mut unrooted_indices = Vec::new();
    let mut by_target: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
    for (idx, entry) in entries.iter().enumerate() {
        match gate.root_of(Path::new(&entry.path)) {
            Some(Target::MusicRoot) => by_target[0].push(idx),
            Some(Target::Pool) => by_target[1].push(idx),
            None => unrooted_indices.push(idx),
        }
    }

    if !unrooted_indices.is_empty() {
        let paths: Vec<String> = unrooted_indices
            .iter()
            .map(|&idx| entries[idx].path.clone())
            .collect();
        let results = tokio::task::spawn_blocking(move || {
            paths
                .into_iter()
                .map(|p| probe_unrooted(&p))
                .collect::<Vec<bool>>()
        })
        .await
        .unwrap_or_default();
        for (idx, ok) in unrooted_indices.into_iter().zip(results) {
            entries[idx].writable = ok;
        }
    }

    for (slot, target) in [(0usize, Target::MusicRoot), (1usize, Target::Pool)] {
        let indices = &by_target[slot];
        if indices.is_empty() {
            continue;
        }
        let paths: Vec<String> = indices.iter().map(|&idx| entries[idx].path.clone()).collect();
        let outcome = gate
            .outer_loop(
                unlocked,
                TargetSet::single(target),
                &GateCancel::none(),
                &mut (),
                move |_locks, passes, ()| {
                    let paths = paths.clone();
                    let child = passes.for_child();
                    Box::pin(async move {
                        let res = gated_fs::run_blocking(move || {
                            let mut out = Vec::with_capacity(paths.len());
                            for path in &paths {
                                out.push(probe_with_pass(path, &child)?);
                            }
                            Ok(out)
                        })
                        .await;
                        match res {
                            Ok(out) => Ok(out),
                            Err(err) => Err(Exit::from(err)),
                        }
                    })
                },
            )
            .await;
        if let LoopOutcome::Done(results) = outcome {
            for (&idx, ok) in indices.iter().zip(results) {
                entries[idx].writable = ok;
            }
        }
    }
}

/// Prove write access by writing through the gate's outer loop when `dir` lies under a gated
/// root, or through the unrooted allowlist outside every gated root. Never writes on a bare
/// mount point.
pub async fn is_writable_gated(unlocked: &mut Unlocked, gate: &Arc<PlacementGate>, dir: &str) -> bool {
    let Some(target) = gate.root_of(Path::new(dir)) else {
        return probe_unrooted_async(dir.to_string()).await;
    };
    let dir_owned = dir.to_string();
    let outcome = gate
        .outer_loop(
            unlocked,
            TargetSet::single(target),
            &GateCancel::none(),
            &mut (),
            move |_locks, passes, ()| {
                let dir_owned = dir_owned.clone();
                let child = passes.for_child();
                Box::pin(async move {
                    match gated_fs::run_blocking(move || probe_with_pass(&dir_owned, &child)).await {
                        Ok(ok) => Ok(ok),
                        Err(err) => Err(Exit::from(err)),
                    }
                })
            },
        )
        .await;
    matches!(outcome, LoopOutcome::Done(true))
}

/// Synchronous write probe for paths outside every gated root. Refuses any path under the live
/// gated roots so a sync caller can never write on a bare mount point; HTTP handlers call
/// [`is_writable_gated`] instead.
pub fn is_writable(dir: &str) -> bool {
    if matches!(
        gated_fs::live_roots_snapshot().match_path(Path::new(dir)),
        RootMatch::Under { .. } | RootMatch::Escaped { .. }
    ) {
        return false;
    }
    probe_unrooted(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_temp_dir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("octo-browse-")
            .tempdir()
            .expect("a temp dir")
    }

    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn the_reported_path_is_canonical_so_it_matches_what_was_listed() {
        let root = new_temp_dir();
        let child = root.path().join("child");
        std::fs::create_dir(&child).expect("creates");

        // Round-trips through the child and back up: the answer must describe
        // the directory actually listed, not the expression used to reach it.
        let result = DirectoryBrowser::new().browse(Some(&s(&child.join(".."))));

        assert!(result.exists);
        assert_eq!(result.path, s(root.path()));
        assert!(!result.path.contains(".."));
        assert!(result.entries.iter().any(|e| e.name == "child"));
    }

    #[test]
    fn listing_returns_subdirectories_and_never_file_names() {
        let root = new_temp_dir();
        std::fs::create_dir(root.path().join("albums")).expect("creates");
        std::fs::write(root.path().join("secret-track.flac"), "x").expect("writes");

        let result = DirectoryBrowser::new().browse(Some(&s(root.path())));

        assert!(result.entries.iter().any(|e| e.name == "albums"));
        assert!(!result.entries.iter().any(|e| e.name.ends_with(".flac")));
    }

    #[test]
    fn a_flat_library_reports_its_track_count_rather_than_looking_empty() {
        // The real library is ~2,350 loose tracks under four album folders. Listing
        // directories alone made it render as an almost-empty folder, so there was
        // no way to tell the right folder from a stray one.
        let root = new_temp_dir();
        std::fs::create_dir(root.path().join("Currents")).expect("creates");
        for n in ["a.flac", "b.mp3", "c.m4a", "d.opus", "cover.jpg", "notes.txt"] {
            std::fs::write(root.path().join(n), "x").expect("writes");
        }

        let result = DirectoryBrowser::new().browse(Some(&s(root.path())));

        assert_eq!(result.audio_files, 4);
        assert_eq!(result.entries.len(), 1); // still directories only
        assert!(!result.entries.iter().any(|e| e.name.contains('.')));
    }

    #[test]
    fn a_missing_path_is_reported_rather_than_throwing() {
        let missing = std::env::temp_dir().join(format!("octo-not-here-{}", uuid::Uuid::new_v4().simple()));
        let result = DirectoryBrowser::new().browse(Some(&s(&missing)));
        assert!(!result.exists);
        assert!(result.entries.is_empty());
        assert!(!result.writable);
    }

    #[test]
    fn writability_is_proved_by_writing_not_by_existence() {
        let root = new_temp_dir();
        let result = DirectoryBrowser::new().browse(Some(&s(root.path())));
        assert!(result.exists);
        assert!(result.writable);
        // The negative case cannot be forced portably (CI often runs as root, for whom mode
        // 0500 is no obstacle), so assert the probe leaves nothing behind instead. A probe
        // that littered the music library would be worse than no probe.
        assert_eq!(std::fs::read_dir(root.path()).expect("lists").count(), 0);
    }

    #[test]
    fn an_empty_path_starts_at_the_platform_root() {
        for path in [None, Some(""), Some("  ")] {
            let result = DirectoryBrowser::new().browse(path);
            assert_eq!(result.path, "/");
            assert!(result.exists);
            assert!(result.parent.is_none());
        }
    }

    #[test]
    fn parent_is_offered_for_navigation_and_is_null_at_the_top() {
        let root = new_temp_dir();
        let child = root.path().join("nested");
        std::fs::create_dir(&child).expect("creates");
        assert_eq!(
            DirectoryBrowser::new().browse(Some(&s(&child))).parent,
            Some(s(root.path()))
        );
        assert!(DirectoryBrowser::new().browse(Some("/")).parent.is_none());
    }

    // ---- Path rules ---------------------------------------------------------------------

    #[test]
    fn full_paths_and_parents_are_normalized() {
        let cases = [
            ("/tmp/x/", "/tmp/x/", Some("/tmp/x")),
            ("/tmp//x", "/tmp/x", Some("/tmp")),
            ("/tmp/./x/../y", "/tmp/y", Some("/tmp")),
            ("/", "/", None),
            ("//", "/", None),
            ("/tmp/x/..", "/tmp", Some("/")),
            ("/tmp/x/.", "/tmp/x", Some("/tmp")),
            ("/tmp/x//", "/tmp/x/", Some("/tmp/x")),
            ("/..", "/", None),
        ];
        for (input, full, parent) in cases {
            let got = get_full_path(input).expect("a path");
            assert_eq!(got, full, "{input}");
            assert_eq!(parent_of(&got).as_deref(), parent, "{input}");
        }
        assert!(get_full_path("/tmp/a\0b").is_none());
        let relative = get_full_path("rel/a").expect("a path");
        assert!(
            relative.starts_with('/') && relative.ends_with("/rel/a"),
            "{relative}"
        );
    }

    #[test]
    fn extensions_and_joins_follow_the_path_rules() {
        assert_eq!(get_extension("/a/b.FLAC"), ".FLAC");
        assert_eq!(get_extension("/a/.flac"), ".flac");
        assert_eq!(get_extension("/a/b."), "");
        assert_eq!(get_extension("/a.b/c"), "");
        assert_eq!(join("/", "bin"), "/bin");
        assert_eq!(join("/tmp/x/", "sub"), "/tmp/x/sub");
        assert_eq!(join("/tmp/x", "sub"), "/tmp/x/sub");
    }

    #[test]
    fn a_nul_path_is_rejected_as_it_was_given() {
        let result = DirectoryBrowser::new().browse(Some(" /tmp/a\0b "));
        assert_eq!(result.path, " /tmp/a\0b ");
        assert!(!result.exists && result.parent.is_none());
    }

    #[test]
    fn entries_sort_ignoring_case_and_the_list_is_capped() {
        let root = new_temp_dir();
        for n in ["beta", "Alpha", "gamma"] {
            std::fs::create_dir(root.path().join(n)).expect("creates");
        }
        let result = DirectoryBrowser::new().browse(Some(&s(root.path())));
        let names: Vec<&str> = result.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "beta", "gamma"]);
        assert_eq!(result.entries[0].path, format!("{}/Alpha", s(root.path())));
        assert!(!result.truncated);

        let big = new_temp_dir();
        for i in 0..=DirectoryBrowser::MAX_ENTRIES {
            std::fs::create_dir(big.path().join(format!("d{i}"))).expect("creates");
        }
        std::fs::write(big.path().join("x.mp3"), "x").expect("writes");
        let result = DirectoryBrowser::new().browse(Some(&s(big.path())));
        assert!(result.truncated);
        assert_eq!(result.entries.len(), DirectoryBrowser::MAX_ENTRIES);
        assert_eq!(result.audio_files, 1, "counting goes on past the cap");
    }

    #[test]
    fn the_api_answer_is_camel_case() {
        let result = DirectoryBrowser::new().browse(Some("/definitely/not/here"));
        let json = octo_core::json::to_string(&result);
        assert_eq!(
            json,
            r#"{"path":"/definitely/not/here","parent":"/definitely/not","separator":"/","writable":false,"exists":false,"entries":[],"truncated":false,"audioFiles":0}"#
        );
    }

    #[tokio::test]
    async fn browse_gated_refuses_writes_under_a_closed_music_root() {
        use crate::services::gate::test_kit::TestGate;

        let music = new_temp_dir();
        let pool = new_temp_dir();
        let tg = TestGate::new(music.path(), pool.path());
        tg.checker
            .set_wait(Target::MusicRoot, "Music folder offline.", false);
        let mut unlocked = tg.mint_unlocked();

        let result = DirectoryBrowser::new()
            .browse_gated(&mut unlocked, &tg.gate, Some(&s(music.path())))
            .await;
        assert!(!result.writable, "closed root is never reported writable");
        assert!(result.entries.is_empty());
        assert_eq!(
            std::fs::read_dir(music.path()).expect("lists").count(),
            0,
            "zero probe files written on a closed root"
        );
        assert!(!is_writable_gated(&mut unlocked, &tg.gate, &s(music.path())).await);
        assert_eq!(std::fs::read_dir(music.path()).expect("lists").count(), 0);
    }

    #[tokio::test]
    async fn browse_gated_lists_parent_and_skips_probes_in_closed_child_root() {
        use crate::services::gate::test_kit::TestGate;

        let parent = new_temp_dir();
        let music = parent.path().join("music");
        let other = parent.path().join("other");
        let pool = new_temp_dir();
        std::fs::create_dir(&music).expect("creates music");
        std::fs::create_dir(&other).expect("creates other");

        let tg = TestGate::new(&music, pool.path());
        tg.checker
            .set_wait(Target::MusicRoot, "Music folder offline.", false);
        let mut unlocked = tg.mint_unlocked();

        let result = DirectoryBrowser::new()
            .browse_gated(&mut unlocked, &tg.gate, Some(&s(parent.path())))
            .await;
        assert!(result.exists);
        assert!(result.writable, "unrooted parent stays writable");
        let music_entry = result
            .entries
            .iter()
            .find(|e| e.name == "music")
            .expect("music child listed");
        let other_entry = result
            .entries
            .iter()
            .find(|e| e.name == "other")
            .expect("other child listed");
        assert!(!music_entry.writable, "closed music root child is not writable");
        assert!(other_entry.writable, "unrooted sibling stays writable");
        assert_eq!(
            std::fs::read_dir(&music).expect("lists").count(),
            0,
            "zero probe files written inside closed child root"
        );
    }

    #[tokio::test]
    async fn browse_gated_and_is_writable_gated_probe_open_music_root_and_clean_up() {
        use crate::services::gate::test_kit::TestGate;

        let music = new_temp_dir();
        let sub = music.path().join("Albums");
        let pool = new_temp_dir();
        std::fs::create_dir(&sub).expect("creates");
        std::fs::write(music.path().join("track.flac"), b"x").expect("writes");

        let tg = TestGate::new(music.path(), pool.path());
        tg.checker.set_pass(Target::MusicRoot);
        let mut unlocked = tg.mint_unlocked();

        let result = DirectoryBrowser::new()
            .browse_gated(&mut unlocked, &tg.gate, Some(&s(music.path())))
            .await;
        assert!(result.exists);
        assert!(result.writable);
        assert_eq!(result.audio_files, 1);
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].name, "Albums");
        assert!(result.entries[0].writable);
        assert!(is_writable_gated(&mut unlocked, &tg.gate, &s(music.path())).await);

        let left: Vec<String> = std::fs::read_dir(music.path())
            .expect("lists")
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|name| name.starts_with(".octo-write-probe-"))
            .collect();
        assert!(left.is_empty(), "probe files cleaned up: {left:?}");
    }

    #[test]
    fn sync_is_writable_refuses_a_path_under_a_live_gated_root() {
        let music = new_temp_dir();
        let previous = gated_fs::live_roots_snapshot();
        gated_fs::set_live_roots(gated_fs::Roots::new(music.path(), None));
        let ok = is_writable(&s(music.path()));
        gated_fs::set_live_roots(previous);
        assert!(!ok, "sync is_writable refuses paths under a live gated root");
        assert_eq!(std::fs::read_dir(music.path()).expect("lists").count(), 0);
    }
}
