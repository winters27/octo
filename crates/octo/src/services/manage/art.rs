//! Covers and artist pictures as Manage runs.
//!
//! A cover goes where each song's art comes from. Embedded front pictures are replaced. A
//! folder holding only this album gets `cover.jpg`, after every other cover-named image in it
//! moves to the run's trash, so none outranks the new picture. A folder shared with other
//! albums loses no sidecar, and its files without art get the picture embedded. Every picture a
//! run replaces is saved under `<data>/edit-runs/<run>/covers/` before its file changes; Undo
//! puts back what is still as the run left it. Each changed folder is committed through the
//! library's ingest door, with a new cover version on its songs and album in the same commit.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use octo_library::LibPath;
use octo_media::tags::{FRONT_COVER, TagError, TagFile, TagPicture};
use octo_store::{Store, WriteOptions};
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::artist_images::{self, write_synced};
use super::candidates::{self, Candidate, MOST_FOUND};
use super::copies;
use super::errors::{ManageError, octo_code};
use super::image_in::{self, Picture};
use super::inspect::{self, READ_ONLY, SongFacts, read_failed, visible_libs, writable};
use super::io::{Reopen, Tried, trash_targets, try_on_passes, waits_of};
use super::merge::{ARTIST_NOT_FOUND, artist_by_id};
use super::remove::TRASH_DIR;
use super::runs::ParkedItem;
use super::service::ManageService;
use crate::services::accounts::Principal;
use crate::services::family::pool::FamilyPool;
use crate::services::gate::tag_commit::{CommitError, commit_tags, new_run_id};
use crate::services::gate::{
    GateParts, GatedFsError, PassSet, Target, TargetSet, WakeTicket, gated_fs, library_read,
};
use crate::services::metadata::DeezerMetadataService;
use crate::services::own_library::cover_v::PREFERRED_STEMS;
use crate::services::own_library::id_moves::Origin;
use crate::services::own_library::ingest::{CoverBump, Ingest};
use crate::services::own_library::report::with_origin;

/// The longest side of a stored cover.
pub const COVER_MAX_PX: u32 = 3000;
/// The JPEG quality of a stored cover.
pub const COVER_QUALITY: u8 = 90;
/// How long replaced pictures are kept.
pub const COVER_KEEP_DAYS: u64 = 30;
/// The sidecar a cover run writes.
pub const COVER_NAME: &str = "cover.jpg";
/// The extensions of the sidecar images a cover run moves aside.
pub const SIDECAR_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp"];
/// The most songs of one album a cover run covers.
pub const MOST_COVER_SONGS: i64 = 5_000;

/// The same words as a run's other put-back items whose saved copy is gone, so the run's view
/// counts them in one line.
pub const SAVED_GONE: &str = super::runs::words::SAVED_GONE;
pub const NO_LIBRARY: &str = "Octo couldn't reach the library folder. Try again.";
pub const CHANGED_SINCE: &str = "Changed since";
pub const RUN_NOT_FOUND: &str = "That change was not found.";
pub const RUN_BUSY: &str = "That change is still running. Try again when it ends.";
pub const ALREADY_UNDONE: &str = "That change was already put back.";
pub const NOT_UNDOABLE: &str = "That change can't be put back.";

const NEW_PICTURE: &str = "new.jpg";
const ARTIST_PICTURE: &str = "artist.jpg";

/// `<data>/edit-runs/<run>/covers`.
pub fn covers_dir(data: &Path, run: &str) -> PathBuf {
    data.join("edit-runs").join(run).join("covers")
}

/// Whether what run `target` saved before it changed anything is still kept: a cover run's
/// `covers` folder, or the picture an artist picture run replaced. Age plays no part.
pub fn saved_kept(data: &Path, target: &str, plan: &ArtPlan) -> bool {
    let covers = covers_dir(data, target);
    match plan {
        ArtPlan::Cover { .. } => covers.is_dir(),
        ArtPlan::ArtistImage { had, .. } => !had || covers.join(ARTIST_PICTURE).is_file(),
        ArtPlan::UndoCover { .. } | ArtPlan::UndoArtistImage { .. } => true,
    }
}

/// The refusal of a put back whose saved copy is gone.
pub fn saved_gone() -> ManageError {
    ManageError::new(70, octo_code::SAVED_GONE, SAVED_GONE)
}

/// A path's bytes, as the library stores them.
pub fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

/// The path stored as `bytes`.
pub fn bytes_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(LibPath::from_bytes(bytes.to_vec()).to_os_string())
}

/// Sixteen lower-case hex digits over `bytes`.
pub fn short_hash(bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(bytes)[..8])
}

/// One folder a cover run touches.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtFolder {
    pub fk: i64,
    pub lib: i64,
    pub root: Vec<u8>,
    pub rel: Vec<u8>,
    /// Every present song in it is of the album being covered.
    pub exclusive: bool,
}

impl ArtFolder {
    pub fn dir(&self) -> PathBuf {
        bytes_path(&self.root).join(bytes_path(&self.rel))
    }

    /// Where this folder's moved sidecars go for run `run`.
    pub fn trash(&self, run: &str) -> PathBuf {
        bytes_path(&self.root)
            .join(TRASH_DIR)
            .join(run)
            .join(bytes_path(&self.rel))
    }
}

/// A song whose cover version a cover run changes, and its folder.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtSong {
    pub sk: i64,
    pub fk: Option<i64>,
}

/// What a cover or artist picture run does, kept as the run's `set_json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum ArtPlan {
    Cover {
        remove: bool,
        album: Option<i64>,
        songs: Vec<ArtSong>,
        folders: Vec<ArtFolder>,
    },
    ArtistImage {
        artist: String,
        remove: bool,
        had: bool,
        after: String,
    },
    UndoCover {
        target: String,
    },
    UndoArtistImage {
        target: String,
    },
}

/// Whether the run of `kind` with plan `set_json` is a cover or artist picture run, or the undo
/// of one: those are finished and put back by [`ManageService::finish_art`] and
/// [`ManageService::undo_art`].
pub fn handles(kind: &str, set_json: Option<&str>) -> bool {
    match kind {
        "cover" | "app_cover" | "artist_image" => true,
        "undo" => set_json
            .and_then(|text| serde_json::from_str::<ArtPlan>(text).ok())
            .is_some_and(|plan| matches!(plan, ArtPlan::UndoCover { .. } | ArtPlan::UndoArtistImage { .. })),
        _ => false,
    }
}

/// The cover-named images among `names`: a stem in `PREFERRED_STEMS` and a picture extension,
/// any case, sorted.
pub fn cover_sidecars(names: &[String]) -> Vec<String> {
    let mut found: Vec<String> = names
        .iter()
        .filter(|name| {
            let lower = name.to_ascii_lowercase();
            lower.rsplit_once('.').is_some_and(|(stem, ext)| {
                PREFERRED_STEMS.contains(&stem) && SIDECAR_EXTENSIONS.contains(&ext)
            })
        })
        .cloned()
        .collect();
    found.sort();
    found
}

/// One sidecar a cover run moved, and where to.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Moved {
    pub from: Vec<u8>,
    pub to: Vec<u8>,
}

/// What a cover run does in one folder that holds only its album, saved before it acts. No
/// moves means the folder had no cover sidecar.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FolderRecord {
    pub fk: i64,
    pub moved: Vec<Moved>,
    /// The `cover.jpg` the run wrote, when it set a cover.
    pub added: Option<Vec<u8>>,
    pub added_hash: String,
}

/// The file operations a cover run makes in a folder.
pub trait FolderFs {
    type Error: std::fmt::Display;
    fn names(&self, dir: &Path) -> Result<Vec<String>, Self::Error>;
    fn exists(&self, path: &Path) -> Result<bool, Self::Error>;
    fn make_dirs(&self, dir: &Path) -> Result<(), Self::Error>;
    fn rename(&self, from: &Path, to: &Path) -> Result<(), Self::Error>;
    fn write_atomic(&self, path: &Path, bytes: &[u8]) -> Result<(), Self::Error>;
    fn read(&self, path: &Path) -> Result<Vec<u8>, Self::Error>;
    fn remove(&self, path: &Path) -> Result<(), Self::Error>;
}

impl FolderFs for PassSet {
    type Error = GatedFsError;

    fn names(&self, dir: &Path) -> Result<Vec<String>, GatedFsError> {
        Ok(gated_fs::read_dir(self, dir)?
            .into_iter()
            .filter_map(|entry| entry.name.into_string().ok())
            .collect())
    }

    fn exists(&self, path: &Path) -> Result<bool, GatedFsError> {
        gated_fs::exists(self, path)
    }

    fn make_dirs(&self, dir: &Path) -> Result<(), GatedFsError> {
        gated_fs::create_dir_all(self, dir).map(|_| ())
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), GatedFsError> {
        gated_fs::rename(self, from, to).map(|_| ())
    }

    fn write_atomic(&self, path: &Path, bytes: &[u8]) -> Result<(), GatedFsError> {
        gated_fs::write_atomic(self, path, bytes).map(|_| ())
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>, GatedFsError> {
        gated_fs::read(self, path)
    }

    fn remove(&self, path: &Path) -> Result<(), GatedFsError> {
        gated_fs::remove_file(self, path)
    }
}

/// What run `run` will do in `folder`: move its cover-named images to the run's trash and, when
/// it sets a cover, write `cover.jpg`.
pub fn plan_folder<F: FolderFs>(
    fs: &F,
    run: &str,
    folder: &ArtFolder,
    set: bool,
    jpeg_hash: &str,
) -> Result<FolderRecord, F::Error> {
    let dir = folder.dir();
    let trash = folder.trash(run);
    let moved = cover_sidecars(&fs.names(&dir)?)
        .into_iter()
        .map(|name| Moved {
            from: path_bytes(&dir.join(&name)),
            to: path_bytes(&trash.join(&name)),
        })
        .collect();
    Ok(FolderRecord {
        fk: folder.fk,
        moved,
        added: set.then(|| path_bytes(&dir.join(COVER_NAME))),
        added_hash: if set { jpeg_hash.to_string() } else { String::new() },
    })
}

/// Carries out `record`. A sidecar already moved is left where it is, so a run that stopped
/// halfway can be finished.
pub fn act_folder<F: FolderFs>(fs: &F, record: &FolderRecord, jpeg: Option<&[u8]>) -> Result<(), F::Error> {
    for moved in &record.moved {
        let (from, to) = (bytes_path(&moved.from), bytes_path(&moved.to));
        if fs.exists(&from)? {
            if let Some(parent) = to.parent() {
                fs.make_dirs(parent)?;
            }
            fs.rename(&from, &to)?;
        }
    }
    if let (Some(added), Some(jpeg)) = (&record.added, jpeg) {
        fs.write_atomic(&bytes_path(added), jpeg)?;
    }
    Ok(())
}

/// Puts `record`'s folder back: the `cover.jpg` the run wrote goes when it is still that
/// picture, and each moved sidecar comes back unless something now has its name. Answers
/// whether the written cover had changed since.
pub fn undo_folder<F: FolderFs>(fs: &F, record: &FolderRecord) -> Result<bool, F::Error> {
    let mut changed_since = false;
    if let Some(added) = &record.added {
        let path = bytes_path(added);
        if fs.exists(&path)? {
            if short_hash(&fs.read(&path)?) == record.added_hash {
                fs.remove(&path)?;
            } else {
                changed_since = true;
            }
        }
    }
    for moved in &record.moved {
        let (from, to) = (bytes_path(&moved.from), bytes_path(&moved.to));
        if fs.exists(&to)? && !fs.exists(&from)? {
            fs.rename(&to, &from)?;
        }
    }
    Ok(changed_since)
}

/// `<covers>/folder-<fk>.json`.
pub fn folder_record_path(covers: &Path, fk: i64) -> PathBuf {
    covers.join(format!("folder-{fk}.json"))
}

pub fn load_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

pub fn save_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    write_synced(path, &serde_json::to_vec(value).map_err(io::Error::other)?)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedPicture {
    picture_type: u8,
    mime_type: String,
    description: String,
    file: String,
}

/// Saves the pictures item `pk` holds before its file changes: `<pk>-<n>.bin` each and
/// `<pk>.json` last. An item saved already keeps its first save, so a finished run still puts
/// back what was there before it started. Blocking.
pub fn save_pictures(covers: &Path, pk: i64, pictures: &[TagPicture]) -> io::Result<()> {
    let record = covers.join(format!("{pk}.json"));
    if record.is_file() {
        return Ok(());
    }
    let mut saved = Vec::with_capacity(pictures.len());
    for (n, picture) in pictures.iter().enumerate() {
        let file = format!("{pk}-{n}.bin");
        write_synced(&covers.join(&file), &picture.data)?;
        saved.push(SavedPicture {
            picture_type: picture.picture_type,
            mime_type: picture.mime_type.clone(),
            description: picture.description.clone(),
            file,
        });
    }
    save_json(&record, &saved)
}

/// The pictures [`save_pictures`] saved for item `pk`. Blocking.
pub fn load_pictures(covers: &Path, pk: i64) -> io::Result<Vec<TagPicture>> {
    let saved: Vec<SavedPicture> = serde_json::from_slice(&std::fs::read(covers.join(format!("{pk}.json")))?)
        .map_err(io::Error::other)?;
    saved
        .into_iter()
        .map(|picture| {
            Ok(TagPicture {
                picture_type: picture.picture_type,
                mime_type: picture.mime_type,
                description: picture.description,
                data: std::fs::read(covers.join(&picture.file))?,
            })
        })
        .collect()
}

/// The pictures a file holds after the run: with `new_front`, that JPEG as its front cover
/// first and every picture that is not a front cover kept; without, none.
pub fn pictures_after(old: &[TagPicture], new_front: Option<&[u8]>) -> Vec<TagPicture> {
    let Some(jpeg) = new_front else {
        return Vec::new();
    };
    let mut pictures = vec![TagPicture::front_cover(jpeg.to_vec(), "image/jpeg")];
    pictures.extend(
        old.iter()
            .filter(|picture| picture.picture_type != FRONT_COVER)
            .cloned(),
    );
    pictures
}

/// The hash of the picture a player shows for these pictures (the front cover, else the first);
/// empty for none.
pub fn front_hash(pictures: &[TagPicture]) -> String {
    let front = pictures
        .iter()
        .position(|picture| picture.picture_type == FRONT_COVER)
        .unwrap_or(0);
    pictures
        .get(front)
        .map(|picture| short_hash(&picture.data))
        .unwrap_or_default()
}

/// Whether a song is an item of a cover run: one with a picture inside always is (it is changed or
/// removed); otherwise a set cover goes inside it unless a cover image already sits beside it,
/// and an app's cover (`embed`) goes inside it even then.
pub fn takes_cover(has_picture: bool, beside_its_cover: bool, remove: bool, embed: bool) -> bool {
    has_picture || (!remove && (embed || !beside_its_cover))
}

/// The files one cover item writes, and the member files whose own libraries are told.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FamilyTargets {
    /// The file the item's pictures are read from first, then every other file that takes the
    /// same pictures. Never empty.
    pub write: Vec<PathBuf>,
    /// Member links and written copies other than the item itself.
    pub refresh: Vec<PathBuf>,
    /// Member copies left with their old art because their audio changed since they were made.
    pub left: usize,
}

/// What a cover item at `item` writes. A file outside the Family pool, and a member copy whose
/// audio changed since it was made, is written alone. A member's link writes the pool file it
/// names; a member's copy writes itself and the pool file; either way every other copy whose
/// audio still matches the pool file is written too, and every other link and written copy is
/// refreshed. Call it on a blocking thread, under passes over the music root and the pool.
pub fn family_targets(passes: &PassSet, family: Option<&FamilyPool>, item: &Path) -> FamilyTargets {
    let alone = || FamilyTargets {
        write: vec![item.to_path_buf()],
        ..FamilyTargets::default()
    };
    let Some(group) = family.and_then(|family| copies::expand_group(passes, family, item)) else {
        return alone();
    };
    let is_copy = group.copies.iter().any(|copy| copy == item);
    if is_copy && copies::diverged(passes, &group.pool, item) {
        return alone();
    }
    let mut targets = FamilyTargets::default();
    if is_copy {
        targets.write.push(item.to_path_buf());
    }
    targets.write.push(group.pool.clone());
    for copy in group.copies.iter().filter(|copy| copy.as_path() != item) {
        if copies::diverged(passes, &group.pool, copy) {
            targets.left += 1;
        } else {
            targets.write.push(copy.clone());
            targets.refresh.push(copy.clone());
        }
    }
    targets
        .refresh
        .extend(group.links.iter().filter(|link| link.as_path() != item).cloned());
    targets
}

/// The pictures of the file at `path`, read through `passes`.
fn read_pictures(passes: &PassSet, path: &Path) -> Result<Result<Vec<TagPicture>, String>, GatedFsError> {
    let mut reader = gated_fs::open_read(passes, path)?;
    Ok(library_read::open_tags_handle(path, &mut reader)
        .map(|file| file.pictures())
        .map_err(|error| error.to_string()))
}

/// Writes `pictures` into the file at `path` as run `run`. A closed or moved root goes back to
/// the gate to wait; any other refusal is the item's words.
fn write_pictures(
    passes: &PassSet,
    run: &str,
    path: &Path,
    pictures: &[TagPicture],
) -> Result<Result<(), String>, GatedFsError> {
    let mut apply = |file: &mut TagFile| -> Result<(), TagError> {
        file.set_pictures(pictures);
        Ok(())
    };
    match with_origin(Origin::run(run), || commit_tags(passes, run, path, &mut apply)) {
        Ok(_) | Err(CommitError::SavedNotListed(_)) => Ok(Ok(())),
        Err(CommitError::Gate(error)) if error.is_stale() || error.is_needs_gate() => Err(error),
        Err(error) => Ok(Err(error.to_string())),
    }
}

/// Removes the saved pictures of runs older than [`COVER_KEEP_DAYS`]: each run's `covers`
/// folder whose last change is older. A folder that cannot be removed now is tried again by the
/// next run. Blocking.
pub fn prune_saved(data: &Path, now: SystemTime) {
    let Ok(runs) = std::fs::read_dir(data.join("edit-runs")) else {
        return;
    };
    let keep = Duration::from_secs(COVER_KEEP_DAYS * 86_400);
    for run in runs.flatten() {
        let covers = run.path().join("covers");
        let old = std::fs::metadata(&covers)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > keep);
        if old {
            let _ = std::fs::remove_dir_all(&covers);
        }
    }
}

/// One file of a cover run, as the worker reads it.
struct Item {
    pk: i64,
    /// For the undo of a cover run, the target run's item.
    seq: i64,
    lib: i64,
    rel: Vec<u8>,
    /// For the undo of a cover run, the front picture's hash the target run left.
    undo_after: Option<String>,
}

enum ItemOp {
    Set(Arc<Vec<u8>>),
    Remove,
    /// Put back the pictures saved in this folder.
    PutBack(PathBuf),
}

enum ItemEnd {
    Done { before: Value, after: Value },
    Failed(String),
    ChangedSince,
}

struct NewRun {
    run: String,
    kind: &'static str,
    label: String,
    by: String,
    target: Option<String>,
    plan: ArtPlan,
}

struct NewItem {
    seq: i64,
    sk: Option<i64>,
    song_id: String,
    lib: i64,
    rel: Vec<u8>,
    stamp: String,
}

struct RunRow {
    state: String,
    label: String,
    undone_by: Option<String>,
    set_json: Option<String>,
    target: Option<String>,
}

struct LoadedRun {
    /// The run row's rowid: the run's own key among what waits on a closed root.
    key: i64,
    state: String,
    label: String,
    undone_by: Option<String>,
    plan: ArtPlan,
    items: Vec<Item>,
    roots: HashMap<i64, Vec<u8>>,
}

/// Why a step of an art run stopped short.
enum Halt {
    /// A root it needs is closed; the gate's ticket fires when the gate opens it again.
    Closed(Target, WakeTicket),
    /// The run's Stop, or Octo stopping.
    Stopped,
}

/// How one turn of an art run ended.
pub(crate) enum ArtEnd {
    /// The run is done.
    Ended,
    /// The run's Stop, or Octo stopping: the files it did not reach are left unchanged.
    Stopped,
    /// A root it needs is closed: the files it did not reach stay queued. `key` is the run's own
    /// key among what waits.
    Waits {
        key: i64,
        target: Target,
        ticket: WakeTicket,
    },
}

impl ArtEnd {
    /// The end of a turn whose last write was [`ManageService::end_run`]: `Ended` when that write
    /// ended the run, else `Stopped` (a Stop ended it first).
    fn ended(ended: bool) -> ArtEnd {
        if ended { ArtEnd::Ended } else { ArtEnd::Stopped }
    }
}

/// What a cover is set on: one song, or the present songs of one album in the admin's
/// libraries.
struct CoverTarget {
    album: Option<i64>,
    name: String,
    songs: Vec<SongFacts>,
    folders: Vec<ArtFolder>,
}

fn not_found_run() -> ManageError {
    ManageError::new(70, octo_code::RUN_NOT_FOUND, RUN_NOT_FOUND)
}

fn save_failed(error: io::Error) -> ManageError {
    ManageError::new(0, "", format!("Octo couldn't save the picture: {error}"))
}

fn front_of(after: &str) -> Option<String> {
    serde_json::from_str::<Value>(after)
        .ok()?
        .get("front")?
        .as_str()
        .map(str::to_string)
}

/// One try of `work` under fresh passes for `targets` ([`try_on_passes`]), which never parks:
/// Err with the halt when a root is closed or `cancel` fired, else what `work` answered, or the
/// words of a failure on a healthy disk.
async fn try_art<T, F>(
    gate: &GateParts,
    targets: TargetSet,
    cancel: &CancellationToken,
    work: F,
) -> Result<Result<T, String>, Halt>
where
    T: Send + 'static,
    F: Fn(&PassSet) -> Result<Result<T, String>, GatedFsError> + Send + Sync + 'static,
{
    match try_on_passes(gate, targets, cancel, work).await {
        Tried::Done(answer) => Ok(answer),
        Tried::Closed(target, ticket) => Err(Halt::Closed(target, ticket)),
        Tried::Stopped => Err(Halt::Stopped),
        Tried::Failed(error) => Ok(Err(error.to_string())),
    }
}

/// The steps of run `run` that are not one file (a folder's `seq` is `-fk`) already recorded,
/// so a run that goes on after a wait or a Stop never works one twice.
async fn handled_steps(store: &Store, run: &str) -> Result<BTreeSet<i64>, ManageError> {
    let run = run.to_string();
    store
        .read(move |conn| {
            let mut statement = conn.prepare("SELECT seq FROM edit_file WHERE run = ?1 AND sk IS NULL")?;
            statement.query_map([&run], |row| row.get(0))?.collect()
        })
        .await
        .map_err(read_failed)
}

/// The folders of `songs`. With `album`, a folder whose present songs are all of that album is
/// exclusive.
fn folders_of(
    conn: &Connection,
    songs: &[SongFacts],
    album: Option<i64>,
) -> rusqlite::Result<Vec<ArtFolder>> {
    let mut seen = BTreeSet::new();
    let mut folders = Vec::new();
    for song in songs {
        let Some(fk) = song.folder_fk else {
            continue;
        };
        if !seen.insert(fk) {
            continue;
        }
        let rel: Vec<u8> = conn.query_row("SELECT rel_path FROM folder WHERE fk = ?1", [fk], |row| {
            row.get(0)
        })?;
        let exclusive = match album {
            Some(ak) => !conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM song WHERE folder_fk = ?1 AND missing_since IS NULL \
                 AND album_fk IS NOT ?2)",
                params![fk, ak],
                |row| row.get::<_, bool>(0),
            )?,
            None => false,
        };
        folders.push(ArtFolder {
            fk,
            lib: song.lib,
            root: path_bytes(&song.root),
            rel,
            exclusive,
        });
    }
    Ok(folders)
}

/// The song with id `id`, else the album with id `id`, in `libs`.
fn read_target(
    conn: &Connection,
    id: &str,
    libs: &Option<Vec<i64>>,
) -> rusqlite::Result<Option<CoverTarget>> {
    if let Some(song) = inspect::song_by_id(conn, id, libs)? {
        let name: String = conn.query_row(
            "SELECT coalesce(title, '') FROM song WHERE sk = ?1",
            [song.sk],
            |row| row.get(0),
        )?;
        let folders = folders_of(conn, std::slice::from_ref(&song), None)?;
        return Ok(Some(CoverTarget {
            album: None,
            name,
            songs: vec![song],
            folders,
        }));
    }
    let Some(ak) = inspect::album_key(conn, id)? else {
        return Ok(None);
    };
    let songs = inspect::album_songs(conn, ak, libs, MOST_COVER_SONGS)?;
    if songs.is_empty() {
        return Ok(None);
    }
    let name: String = conn.query_row("SELECT name FROM album WHERE ak = ?1", [ak], |row| row.get(0))?;
    let folders = folders_of(conn, &songs, Some(ak))?;
    Ok(Some(CoverTarget {
        album: Some(ak),
        name,
        songs,
        folders,
    }))
}

/// Whether artist row `rk` is credited on a present song in `libs` (None: every library).
pub(crate) fn artist_seen(conn: &Connection, rk: i64, libs: &Option<Vec<i64>>) -> rusqlite::Result<bool> {
    if libs.is_none() {
        return Ok(true);
    }
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM song_artist sa JOIN song s ON s.sk = sa.sk \
         WHERE sa.rk = ?1 AND s.missing_since IS NULL AND {})",
        inspect::lib_clause("s", libs)
    );
    conn.query_row(&sql, [rk], |row| row.get(0))
}

fn insert_rows(
    conn: &Connection,
    new: &NewRun,
    plan: &str,
    items: &[NewItem],
    now: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO edit_run (run, kind, state, label, started_by, target_run, set_json, total, created_at, \
         started_at) VALUES (?1, ?2, 'running', ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
        params![
            new.run,
            new.kind,
            new.label,
            new.by,
            new.target,
            plan,
            items.len() as i64,
            now
        ],
    )?;
    let mut statement = conn.prepare(
        "INSERT INTO edit_file (run, seq, role, sk, song_id, lib, rel_path, stamp, state) \
         VALUES (?1, ?2, 'song', ?3, ?4, ?5, ?6, ?7, 'queued')",
    )?;
    for item in items {
        statement.execute(params![
            new.run,
            item.seq,
            item.sk,
            item.song_id,
            item.lib,
            item.rel,
            item.stamp
        ])?;
    }
    Ok(())
}

fn run_row(conn: &Connection, run: &str) -> rusqlite::Result<Option<RunRow>> {
    conn.query_row(
        "SELECT state, label, undone_by, set_json, target_run FROM edit_run WHERE run = ?1",
        [run],
        |row| {
            Ok(RunRow {
                state: row.get(0)?,
                label: row.get(1)?,
                undone_by: row.get(2)?,
                set_json: row.get(3)?,
                target: row.get(4)?,
            })
        },
    )
    .optional()
}

/// Run `run` with its queued files and the library roots.
async fn load_run(store: &Store, run: &str) -> Result<LoadedRun, ManageError> {
    let run = run.to_string();
    let read = store
        .read(move |conn| {
            let Some(row) = run_row(conn, &run)? else {
                return Ok(None);
            };
            let mut statement = conn.prepare(
                "SELECT f.pk, f.seq, f.lib, f.rel_path, t.after FROM edit_file f \
                 LEFT JOIN edit_file t ON t.pk = f.seq AND t.run = ?2 \
                 WHERE f.run = ?1 AND f.state = 'queued' AND f.sk IS NOT NULL ORDER BY f.seq",
            )?;
            let items = statement
                .query_map(params![run, row.target], |row| {
                    Ok(Item {
                        pk: row.get(0)?,
                        seq: row.get(1)?,
                        lib: row.get(2)?,
                        rel: row.get(3)?,
                        undo_after: row.get::<_, Option<String>>(4)?.as_deref().and_then(front_of),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut root_rows = conn.prepare("SELECT lib, root FROM library")?;
            let roots = root_rows
                .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)))?
                .collect::<rusqlite::Result<HashMap<_, _>>>()?;
            let key: i64 = conn.query_row("SELECT rowid FROM edit_run WHERE run = ?1", [&run], |row| {
                row.get(0)
            })?;
            Ok(Some((row, key, items, roots)))
        })
        .await
        .map_err(read_failed)?;
    let Some((row, key, items, roots)) = read else {
        return Err(not_found_run());
    };
    let plan = row
        .set_json
        .as_deref()
        .and_then(|text| serde_json::from_str::<ArtPlan>(text).ok())
        .ok_or_else(not_found_run)?;
    Ok(LoadedRun {
        key,
        state: row.state,
        label: row.label,
        undone_by: row.undone_by,
        plan,
        items,
        roots,
    })
}

/// The files of run `run` that were changed, as the items of its undo: `seq` names each one.
async fn done_items(store: &Store, run: &str) -> Result<Vec<NewItem>, ManageError> {
    let run = run.to_string();
    store
        .read(move |conn| {
            let mut statement = conn.prepare(
                "SELECT pk, sk, coalesce(song_id, ''), lib, rel_path, coalesce(stamp, '') FROM edit_file \
                 WHERE run = ?1 AND state = 'done' AND sk IS NOT NULL ORDER BY seq",
            )?;
            statement
                .query_map([&run], |row| {
                    Ok(NewItem {
                        seq: row.get(0)?,
                        sk: row.get(1)?,
                        song_id: row.get(2)?,
                        lib: row.get(3)?,
                        rel: row.get(4)?,
                        stamp: row.get(5)?,
                    })
                })?
                .collect()
        })
        .await
        .map_err(read_failed)
}

/// Ends item `pk` as `end`.
async fn end_item(store: &Store, pk: i64, end: ItemEnd, now: i64) -> Result<(), ManageError> {
    let (state, before, after, message, kind, changed) = match end {
        ItemEnd::Done { before, after } => (
            "done",
            Some(before.to_string()),
            Some(after.to_string()),
            None,
            None,
            1,
        ),
        ItemEnd::Failed(words) => ("failed", None, None, Some(words), Some("write"), 0),
        ItemEnd::ChangedSince => (
            "skipped",
            None,
            None,
            Some(CHANGED_SINCE.to_string()),
            Some("changed_since"),
            0,
        ),
    };
    store
        .write_with(WriteOptions { durable: true }, move |ctx| {
            ctx.execute(
                "UPDATE edit_file SET state = ?2, before = ?3, after = ?4, message = ?5, error_kind = ?6, \
                 changed = ?7, at = ?8 WHERE pk = ?1",
                params![pk, state, before, after, message, kind, changed, now],
            )?;
            Ok(())
        })
        .await
        .map_err(read_failed)
}

/// Records a step of run `run` that is not one file (a folder, an artist picture) as `state`
/// with `words`. The step counts in the run's `total`.
async fn note_step(
    store: &Store,
    run: &str,
    seq: i64,
    state: &'static str,
    kind: &'static str,
    words: String,
    now: i64,
) -> Result<(), ManageError> {
    let run = run.to_string();
    store
        .write_with(WriteOptions { durable: true }, move |ctx| {
            ctx.execute(
                "INSERT INTO edit_file (run, seq, role, state, message, error_kind, at) \
                 VALUES (?1, ?2, 'song', ?3, ?4, ?5, ?6)",
                params![run, seq, state, words, kind, now],
            )?;
            ctx.execute("UPDATE edit_run SET total = total + 1 WHERE run = ?1", [&run])?;
            Ok(())
        })
        .await
        .map_err(read_failed)
}

/// Records that a step of run `run` that is not one file (a folder's cover pictures, an artist
/// picture) changed something, once per `seq`: a done row with `changed = 1` and no song, so the
/// run counts a change and can be put back even when no song file changed. Its `sk` is NULL, so
/// the run's work and its put back never take it as a file.
pub(crate) fn insert_changed_step(conn: &Connection, run: &str, seq: i64, now: i64) -> rusqlite::Result<()> {
    let added = conn.execute(
        "INSERT INTO edit_file (run, seq, role, state, changed, at) \
         SELECT ?1, ?2, 'song', 'done', 1, ?3 \
         WHERE NOT EXISTS (SELECT 1 FROM edit_file WHERE run = ?1 AND seq = ?2 AND sk IS NULL AND state = 'done')",
        params![run, seq, now],
    )?;
    if added == 1 {
        conn.execute("UPDATE edit_run SET total = total + 1 WHERE run = ?1", [run])?;
    }
    Ok(())
}

/// [`insert_changed_step`] in its own durable write.
async fn note_changed(store: &Store, run: &str, seq: i64, now: i64) -> Result<(), ManageError> {
    let run = run.to_string();
    store
        .write_with(WriteOptions { durable: true }, move |ctx| {
            insert_changed_step(ctx, &run, seq, now)?;
            Ok(())
        })
        .await
        .map_err(read_failed)
}

/// The services `findCovers` asks.
pub struct CoverSources<'a> {
    pub deezer: &'a DeezerMetadataService,
    pub archive: &'a crate::services::cover_art::CoverArtArchiveLookup,
    pub music_brainz: &'a crate::services::fingerprint::MusicBrainzClient,
}

/// What `findCovers` answers: the covers, and the sources that could not be reached now.
pub struct FoundCovers {
    pub candidates: Vec<Value>,
    pub unreached: Vec<&'static str>,
}

/// One cover a source answered, before it gets its token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub url: String,
    pub source: &'static str,
    pub width: u32,
    pub height: u32,
}

/// The sources' names as the answer shows them.
pub const DEEZER: &str = "Deezer";
pub const COVER_ART_ARCHIVE: &str = "Cover Art Archive";
/// How many MusicBrainz release matches the Cover Art Archive is asked about.
pub const ARCHIVE_RELEASES: usize = 3;

/// A source's key in the answer (`sourceKey`).
pub fn source_key(source: &str) -> &'static str {
    if source == COVER_ART_ARCHIVE {
        "coverartarchive"
    } else {
        "deezer"
    }
}

/// Every list in order, each address once, at most [`MOST_FOUND`].
pub fn merge_found(lists: Vec<Vec<Found>>) -> Vec<Found> {
    let mut seen = std::collections::HashSet::new();
    lists
        .into_iter()
        .flatten()
        .filter(|found| seen.insert(found.url.clone()))
        .take(MOST_FOUND)
        .collect()
}

/// The `(release, release group)` ids of the best matches of a MusicBrainz release search, in
/// its order, at most [`ARCHIVE_RELEASES`].
pub fn release_ids(doc: &Value) -> Vec<(String, String)> {
    let Some(releases) = doc.get("releases").and_then(Value::as_array) else {
        return Vec::new();
    };
    releases
        .iter()
        .filter_map(|release| {
            let id = release.get("id")?.as_str()?.to_string();
            let group = release
                .get("release-group")
                .and_then(|group| group.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some((id, group))
        })
        .take(ARCHIVE_RELEASES)
        .collect()
}

impl ManageService {
    /// `findCovers`: covers for the album of `id` (an album or a song), each behind a token issued
    /// to `admin`; the answer never carries an address. The Cover Art Archive is asked by the
    /// album's own MusicBrainz release ids, or else by the best release matches of a MusicBrainz
    /// search, and Deezer by the album's names, both at once. The archive's covers come first;
    /// an address found twice is kept once. A source that could not be reached is named in
    /// `unreached`, and the other still answers.
    pub async fn find_covers(
        &self,
        principal: &Principal,
        admin: &str,
        sources: CoverSources<'_>,
        id: &str,
    ) -> Result<FoundCovers, ManageError> {
        let (found, unreached) = self.found_covers(visible_libs(principal), sources, id).await?;
        let now = self.parts.clock.now_ms();
        let item = id.trim().to_string();
        let candidates = found
            .into_iter()
            .map(|found| {
                let (source, width, height) = (found.source, found.width, found.height);
                let candidate = Candidate {
                    url: found.url,
                    item: item.clone(),
                    source: source.into(),
                    width,
                    height,
                };
                let token = self.candidates.issue(admin, candidate, now);
                json!({
                    "token": token,
                    "source": source,
                    "sourceKey": source_key(source),
                    "width": width,
                    "height": height,
                })
            })
            .collect();
        Ok(FoundCovers {
            candidates,
            unreached,
        })
    }

    /// The first cover the sources answer for the album of song `id` that Octo can fetch and
    /// read, as a JPEG of at most [`COVER_MAX_PX`], with its source's name; None when no source
    /// has one it can use.
    pub async fn first_cover(
        &self,
        sources: CoverSources<'_>,
        http: &reqwest::Client,
        id: &str,
    ) -> Result<Option<(Picture, &'static str)>, ManageError> {
        let (found, _) = self.found_covers(None, sources, id).await?;
        for found in found {
            let Ok(bytes) = candidates::fetch_capped(http, &found.url).await else {
                continue;
            };
            if let Ok(picture) = image_in::prepare(bytes, COVER_MAX_PX, COVER_QUALITY).await {
                return Ok(Some((picture, found.source)));
            }
        }
        Ok(None)
    }

    /// The covers both sources answer for the album of `id` in `libs` (None: every library),
    /// merged in order, and the sources that could not be reached.
    async fn found_covers(
        &self,
        libs: Option<Vec<i64>>,
        sources: CoverSources<'_>,
        id: &str,
    ) -> Result<(Vec<Found>, Vec<&'static str>), ManageError> {
        let store = self.library()?;
        let wanted = id.trim().to_string();
        let names = store
            .read(move |conn| {
                let ak = match inspect::album_key(conn, &wanted)? {
                    Some(ak) => Some(ak),
                    None => inspect::song_by_id(conn, &wanted, &libs)?.and_then(|song| song.album_fk),
                };
                let Some(ak) = ak else {
                    return Ok(None);
                };
                if inspect::album_songs(conn, ak, &libs, 1)?.is_empty() {
                    return Ok(None);
                }
                conn.query_row(
                    "SELECT name, album_artist, mbz_album_id, mbz_release_group_id FROM album WHERE ak = ?1",
                    [ak],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    },
                )
                .optional()
            })
            .await
            .map_err(read_failed)?;
        let Some((album, artist, release, group)) = names else {
            return Err(ManageError::new(
                70,
                octo_code::NOT_FOUND,
                inspect::ALBUM_NOT_FOUND,
            ));
        };
        let query = format!("{artist} {album}").trim().to_string();
        // The archive's covers, and whether any ask of it failed. A failed ask does not drop the
        // covers the other asks found.
        let archive = async {
            let pairs = if release.trim().is_empty() && group.trim().is_empty() {
                match sources.music_brainz.search_releases(&artist, &album).await {
                    Ok(doc) => doc.as_ref().map(release_ids).unwrap_or_default(),
                    Err(_) => return (Vec::new(), true),
                }
            } else {
                vec![(release.trim().to_string(), group.trim().to_string())]
            };
            let (mut urls, mut failed) = (Vec::new(), false);
            for (release, group) in pairs {
                match sources.archive.front_address(Some(&release), Some(&group)).await {
                    Ok(Some(url)) => urls.push(url),
                    Ok(None) => {}
                    Err(_) => failed = true,
                }
            }
            (urls, failed)
        };
        let (deezer, (archive, archive_failed)) =
            tokio::join!(sources.deezer.release_covers_checked(&query), archive);
        let mut unreached = Vec::new();
        // The archive's thumbnails name no size; the answer says 0 for "not known".
        let archive: Vec<Found> = archive
            .into_iter()
            .map(|url| Found {
                url,
                source: COVER_ART_ARCHIVE,
                width: 0,
                height: 0,
            })
            .collect();
        if archive_failed {
            unreached.push(COVER_ART_ARCHIVE);
        }
        let deezer: Vec<Found> = match deezer {
            Some(found) => found
                .into_iter()
                .map(|(_, _, url)| {
                    let (width, height) = candidates::size_from_url(&url);
                    Found {
                        url,
                        source: DEEZER,
                        width,
                        height,
                    }
                })
                .collect(),
            None => {
                unreached.push(DEEZER);
                Vec::new()
            }
        };
        Ok((merge_found(vec![archive, deezer]), unreached))
    }

    /// The cover behind `token`, fetched from the address the server kept, as a JPEG of at most
    /// `max_side` px. With `item`, the token must have been issued for that id.
    pub async fn cover_candidate(
        &self,
        admin: &str,
        http: &reqwest::Client,
        token: &str,
        item: Option<&str>,
        max_side: u32,
    ) -> Result<Picture, ManageError> {
        let candidate = self
            .candidates
            .get(admin, token, item, self.parts.clock.now_ms())?;
        let bytes = candidates::fetch_capped(http, &candidate.url).await?;
        image_in::prepare(bytes, max_side, COVER_QUALITY).await
    }

    /// `setCover`: a `cover` run that sets `picture` on the song or album `id`.
    pub async fn set_cover(
        self: &Arc<Self>,
        principal: &Principal,
        by: &str,
        id: &str,
        picture: Picture,
    ) -> Result<String, ManageError> {
        self.start_cover(visible_libs(principal), "cover", by, id, Some(picture))
            .await
    }

    /// `removeCover`: a `cover` run that removes the cover of the song or album `id`.
    pub async fn remove_cover(
        self: &Arc<Self>,
        principal: &Principal,
        by: &str,
        id: &str,
    ) -> Result<String, ManageError> {
        self.start_cover(visible_libs(principal), "cover", by, id, None)
            .await
    }

    /// An app's `cover` in Octo mode: an `app_cover` run that puts `picture` inside song `id`,
    /// even when a cover image sits beside it, as the app's own cover action always did.
    pub async fn set_app_cover(
        self: &Arc<Self>,
        by: &str,
        id: &str,
        picture: Picture,
    ) -> Result<String, ManageError> {
        self.start_cover(None, "app_cover", by, id, Some(picture)).await
    }

    /// A `kind` run (`cover` or `app_cover`) over `id` in `libs` (None: every library).
    async fn start_cover(
        self: &Arc<Self>,
        libs: Option<Vec<i64>>,
        kind: &'static str,
        by: &str,
        id: &str,
        picture: Option<Picture>,
    ) -> Result<String, ManageError> {
        let store = self.library()?;
        let pool = self.pool_dir();
        let wanted = id.trim().to_string();
        let read = store
            .read(move |conn| {
                let Some(target) = read_target(conn, &wanted, &libs)? else {
                    return Ok(None);
                };
                Ok(Some((target, inspect::roots_of(conn, pool.as_deref())?)))
            })
            .await
            .map_err(read_failed)?;
        let Some((target, roots)) = read else {
            return Err(ManageError::new(
                70,
                octo_code::NOT_FOUND,
                inspect::ALBUM_NOT_FOUND,
            ));
        };
        let checked = target.songs.clone();
        let read_only = tokio::task::spawn_blocking(move || {
            checked
                .iter()
                .any(|song| writable(song, &roots) == Err(READ_ONLY))
        })
        .await
        .map_err(read_failed)?;
        if read_only {
            return Err(ManageError::new(10, octo_code::READ_ONLY, READ_ONLY));
        }
        let remove = picture.is_none();
        let embed = kind == "app_cover";
        let exclusive: BTreeSet<i64> = target
            .folders
            .iter()
            .filter(|folder| folder.exclusive)
            .map(|folder| folder.fk)
            .collect();
        let items: Vec<NewItem> = target
            .songs
            .iter()
            .filter(|song| {
                let beside_its_cover = song.folder_fk.is_some_and(|fk| exclusive.contains(&fk));
                takes_cover(song.has_cover_art, beside_its_cover, remove, embed)
            })
            .enumerate()
            .map(|(seq, song)| NewItem {
                seq: seq as i64,
                sk: Some(song.sk),
                song_id: song.id.clone(),
                lib: song.lib,
                rel: song
                    .rel_path
                    .clone()
                    .unwrap_or_else(|| song.last_rel_path.clone()),
                stamp: song.stamp(),
            })
            .collect();
        let run = new_run_id();
        if let Some(picture) = picture {
            let saved = covers_dir(&self.parts.data_dir, &run).join(NEW_PICTURE);
            tokio::task::spawn_blocking(move || write_synced(&saved, &picture.jpeg))
                .await
                .map_err(read_failed)?
                .map_err(save_failed)?;
        }
        let label = if remove {
            format!("Remove cover of {}", target.name)
        } else if embed {
            format!("Cover of {} from an app", target.name)
        } else {
            format!("Cover of {}", target.name)
        };
        let plan = ArtPlan::Cover {
            remove,
            album: target.album,
            songs: target
                .songs
                .iter()
                .map(|song| ArtSong {
                    sk: song.sk,
                    fk: song.folder_fk,
                })
                .collect(),
            folders: target.folders,
        };
        self.insert_art_run(
            &store,
            NewRun {
                run: run.clone(),
                kind,
                label,
                by: by.to_string(),
                target: None,
                plan,
            },
            items,
        )
        .await?;
        self.spawn_art(run.clone());
        Ok(run)
    }

    /// `setArtistImage` with a picture, `removeArtistImage` without: an `artist_image` run over
    /// an artist the caller sees (a song crediting it in one of the caller's libraries); any other
    /// artist answers not found, as one with no row does.
    pub async fn set_artist_image(
        self: &Arc<Self>,
        principal: &Principal,
        by: &str,
        id: &str,
        picture: Option<Picture>,
    ) -> Result<String, ManageError> {
        let store = self.library()?;
        // One art run at a time: a put back of the same picture never runs beside this.
        let _one = self.art_runs.lock().await;
        let (wanted, libs) = (id.trim().to_string(), visible_libs(principal));
        let artist = store
            .read(move |conn| {
                let Some(artist) = artist_by_id(conn, &wanted)? else {
                    return Ok(None);
                };
                Ok(artist_seen(conn, artist.rk, &libs)?.then_some(artist))
            })
            .await
            .map_err(read_failed)?
            .filter(|artist| artist_images::valid_id(&artist.id))
            .ok_or_else(|| ManageError::new(70, octo_code::NOT_FOUND, ARTIST_NOT_FOUND))?;
        let run = new_run_id();
        let remove = picture.is_none();
        let path = artist_images::image_path(&self.parts.data_dir, &artist.id);
        let had = tokio::task::spawn_blocking(move || path.is_file())
            .await
            .map_err(read_failed)?;
        let label = if remove {
            format!("Remove picture of {}", artist.name)
        } else {
            format!("Picture of {}", artist.name)
        };
        // The run row comes first, so a picture changed by a run that stopped halfway can still
        // be put back.
        self.insert_art_run(
            &store,
            NewRun {
                run: run.clone(),
                kind: "artist_image",
                label,
                by: by.to_string(),
                target: None,
                plan: ArtPlan::ArtistImage {
                    artist: artist.id.clone(),
                    remove,
                    had,
                    after: String::new(),
                },
            },
            Vec::new(),
        )
        .await?;
        let (data, covers, artist_id) = (
            self.parts.data_dir.clone(),
            covers_dir(&self.parts.data_dir, &run),
            artist.id.clone(),
        );
        let changed = tokio::task::spawn_blocking(move || -> io::Result<String> {
            let path = artist_images::image_path(&data, &artist_id);
            if had {
                write_synced(&covers.join(ARTIST_PICTURE), &std::fs::read(&path)?)?;
            }
            match &picture {
                Some(picture) => artist_images::store(&data, &artist_id, &picture.jpeg)?,
                None => {
                    if had {
                        std::fs::remove_file(&path)?;
                    }
                }
            }
            Ok(artist_images::current_version(&data, &artist_id).unwrap_or_default())
        })
        .await
        .map_err(read_failed)?;
        let now = self.parts.clock.now_ms();
        let after = match changed {
            Ok(after) => after,
            Err(error) => {
                note_step(
                    &store,
                    &run,
                    0,
                    "failed",
                    "write",
                    format!("Octo couldn't save the picture: {error}"),
                    now,
                )
                .await?;
                self.end_run(&store, &run, None).await?;
                return Err(save_failed(error));
            }
        };
        let plan = serde_json::to_string(&ArtPlan::ArtistImage {
            artist: artist.id,
            remove,
            had,
            after,
        })
        .map_err(read_failed)?;
        let id = run.clone();
        store
            .write_with(WriteOptions { durable: true }, move |ctx| {
                ctx.execute(
                    "UPDATE edit_run SET set_json = ?2 WHERE run = ?1",
                    params![id, plan],
                )?;
                // The picture changed (a removal of no picture changes nothing): the run counts
                // one change, so it can be put back.
                if had || !remove {
                    insert_changed_step(ctx, &id, 0, now)?;
                }
                Ok(())
            })
            .await
            .map_err(read_failed)?;
        self.end_run(&store, &run, None).await?;
        Ok(run)
    }

    /// Whether run `run` is a cover or artist picture run, or the undo of one: those are put
    /// back and finished here, not by the run engine.
    pub async fn is_art_run(&self, run: &str) -> Result<bool, ManageError> {
        let store = self.library()?;
        let run = run.trim().to_string();
        let found = store
            .read(move |conn| {
                conn.query_row(
                    "SELECT kind, set_json FROM edit_run WHERE run = ?1",
                    [&run],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .optional()
            })
            .await
            .map_err(read_failed)?;
        Ok(found.is_some_and(|(kind, set_json)| handles(&kind, set_json.as_deref())))
    }

    /// Puts back the cover or artist picture run `target` as a new `undo` run.
    pub async fn undo_art(self: &Arc<Self>, by: &str, target: &str) -> Result<String, ManageError> {
        let store = self.library()?;
        let loaded = load_run(&store, target).await?;
        if matches!(loaded.state.as_str(), "queued" | "running") {
            return Err(ManageError::new(10, octo_code::RUN_BUSY, RUN_BUSY));
        }
        if loaded.undone_by.is_some() {
            return Err(ManageError::new(10, octo_code::BAD_PARAM, ALREADY_UNDONE));
        }
        let (data, wanted, plan) = (
            self.parts.data_dir.clone(),
            target.to_string(),
            loaded.plan.clone(),
        );
        let kept = tokio::task::spawn_blocking(move || saved_kept(&data, &wanted, &plan))
            .await
            .map_err(read_failed)?;
        if !kept {
            return Err(saved_gone());
        }
        let run = new_run_id();
        let label = format!("Undo: {}", loaded.label);
        match loaded.plan {
            ArtPlan::Cover { .. } => {
                let items = done_items(&store, target).await?;
                let new = NewRun {
                    run: run.clone(),
                    kind: "undo",
                    label,
                    by: by.to_string(),
                    target: Some(target.to_string()),
                    plan: ArtPlan::UndoCover {
                        target: target.to_string(),
                    },
                };
                self.insert_art_run(&store, new, items).await?;
                self.spawn_art(run.clone());
                Ok(run)
            }
            ArtPlan::ArtistImage {
                artist, had, after, ..
            } => {
                let _one = self.art_runs.lock().await;
                let new = NewRun {
                    run: run.clone(),
                    kind: "undo",
                    label,
                    by: by.to_string(),
                    target: Some(target.to_string()),
                    plan: ArtPlan::UndoArtistImage {
                        target: target.to_string(),
                    },
                };
                self.insert_art_run(&store, new, Vec::new()).await?;
                let (data, saved) = (
                    self.parts.data_dir.clone(),
                    covers_dir(&self.parts.data_dir, target).join(ARTIST_PICTURE),
                );
                let put_back = tokio::task::spawn_blocking(move || -> io::Result<bool> {
                    if artist_images::current_version(&data, &artist).unwrap_or_default() != after {
                        return Ok(false);
                    }
                    let path = artist_images::image_path(&data, &artist);
                    if had {
                        artist_images::store(&data, &artist, &std::fs::read(&saved)?)?;
                    } else if path.is_file() {
                        std::fs::remove_file(&path)?;
                    }
                    Ok(true)
                })
                .await
                .map_err(read_failed)?;
                let now = self.parts.clock.now_ms();
                match put_back {
                    Ok(true) => {}
                    Ok(false) => {
                        note_step(
                            &store,
                            &run,
                            0,
                            "skipped",
                            "changed_since",
                            CHANGED_SINCE.to_string(),
                            now,
                        )
                        .await?
                    }
                    Err(_) => {
                        note_step(&store, &run, 0, "failed", "write", SAVED_GONE.to_string(), now).await?
                    }
                }
                self.end_run(&store, &run, Some(target)).await?;
                Ok(run)
            }
            ArtPlan::UndoCover { .. } | ArtPlan::UndoArtistImage { .. } => {
                Err(ManageError::new(10, octo_code::BAD_PARAM, NOT_UNDOABLE))
            }
        }
    }

    /// Finishes cover run `run` after it was interrupted or stopped: its files still queued are
    /// done, and folders it already changed are left as they are.
    pub async fn finish_art(self: &Arc<Self>, run: &str) -> Result<String, ManageError> {
        let store = self.library()?;
        let loaded = load_run(&store, run).await?;
        match loaded.state.as_str() {
            "queued" | "running" => return Err(ManageError::new(10, octo_code::RUN_BUSY, RUN_BUSY)),
            "interrupted" | "cancelled" | "partial" => {}
            _ => return Ok(run.to_string()),
        }
        let id = run.to_string();
        store
            .write_with(WriteOptions { durable: true }, move |ctx| {
                // The files a Stop left unchanged are queued again.
                ctx.execute(
                    "UPDATE edit_file SET state = 'queued' WHERE run = ?1 AND state = 'cancelled' AND sk IS NOT NULL",
                    [&id],
                )?;
                ctx.execute("UPDATE edit_run SET state = 'running', stop = 0, finished_at = NULL WHERE run = ?1", [&id])?;
                Ok(())
            })
            .await
            .map_err(read_failed)?;
        // The Stop that ended the run is not the new turn's: it starts with a fresh one.
        self.engine.stops.lock().remove(run);
        self.spawn_art(run.to_string());
        Ok(run.to_string())
    }

    async fn insert_art_run(
        &self,
        store: &Store,
        new: NewRun,
        items: Vec<NewItem>,
    ) -> Result<(), ManageError> {
        let now = self.parts.clock.now_ms();
        let plan = serde_json::to_string(&new.plan).map_err(read_failed)?;
        store
            .write_with(WriteOptions { durable: true }, move |ctx| {
                insert_rows(ctx, &new, &plan, &items, now)?;
                Ok(())
            })
            .await
            .map_err(read_failed)
    }

    /// The one place an art run's row takes an end state: `running` becomes `done`, and with
    /// `undone` the put back's target is marked undone in the same write. The update is guarded on
    /// `state = 'running'`, so a run a Stop already ended (`cancelled`) keeps that state and
    /// marks no target. Art runs never write `partial` or `cancelled` themselves: a Stop is
    /// `RunEngine::cancel`'s write. Answers whether this write ended the run.
    async fn end_run(&self, store: &Store, run: &str, undone: Option<&str>) -> Result<bool, ManageError> {
        let (run, undone, now) = (
            run.to_string(),
            undone.map(str::to_string),
            self.parts.clock.now_ms(),
        );
        let ended = store
            .write_with(WriteOptions { durable: true }, move |ctx| {
                let ended = ctx.execute(
                    "UPDATE edit_run SET state = 'done', finished_at = ?2 WHERE run = ?1 AND state = 'running'",
                    params![run, now],
                )? == 1;
                if ended && let Some(target) = undone {
                    ctx.execute("UPDATE edit_run SET undone_by = ?1 WHERE run = ?2", params![run, target])?;
                }
                Ok(ended)
            })
            .await
            .map_err(read_failed);
        self.engine.changed();
        ended
    }

    /// Lets go of run `run`'s Stop once it fired, so the engine keeps no stop for a run that
    /// ended. A Stop that has not fired is kept: it may be a Finish's fresh one.
    fn forget_stop(&self, run: &str) {
        let mut stops = self.engine.stops.lock();
        if stops.get(run).is_some_and(CancellationToken::is_cancelled) {
            stops.remove(run);
        }
    }

    /// Works cover run `run` on its own task. A run that waits on a closed root is set aside
    /// ([`ManageService::wait_for_root`]). A run that ended lets go of its Stop; a stopped one
    /// lets go of the Stop that fired, so a Finish starts it with a fresh one.
    fn spawn_art(self: &Arc<Self>, run: String) {
        let service = Arc::clone(self);
        tokio::spawn(async move {
            match service.work_art(&run).await {
                Ok(ArtEnd::Waits { key, target, ticket }) => service.wait_for_root(run, key, target, ticket),
                Ok(ArtEnd::Ended) => {
                    service.engine.stops.lock().remove(&run);
                }
                Ok(ArtEnd::Stopped) => {
                    service.forget_stop(&run);
                    service.engine.changed();
                }
                Err(error) => {
                    service.forget_stop(&run);
                    service.engine.changed();
                    tracing::warn!(run = %run, "a cover run stopped: {}", error.message);
                }
            }
        });
    }

    /// Sets run `run` aside on closed `target`: the run row says why it waits
    /// ([`super::runs::RunEngine::waiting_words`]), and one task of its own waits on the gate's
    /// ticket, the run's Stop or Octo stopping, holding no request, no engine turn and no art
    /// lock. When the gate opens the root and the run was not stopped, the run goes on from the
    /// files it did not reach.
    fn wait_for_root(self: &Arc<Self>, run: String, key: i64, target: Target, ticket: WakeTicket) {
        let why = waits_of(target, self.active_family().is_some());
        let stop = self.engine.stop_token(&run);
        {
            let mut parked = self.engine.parked.lock();
            // Checked under the lock `RunEngine::cancel`'s `unpark_run` takes: a Stop that landed
            // since the run's turn ended is seen here, and the run is never set aside again.
            if stop.is_cancelled() {
                drop(parked);
                self.forget_stop(&run);
                return;
            }
            parked.runs.entry(run.clone()).or_default().insert(target);
            parked.items.insert(
                -key,
                ParkedItem {
                    run: run.clone(),
                    target,
                    why,
                },
            );
        }
        self.engine.changed();
        let (service, reopen) = (Arc::downgrade(self), Reopen::new(ticket));
        tokio::spawn(async move {
            // A Stop wins over a root that opened at the same moment.
            let opened = tokio::select! {
                biased;
                () = stop.cancelled() => false,
                () = reopen.0.wait() => true,
            };
            let Some(service) = service.upgrade() else {
                return;
            };
            if opened && !stop.is_cancelled() {
                service.engine.unpark_run(&run);
                service.engine.changed();
                service.spawn_art(run);
            } else {
                // `RunEngine::cancel` already took a stopped run out of what waits, and a Finish
                // since may have set it aside again; only a shutdown leaves the entry here.
                if service.engine.lifetime.is_cancelled() {
                    service.engine.unpark_run(&run);
                }
                service.forget_stop(&run);
                service.engine.changed();
            }
        });
    }

    /// Works cover run `run` (or its undo) as far as it can: to its end, to its Stop, or to a
    /// closed root, where the files it did not reach stay queued. The art lock is let go before
    /// it answers, so nothing waits on a closed root while holding it.
    pub(crate) async fn work_art(self: &Arc<Self>, run: &str) -> Result<ArtEnd, ManageError> {
        let _one = self.art_runs.lock().await;
        let store = self.library()?;
        let data = self.parts.data_dir.clone();
        tokio::task::spawn_blocking(move || prune_saved(&data, SystemTime::now()))
            .await
            .map_err(read_failed)?;
        let loaded = load_run(&store, run).await?;
        // The run's Stop, a child of Octo's lifetime: manageStop and a shutdown both end a try.
        let cancel = self.engine.stop_token(run);
        // A Stop that landed while this turn waited for the art lock already ended the run.
        if loaded.state != "running" || cancel.is_cancelled() {
            return Ok(ArtEnd::Stopped);
        }
        match loaded.plan.clone() {
            ArtPlan::Cover {
                remove,
                album,
                songs,
                folders,
            } => {
                let covers = covers_dir(&self.parts.data_dir, run);
                let jpeg = if remove {
                    None
                } else {
                    let path = covers.join(NEW_PICTURE);
                    let bytes = tokio::task::spawn_blocking(move || std::fs::read(path))
                        .await
                        .map_err(read_failed)?
                        .map_err(|_| ManageError::new(0, "", SAVED_GONE))?;
                    Some(Arc::new(bytes))
                };
                if album.is_some()
                    && let Some(halt) = self
                        .folder_phase(&store, run, &cancel, &covers, &folders, jpeg.clone())
                        .await?
                {
                    return Ok(self.halted(&loaded, &folders, &songs, album, &[], halt).await);
                }
                let op = match jpeg {
                    Some(jpeg) => ItemOp::Set(jpeg),
                    None => ItemOp::Remove,
                };
                let (members, halt) = self
                    .item_phase(&store, run, &cancel, &covers, &loaded, &op)
                    .await?;
                if let Some(halt) = halt {
                    return Ok(self
                        .halted(&loaded, &folders, &songs, album, &members, halt)
                        .await);
                }
                self.commit_folders(&folders, &songs, album).await;
                self.refresh_members(&members).await;
                Ok(ArtEnd::ended(self.end_run(&store, run, None).await?))
            }
            ArtPlan::UndoCover { target } => {
                let ArtPlan::Cover {
                    album,
                    songs,
                    folders,
                    ..
                } = load_run(&store, &target).await?.plan
                else {
                    return Err(not_found_run());
                };
                let saved = covers_dir(&self.parts.data_dir, &target);
                if album.is_some()
                    && let Some(halt) = self
                        .undo_folder_phase(&store, run, &cancel, &saved, &folders)
                        .await?
                {
                    return Ok(self.halted(&loaded, &folders, &songs, album, &[], halt).await);
                }
                let op = ItemOp::PutBack(saved.clone());
                let (members, halt) = self
                    .item_phase(&store, run, &cancel, &saved, &loaded, &op)
                    .await?;
                if let Some(halt) = halt {
                    return Ok(self
                        .halted(&loaded, &folders, &songs, album, &members, halt)
                        .await);
                }
                self.commit_folders(&folders, &songs, album).await;
                self.refresh_members(&members).await;
                Ok(ArtEnd::ended(self.end_run(&store, run, Some(&target)).await?))
            }
            ArtPlan::ArtistImage { .. } | ArtPlan::UndoArtistImage { .. } => Ok(ArtEnd::Ended),
        }
    }

    /// A cover run's turn that stopped short. The member libraries of the files it wrote are told
    /// now. A stopped run also commits its folders, as its end would; a run that waits commits
    /// them at its end, since a folder may be under the closed root. Nothing more is done while
    /// Octo stops.
    async fn halted(
        &self,
        loaded: &LoadedRun,
        folders: &[ArtFolder],
        songs: &[ArtSong],
        album: Option<i64>,
        members: &[PathBuf],
        halt: Halt,
    ) -> ArtEnd {
        if !self.engine.lifetime.is_cancelled() {
            if matches!(halt, Halt::Stopped) {
                self.commit_folders(folders, songs, album).await;
            }
            self.refresh_members(members).await;
        }
        match halt {
            Halt::Closed(target, ticket) => ArtEnd::Waits {
                key: loaded.key,
                target,
                ticket,
            },
            Halt::Stopped => ArtEnd::Stopped,
        }
    }

    async fn folder_phase(
        &self,
        store: &Store,
        run: &str,
        cancel: &CancellationToken,
        covers: &Path,
        folders: &[ArtFolder],
        jpeg: Option<Arc<Vec<u8>>>,
    ) -> Result<Option<Halt>, ManageError> {
        let gate = self.parts.own_library.gate_parts();
        let hash = jpeg
            .as_deref()
            .map_or_else(String::new, |jpeg| short_hash(jpeg.as_slice()));
        let handled = handled_steps(store, run).await?;
        for folder in folders
            .iter()
            .filter(|folder| folder.exclusive && !handled.contains(&-folder.fk))
        {
            if cancel.is_cancelled() {
                return Ok(Some(Halt::Stopped));
            }
            let record_path = folder_record_path(covers, folder.fk);
            let (run_id, place, picture, picture_hash) =
                (run.to_string(), folder.clone(), jpeg.clone(), hash.clone());
            let outcome = try_art(gate, self.art_targets(&folder.dir()), cancel, move |passes| {
                let record = match load_json::<FolderRecord>(&record_path) {
                    Some(record) => record,
                    None => {
                        let record = plan_folder(passes, &run_id, &place, picture.is_some(), &picture_hash)?;
                        if let Err(error) = save_json(&record_path, &record) {
                            return Ok(Err(format!("Octo couldn't save the old cover: {error}")));
                        }
                        record
                    }
                };
                act_folder(passes, &record, picture.as_deref().map(Vec::as_slice))?;
                Ok(Ok(!record.moved.is_empty() || record.added.is_some()))
            })
            .await;
            let now = self.parts.clock.now_ms();
            match outcome {
                // Nothing of the folder is recorded: the run acts on it again when it goes on,
                // which changes nothing it already did.
                Err(halt) => return Ok(Some(halt)),
                // A folder whose pictures changed is a change of the run even when no song file
                // changed (a cover written beside songs with no art of their own).
                Ok(Ok(true)) => note_changed(store, run, -folder.fk, now).await?,
                Ok(Ok(false)) => {}
                Ok(Err(words)) => note_step(store, run, -folder.fk, "failed", "write", words, now).await?,
            }
        }
        Ok(None)
    }

    async fn undo_folder_phase(
        &self,
        store: &Store,
        run: &str,
        cancel: &CancellationToken,
        saved: &Path,
        folders: &[ArtFolder],
    ) -> Result<Option<Halt>, ManageError> {
        let gate = self.parts.own_library.gate_parts();
        let handled = handled_steps(store, run).await?;
        for folder in folders
            .iter()
            .filter(|folder| folder.exclusive && !handled.contains(&-folder.fk))
        {
            if cancel.is_cancelled() {
                return Ok(Some(Halt::Stopped));
            }
            let Some(record) = load_json::<FolderRecord>(&folder_record_path(saved, folder.fk)) else {
                continue;
            };
            let targets = self.art_targets(&folder.dir());
            let outcome = try_art(gate, targets, cancel, move |passes| {
                undo_folder(passes, &record).map(Ok)
            })
            .await;
            let now = self.parts.clock.now_ms();
            match outcome {
                Err(halt) => return Ok(Some(halt)),
                // The folder's pictures are back: a change of the put back, recorded so a put back
                // that goes on after a wait or a Stop never puts the folder back twice.
                Ok(Ok(false)) => note_changed(store, run, -folder.fk, now).await?,
                Ok(Ok(true)) => {
                    note_step(
                        store,
                        run,
                        -folder.fk,
                        "skipped",
                        "changed_since",
                        CHANGED_SINCE.to_string(),
                        now,
                    )
                    .await?;
                }
                Ok(Err(words)) => note_step(store, run, -folder.fk, "failed", "write", words, now).await?,
            }
        }
        Ok(None)
    }

    /// Works every item of the run until a root it needs is closed or the run stops; an item not
    /// reached stays queued. Answers the Family members' links and copies the items wrote
    /// through, whose own libraries still have to be told, and the halt if there was one.
    async fn item_phase(
        &self,
        store: &Store,
        run: &str,
        cancel: &CancellationToken,
        covers: &Path,
        loaded: &LoadedRun,
        op: &ItemOp,
    ) -> Result<(Vec<PathBuf>, Option<Halt>), ManageError> {
        let gate = self.parts.own_library.gate_parts();
        let mut members = Vec::new();
        for item in &loaded.items {
            if cancel.is_cancelled() {
                return Ok((members, Some(Halt::Stopped)));
            }
            let end = match loaded.roots.get(&item.lib) {
                Some(root) => {
                    let path = bytes_path(root).join(bytes_path(&item.rel));
                    match self.cover_item(gate, cancel, run, covers, item, path, op).await {
                        Ok((end, refresh)) => {
                            members.extend(refresh);
                            end
                        }
                        // A closed root is never the file gone: the item stays queued.
                        Err(halt) => return Ok((members, Some(halt))),
                    }
                }
                None => ItemEnd::Failed(NO_LIBRARY.to_string()),
            };
            end_item(store, item.pk, end, self.parts.clock.now_ms()).await?;
        }
        Ok((members, None))
    }

    /// The Family pool while it is on.
    fn active_family(&self) -> Option<Arc<FamilyPool>> {
        self.parts.family.clone().filter(|family| family.active())
    }

    /// The roots an art step on `path` declares: the music root, and the Family pool while it
    /// is on or when `path` is under the members' folder ([`trash_targets`]). With Family off a
    /// member's file finds the pool's folder closed up front and waits for Family.
    fn art_targets(&self, path: &Path) -> TargetSet {
        trash_targets(self.parts.family.as_deref(), path)
    }

    /// Tells each member library holding a link or copy a cover run wrote through that the file's
    /// folder changed, with a new cover version on the file's song and album in the same commit.
    /// A library that is not running is left for its next pass.
    async fn refresh_members(&self, files: &[PathBuf]) {
        let mut folders: HashMap<PathBuf, (Ingest, Vec<LibPath>)> = HashMap::new();
        for file in files {
            let Some((ingest, rel)) = self.parts.own_library.ingest_for_path(file) else {
                continue;
            };
            let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
            folders
                .entry(dir)
                .or_insert_with(|| (ingest, Vec::new()))
                .1
                .push(rel);
        }
        for (dir, (ingest, paths)) in folders {
            let folder = paths[0].parent().unwrap_or_else(LibPath::root);
            let bump = CoverBump {
                paths,
                ..CoverBump::default()
            };
            if let Err(error) = ingest.folder_changed_with(&folder, Some(bump)).await {
                tracing::warn!(dir = %dir.display(), "a member library's cover commit waits for the next pass: {error}");
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn cover_item(
        &self,
        gate: &GateParts,
        cancel: &CancellationToken,
        run: &str,
        covers: &Path,
        item: &Item,
        path: PathBuf,
        op: &ItemOp,
    ) -> Result<(ItemEnd, Vec<PathBuf>), Halt> {
        let family = self.active_family();
        let targets = self.art_targets(&path);
        let read_path = path.clone();
        let read = try_art(gate, targets, cancel, move |passes| {
            let found = family_targets(passes, family.as_deref(), &read_path);
            Ok(read_pictures(passes, &found.write[0])?.map(|pictures| (found, pictures)))
        })
        .await?;
        let (found, mut current) = match read {
            Ok(read) => read,
            Err(words) => return Ok((ItemEnd::Failed(words), Vec::new())),
        };
        let pictures = match op {
            ItemOp::PutBack(saved) => {
                if item.undo_after.as_deref() != Some(front_hash(&current).as_str()) {
                    return Ok((ItemEnd::ChangedSince, Vec::new()));
                }
                let (saved, pk) = (saved.clone(), item.seq);
                match tokio::task::spawn_blocking(move || load_pictures(&saved, pk)).await {
                    Ok(Ok(pictures)) => pictures,
                    _ => return Ok((ItemEnd::Failed(SAVED_GONE.to_string()), Vec::new())),
                }
            }
            ItemOp::Set(_) | ItemOp::Remove => {
                // The pictures saved first: an item that goes on after a wait, whose files were
                // partly written before the root closed, keeps the pictures it had before.
                let (saved, keep, pk) = (covers.to_path_buf(), current.clone(), item.pk);
                match tokio::task::spawn_blocking(move || {
                    save_pictures(&saved, pk, &keep).and_then(|()| load_pictures(&saved, pk))
                })
                .await
                {
                    Ok(Ok(kept)) => current = kept,
                    Ok(Err(error)) => {
                        return Ok((
                            ItemEnd::Failed(format!("Octo couldn't save the old cover: {error}")),
                            Vec::new(),
                        ));
                    }
                    Err(error) => return Ok((ItemEnd::Failed(error.to_string()), Vec::new())),
                }
                let new_front = match op {
                    ItemOp::Set(jpeg) => Some(jpeg.as_slice()),
                    _ => None,
                };
                pictures_after(&current, new_front)
            }
        };
        let before = json!({ "pictures": current.len(), "front": front_hash(&current) });
        let mut after = json!({ "front": front_hash(&pictures) });
        // The first file is the item's own; the pool file and matching copies hold the same
        // pictures, so each takes the same list. One that cannot be written keeps its old art.
        let (files, run_id, pictures) = (Arc::new(found.write.clone()), run.to_string(), Arc::new(pictures));
        let written = try_art(gate, targets, cancel, move |passes| {
            let Some((first, rest)) = files.split_first() else {
                return Ok(Ok(0));
            };
            if let Err(words) = write_pictures(passes, &run_id, first, &pictures)? {
                return Ok(Err(words));
            }
            let mut missed = 0usize;
            for file in rest {
                if write_pictures(passes, &run_id, file, &pictures)?.is_err() {
                    missed += 1;
                }
            }
            Ok(Ok(missed))
        })
        .await?;
        Ok(match written {
            Ok(missed) => {
                let left = found.left + missed;
                if left > 0 {
                    after["copiesLeft"] = json!(left);
                }
                (ItemEnd::Done { before, after }, found.refresh)
            }
            Err(words) => (ItemEnd::Failed(words), Vec::new()),
        })
    }

    /// Commits each folder through its library's ingest door, with new cover versions on the
    /// folder's songs of the run and on the album in the same commit. A library that is not
    /// running is left for its next pass.
    async fn commit_folders(&self, folders: &[ArtFolder], songs: &[ArtSong], album: Option<i64>) {
        for folder in folders {
            let Some(ingest) = self.parts.own_library.ingest_of(folder.lib) else {
                continue;
            };
            let bump = CoverBump {
                songs: songs
                    .iter()
                    .filter(|song| song.fk == Some(folder.fk))
                    .map(|song| song.sk)
                    .collect(),
                albums: album.into_iter().collect(),
                paths: Vec::new(),
            };
            if let Err(error) = ingest
                .folder_changed_with(&LibPath::from_bytes(folder.rel.clone()), Some(bump))
                .await
            {
                tracing::warn!(
                    fk = folder.fk,
                    "a cover run's folder commit waits for the next pass: {error}"
                );
            }
        }
    }
}
