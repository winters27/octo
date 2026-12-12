//! Strictly read-only multi-topology music files preflight probe for migration.
//!
//! Samples up to 25 tracks across source libraries to verify whether Octo can see
//! the audio files in place, auto-detect container or host path prefix remaps,
//! flag partial multi-library mounts, and warn before removing an old server.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use super::model::SourceKind;
use super::normalizer::{normalize_file_path, path_without_extension};

const MAX_SAMPLE_FILES: usize = 25;
const MAX_DIR_ENTRIES: usize = 1_000;
const MAX_EMPTY_CHECK_ENTRIES: usize = 32;
const MAX_REMAP_STRIP_SEGMENTS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MusicFilesStatus {
    Verified,
    Partial,
    RemapSuggested,
    NotVisible,
    FolderMissing,
    NotApplicable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryRootPreflight {
    pub name: String,
    pub source_path: String,
    pub sampled: usize,
    pub found: usize,
    pub status: MusicFilesStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MusicFilesPreflight {
    pub status: MusicFilesStatus,
    pub octo_music_folder: String,
    pub octo_folder_exists: bool,
    pub octo_folder_empty: bool,
    pub octo_folder_read_only: bool,
    pub sampled_count: usize,
    pub found_count: usize,
    pub found_via_remap_count: usize,
    pub suggested_prefix_from: Option<String>,
    pub suggested_prefix_to: Option<String>,
    pub libraries: Vec<LibraryRootPreflight>,
    pub summary: String,
    pub guidance: Vec<String>,
    pub do_not_delete_source_warning: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightLibraryRoot {
    pub id: i64,
    pub name: String,
    pub source_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightSampleTrack {
    pub library_id: i64,
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct PreflightInput<'a> {
    pub source_kind: SourceKind,
    pub octo_music_folder: Option<&'a Path>,
    pub libraries: &'a [PreflightLibraryRoot],
    pub sample_tracks: &'a [PreflightSampleTrack],
    pub path_prefix_from: Option<&'a str>,
    pub path_prefix_to: Option<&'a str>,
}

struct ParsedPath {
    raw_segments: Vec<String>,
    norm_segments: Vec<String>,
    had_leading_slash: bool,
    has_parent_traversal: bool,
}

struct DirCacheEntry {
    file_names: HashSet<String>,
    file_stems: HashSet<String>,
    subdirs: HashMap<String, OsString>,
}

enum TrackProbeMatch {
    Direct,
    Remapped {
        prefix_norm: String,
        prefix_display: String,
    },
    Missing,
}

pub fn probe_music_files_preflight(input: &PreflightInput<'_>) -> MusicFilesPreflight {
    let source_name = input.source_kind.display_name();
    let is_server = input.source_kind.descriptor().is_server;
    let folder_display = input
        .octo_music_folder
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let non_empty_tracks: Vec<&PreflightSampleTrack> = input
        .sample_tracks
        .iter()
        .filter(|t| !t.path.trim().is_empty())
        .collect();

    if is_pure_streaming_or_scrobbler(input.source_kind) || non_empty_tracks.is_empty() {
        return MusicFilesPreflight {
            status: MusicFilesStatus::NotApplicable,
            octo_music_folder: folder_display,
            octo_folder_exists: false,
            octo_folder_empty: false,
            octo_folder_read_only: false,
            sampled_count: 0,
            found_count: 0,
            found_via_remap_count: 0,
            suggested_prefix_from: None,
            suggested_prefix_to: None,
            libraries: Vec::new(),
            summary: format!(
                "Music file preflight is not required for {source_name} because this source does not reference local audio file paths."
            ),
            guidance: Vec::new(),
            do_not_delete_source_warning: false,
        };
    }

    let Some(root) = input
        .octo_music_folder
        .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
    else {
        let libraries = input
            .libraries
            .iter()
            .map(|lib| LibraryRootPreflight {
                name: lib.name.clone(),
                source_path: lib.source_path.clone(),
                sampled: 0,
                found: 0,
                status: MusicFilesStatus::FolderMissing,
            })
            .collect();
        let summary = if folder_display.is_empty() {
            format!(
                "Octo's music folder is not configured yet. Audio files from {source_name} are not visible to Octo."
            )
        } else {
            format!(
                "Octo's music folder ('{folder_display}') does not exist yet. Audio files from {source_name} are not visible to Octo."
            )
        };
        let guidance = build_not_visible_guidance(input.source_kind, is_server, false);
        return MusicFilesPreflight {
            status: MusicFilesStatus::FolderMissing,
            octo_music_folder: folder_display,
            octo_folder_exists: false,
            octo_folder_empty: true,
            octo_folder_read_only: false,
            sampled_count: 0,
            found_count: 0,
            found_via_remap_count: 0,
            suggested_prefix_from: None,
            suggested_prefix_to: None,
            libraries,
            summary,
            guidance,
            do_not_delete_source_warning: is_server,
        };
    };

    let octo_folder_read_only = is_dir_read_only(root);
    let octo_folder_empty = is_dir_effectively_empty(root);

    let root_parsed = parse_path_segments(&root.to_string_lossy());
    let explicit_from = input
        .path_prefix_from
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_path_segments);
    let explicit_to_rel: Option<Vec<String>> =
        match input.path_prefix_to.map(str::trim).filter(|s| !s.is_empty()) {
            None => Some(Vec::new()),
            Some(raw_to) => {
                let parsed = parse_path_segments(raw_to);
                if parsed.has_parent_traversal {
                    None
                } else {
                    let remaining = if !root_parsed.norm_segments.is_empty()
                        && parsed.norm_segments.starts_with(&root_parsed.norm_segments)
                    {
                        parsed.raw_segments[root_parsed.norm_segments.len()..].to_vec()
                    } else {
                        parsed.raw_segments
                    };
                    remaining
                        .iter()
                        .all(|s| is_safe_rel_segment(s))
                        .then_some(remaining)
                }
            }
        };

    let lib_roots_by_id: HashMap<i64, ParsedPath> = input
        .libraries
        .iter()
        .map(|lib| (lib.id, parse_path_segments(&lib.source_path)))
        .collect();

    let sampled = select_even_samples(&non_empty_tracks, input.libraries);
    let sampled_count = sampled.len();

    let mut dir_cache: HashMap<PathBuf, Option<DirCacheEntry>> = HashMap::new();
    let mut lib_stats: HashMap<i64, (usize, usize, usize)> = HashMap::new();
    let mut prefix_votes: HashMap<String, (usize, String)> = HashMap::new();
    let mut found_count = 0usize;
    let mut found_via_remap_count = 0usize;

    for track in &sampled {
        let parsed = parse_path_segments(&track.path);
        let lib_norm_segs = lib_roots_by_id
            .get(&track.library_id)
            .map(|p| p.norm_segments.as_slice())
            .unwrap_or(&[]);

        let probe_match = probe_single_track(
            root,
            &parsed,
            &root_parsed.norm_segments,
            explicit_from.as_ref().map(|p| p.norm_segments.as_slice()),
            explicit_to_rel.as_deref(),
            lib_norm_segs,
            &mut dir_cache,
        );

        let entry = lib_stats.entry(track.library_id).or_insert((0, 0, 0));
        entry.0 += 1;
        match probe_match {
            TrackProbeMatch::Direct => {
                found_count += 1;
                entry.1 += 1;
            }
            TrackProbeMatch::Remapped {
                prefix_norm,
                prefix_display,
            } => {
                found_count += 1;
                found_via_remap_count += 1;
                entry.1 += 1;
                entry.2 += 1;
                let vote = prefix_votes
                    .entry(prefix_norm)
                    .or_insert_with(|| (0, prefix_display));
                vote.0 += 1;
            }
            TrackProbeMatch::Missing => {}
        }
    }

    let libraries: Vec<LibraryRootPreflight> = input
        .libraries
        .iter()
        .map(|lib| {
            let (lib_sampled, lib_found, lib_remapped) = lib_stats.get(&lib.id).copied().unwrap_or((0, 0, 0));
            let lib_status = if lib_sampled == 0 {
                MusicFilesStatus::NotApplicable
            } else {
                classify_status(lib_sampled, lib_found, lib_remapped)
            };
            LibraryRootPreflight {
                name: lib.name.clone(),
                source_path: lib.source_path.clone(),
                sampled: lib_sampled,
                found: lib_found,
                status: lib_status,
            }
        })
        .collect();

    let status = classify_status(sampled_count, found_count, found_via_remap_count);
    let winning_prefix = select_majority_prefix(&prefix_votes, found_via_remap_count);

    let (suggested_prefix_from, suggested_prefix_to) = match status {
        MusicFilesStatus::RemapSuggested | MusicFilesStatus::Partial => match winning_prefix {
            Some(prefix) => (Some(prefix), Some(String::new())),
            None => (None, None),
        },
        _ => (None, None),
    };

    let do_not_delete_source_warning = is_server
        && matches!(
            status,
            MusicFilesStatus::NotVisible | MusicFilesStatus::FolderMissing | MusicFilesStatus::Partial
        );

    let (summary, guidance) = build_messages(
        input.source_kind,
        is_server,
        status,
        &folder_display,
        octo_folder_empty,
        octo_folder_read_only,
        sampled_count,
        non_empty_tracks.len(),
        found_count,
        found_via_remap_count,
        suggested_prefix_from.as_deref(),
        &libraries,
    );

    MusicFilesPreflight {
        status,
        octo_music_folder: folder_display,
        octo_folder_exists: true,
        octo_folder_empty,
        octo_folder_read_only,
        sampled_count,
        found_count,
        found_via_remap_count,
        suggested_prefix_from,
        suggested_prefix_to,
        libraries,
        summary,
        guidance,
        do_not_delete_source_warning,
    }
}

fn is_pure_streaming_or_scrobbler(kind: SourceKind) -> bool {
    matches!(
        kind,
        SourceKind::Spotify
            | SourceKind::YoutubeMusic
            | SourceKind::Tidal
            | SourceKind::Qobuz
            | SourceKind::LastFm
            | SourceKind::ListenBrainz
    )
}

fn classify_status(sampled: usize, found: usize, found_via_remap: usize) -> MusicFilesStatus {
    if found == 0 {
        MusicFilesStatus::NotVisible
    } else if found < sampled {
        MusicFilesStatus::Partial
    } else if found_via_remap > 0 {
        MusicFilesStatus::RemapSuggested
    } else {
        MusicFilesStatus::Verified
    }
}

fn select_majority_prefix(votes: &HashMap<String, (usize, String)>, total_remapped: usize) -> Option<String> {
    if total_remapped == 0 || votes.is_empty() {
        return None;
    }
    let majority_threshold = total_remapped.div_ceil(2);
    let best = votes
        .iter()
        .max_by(|(k_a, (cnt_a, _)), (k_b, (cnt_b, _))| cnt_a.cmp(cnt_b).then_with(|| k_b.cmp(k_a)));
    best.and_then(|(_, (count, display))| (*count >= majority_threshold).then(|| display.clone()))
}

fn select_even_samples<'a>(
    tracks: &[&'a PreflightSampleTrack],
    libraries: &[PreflightLibraryRoot],
) -> Vec<&'a PreflightSampleTrack> {
    if tracks.len() <= MAX_SAMPLE_FILES {
        return tracks.to_vec();
    }

    let mut by_lib: HashMap<i64, Vec<usize>> = HashMap::new();
    for (idx, tr) in tracks.iter().enumerate() {
        by_lib.entry(tr.library_id).or_default().push(idx);
    }

    let mut chosen: Vec<usize> = Vec::with_capacity(MAX_SAMPLE_FILES);
    let mut picked: HashSet<usize> = HashSet::with_capacity(MAX_SAMPLE_FILES);

    for round in 0..2usize {
        for lib in libraries {
            if chosen.len() >= MAX_SAMPLE_FILES {
                break;
            }
            let Some(indices) = by_lib.get(&lib.id) else {
                continue;
            };
            if indices.is_empty() {
                continue;
            }
            let slot = if round == 0 {
                indices[0]
            } else if indices.len() >= 2 {
                indices[indices.len() / 2]
            } else {
                continue;
            };
            if picked.insert(slot) {
                chosen.push(slot);
            }
        }
    }

    let remaining = MAX_SAMPLE_FILES.saturating_sub(chosen.len());
    if remaining > 0 {
        let total = tracks.len();
        for step in 0..remaining {
            let mut idx = (step * total) / remaining;
            let mut probes = 0usize;
            while !picked.insert(idx) && probes < total {
                idx = (idx + 1) % total;
                probes += 1;
            }
            if probes < total {
                chosen.push(idx);
            }
        }
    }

    chosen.sort_unstable();
    chosen.into_iter().map(|idx| tracks[idx]).collect()
}

fn probe_single_track(
    root: &Path,
    parsed: &ParsedPath,
    root_norm_segs: &[String],
    explicit_from_norm: Option<&[String]>,
    explicit_to_rel: Option<&[String]>,
    lib_norm_segs: &[String],
    dir_cache: &mut HashMap<PathBuf, Option<DirCacheEntry>>,
) -> TrackProbeMatch {
    if parsed.raw_segments.is_empty() || parsed.has_parent_traversal {
        return TrackProbeMatch::Missing;
    }

    if let Some(from_segs) = explicit_from_norm
        && let Some(to_rel) = explicit_to_rel
        && !from_segs.is_empty()
        && parsed.norm_segments.starts_with(from_segs)
        && parsed.raw_segments.len() > from_segs.len()
    {
        let tail = &parsed.raw_segments[from_segs.len()..];
        let mut combined = Vec::with_capacity(to_rel.len() + tail.len());
        combined.extend(to_rel.iter().cloned());
        combined.extend(tail.iter().cloned());
        if check_rel_under_root(root, &combined, dir_cache) {
            return TrackProbeMatch::Direct;
        }
    }

    if !lib_norm_segs.is_empty()
        && parsed.norm_segments.starts_with(lib_norm_segs)
        && parsed.raw_segments.len() > lib_norm_segs.len()
    {
        let tail = &parsed.raw_segments[lib_norm_segs.len()..];
        if check_rel_under_root(root, tail, dir_cache) {
            return TrackProbeMatch::Direct;
        }
    }

    if !root_norm_segs.is_empty()
        && parsed.norm_segments.starts_with(root_norm_segs)
        && parsed.raw_segments.len() > root_norm_segs.len()
    {
        let tail = &parsed.raw_segments[root_norm_segs.len()..];
        if check_rel_under_root(root, tail, dir_cache) {
            return TrackProbeMatch::Direct;
        }
    }

    if check_rel_under_root(root, &parsed.raw_segments, dir_cache) {
        return TrackProbeMatch::Direct;
    }

    for strip in 1..=MAX_REMAP_STRIP_SEGMENTS {
        if strip >= parsed.raw_segments.len() {
            break;
        }
        let tail = &parsed.raw_segments[strip..];
        if check_rel_under_root(root, tail, dir_cache) {
            let prefix_display =
                format_stripped_prefix(&parsed.raw_segments[..strip], parsed.had_leading_slash);
            let prefix_norm = normalize_file_path(&prefix_display);
            return TrackProbeMatch::Remapped {
                prefix_norm,
                prefix_display,
            };
        }
    }

    TrackProbeMatch::Missing
}

fn is_safe_rel_segment(seg: &str) -> bool {
    let is_windows_drive =
        seg.len() >= 2 && seg.as_bytes()[0].is_ascii_alphabetic() && seg.as_bytes()[1] == b':';
    if seg.is_empty() || seg == "." || seg == ".." || is_windows_drive {
        return false;
    }
    #[cfg(windows)]
    if seg.contains(':') {
        return false;
    }
    let mut comps = Path::new(seg).components();
    matches!(comps.next(), Some(std::path::Component::Normal(_))) && comps.next().is_none()
}

fn check_rel_under_root(
    root: &Path,
    rel_segs: &[String],
    dir_cache: &mut HashMap<PathBuf, Option<DirCacheEntry>>,
) -> bool {
    if rel_segs.is_empty() || !rel_segs.iter().all(|s| is_safe_rel_segment(s)) {
        return false;
    }
    let mut direct_path = root.to_path_buf();
    for seg in rel_segs {
        direct_path.push(seg);
    }
    if direct_path.is_file() {
        return true;
    }

    let parent_segs = &rel_segs[..rel_segs.len() - 1];
    let target_name = &rel_segs[rel_segs.len() - 1];
    let parent_dir = if parent_segs.is_empty() {
        root.to_path_buf()
    } else {
        let Some(dir) = resolve_parent_dir(root, parent_segs, dir_cache) else {
            return false;
        };
        dir
    };
    let Some(listing) = load_dir_listing(&parent_dir, dir_cache) else {
        return false;
    };

    let norm_name = normalize_segment(target_name);
    if listing.file_names.contains(&norm_name) {
        return true;
    }
    let stem = path_without_extension(&norm_name);
    stem != norm_name && listing.file_stems.contains(stem)
}

fn resolve_parent_dir(
    root: &Path,
    parent_segs: &[String],
    dir_cache: &mut HashMap<PathBuf, Option<DirCacheEntry>>,
) -> Option<PathBuf> {
    if parent_segs.is_empty() || !parent_segs.iter().all(|s| is_safe_rel_segment(s)) {
        return None;
    }
    let mut direct = root.to_path_buf();
    for seg in parent_segs {
        direct.push(seg);
    }
    if direct.is_dir() {
        return Some(direct);
    }

    let mut cur = root.to_path_buf();
    for seg in parent_segs {
        let next = cur.join(seg);
        if next.is_dir() {
            cur = next;
            continue;
        }
        let norm_seg = normalize_segment(seg);
        let matched =
            load_dir_listing(&cur, dir_cache).and_then(|listing| listing.subdirs.get(&norm_seg).cloned())?;
        cur = cur.join(matched);
    }
    cur.is_dir().then_some(cur)
}

fn load_dir_listing<'a>(
    dir: &Path,
    dir_cache: &'a mut HashMap<PathBuf, Option<DirCacheEntry>>,
) -> Option<&'a DirCacheEntry> {
    if !dir_cache.contains_key(dir) {
        let listing = read_dir_bounded(dir);
        dir_cache.insert(dir.to_path_buf(), listing);
    }
    dir_cache.get(dir).and_then(|opt| opt.as_ref())
}

fn read_dir_bounded(dir: &Path) -> Option<DirCacheEntry> {
    let iter = std::fs::read_dir(dir).ok()?;
    let mut file_names = HashSet::new();
    let mut file_stems = HashSet::new();
    let mut subdirs = HashMap::new();

    for entry in iter.take(MAX_DIR_ENTRIES).flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let os_name = entry.file_name();
        let norm = normalize_segment(&os_name.to_string_lossy());
        if ft.is_dir() {
            subdirs.entry(norm).or_insert(os_name);
        } else if ft.is_file() {
            let stem = path_without_extension(&norm);
            if stem != norm {
                file_stems.insert(stem.to_string());
            }
            file_names.insert(norm);
        } else if ft.is_symlink() {
            let path = entry.path();
            if path.is_dir() {
                subdirs.entry(norm).or_insert(os_name);
            } else if path.is_file() {
                let stem = path_without_extension(&norm);
                if stem != norm {
                    file_stems.insert(stem.to_string());
                }
                file_names.insert(norm);
            }
        }
    }

    Some(DirCacheEntry {
        file_names,
        file_stems,
        subdirs,
    })
}

fn strip_prefix_ascii_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    input
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &input[prefix.len()..])
}

fn parse_path_segments(raw: &str) -> ParsedPath {
    let trimmed = raw.trim();
    let is_file_uri = trimmed
        .get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case("file://"));
    let (decoded, mut had_leading_slash): (Cow<'_, str>, bool) = if is_file_uri {
        let without_scheme = strip_prefix_ascii_ci(trimmed, "file://localhost/")
            .or_else(|| strip_prefix_ascii_ci(trimmed, "file:///"))
            .or_else(|| strip_prefix_ascii_ci(trimmed, "file://"))
            .unwrap_or(trimmed);
        (
            percent_encoding::percent_decode_str(without_scheme).decode_utf8_lossy(),
            true,
        )
    } else {
        (Cow::Borrowed(trimmed), trimmed.starts_with('/'))
    };

    let without_ext = if let Some(rest) = strip_prefix_ascii_ci(&decoded, r"\\?\UNC\") {
        had_leading_slash = false;
        rest
    } else if let Some(rest) = decoded.strip_prefix(r"\\?\") {
        had_leading_slash = false;
        rest
    } else {
        decoded.as_ref()
    };

    let mut raw_segments = Vec::new();
    let mut norm_segments = Vec::new();
    let mut has_parent_traversal = false;

    for seg in without_ext.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            has_parent_traversal = true;
            continue;
        }
        raw_segments.push(seg.to_string());
        norm_segments.push(normalize_segment(seg));
    }

    ParsedPath {
        raw_segments,
        norm_segments,
        had_leading_slash,
        has_parent_traversal,
    }
}

fn normalize_segment(seg: &str) -> String {
    if seg.is_ascii() {
        seg.to_ascii_lowercase()
    } else {
        seg.nfc().collect::<String>().to_lowercase().nfc().collect()
    }
}

fn format_stripped_prefix(prefix_segs: &[String], had_leading_slash: bool) -> String {
    let joined = prefix_segs.join("/");
    if prefix_segs.first().is_some_and(|first| first.ends_with(':')) {
        joined
    } else if had_leading_slash {
        format!("/{joined}")
    } else {
        joined
    }
}

fn is_dir_read_only(root: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(root) else {
        return false;
    };
    let perms = meta.permissions();
    if perms.readonly() {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if perms.mode() & 0o222 == 0 {
            return true;
        }
        if rustix::fs::statvfs(root)
            .map(|stat| stat.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY))
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

fn is_dir_effectively_empty(root: &Path) -> bool {
    let Ok(iter) = std::fs::read_dir(root) else {
        return true;
    };
    for entry in iter.take(MAX_EMPTY_CHECK_ENTRIES).flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(".octo-") {
            return false;
        }
    }
    true
}

fn read_only_note() -> String {
    "Your Octo music folder is mounted read-only. Scanning and streaming work normally, while tag edits, cover updates, and deleting tracks require write access.".to_string()
}

fn build_not_visible_guidance(
    source_kind: SourceKind,
    is_server: bool,
    octo_folder_read_only: bool,
) -> Vec<String> {
    let source_name = source_kind.display_name();
    let mut guidance = Vec::new();
    if is_server {
        guidance.push(format!(
            "Do not delete your old {source_name} server, container, or data volumes yet. Migration transfers playlists, ratings, stars, and play history from the database only; it does not copy audio files."
        ));
    } else {
        guidance.push(
            "Migration imports playlists, ratings, stars, and listening history only; it does not copy audio files."
                .to_string(),
        );
    }
    guidance.push(
        "Docker users: bind-mount the same host music directory into Octo's music folder (for example, -v /host/music:/music). If files live inside an old container's writable layer, copy them out first with 'docker cp <container>:<music_path> /host/music'."
            .to_string(),
    );
    guidance.push(
        "Bare-metal installs: point Library:DownloadPath (Octo's Music Folder) at the directory that holds your audio files, or enter a Path Prefix Mapping if your folder layout changed."
            .to_string(),
    );
    guidance.push(
        "Cloud and network mounts (SMB, NFS, rclone/FUSE): confirm the share is mounted and readable by Octo before scanning."
            .to_string(),
    );
    if matches!(
        source_kind,
        SourceKind::Plex | SourceKind::Jellyfin | SourceKind::Emby | SourceKind::OpenSubsonic
    ) {
        guidance.push(
            "Zero-Wait Stream option: you can still migrate now with hybrid streaming enabled so playlists and favorites play immediately, then bind local files whenever they are mounted."
                .to_string(),
        );
    }
    if octo_folder_read_only {
        guidance.push(read_only_note());
    }
    guidance
}

/// "25 songs sampled across all 2,827 in the library", or "the library's 12 songs" when every one
/// was checked.
fn sample_words(sampled: usize, total: usize) -> String {
    let count = |n: usize| crate::services::health::health_words::n0(i64::try_from(n).unwrap_or(i64::MAX));
    let songs = |n: usize| if n == 1 { "song" } else { "songs" };
    if total > sampled {
        format!(
            "{} {} sampled across all {} in the library",
            count(sampled),
            songs(sampled),
            count(total)
        )
    } else {
        format!("the library's {} {}", count(sampled), songs(sampled))
    }
}

fn build_messages(
    source_kind: SourceKind,
    is_server: bool,
    status: MusicFilesStatus,
    folder_display: &str,
    octo_folder_empty: bool,
    octo_folder_read_only: bool,
    sampled_count: usize,
    total_tracks: usize,
    found_count: usize,
    found_via_remap_count: usize,
    suggested_prefix_from: Option<&str>,
    libraries: &[LibraryRootPreflight],
) -> (String, Vec<String>) {
    let source_name = source_kind.display_name();
    let sample = sample_words(sampled_count, total_tracks);
    match status {
        MusicFilesStatus::Verified => {
            let summary = format!(
                "Opened {found_count} of {sample} at the paths {source_name} recorded, under '{folder_display}'. This is a spot check that the folder is mounted and the paths line up; Octo reads every song when it indexes."
            );
            let mut guidance = vec![
                "Octo reads your existing music files in place with zero copying or moving.".to_string(),
            ];
            if is_server {
                guidance.push(format!(
                    "After migration finishes and you confirm tracks play normally in Octo, it is safe to stop your old {source_name} server."
                ));
            }
            if octo_folder_read_only {
                guidance.push(read_only_note());
            }
            (summary, guidance)
        }
        MusicFilesStatus::RemapSuggested => {
            let pfx = suggested_prefix_from.unwrap_or_default();
            let summary = format!(
                "Opened {found_count} of {sample} once '{pfx}' is read as '{folder_display}': {source_name} recorded a different folder path than Octo sees. Apply this path mapping to bind files in place."
            );
            let mut guidance = vec![
                format!(
                    "Detected a container or host path prefix difference: {source_name} stores paths under '{pfx}', while Octo sees them under '{folder_display}'."
                ),
                "Applying this path mapping binds your existing files in place with zero copying or moving."
                    .to_string(),
            ];
            if octo_folder_read_only {
                guidance.push(read_only_note());
            }
            (summary, guidance)
        }
        MusicFilesStatus::Partial => {
            let summary = format!(
                "Opened {found_count} of {sample} under '{folder_display}'. Some library folders are not visible to Octo yet."
            );
            let mut guidance = Vec::new();
            let missing_libs: Vec<String> = libraries
                .iter()
                .filter(|lib| lib.sampled > 0 && lib.found < lib.sampled)
                .map(|lib| {
                    if lib.source_path.trim().is_empty() {
                        lib.name.clone()
                    } else {
                        format!("{} ({})", lib.name, lib.source_path)
                    }
                })
                .collect();
            if !missing_libs.is_empty() {
                guidance.push(format!(
                    "Source libraries Octo cannot fully see yet: {}.",
                    missing_libs.join(", ")
                ));
            }
            if is_server {
                guidance.push(format!(
                    "Do not delete or uninstall your old {source_name} server until every library root is mounted and visible in Octo."
                ));
            }
            if let Some(pfx) = suggested_prefix_from {
                guidance.push(format!(
                    "Partial path remap detected: '{pfx}' matched {found_via_remap_count} sampled tracks under '{folder_display}'."
                ));
            }
            guidance.push(
                "Mount any missing library folders into Octo (or configure additional library roots) and run a scan so remaining tracks bind automatically."
                    .to_string(),
            );
            if octo_folder_read_only {
                guidance.push(read_only_note());
            }
            (summary, guidance)
        }
        MusicFilesStatus::NotVisible => {
            let empty_note = if octo_folder_empty {
                " The folder is currently empty."
            } else {
                ""
            };
            let summary = format!(
                "Octo tried {sample} under '{folder_display}' and could open none of them.{empty_note}"
            );
            let guidance = build_not_visible_guidance(source_kind, is_server, octo_folder_read_only);
            (summary, guidance)
        }
        MusicFilesStatus::FolderMissing => {
            let summary = format!(
                "Octo's music folder ('{folder_display}') does not exist yet. Audio files from {source_name} are not visible to Octo."
            );
            let guidance = build_not_visible_guidance(source_kind, is_server, false);
            (summary, guidance)
        }
        MusicFilesStatus::NotApplicable => (
            format!(
                "Music file preflight is not required for {source_name} because this source does not reference local audio file paths."
            ),
            Vec::new(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sample_says_how_much_of_the_library_it_covers() {
        assert_eq!(
            sample_words(25, 2827),
            "25 songs sampled across all 2,827 in the library"
        );
        assert_eq!(sample_words(12, 12), "the library's 12 songs");
        assert_eq!(sample_words(1, 1), "the library's 1 song");
        assert_eq!(sample_words(1, 3), "1 song sampled across all 3 in the library");
    }

    fn write_audio_file(root: &Path, rel: &str) {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(&full, b"audio").expect("write dummy audio");
    }

    fn snapshot_tree(root: &Path) -> Vec<PathBuf> {
        fn walk(base: &Path, cur: &Path, out: &mut Vec<PathBuf>) {
            if let Ok(entries) = std::fs::read_dir(cur) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if let Ok(rel) = path.strip_prefix(base) {
                        out.push(rel.to_path_buf());
                    }
                    if path.is_dir() {
                        walk(base, &path, out);
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    #[test]
    fn shared_mount_verified_when_files_exist_directly() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_audio_file(dir.path(), "Radiohead/Kid A/01 Everything.flac");
        write_audio_file(dir.path(), "Radiohead/Kid A/02 Kid A.flac");

        let libs = [PreflightLibraryRoot {
            id: 1,
            name: "Music".to_string(),
            source_path: "/music".to_string(),
        }];
        let samples = [
            PreflightSampleTrack {
                library_id: 1,
                path: "/music/Radiohead/Kid A/01 Everything.flac".to_string(),
            },
            PreflightSampleTrack {
                library_id: 1,
                path: "Radiohead/Kid A/02 Kid A.flac".to_string(),
            },
        ];

        let out = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Navidrome,
            octo_music_folder: Some(dir.path()),
            libraries: &libs,
            sample_tracks: &samples,
            path_prefix_from: None,
            path_prefix_to: None,
        });

        assert_eq!(out.status, MusicFilesStatus::Verified);
        assert!(out.octo_folder_exists);
        assert!(!out.octo_folder_empty);
        assert_eq!(out.sampled_count, 2);
        assert_eq!(out.found_count, 2);
        assert_eq!(out.found_via_remap_count, 0);
        assert_eq!(out.suggested_prefix_from, None);
        assert!(!out.do_not_delete_source_warning);
        assert_eq!(out.libraries.len(), 1);
        assert_eq!(out.libraries[0].status, MusicFilesStatus::Verified);
    }

    #[test]
    fn remapped_container_path_auto_detected_and_applying_remap_verifies() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_audio_file(dir.path(), "Daft Punk/Discovery/01 One More Time.flac");
        write_audio_file(dir.path(), "Daft Punk/Discovery/02 Aerodynamic.flac");

        let samples = [
            PreflightSampleTrack {
                library_id: 1,
                path: "/data/media/music/Daft Punk/Discovery/01 One More Time.flac".to_string(),
            },
            PreflightSampleTrack {
                library_id: 1,
                path: "/data/media/music/Daft Punk/Discovery/02 Aerodynamic.flac".to_string(),
            },
        ];

        let out = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Plex,
            octo_music_folder: Some(dir.path()),
            libraries: &[],
            sample_tracks: &samples,
            path_prefix_from: None,
            path_prefix_to: None,
        });

        assert_eq!(out.status, MusicFilesStatus::RemapSuggested);
        assert_eq!(out.found_count, 2);
        assert_eq!(out.found_via_remap_count, 2);
        assert_eq!(out.suggested_prefix_from.as_deref(), Some("/data/media/music"));
        assert_eq!(out.suggested_prefix_to.as_deref(), Some(""));
        assert!(!out.do_not_delete_source_warning);

        let after_remap = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Plex,
            octo_music_folder: Some(dir.path()),
            libraries: &[],
            sample_tracks: &samples,
            path_prefix_from: out.suggested_prefix_from.as_deref(),
            path_prefix_to: out.suggested_prefix_to.as_deref(),
        });
        assert_eq!(after_remap.status, MusicFilesStatus::Verified);
        assert_eq!(after_remap.found_via_remap_count, 0);
    }

    #[test]
    fn windows_and_apple_file_localhost_paths_resolve_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_audio_file(dir.path(), "Radiohead/Kid A/01 Track.flac");
        write_audio_file(dir.path(), "Radiohead/Kid A/100% Pure.flac");

        let samples = [
            PreflightSampleTrack {
                library_id: 1,
                path: "file://localhost/D:/Music/Radiohead/Kid%20A/01%20Track.flac".to_string(),
            },
            PreflightSampleTrack {
                library_id: 1,
                path: r"\\?\D:\Music\Radiohead\Kid A\100% Pure.flac".to_string(),
            },
        ];

        let out = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::AppleMusic,
            octo_music_folder: Some(dir.path()),
            libraries: &[],
            sample_tracks: &samples,
            path_prefix_from: None,
            path_prefix_to: None,
        });

        assert_eq!(out.status, MusicFilesStatus::RemapSuggested);
        assert_eq!(out.found_count, 2);
        assert_eq!(out.suggested_prefix_from.as_deref(), Some("D:/Music"));
        assert!(!out.do_not_delete_source_warning);
    }

    #[test]
    fn unicode_nfd_vs_nfc_filenames_and_folders_match() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_audio_file(
            dir.path(),
            "Bj\u{00f6}rk/Caf\u{00e9}/01 R\u{00e9}sum\u{00e9}.flac",
        );

        let samples = [PreflightSampleTrack {
            library_id: 1,
            path: "Bjo\u{0308}rk/Cafe\u{0301}/01 Re\u{0301}sume\u{0301}.flac".to_string(),
        }];

        let out = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Navidrome,
            octo_music_folder: Some(dir.path()),
            libraries: &[],
            sample_tracks: &samples,
            path_prefix_from: None,
            path_prefix_to: None,
        });

        assert_eq!(out.status, MusicFilesStatus::Verified);
        assert_eq!(out.found_count, 1);
    }

    #[test]
    fn extension_agnostic_stem_match_handles_mp3_to_flac_upgrade() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_audio_file(dir.path(), "Artist/Album/01 Track.flac");
        write_audio_file(dir.path(), "Artist/Album/cover.jpg");

        let audio_sample = [PreflightSampleTrack {
            library_id: 1,
            path: "Artist/Album/01 Track.mp3".to_string(),
        }];
        let out = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Jellyfin,
            octo_music_folder: Some(dir.path()),
            libraries: &[],
            sample_tracks: &audio_sample,
            path_prefix_from: None,
            path_prefix_to: None,
        });
        assert_eq!(out.status, MusicFilesStatus::Verified);

        let cover_sample = [PreflightSampleTrack {
            library_id: 1,
            path: "Artist/Album/cover.mp3".to_string(),
        }];
        let out_cover = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Jellyfin,
            octo_music_folder: Some(dir.path()),
            libraries: &[],
            sample_tracks: &cover_sample,
            path_prefix_from: None,
            path_prefix_to: None,
        });
        assert_eq!(out_cover.status, MusicFilesStatus::NotVisible);
    }

    #[test]
    fn multi_library_partial_visibility_reports_missing_library_and_warns() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_audio_file(dir.path(), "Radiohead/Kid A/01.flac");

        let libs = [
            PreflightLibraryRoot {
                id: 1,
                name: "Studio Music".to_string(),
                source_path: "/music".to_string(),
            },
            PreflightLibraryRoot {
                id: 2,
                name: "Live Bootlegs".to_string(),
                source_path: "/bootlegs".to_string(),
            },
        ];
        let samples = [
            PreflightSampleTrack {
                library_id: 1,
                path: "/music/Radiohead/Kid A/01.flac".to_string(),
            },
            PreflightSampleTrack {
                library_id: 2,
                path: "/bootlegs/Radiohead/Bonnaroo/01.flac".to_string(),
            },
        ];

        let out = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Navidrome,
            octo_music_folder: Some(dir.path()),
            libraries: &libs,
            sample_tracks: &samples,
            path_prefix_from: None,
            path_prefix_to: None,
        });

        assert_eq!(out.status, MusicFilesStatus::Partial);
        assert_eq!(out.sampled_count, 2);
        assert_eq!(out.found_count, 1);
        assert!(out.do_not_delete_source_warning);
        assert_eq!(out.libraries[0].status, MusicFilesStatus::Verified);
        assert_eq!(out.libraries[1].status, MusicFilesStatus::NotVisible);
        assert!(out.guidance.iter().any(|g| g.contains("Live Bootlegs")));
    }

    #[test]
    fn empty_and_missing_folder_set_do_not_delete_source_warning_and_guidance() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_dir = dir.path().join("does-not-exist");
        let empty_dir = dir.path().join("empty-music");
        std::fs::create_dir_all(empty_dir.join(".octo-trash")).expect("create empty with hidden");

        let samples = [PreflightSampleTrack {
            library_id: 1,
            path: "/music/Artist/01.flac".to_string(),
        }];

        let missing = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Plex,
            octo_music_folder: Some(&missing_dir),
            libraries: &[],
            sample_tracks: &samples,
            path_prefix_from: None,
            path_prefix_to: None,
        });
        assert_eq!(missing.status, MusicFilesStatus::FolderMissing);
        assert!(!missing.octo_folder_exists);
        assert!(missing.do_not_delete_source_warning);
        assert!(missing.guidance.iter().any(|g| g.contains("docker cp")));
        assert!(
            missing
                .guidance
                .iter()
                .any(|g| g.contains("Library:DownloadPath"))
        );
        assert!(missing.guidance.iter().any(|g| g.contains("Zero-Wait Stream")));

        let empty = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Navidrome,
            octo_music_folder: Some(&empty_dir),
            libraries: &[],
            sample_tracks: &samples,
            path_prefix_from: None,
            path_prefix_to: None,
        });
        assert_eq!(empty.status, MusicFilesStatus::NotVisible);
        assert!(empty.octo_folder_exists);
        assert!(empty.octo_folder_empty);
        assert!(empty.do_not_delete_source_warning);
    }

    #[test]
    fn read_only_folder_detected_without_writing_and_strict_readonly_invariant_holds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let music_dir = dir.path().join("ro-music");
        write_audio_file(&music_dir, "Artist/Album/01.flac");
        let before = snapshot_tree(&music_dir);

        let original_perms = std::fs::metadata(&music_dir).expect("meta").permissions();
        let mut perms = original_perms.clone();
        perms.set_readonly(true);
        std::fs::set_permissions(&music_dir, perms).expect("set readonly");

        let samples = [PreflightSampleTrack {
            library_id: 1,
            path: "Artist/Album/01.flac".to_string(),
        }];
        let out = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Navidrome,
            octo_music_folder: Some(&music_dir),
            libraries: &[],
            sample_tracks: &samples,
            path_prefix_from: None,
            path_prefix_to: None,
        });

        std::fs::set_permissions(&music_dir, original_perms).expect("restore writable");

        let after = snapshot_tree(&music_dir);
        assert_eq!(before, after, "preflight must never create or modify any file");
        assert_eq!(out.status, MusicFilesStatus::Verified);
        assert!(out.octo_folder_read_only);
        assert!(out.guidance.iter().any(|g| g.contains("read-only")));
    }

    #[test]
    fn streaming_and_scrobbler_sources_return_not_applicable() {
        let samples = [PreflightSampleTrack {
            library_id: 1,
            path: "/music/Artist/01.flac".to_string(),
        }];
        for kind in [
            SourceKind::Spotify,
            SourceKind::YoutubeMusic,
            SourceKind::Tidal,
            SourceKind::Qobuz,
            SourceKind::LastFm,
            SourceKind::ListenBrainz,
        ] {
            let out = probe_music_files_preflight(&PreflightInput {
                source_kind: kind,
                octo_music_folder: Some(Path::new("/definitely/not/a/real/path")),
                libraries: &[],
                sample_tracks: &samples,
                path_prefix_from: None,
                path_prefix_to: None,
            });
            assert_eq!(out.status, MusicFilesStatus::NotApplicable);
            assert!(!out.do_not_delete_source_warning);
            assert_eq!(out.sampled_count, 0);
        }

        let no_paths = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::OpenSubsonic,
            octo_music_folder: Some(Path::new("/definitely/not/a/real/path")),
            libraries: &[],
            sample_tracks: &[PreflightSampleTrack {
                library_id: 1,
                path: "   ".to_string(),
            }],
            path_prefix_from: None,
            path_prefix_to: None,
        });
        assert_eq!(no_paths.status, MusicFilesStatus::NotApplicable);
    }

    #[test]
    fn sampling_caps_at_25_and_covers_every_library() {
        let dir = tempfile::tempdir().expect("tempdir");
        let libs = [
            PreflightLibraryRoot {
                id: 1,
                name: "Lib 1".to_string(),
                source_path: "/lib1".to_string(),
            },
            PreflightLibraryRoot {
                id: 2,
                name: "Lib 2".to_string(),
                source_path: "/lib2".to_string(),
            },
            PreflightLibraryRoot {
                id: 3,
                name: "Lib 3".to_string(),
                source_path: "/lib3".to_string(),
            },
        ];
        let mut samples = Vec::new();
        for lib in &libs {
            for i in 0..20 {
                let rel = format!("L{}/Track{i:02}.flac", lib.id);
                write_audio_file(dir.path(), &rel);
                samples.push(PreflightSampleTrack {
                    library_id: lib.id,
                    path: format!("{}/{rel}", lib.source_path),
                });
            }
        }

        let out = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Plex,
            octo_music_folder: Some(dir.path()),
            libraries: &libs,
            sample_tracks: &samples,
            path_prefix_from: None,
            path_prefix_to: None,
        });

        assert_eq!(out.status, MusicFilesStatus::Verified);
        assert_eq!(out.sampled_count, MAX_SAMPLE_FILES);
        assert_eq!(out.found_count, MAX_SAMPLE_FILES);
        assert!(
            out.summary
                .starts_with("Opened 25 of 25 songs sampled across all 60 in the library at the paths "),
            "{}",
            out.summary
        );
        assert!(
            out.summary.ends_with("Octo reads every song when it indexes."),
            "{}",
            out.summary
        );
        for lib in &out.libraries {
            assert!(
                lib.sampled >= 2,
                "library {} should get at least 2 samples, got {}",
                lib.name,
                lib.sampled
            );
        }
    }

    #[test]
    fn windows_drive_and_absolute_paths_never_escape_empty_octo_music_folder() {
        let base = tempfile::tempdir().expect("tempdir");
        let other_dir = base.path().join("other_dir");
        let empty_octo_music = base.path().join("empty_octo_music");
        std::fs::create_dir_all(&empty_octo_music).expect("create empty octo dir");
        write_audio_file(&other_dir, "Artist/01.flac");
        let real_other_file = other_dir.join("Artist").join("01.flac");

        assert!(!is_safe_rel_segment(""));
        assert!(!is_safe_rel_segment("."));
        assert!(!is_safe_rel_segment(".."));
        assert!(!is_safe_rel_segment("D:"));
        assert!(!is_safe_rel_segment("C:"));
        #[cfg(windows)]
        assert!(!is_safe_rel_segment("01.flac:zone"));
        #[cfg(not(windows))]
        assert!(is_safe_rel_segment("2001: A Space Odyssey"));
        assert!(!is_safe_rel_segment("/Artist"));
        assert!(is_safe_rel_segment("Artist"));
        assert!(is_safe_rel_segment("01.flac"));

        let mut cache = HashMap::new();
        let drive_segs = vec![
            "D:".to_string(),
            "Music".to_string(),
            "Artist".to_string(),
            "01.flac".to_string(),
        ];
        assert!(!check_rel_under_root(&empty_octo_music, &drive_segs, &mut cache));
        assert!(resolve_parent_dir(&empty_octo_music, &drive_segs[..3], &mut cache).is_none());

        let parsed_other = parse_path_segments(&real_other_file.to_string_lossy());
        assert!(!check_rel_under_root(
            &empty_octo_music,
            &parsed_other.raw_segments,
            &mut cache
        ));

        let samples = [
            PreflightSampleTrack {
                library_id: 1,
                path: real_other_file.to_string_lossy().into_owned(),
            },
            PreflightSampleTrack {
                library_id: 1,
                path: r"D:\Music\Artist\01.flac".to_string(),
            },
        ];

        let out = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Navidrome,
            octo_music_folder: Some(&empty_octo_music),
            libraries: &[],
            sample_tracks: &samples,
            path_prefix_from: None,
            path_prefix_to: None,
        });
        assert_eq!(out.status, MusicFilesStatus::NotVisible);
        assert_eq!(out.found_count, 0);
        assert!(out.do_not_delete_source_warning);

        let escape_via_prefix_to = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Navidrome,
            octo_music_folder: Some(&empty_octo_music),
            libraries: &[],
            sample_tracks: &[PreflightSampleTrack {
                library_id: 1,
                path: "/virtual/Artist/01.flac".to_string(),
            }],
            path_prefix_from: Some("/virtual"),
            path_prefix_to: Some(&other_dir.to_string_lossy()),
        });
        assert_eq!(escape_via_prefix_to.status, MusicFilesStatus::NotVisible);
        assert_eq!(escape_via_prefix_to.found_count, 0);
        assert!(escape_via_prefix_to.do_not_delete_source_warning);

        let escape_via_parent_traversal = probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Navidrome,
            octo_music_folder: Some(&empty_octo_music),
            libraries: &[],
            sample_tracks: &[PreflightSampleTrack {
                library_id: 1,
                path: "/virtual/Artist/01.flac".to_string(),
            }],
            path_prefix_from: Some("/virtual"),
            path_prefix_to: Some("../other_dir"),
        });
        assert_eq!(escape_via_parent_traversal.status, MusicFilesStatus::NotVisible);
        assert_eq!(escape_via_parent_traversal.found_count, 0);
        assert!(escape_via_parent_traversal.do_not_delete_source_warning);
    }

    #[test]
    fn deep_macos_apple_music_windows_itunes_and_unraid_paths_auto_remap_and_verify() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_audio_file(dir.path(), "Artist/Album/01.flac");

        let cases = [
            (
                SourceKind::AppleMusic,
                "file://localhost/Users/alex/Music/Music/Media.localized/Music/Artist/Album/01.flac",
                "/Users/alex/Music/Music/Media.localized/Music",
            ),
            (
                SourceKind::AppleMusic,
                "file://localhost/C:/Users/alex/Music/iTunes/iTunes%20Media/Music/Artist/Album/01.flac",
                "C:/Users/alex/Music/iTunes/iTunes Media/Music",
            ),
            (
                SourceKind::Navidrome,
                "/mnt/user/data/media/music/Artist/Album/01.flac",
                "/mnt/user/data/media/music",
            ),
        ];

        for (kind, sample_path, expected_prefix) in cases {
            let samples = [PreflightSampleTrack {
                library_id: 1,
                path: sample_path.to_string(),
            }];
            let out = probe_music_files_preflight(&PreflightInput {
                source_kind: kind,
                octo_music_folder: Some(dir.path()),
                libraries: &[],
                sample_tracks: &samples,
                path_prefix_from: None,
                path_prefix_to: None,
            });
            assert_eq!(
                out.status,
                MusicFilesStatus::RemapSuggested,
                "path: {sample_path}"
            );
            assert_eq!(out.found_count, 1, "path: {sample_path}");
            assert_eq!(
                out.suggested_prefix_from.as_deref(),
                Some(expected_prefix),
                "path: {sample_path}"
            );
            assert_eq!(out.suggested_prefix_to.as_deref(), Some(""));

            let verified = probe_music_files_preflight(&PreflightInput {
                source_kind: kind,
                octo_music_folder: Some(dir.path()),
                libraries: &[],
                sample_tracks: &samples,
                path_prefix_from: out.suggested_prefix_from.as_deref(),
                path_prefix_to: out.suggested_prefix_to.as_deref(),
            });
            assert_eq!(
                verified.status,
                MusicFilesStatus::Verified,
                "verified path: {sample_path}"
            );
            assert_eq!(verified.found_via_remap_count, 0);
        }
    }
}
