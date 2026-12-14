//! Which songs Lidarr keeps, while hearted albums are left to it (`Lidarr:KeepsAlbums`). Every
//! song in an artist folder of Lidarr's is Lidarr's, except the ones Octo put there itself, and
//! Octo never moves, retags, replaces or deletes one: the gate asks here before any change
//! ([`FileKeeper`]). The folders are saved with the handed hearts, so a restart knows them before
//! Lidarr answers. Until Lidarr has answered once, nobody can say which songs are Lidarr's, so
//! every song Octo did not put there is left alone too.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use octo_core::settings::SettingsStore;
use parking_lot::{Mutex, RwLock};
#[allow(
    clippy::disallowed_types,
    reason = "a worker's wake for new work, awaited at its own top"
)]
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::{LidarrArtistMusic, LidarrClient, LidarrKeptAlbums, LidarrPendingAlbums};
use crate::services::gate::FileKeeper;
use crate::services::library::navidrome_song_path_resolver::get_full_path;
use crate::services::local::ILocalLibraryService;

/// Why Octo leaves a song of Lidarr's as it is.
pub const LIDARR_KEEPS: &str = "Lidarr keeps this song, so Octo leaves the file alone. Change it in Lidarr.";

/// Why Octo leaves a song alone while it cannot tell whose it is.
pub const LIDARR_SILENT: &str =
    "Lidarr isn't answering, so Octo can't tell whether Lidarr keeps this song and leaves the file alone.";

/// How often Lidarr's artist folders are read again.
const READ_AGAIN: Duration = Duration::from_secs(300);
/// How soon Lidarr is asked again while it has not answered.
const ASK_AGAIN: Duration = Duration::from_secs(30);
/// The most files Octo put in place since the last read that are remembered at once.
const PLACED_KEPT: usize = 10_000;

/// Lidarr's artist folders in Octo's paths, each with its artist, and the songs Octo put in the
/// library.
#[derive(Default)]
struct Known {
    folders: HashMap<String, i32>,
    octos: HashSet<String>,
}

/// The files Octo put in place since the server started, oldest first out.
#[derive(Default)]
struct Placed {
    order: VecDeque<String>,
    paths: HashSet<String>,
}

/// Says which songs Lidarr keeps.
pub struct LidarrFiles {
    client: Arc<LidarrClient>,
    settings: Arc<SettingsStore>,
    music: LidarrArtistMusic,
    library: Weak<dyn ILocalLibraryService>,
    pending: Arc<LidarrPendingAlbums>,
    kept: Arc<LidarrKeptAlbums>,
    known: RwLock<Option<Known>>,
    placed: Mutex<Placed>,
    #[allow(
        clippy::disallowed_types,
        reason = "a worker's wake for new work, awaited at its own top"
    )]
    wake: Notify,
    reads: AtomicU64,
}

impl LidarrFiles {
    #[allow(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "a worker's wake for new work, awaited at its own top"
    )]
    pub fn new(
        client: Arc<LidarrClient>,
        settings: Arc<SettingsStore>,
        music: LidarrArtistMusic,
        library: Weak<dyn ILocalLibraryService>,
        pending: Arc<LidarrPendingAlbums>,
        kept: Arc<LidarrKeptAlbums>,
    ) -> Arc<Self> {
        let folders = kept.folders();
        let known = (!folders.is_empty()).then(|| Known {
            folders,
            octos: HashSet::new(),
        });
        Arc::new(LidarrFiles {
            client,
            settings,
            music: music.without_gate_parts(),
            library,
            pending,
            kept,
            known: RwLock::new(known),
            placed: Mutex::new(Placed::default()),
            wake: Notify::new(),
            reads: AtomicU64::new(0),
        })
    }

    fn on(&self) -> bool {
        self.settings.current().lidarr.keeps_hearted_albums()
    }

    /// Reads Lidarr's artist folders and the songs Octo placed. Whether Lidarr answered.
    pub async fn read(&self) -> bool {
        if !self.on() {
            *self.known.write() = None;
            self.kept.set_folders(&HashMap::new());
            return true;
        }
        let octos: HashSet<String> = match self.library.upgrade() {
            Some(library) => library
                .get_mappings()
                .await
                .into_iter()
                .filter(|mapping| !mapping.external_provider.eq_ignore_ascii_case("lidarr"))
                .map(|mapping| clean(&mapping.local_path))
                .collect(),
            None => HashSet::new(),
        };
        let artists = match self.client.artists().await {
            Ok(artists) => artists,
            Err(e) => {
                warn!("Could not read which artist folders are Lidarr's: {e}");
                if let Some(known) = self.known.write().as_mut() {
                    known.octos = octos;
                }
                return false;
            }
        };
        let has_artist_paths = artists
            .iter()
            .any(|artist| artist.path.as_deref().is_some_and(|path| !path.trim().is_empty()));
        let folders: HashMap<String, i32> = artists
            .iter()
            .filter_map(|artist| {
                let path = artist.path.as_deref().filter(|path| !path.trim().is_empty())?;
                let local = self.music.local(path)?;
                Some((clean(&local.to_string_lossy()), artist.id))
            })
            .collect();
        if has_artist_paths && folders.is_empty() {
            warn!(
                "Lidarr has artist folders, but Octo cannot map them to its music folder (check Lidarr:RootFolderPath and Library:DownloadPath); leaving songs alone until mapped"
            );
            if let Some(known) = self.known.write().as_mut() {
                known.octos = octos;
            }
            return false;
        }
        if self.known.read().is_none() {
            info!(
                "Lidarr keeps {} artist folders; Octo leaves their songs alone",
                folders.len()
            );
        }
        self.kept.set_folders(&folders);
        *self.known.write() = Some(Known { folders, octos });
        self.reads.fetch_add(1, Ordering::SeqCst);
        true
    }

    /// Lidarr put its own files at `paths`: one Octo had there before is Octo's no more.
    pub async fn lidarr_placed(&self, paths: &[String]) {
        let paths: HashSet<String> = paths.iter().map(|path| clean(path)).collect();
        for path in &paths {
            self.gone(Path::new(path));
        }
        let Some(library) = self.library.upgrade() else {
            return;
        };
        for mapping in library.get_mappings().await {
            if paths.contains(&clean(&mapping.local_path))
                && let Err(e) = library.forget_mapping(&mapping.local_path).await
            {
                warn!("Could not note that {} is Lidarr's now: {e}", mapping.local_path);
            }
        }
    }

    /// Lidarr gained an artist, or the setting may have changed: the folders are read again now.
    pub fn read_soon(&self) {
        self.wake.notify_one();
    }

    /// Keeps the folders current until the server stops: at the start, when the settings change,
    /// when told to ([`Self::read_soon`]) and every few minutes.
    #[allow(
        clippy::disallowed_methods,
        reason = "a worker's own wakes, awaited at its top holding nothing"
    )]
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        let mut changes = self.settings.subscribe();
        loop {
            changes.borrow_and_update();
            let pace = if self.read().await { READ_AGAIN } else { ASK_AGAIN };
            let was = self.settings.current().lidarr.clone();
            loop {
                tokio::select! {
                    () = tokio::time::sleep(pace) => break,
                    () = self.wake.notified() => break,
                    changed = changes.changed() => {
                        if changed.is_err() {
                            return Ok(());
                        }
                        if changes.borrow_and_update().lidarr != was {
                            break;
                        }
                    }
                    () = stopping.cancelled() => return Ok(()),
                }
            }
        }
    }

    /// How many times Lidarr's folders were read, for tests that wait for a read.
    #[cfg(test)]
    pub(crate) fn reads(&self) -> u64 {
        self.reads.load(Ordering::SeqCst)
    }
}

fn clean(path: &str) -> String {
    get_full_path(&path.replace('\\', "/"))
        .trim_end_matches('/')
        .to_string()
}

/// Whether the path is in one of Octo's own folders (`.octo-incoming`, its trash).
fn in_octos_folder(path: &str) -> bool {
    path.split('/').any(|part| part.starts_with(".octo"))
}

impl FileKeeper for LidarrFiles {
    fn watches(&self) -> bool {
        self.on()
    }

    fn keeps(&self, path: &Path) -> Option<&'static str> {
        let path = clean(&path.to_string_lossy());
        if in_octos_folder(&path) || self.placed.lock().paths.contains(&path) {
            return None;
        }
        let known = self.known.read();
        let Some(known) = known.as_ref() else {
            let root = clean(&self.music.octo_root());
            return path
                .strip_prefix(root.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
                .then_some(LIDARR_SILENT);
        };
        if known.octos.contains(&path) {
            return None;
        }
        let mut folder = path.as_str();
        while let Some((parent, _)) = folder.rsplit_once('/') {
            if let Some(artist) = known.folders.get(parent) {
                let borrowed = self.pending.uses_artist(*artist, "");
                return (!borrowed).then_some(LIDARR_KEEPS);
            }
            folder = parent;
        }
        None
    }

    fn made(&self, path: &Path) {
        let path = clean(&path.to_string_lossy());
        let mut placed = self.placed.lock();
        if placed.paths.insert(path.clone()) {
            placed.order.push_back(path);
            if placed.order.len() > PLACED_KEPT
                && let Some(oldest) = placed.order.pop_front()
            {
                placed.paths.remove(&oldest);
            }
        }
    }

    fn gone(&self, path: &Path) {
        let path = clean(&path.to_string_lossy());
        let mut placed = self.placed.lock();
        if placed.paths.remove(&path) {
            placed.order.retain(|known| *known != path);
        }
        drop(placed);
        if let Some(known) = self.known.write().as_mut() {
            known.octos.remove(&path);
        }
    }
}

#[cfg(test)]
#[path = "lidarr_files_tests.rs"]
mod tests;
