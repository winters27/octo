//! Where members' music lives, and what the owner is told about it.
//!
//! `Family:MembersPath` is `Auto` by default: a `.octo-family` folder in the music folder Octo
//! shares with Navidrome (the one downloads go to: Navidrome's detected music folder, else
//! `Library:DownloadPath`). Both containers already mount that folder at the same path, so a
//! member's library works with no volume of its own. Navidrome skips folders whose names start
//! with a dot, and the music folder's `.ndignore` lists `.octo-family/` as well, so members'
//! music stays out of the owner's library either way. A member's own library has its root
//! inside the folder, and Navidrome reads `.ndignore` files from a library's root down, so the
//! line never hides a member's music from that member.
//!
//! Any other value is a folder of the owner's choosing, which both containers must mount at the
//! same path. Turning Family on writes the folder in use into `Family:MembersPath`, so a later
//! change in what Octo detects never moves members' music. Nothing here moves or copies files.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use indexmap::IndexMap;
use octo_core::i18n::Lang;
use octo_core::i18n::words::Words;
use octo_core::json::dom::Node;
use octo_core::key;
use octo_core::settings::family::{FAMILY_FOLDER, next_to_music};
use octo_core::settings::{AppSettings, SettingsStore};
use serde::Serialize;
use serde_json::Value;
use tracing::{info, warn};

use super::family_service::{FamilyError, FamilyResult};
use super::pool::{LinkMode, POOL_FOLDER, POOL_MARKER};
use crate::app::AppState;
use crate::services::common::MusicFolder;
use crate::services::common::folder_token::{MarkerRead, ProofTimes, look_within, read_marker_file_now};
use crate::services::gate::check::{GateCancel, TargetSet};
use crate::services::gate::gated_fs::{self, GatedFsError, PassSet, RootFileError};
use crate::services::gate::outer_loop::{Exit, LoopOutcome};

/// Where members' music lived before `Auto`: a `/members` volume of its own.
pub const LEGACY_MEMBERS_PATH: &str = "/members";

/// The line in the music folder's `.ndignore` that keeps the members folder out of the
/// owner's library.
pub const NDIGNORE_LINE: &str = ".octo-family/";

/// The enable body's `membersPath` for the folder next to the music.
pub const NEXT_TO_MUSIC_CHOICE: &str = "NextToMusic";

/// How long Octo waits for Navidrome's settings before calling them unknown.
const NAVIDROME_CONFIG_WAIT: Duration = Duration::from_secs(3);

/// The music folder Octo shares with Navidrome: Navidrome's detected music folder, else
/// `Library:DownloadPath` as it stood at start.
pub fn music_root(music_folder: &MusicFolder) -> String {
    music_folder.current_string()
}

/// The members folder for `settings` with the music folder at `music_root`. `Auto` on an
/// install whose pool is already marked in `/members` stays there.
pub fn resolve_in(settings: &AppSettings, music_root: &str) -> String {
    if settings.family.members_path_is_auto() && LEGACY.in_use() {
        return LEGACY_MEMBERS_PATH.to_string();
    }
    settings.family.members_path_in(music_root)
}

/// The members folder now, without a trailing slash.
pub fn resolve(settings: &SettingsStore, music_folder: &MusicFolder) -> String {
    resolve_in(&settings.current(), &music_root(music_folder))
}

/// The members folder `state` uses now, without a trailing slash.
pub fn members_path(state: &AppState) -> String {
    resolve(&state.settings, &state.music_folder)
}

/// Whether `/members` holds a marked pool, as the last look found it.
static LEGACY: LegacyAnswer = LegacyAnswer::new();

/// What a look at the old members folder found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegacyLook {
    /// It holds a marked pool (a marker with a token, or one an older Octo wrote).
    Marked,
    /// It is a folder with no marked pool in it: perhaps the mount point of a disk not mounted
    /// yet.
    FolderWithoutPool,
    /// Nothing (or a plain file) is there.
    Absent,
    /// It could not be read.
    Unknown,
}

/// Looks at the old members folder `root` now, on the calling thread.
pub(crate) fn look_at_legacy(root: &Path) -> LegacyLook {
    let pool = root.join(POOL_FOLDER);
    if matches!(
        read_marker_file_now(&pool, &pool.join(POOL_MARKER)),
        MarkerRead::Token(_) | MarkerRead::OldText
    ) {
        return LegacyLook::Marked;
    }
    match std::fs::metadata(root) {
        Ok(meta) if meta.is_dir() => LegacyLook::FolderWithoutPool,
        Ok(_) => LegacyLook::Absent,
        Err(e) if e.kind() == io::ErrorKind::NotFound => LegacyLook::Absent,
        Err(_) => LegacyLook::Unknown,
    }
}

/// Whether the old members folder holds a marked pool. Sync readers only read the answer; looks
/// run one at a time on a helper thread, from async code or a thread of their own. A true answer
/// sticks for good.
pub(crate) struct LegacyAnswer {
    in_use: AtomicBool,
    looking: AtomicBool,
}

/// Ends a look's turn when the look ends, or when it never ran.
struct LookTurn(&'static AtomicBool);

impl Drop for LookTurn {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl LegacyAnswer {
    pub(crate) const fn new() -> Self {
        LegacyAnswer {
            in_use: AtomicBool::new(false),
            looking: AtomicBool::new(false),
        }
    }

    /// The answer now, without touching the disk.
    pub(crate) fn in_use(&self) -> bool {
        self.in_use.load(Ordering::Acquire)
    }

    /// Looks at `root` once on a helper thread, waiting at most `limit`; a marked pool sets the
    /// answer for good, even when it is found after the wait. None when a look is still out or
    /// this one took longer. Blocks the calling thread for at most `limit`.
    pub(crate) fn refresh_now(&'static self, root: PathBuf, limit: Duration) -> Option<LegacyLook> {
        if self.looking.swap(true, Ordering::AcqRel) {
            return None;
        }
        let turn = LookTurn(&self.looking);
        look_within(limit, move || {
            let _turn = turn;
            let found = look_at_legacy(&root);
            if found == LegacyLook::Marked {
                self.in_use.store(true, Ordering::Release);
            }
            found
        })
    }

    /// [`Self::refresh_now`] on a blocking thread.
    pub(crate) async fn refresh(&'static self, root: PathBuf, limit: Duration) -> Option<LegacyLook> {
        tokio::task::spawn_blocking(move || self.refresh_now(root, limit))
            .await
            .ok()
            .flatten()
    }
}

/// Looks at `/members` again (unless it is known to hold a marked pool), within the folder look
/// limit. From async code: a member's placement, before the pool folder is resolved.
pub async fn refresh_legacy() {
    if !LEGACY.in_use() {
        LEGACY
            .refresh(
                PathBuf::from(LEGACY_MEMBERS_PATH),
                ProofTimes::default().check_within,
            )
            .await;
    }
}

/// Starts a look at `/members` on a thread of its own, waiting for nothing, so sync readers have
/// an answer as soon as the disk gives one.
pub fn start_legacy_look() {
    if LEGACY.in_use() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("octo-members-look".into())
        .spawn(|| {
            LEGACY.refresh_now(
                PathBuf::from(LEGACY_MEMBERS_PATH),
                ProofTimes::default().check_within,
            );
        });
}

/// Refreshes `answer` from `root` and says whether an `Auto` members folder may be saved now:
/// `root` holds a marked pool (the members folder is `root`), or nothing is there. A folder at
/// `root` with no marked pool may be a members disk not mounted yet, and a look that did not
/// answer tells nothing, so neither is saved.
pub(crate) async fn legacy_allows_pin(answer: &'static LegacyAnswer, root: PathBuf, limit: Duration) -> bool {
    match answer.refresh(root.clone(), limit).await {
        Some(LegacyLook::Marked | LegacyLook::Absent) => true,
        None if answer.in_use() => true,
        Some(LegacyLook::FolderWithoutPool) => {
            warn!(
                "FAMILY {} is a folder with no family pool in it; its disk may not be mounted yet, so the members folder is not saved until it is or the folder is gone",
                root.display()
            );
            false
        }
        Some(LegacyLook::Unknown) | None => {
            warn!(
                "FAMILY could not look at {} in time; the members folder is not saved yet",
                root.display()
            );
            false
        }
    }
}

// ------------------------------------------------------------------------------------------
// What the pages show
// ------------------------------------------------------------------------------------------

/// Whether members' music is next to the music folder or somewhere the owner chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum PlaceMode {
    NextToMusic,
    Custom,
}

/// Where members' music lives, as the dashboard and the Family page show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MembersPlace {
    pub mode: PlaceMode,
    pub path: String,
    /// How members' libraries get a pool song; None before the first link probe.
    pub link_mode: Option<LinkMode>,
    pub message: String,
}

/// A members folder named `.octo-family` sits next to the music; any other is the owner's own.
pub fn mode_of(path: &str) -> PlaceMode {
    if Path::new(path)
        .file_name()
        .is_some_and(|name| name == FAMILY_FOLDER)
    {
        PlaceMode::NextToMusic
    } else {
        PlaceMode::Custom
    }
}

/// The music folder of a members folder next to the music: its parent.
fn music_of(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Where members' music lives now, its words in `lang`. `skips_dot_folders` is Navidrome's
/// `IgnoreDotFolders`, when known.
pub fn place(state: &AppState, skips_dot_folders: Option<bool>, lang: Lang) -> MembersPlace {
    let path = members_path(state);
    let mode = mode_of(&path);
    let message = match mode {
        PlaceMode::NextToMusic => say_all(&next_to_music_message(&path, skips_dot_folders), lang),
        PlaceMode::Custom => custom_message(&path).render(lang),
    };
    MembersPlace {
        mode,
        link_mode: state.family.links(state),
        path,
        message,
    }
}

/// Sentences in `lang`, one space between them.
pub fn say_all(sentences: &[Words], lang: Lang) -> String {
    sentences
        .iter()
        .map(|words| words.render(lang))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What the owner reads about a members folder next to the music.
pub fn next_to_music_message(path: &str, skips_dot_folders: Option<bool>) -> Vec<Words> {
    let music = music_of(path);
    let mut message = vec![Words::new(key!("family.place.next_to_music")).arg("path", path)];
    let listed = std::fs::read_to_string(Path::new(&music).join(".ndignore"))
        .is_ok_and(|text| lists_family_folder(&text));
    if listed && skips_dot_folders == Some(false) {
        message.push(dot_folders_scanned());
    } else if !listed && skips_dot_folders != Some(true) {
        message.push(
            Words::new(key!("family.place.add_ignore_line"))
                .arg("line", NDIGNORE_LINE)
                .arg("file", format!("{music}/.ndignore")),
        );
    }
    message
}

/// Said when Navidrome scans folders whose names start with a dot.
fn dot_folders_scanned() -> Words {
    Words::new(key!("family.place.dot_folders_scanned"))
        .arg("line", NDIGNORE_LINE)
        .arg("file", ".ndignore")
}

/// What the owner reads about a members folder of their own choosing.
pub fn custom_message(path: &str) -> Words {
    Words::new(key!("family.place.custom")).arg("path", path)
}

/// What turning Family on adds to its answer: the mount advice for a folder of the owner's
/// choosing, and the `.ndignore` note when Navidrome scans folders whose names start with a dot.
pub fn turn_on_note(place: &MembersPlace, skips_dot_folders: Option<bool>) -> Option<Words> {
    match place.mode {
        PlaceMode::Custom => Some(custom_message(&place.path)),
        PlaceMode::NextToMusic if skips_dot_folders == Some(false) => Some(dot_folders_scanned()),
        PlaceMode::NextToMusic => None,
    }
}

/// `navidromeSkipsDotFolders` as the API answers it: `true`, `false` or `"unknown"`.
pub fn dot_folders_json(skips: Option<bool>) -> Value {
    skips.map_or_else(|| Value::String("unknown".into()), Value::Bool)
}

/// Navidrome's `Scanner.IgnoreDotFolders`, read through its admin settings page
/// (`/api/config/config`). None when Navidrome does not offer that page, refuses, or is slow.
pub async fn navidrome_skips_dot_folders(state: &AppState) -> Option<bool> {
    match tokio::time::timeout(NAVIDROME_CONFIG_WAIT, state.navidrome_admin.server_config()).await {
        Ok(Ok(config)) => dot_folder_setting(&config),
        _ => None,
    }
}

/// `config.Scanner.IgnoreDotFolders` in Navidrome's settings answer, as a bool or its text.
pub fn dot_folder_setting(answer: &Value) -> Option<bool> {
    fn field<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
        value
            .as_object()?
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }
    let config = field(answer, "config").unwrap_or(answer);
    match field(field(config, "Scanner")?, "IgnoreDotFolders")? {
        Value::Bool(on) => Some(*on),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

// ------------------------------------------------------------------------------------------
// Turning Family on
// ------------------------------------------------------------------------------------------

/// Where the owner asked members' music to live when turning Family on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// What `Family:MembersPath` says now.
    AsSet,
    /// Next to the music folder.
    NextToMusic,
    /// A full folder path.
    Folder(String),
}

/// Reads the enable body's `membersPath`: absent, `NextToMusic`, or a full folder path.
pub fn parse_choice(raw: Option<&str>) -> FamilyResult<Choice> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(Choice::AsSet);
    };
    if raw.eq_ignore_ascii_case(NEXT_TO_MUSIC_CHOICE) {
        return Ok(Choice::NextToMusic);
    }
    let path = raw.trim_end_matches('/');
    let plain = path
        .split('/')
        .skip(1)
        .all(|part| !part.is_empty() && part != "." && part != "..");
    if !raw.starts_with('/') || path.is_empty() || !plain || path.chars().any(char::is_control) {
        return Err(FamilyError::Invalid(
            Words::new(key!("family.place.bad_choice"))
                .arg("field", "membersPath")
                .arg("choice", NEXT_TO_MUSIC_CHOICE),
        ));
    }
    Ok(Choice::Folder(path.to_string()))
}

/// Settles where members' music lives as Family is turned on: the folder chosen (or the one
/// set), made and written to, then saved as `Family:MembersPath`. A folder next to the music
/// also gets its `.ndignore` line. Members who already have music keep their folder.
pub async fn settle(state: &AppState, choice: Choice) -> FamilyResult<String> {
    state.navidrome_identity.detect_music_folder(false).await;
    let current = members_path(state);
    let wanted = match choice {
        Choice::AsSet => current.clone(),
        Choice::NextToMusic => next_to_music(&music_root(&state.music_folder)),
        Choice::Folder(path) => path,
    };
    if wanted != current && state.family_store.has_personal_libraries() {
        return Err(FamilyError::Conflict(
            Words::new(key!("family.place.already_there")).arg("path", current),
        ));
    }
    check_writable(state, &wanted).await?;
    persist(state, &wanted)?;
    keep_out_of_library(state, &wanted).await;
    Ok(wanted)
}

/// For Family turned on outside the pages (`FAMILY_ENABLED`, `settings.json` by hand): an `Auto`
/// setting is saved as the folder in use, once Octo can write to it. Not while `/members` is a
/// folder with no marked pool in it (a late `/members` mount would otherwise pin the folder next to
/// the music for good).
pub async fn pin_at_start(state: &AppState) {
    if !state.settings.current().family.members_path_is_auto() {
        return;
    }
    if !legacy_allows_pin(
        &LEGACY,
        PathBuf::from(LEGACY_MEMBERS_PATH),
        ProofTimes::default().check_within,
    )
    .await
    {
        return;
    }
    state.navidrome_identity.detect_music_folder(false).await;
    let path = members_path(state);
    if let Err(e) = check_writable(state, &path).await {
        warn!("FAMILY members folder not saved yet: {e}");
        return;
    }
    if let Err(e) = persist(state, &path) {
        warn!("FAMILY members folder not saved: {e}");
        return;
    }
    keep_out_of_library(state, &path).await;
}

/// Adds the `.ndignore` line for a members folder next to the music through the placement gate.
/// A failure is logged; the pages then say to add the line by hand.
async fn keep_out_of_library(state: &AppState, path: &str) {
    if mode_of(path) != PlaceMode::NextToMusic {
        return;
    }
    let music = music_of(path);
    let gate = std::sync::Arc::clone(&state.placement_gate);
    let gate_inner = std::sync::Arc::clone(&gate);
    let folder = PathBuf::from(&music);
    let outcome = gate
        .run_root(|mut unlocked| async move {
            gate_inner
                .outer_loop(
                    &mut unlocked,
                    TargetSet::music_root(),
                    &GateCancel::none(),
                    &mut (),
                    |_locks, passes, ()| {
                        let folder = folder.clone();
                        let child_passes = passes.for_child();
                        Box::pin(async move {
                            tokio::task::spawn_blocking(move || {
                                ensure_ndignore_with_pass(&child_passes, &folder)
                            })
                            .await
                            .map_err(|err| Exit::Judge(err.into()))?
                            .map_err(Exit::from)
                        })
                    },
                )
                .await
        })
        .await;
    match outcome {
        LoopOutcome::Done(true) => info!("FAMILY added {NDIGNORE_LINE} to {music}/.ndignore"),
        LoopOutcome::Done(false) => {}
        LoopOutcome::GateClosed(wait) => {
            warn!(
                "FAMILY could not add {NDIGNORE_LINE} to {music}/.ndignore: {}",
                wait.line
            );
        }
        LoopOutcome::JudgedError(e) => {
            warn!("FAMILY could not add {NDIGNORE_LINE} to {music}/.ndignore: {e}");
        }
        LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {}
    }
}

/// Makes the folder and writes a probe file in it. Paths under `Target::MusicRoot` (such as
/// `<music>/.octo-family`) gate on `Target::MusicRoot` alone without escalating to `Target::Pool`
/// before the pool marker exists; standalone custom pool roots outside `Target::MusicRoot` run
/// the bootstrap writability check directly before `mark_pool()`.
async fn check_writable(state: &AppState, path: &str) -> FamilyResult<()> {
    let root = PathBuf::from(path);
    let music = music_root(&state.music_folder);
    let under_music = mode_of(path) == PlaceMode::NextToMusic
        || (!music.is_empty() && {
            let norm_root = gated_fs::normalize_lexical(&root);
            let norm_music = gated_fs::normalize_lexical(Path::new(&music));
            !norm_root.escaped && !norm_music.escaped && norm_root.path.starts_with(&norm_music.path)
        });
    if under_music {
        let gate = std::sync::Arc::clone(&state.placement_gate);
        let gate_inner = std::sync::Arc::clone(&gate);
        let outcome = gate
            .run_root(|mut unlocked| {
                let root = root.clone();
                async move {
                    gate_inner
                        .outer_loop(
                            &mut unlocked,
                            TargetSet::music_root(),
                            &GateCancel::none(),
                            &mut (),
                            |_locks, passes, ()| {
                                let root = root.clone();
                                let child_passes = passes.for_music_root_bootstrap();
                                Box::pin(async move {
                                    tokio::task::spawn_blocking(move || -> Result<(), GatedFsError> {
                                        let _ = gated_fs::create_dir_all(&child_passes, &root)?;
                                        #[cfg(unix)]
                                        let _ = gated_fs::set_mode(&child_passes, &root, 0o775);
                                        let probe = root.join(format!(
                                            ".octo-write-probe-{}",
                                            hex::encode(rand::random::<[u8; 6]>())
                                        ));
                                        let _ = gated_fs::write(&child_passes, &probe, b"octo")?;
                                        gated_fs::remove_file(&child_passes, &probe)
                                    })
                                    .await
                                    .map_err(|err| Exit::Judge(err.into()))?
                                    .map_err(Exit::from)
                                })
                            },
                        )
                        .await
                }
            })
            .await;
        return match outcome {
            LoopOutcome::Done(()) => Ok(()),
            LoopOutcome::GateClosed(wait) => {
                warn!("FAMILY members folder {path} not checked: {}", wait.line);
                Err(FamilyError::Conflict(super::pool::gate_closed_words(wait.target)))
            }
            LoopOutcome::JudgedError(e) => Err(writable_conflict(path, e)),
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => Err(FamilyError::Unavailable(Words::new(
                key!("family.place.stopping"),
            ))),
        };
    }

    let root_clone = root.clone();
    let written = tokio::task::spawn_blocking(move || check_writable_standalone_pool(&root_clone))
        .await
        .map_err(|e| writable_conflict(path, e))?;
    written.map_err(|e| writable_conflict(path, e))
}

/// Bootstraps standalone custom members folder writability before `mark_pool()` writes the pool
/// marker.
fn check_writable_standalone_pool(root: &Path) -> io::Result<()> {
    std::fs::create_dir_all(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o775))?;
    }
    let probe = root.join(format!(
        ".octo-write-probe-{}",
        hex::encode(rand::random::<[u8; 6]>())
    ));
    std::fs::write(&probe, b"octo")?;
    std::fs::remove_file(&probe)
}

fn writable_conflict(path: &str, err: impl std::fmt::Display) -> FamilyError {
    warn!("FAMILY Octo cannot write to the members folder {path}: {err}");
    FamilyError::Conflict(
        match mode_of(path) {
            PlaceMode::NextToMusic => Words::new(key!("family.place.not_writable_music")),
            PlaceMode::Custom => Words::new(key!("family.place.not_writable_custom")),
        }
        .arg("path", path),
    )
}

/// Saves `path` as `Family:MembersPath`.
fn persist(state: &AppState, path: &str) -> FamilyResult<()> {
    if state.settings.settings_path().is_some() {
        let mut section = IndexMap::new();
        section.insert("MembersPath".to_string(), Node::String(path.to_string()));
        let mut patch = IndexMap::new();
        patch.insert("Family".to_string(), Node::Object(section));
        state.settings_writer.merge(&patch, &[]).map_err(|e| {
            warn!("FAMILY Family:MembersPath could not be saved: {e}");
            FamilyError::Unavailable(Words::new(key!("family.enable.setting_not_saved")))
        })?;
        if let Err(e) = state.settings.reload_now() {
            warn!("FAMILY settings could not be read again: {e}");
        }
    }
    if state.settings.current().family.members_path.trim() == path {
        return Ok(());
    }
    if state.settings.settings_path().is_some() && state.settings.raw("Family:MembersPath").is_some() {
        if members_path(state) == path {
            warn!(
                "FAMILY Family:MembersPath in Octo's environment wins over settings.json; it names {path} today"
            );
            return Ok(());
        }
        return Err(FamilyError::Conflict(
            Words::new(key!("family.enable.set_in_environment"))
                .arg("setting", "Family:MembersPath")
                .arg("value", state.settings.current().family.members_path.clone())
                .arg("variable", "FAMILY__MEMBERSPATH"),
        ));
    }
    let mut settings = (*state.settings.current()).clone();
    settings.family.members_path = path.to_string();
    state.settings.set(settings);
    Ok(())
}

// ------------------------------------------------------------------------------------------
// .ndignore
// ------------------------------------------------------------------------------------------

/// Whether `.ndignore` text already keeps the members folder out.
fn lists_family_folder(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        let line = line.strip_prefix('/').unwrap_or(line);
        line == NDIGNORE_LINE || line == FAMILY_FOLDER
    })
}

/// Makes sure `<music_root>/.ndignore` has the [`NDIGNORE_LINE`] through `gated_fs`: the file is
/// made when missing, and the line is added at the end when absent; other lines stay in order.
/// The new file replaces the old one in one rename. True when the file changed.
pub(crate) fn ensure_ndignore_with_pass(passes: &PassSet, music_root: &Path) -> Result<bool, GatedFsError> {
    let file = music_root.join(".ndignore");
    let existing = match gated_fs::read_to_string(passes, &file) {
        Ok(text) => text,
        Err(err) if err.is_not_found() => String::new(),
        Err(err) => return Err(err),
    };
    if lists_family_folder(&existing) {
        return Ok(false);
    }
    let newline = if existing.contains("\r\n") { "\r\n" } else { "\n" };
    let mut text = existing;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push_str(newline);
    }
    text.push_str(NDIGNORE_LINE);
    text.push_str(newline);

    let temp = music_root.join(format!(
        ".ndignore.octo-{}",
        hex::encode(rand::random::<[u8; 6]>())
    ));
    let written = (|| -> Result<(), GatedFsError> {
        let (mut out, _made) = gated_fs::create(passes, &temp)?;
        out.write_all(text.as_bytes())
            .map_err(|source| GatedFsError::UnrootedIo {
                op: "write_all",
                path: temp.clone(),
                source,
            })?;
        out.sync_all().map_err(|source| GatedFsError::UnrootedIo {
            op: "sync_all",
            path: temp.clone(),
            source,
        })?;
        #[cfg(unix)]
        if let Ok(meta) = gated_fs::stat(passes, &file) {
            let _ = gated_fs::set_mode(passes, &temp, meta.mode);
        }
        let _ = gated_fs::rename(passes, &temp, &file)?;
        Ok(())
    })();
    if let Err(err) = written {
        if !err.as_root_file().is_some_and(RootFileError::is_lost_disk)
            && !matches!(err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
        {
            let _ = gated_fs::remove_file(passes, &temp);
        }
        return Err(err);
    }
    Ok(true)
}

// ------------------------------------------------------------------------------------------
// Links on cloud and network storage
// ------------------------------------------------------------------------------------------

/// What the owner reads when the members folder cannot keep links, and how to fix it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkHint {
    pub problem: Words,
    pub fix: Words,
}

impl LinkHint {
    /// The whole hint in `lang`: the problem, the fix, and that Family works either way.
    pub fn message(&self, lang: Lang) -> String {
        say_all(
            &[
                self.problem.clone(),
                self.fix.clone(),
                Words::new(key!("family.place.either_way")),
            ],
            lang,
        )
    }
}

/// The hint for the members folder at `path`, from the file system `/proc/mounts` names for it.
pub fn link_hint(path: &str) -> LinkHint {
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let real = std::fs::canonicalize(path)
        .map(|real| real.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string());
    link_hint_from(&mounts, &real)
}

/// [`link_hint`] over the text of a `/proc/mounts`.
pub fn link_hint_from(mounts: &str, path: &str) -> LinkHint {
    let (problem, fix) = match mount_type(mounts, Path::new(path)).as_deref() {
        Some("fuse.rclone") => (
            Words::new(key!("family.place.links_rclone_problem")),
            Words::new(key!("family.place.links_rclone_fix"))
                .arg("option", "--vfs-links")
                .arg("tool", "rclone"),
        ),
        Some("cifs" | "smb3" | "smbfs") => (
            Words::new(key!("family.place.links_share_problem")),
            Words::new(key!("family.place.links_share_fix")).arg("option", "mfsymlinks"),
        ),
        _ => (
            Words::new(key!("family.place.links_other_problem")),
            Words::new(key!("family.place.links_other_fix")),
        ),
    };
    LinkHint { problem, fix }
}

/// The file system type of the mount that holds `path`: the longest mount point above it.
pub fn mount_type(mounts: &str, path: &Path) -> Option<String> {
    mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let _source = fields.next()?;
            let point = unescape_mount(fields.next()?);
            let kind = fields.next()?;
            path.starts_with(&point).then(|| (point.len(), kind.to_string()))
        })
        .max_by_key(|(length, _)| *length)
        .map(|(_, kind)| kind)
}

/// A `/proc/mounts` field with its octal escapes (`\040` for a space) read back.
fn unescape_mount(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'\\'
            && at + 3 < bytes.len()
            && (b'0'..=b'3').contains(&bytes[at + 1])
            && bytes[at + 2..at + 4].iter().all(|b| (b'0'..=b'7').contains(b))
        {
            let code = (bytes[at + 1] - b'0') * 64 + (bytes[at + 2] - b'0') * 8 + (bytes[at + 3] - b'0');
            out.push(code);
            at += 4;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
#[path = "members_place_tests.rs"]
mod tests;
