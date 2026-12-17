//! A member's own library as Octo sees it: its folder (`<members>/<user>`), where their songs
//! land, how much room they take, and taking one out again. Creating and deleting the member's
//! Navidrome account and library is the family service's job; it calls
//! [`PersonalLibrary::ensure_folder`] before it makes the library.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use octo_core::i18n::Lang;
use octo_core::i18n::words::Words;
use octo_core::key;
use octo_core::settings::{LibraryAction, SettingsStore};
use tracing::info;

use super::family_store::{FamilyStore, Member};
use super::library_index::{IndexedSong, LibraryIndex};
use super::pool::{FamilyPool, PoolError};
use crate::services::gate::library_read::open_tags_handle;
use crate::services::gate::{
    Exit, GateCancel, GatedFsError, LoopOutcome, PassSet, RootFileError, TargetSet, gated_fs,
};
use crate::services::library::library_action_quarantine::{LibraryActionQuarantine, QuarantineResult};
use crate::services::library::library_write_gate::LibraryWriteGate;
use crate::services::library::navidrome_song_path_resolver::{
    LibraryRoots, PathSource, ResolvedSongFile, get_full_path, is_inside,
};

/// Where a member's songs go: their folder and their Navidrome library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryDestination {
    /// The member's name as Octo keeps it.
    pub user: String,
    /// `<members>/<user>`.
    pub root: PathBuf,
    /// Their Navidrome library, once it has been made.
    pub library_id: Option<i64>,
}

/// Why a song could not be taken out of a member's library, with the Subsonic error code the
/// app gets (50 not allowed, 70 not found) and the words the member reads.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", .words.render(Lang::En))]
pub struct LibraryError {
    pub code: i32,
    pub words: Words,
}

impl LibraryError {
    fn new(code: i32, words: Words) -> Self {
        LibraryError { code, words }
    }

    fn not_found() -> Self {
        LibraryError::new(70, Words::new(key!("family.library.song_not_found")))
    }

    /// A removal that failed for a reason only the log keeps.
    fn failed(reason: impl std::fmt::Display) -> Self {
        tracing::warn!("FAMILY a song could not be taken out of a member's library: {reason}");
        LibraryError::new(0, Words::new(key!("family.library.not_trashed")))
    }
}

/// Members' own libraries. See the module comment.
pub struct PersonalLibrary {
    settings: Arc<SettingsStore>,
    family: Arc<FamilyStore>,
    index: Arc<LibraryIndex>,
    pool: Arc<FamilyPool>,
    quarantine: OnceLock<Arc<LibraryActionQuarantine>>,
    resolver: OnceLock<Arc<dyn LibraryRoots>>,
    write_gate: OnceLock<LibraryWriteGate>,
}

impl PersonalLibrary {
    pub fn new(
        settings: Arc<SettingsStore>,
        family: Arc<FamilyStore>,
        index: Arc<LibraryIndex>,
        pool: Arc<FamilyPool>,
    ) -> Self {
        PersonalLibrary {
            settings,
            family,
            index,
            pool,
            quarantine: OnceLock::new(),
            resolver: OnceLock::new(),
            write_gate: OnceLock::new(),
        }
    }

    /// Wires `AppState`'s quarantine, resolver and write gate so removing a detached or manual
    /// file from a member's library moves it safely into the shared quarantine (never unlinking
    /// directly with `remove_file`) under the matching root and write gate.
    pub fn set_quarantine_services(
        &self,
        quarantine: Arc<LibraryActionQuarantine>,
        resolver: Arc<dyn LibraryRoots>,
        write_gate: LibraryWriteGate,
    ) {
        let _ = self.quarantine.set(quarantine);
        let _ = self.resolver.set(resolver);
        let _ = self.write_gate.set(write_gate);
    }

    pub fn pool(&self) -> &Arc<FamilyPool> {
        &self.pool
    }

    /// A family member, while Family is on.
    fn member(&self, user: &str) -> Option<Member> {
        if !self.settings.current().family.enabled {
            return None;
        }
        self.family.member(user.trim())
    }

    /// `<members>/<user>`.
    pub fn folder_of(&self, user: &str) -> PathBuf {
        PathBuf::from(self.pool.member_root(user))
    }

    /// Makes the member's folder through the placement gate and answers its path.
    pub async fn ensure_folder(&self, user: &str) -> io::Result<PathBuf> {
        let folder = self
            .pool
            .ensure_member_folder(user)
            .await
            .map(PathBuf::from)
            .map_err(io::Error::other)?;
        info!("FAMILY ensured {}", folder.display());
        Ok(folder)
    }

    /// The member's own Navidrome library.
    pub fn library_id(&self, user: &str) -> Option<i64> {
        self.member(user).and_then(|m| m.personal_library_id)
    }

    /// Where `user`'s songs go; None when they are not a member (or Family is off).
    pub fn destination(&self, user: &str) -> Option<LibraryDestination> {
        let member = self.member(user)?;
        Some(LibraryDestination {
            root: self.folder_of(&member.username),
            library_id: member.personal_library_id,
            user: member.username,
        })
    }

    /// Whether library song `song_id` is in `user`'s own library.
    pub fn owns_song(&self, user: &str, song_id: &str) -> bool {
        let Some(library) = self.library_id(user) else {
            return false;
        };
        self.index.library_of(song_id) == Some(library)
    }

    /// The songs in `user`'s own library, as the index knows them.
    pub fn songs(&self, user: &str) -> Vec<IndexedSong> {
        self.library_id(user)
            .map(|library| self.index.songs_in_library(library))
            .unwrap_or_default()
    }

    /// The average size of a song in `user`'s own library, read in one pass of the index without
    /// copying it; None while it holds none.
    pub fn average_song_bytes(&self, user: &str) -> Option<u64> {
        let library = self.library_id(user)?;
        let (mut songs, mut bytes) = (0u64, 0u64);
        self.index.each_song(|song| {
            if song.library_id == Some(library) {
                songs += 1;
                bytes += song.size;
            }
        });
        bytes.checked_div(songs)
    }

    /// How many bytes `user`'s own library holds: every song at full size, linked or not (the
    /// index's sizes plus files placed since it was last read). 0 for anyone who is not a
    /// member.
    pub fn storage_used(&self, user: &str) -> u64 {
        let Some(member) = self.member(user) else {
            return 0;
        };
        let indexed = member
            .personal_library_id
            .map(|library| self.index.bytes_in_library(library))
            .unwrap_or(0);
        // Before the index is first read (just after a restart) the pool's record still knows.
        indexed.max(self.pool.store().bytes_linked_by(&member.username))
    }

    /// Takes song `song_id` out of `user`'s own library: for pooled songs, their link goes and
    /// the pool file goes to the trash once nobody else has it; for detached or manual regular
    /// files, moves the file into `AppState.library_action_quarantine` (recoverable in Recently
    /// removed) instead of permanently deleting it. Only their own songs: a shared song is
    /// refused (50).
    pub async fn remove_from_my_library(&self, user: &str, song_id: &str) -> Result<(), LibraryError> {
        let Some(member) = self.member(user) else {
            return Err(LibraryError::new(
                50,
                Words::new(key!("family.library.members_only")),
            ));
        };
        let Some(song) = self.index.song(song_id) else {
            return Err(LibraryError::not_found());
        };
        if member.personal_library_id.is_none() || song.library_id != member.personal_library_id {
            return Err(LibraryError::new(
                50,
                Words::new(key!("family.library.shared_song")),
            ));
        }
        if let Some(pool_path) = self.pool.is_pooled_for(&member.username, &song.path) {
            match self.pool.unlink_if_present(&pool_path, &member.username).await {
                Ok(true) => {}
                Ok(false) => return Err(LibraryError::not_found()),
                Err(PoolError::GateClosed { .. }) => return Err(members_folder_unavailable()),
                Err(e) => return Err(LibraryError::failed(e)),
            }
            info!(
                "FAMILY {} removed pooled {} from their library",
                member.username, song.path
            );
            return Ok(());
        }

        // Detached or manually placed regular file in `<members>/<user>/`: move to quarantine.
        let member_folder = self.folder_of(&member.username).to_string_lossy().into_owned();
        let full_song = get_full_path(&song.path);
        if !is_inside(&full_song, &member_folder) {
            return Err(LibraryError::new(
                50,
                Words::new(key!("family.library.outside_song")),
            ));
        }
        let quarantine = match self.quarantine.get() {
            Some(q) => Arc::clone(q),
            None => {
                // Standalone test fallback without AppState quarantine wiring.
                Arc::new(LibraryActionQuarantine::new(Arc::clone(&self.settings)))
            }
        };
        let root = self
            .resolver
            .get()
            .and_then(|r| r.root_for(&full_song))
            .unwrap_or_else(|| self.pool.members_root());
        let target = MemberFile {
            path: full_song.clone(),
            song_id: song.id.clone(),
            library_id: song.library_id,
            username: member.username.clone(),
        };
        let parts = self
            .write_gate
            .get()
            .and_then(LibraryWriteGate::gate_parts)
            .unwrap_or_else(|| self.pool.gate_parts());
        let gate = Arc::clone(&parts.gate);
        let gate_inner = Arc::clone(&gate);
        let outcome = gate
            .run_root(|mut unlocked| async move {
                gate_inner
                    .outer_loop(
                        &mut unlocked,
                        TargetSet::pool(),
                        &GateCancel::none(),
                        &mut (),
                        |locks, passes, ()| {
                            let (quarantine, root, target) =
                                (Arc::clone(&quarantine), root.clone(), target.clone());
                            let child_passes = passes.for_child();
                            Box::pin(async move {
                                let _share = locks.write_share().await;
                                gated_fs::run_blocking(move || {
                                    trash_member_file(&child_passes, &quarantine, &root, &target)
                                })
                                .await
                                .map_err(Exit::from)
                            })
                        },
                    )
                    .await
            })
            .await;
        let moved = match outcome {
            LoopOutcome::Done(Some(moved)) => moved,
            LoopOutcome::Done(None) => return Err(LibraryError::not_found()),
            LoopOutcome::GateClosed(_) => return Err(members_folder_unavailable()),
            LoopOutcome::JudgedError(e) => return Err(LibraryError::failed(e)),
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                return Err(LibraryError::new(
                    0,
                    Words::new(key!("family.library.not_trashed")),
                ));
            }
        };
        if !moved.moved {
            return Err(match moved.error {
                Some(reason) => LibraryError::failed(reason),
                None => LibraryError::new(0, Words::new(key!("family.library.not_trashed"))),
            });
        }
        if let Some(library_id) = member.personal_library_id {
            self.pool.trigger_library_scan_of(library_id).await;
        }
        info!(
            "FAMILY {} quarantined {} from their library",
            member.username, full_song
        );
        Ok(())
    }
}

fn members_folder_unavailable() -> LibraryError {
    LibraryError::new(0, Words::new(key!("family.library.members_folder_unavailable")))
}

/// A member's own regular file on its way to the trash.
#[derive(Clone)]
struct MemberFile {
    path: String,
    song_id: String,
    library_id: Option<i64>,
    username: String,
}

/// Moves `file` and its lyrics into the trash under `root` through `passes`, with the title,
/// artist and album its tags hold. None when nothing regular stands at its path.
fn trash_member_file(
    passes: &PassSet,
    quarantine: &LibraryActionQuarantine,
    root: &str,
    file: &MemberFile,
) -> Result<Option<QuarantineResult>, GatedFsError> {
    let path = Path::new(&file.path);
    let stat = match gated_fs::lstat(passes, path) {
        Ok(stat) => stat,
        Err(err) if err.is_not_found() => return Ok(None),
        Err(err) => return Err(err),
    };
    if !stat.is_file() {
        return Ok(None);
    }
    let suffix = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_string();
    let fallback_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&file.song_id)
        .to_string();
    let tags = match gated_fs::open_read(passes, path) {
        Ok(mut handle) => open_tags_handle(path, &mut handle).ok(),
        Err(err)
            if err.is_stale()
                || err.is_needs_gate()
                || err.as_root_file().is_some_and(RootFileError::is_lost_disk) =>
        {
            return Err(err);
        }
        Err(_) => None,
    };
    let (title, artist, album) = match tags {
        Some(tags) => (
            tags.title()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| fallback_title.clone()),
            tags.first_performer().unwrap_or_default(),
            tags.album().unwrap_or_default(),
        ),
        None => (fallback_title, String::new(), String::new()),
    };
    let song = ResolvedSongFile {
        navidrome_id: file.song_id.clone(),
        absolute_path: file.path.clone(),
        size_bytes: stat.size as i64,
        title,
        artist,
        album,
        suffix,
        duration_seconds: None,
        source: PathSource::NativeApi,
        album_artist: None,
        raw_path: None,
        library_id: file.library_id,
    };
    quarantine
        .move_file_with_sidecars_with_pass(
            passes,
            &song,
            root,
            LibraryAction::Delete,
            &file.username,
            true,
            None,
        )
        .map(Some)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::services::family::test_support::{World, navidrome_with_songs, song_row};
    use serde_json::json;

    const SONG: &str = "Artist/Album/01 Song.flac";

    fn personal(world: &World) -> PersonalLibrary {
        PersonalLibrary::new(
            world.settings.clone(),
            world.family.clone(),
            world.index.clone(),
            world.pool.clone(),
        )
    }

    #[tokio::test]
    async fn usage_counts_linked_songs_at_full_size() {
        let world = World::new(None);
        let library = personal(&world);
        let pooled = world.pool_file(SONG, 30_000);
        world.pool.link(&pooled, "alex").await.expect("linked");
        world.pool.link(&pooled, "sam").await.expect("linked");
        // One file on disk, and each member's library holds all of it.
        assert_eq!(library.storage_used("alex"), 30_000);
        assert_eq!(library.storage_used("SAM"), 30_000);
        assert_eq!(
            library.storage_used("winters"),
            0,
            "the owner has no library of their own"
        );

        // Read from the index once Navidrome has scanned it, still at full size.
        let members = world.members();
        let navidrome = navidrome_with_songs(json!([
            song_row("a1", 3, &format!("{members}/alex"), SONG, 30_000),
            song_row("a2", 3, &format!("{members}/alex"), "Other/Album/02.mp3", 5_000),
        ]))
        .await;
        world.point_at(&navidrome.uri());
        world.index.refresh().await.expect("read");
        assert_eq!(library.storage_used("alex"), 35_000);
    }

    #[tokio::test]
    async fn folders_and_destinations() {
        let world = World::new(None);
        let library = personal(&world);
        let folder = library.ensure_folder("alex").await.expect("made");
        assert!(folder.is_dir());
        assert_eq!(folder, PathBuf::from(format!("{}/alex", world.members())));
        let destination = library.destination("ALEX").expect("a member");
        assert_eq!(destination.user, "alex");
        assert_eq!(destination.library_id, Some(3));
        assert!(library.destination("winters").is_none());
    }

    #[tokio::test]
    async fn remove_from_my_library_takes_only_their_own_songs() {
        let world = World::new(None);
        let library = personal(&world);
        let pooled = world.pool_file(SONG, 10);
        world.pool.link(&pooled, "alex").await.expect("linked");
        world.pool.link(&pooled, "sam").await.expect("linked");
        let members = world.members();
        let music = world.music();
        let navidrome = navidrome_with_songs(json!([
            song_row("alex-1", 3, &format!("{members}/alex"), SONG, 10),
            song_row("sam-1", 4, &format!("{members}/sam"), SONG, 10),
            song_row("shared-1", 1, &music, "Shared/Album/01.flac", 10),
        ]))
        .await;
        world.point_at(&navidrome.uri());
        world.index.refresh().await.expect("read");
        assert!(library.owns_song("alex", "alex-1"));
        assert!(!library.owns_song("alex", "sam-1"));

        let shared = library.remove_from_my_library("alex", "shared-1").await;
        assert_eq!(shared.expect_err("refused").code, 50);
        let others = library.remove_from_my_library("alex", "sam-1").await;
        assert_eq!(others.expect_err("refused").code, 50);
        let missing = library.remove_from_my_library("alex", "nothing").await;
        assert_eq!(missing.expect_err("refused").code, 70);
        let owner = library.remove_from_my_library("winters", "shared-1").await;
        assert_eq!(owner.expect_err("refused").code, 50);

        library
            .remove_from_my_library("alex", "alex-1")
            .await
            .expect("removed");
        assert!(!Path::new(&format!("{members}/alex/{SONG}")).exists());
        assert!(Path::new(&pooled).is_file(), "Sam still has it");
        library
            .remove_from_my_library("sam", "sam-1")
            .await
            .expect("removed");
        assert!(!Path::new(&pooled).exists(), "nobody has it now");
    }

    #[tokio::test]
    async fn remove_from_my_library_returns_fast_gated_refusal_when_pool_is_closed() {
        use crate::services::gate::check::GateCancel;
        use crate::services::gate::gated_fs::Target;
        use crate::services::gate::test_kit::TestGate;

        let world = World::new(None);
        let tg = TestGate::new(world.music(), world.members());
        world.pool.set_gate_parts(tg.parts());
        let library = personal(&world);
        let pooled = world.pool_file(SONG, 10);
        world.pool.link(&pooled, "alex").await.expect("linked");
        let members = world.members();
        let navidrome = navidrome_with_songs(json!([song_row(
            "alex-1",
            3,
            &format!("{members}/alex"),
            SONG,
            10
        )]))
        .await;
        world.point_at(&navidrome.uri());
        world.index.refresh().await.expect("read");

        tg.checker.set_wait(Target::Pool, "members folder offline", false);
        let mut unlocked = tg.mint_unlocked();
        let _ = tg
            .gate
            .check_now(&mut unlocked, Target::Pool, &GateCancel::none())
            .await;

        let err = library
            .remove_from_my_library("alex", "alex-1")
            .await
            .expect_err("closed pool must refuse");
        assert_eq!(err.to_string(), "The members folder is not available right now.");
        let russian = err.words.render(Lang::Ru);
        assert_eq!(
            octo_core::i18n::latin_left(&russian, &octo_core::i18n::brands()),
            None,
            "{russian}"
        );
        assert!(
            Path::new(&format!("{members}/alex/{SONG}")).exists(),
            "member link must remain untouched when pool gate is closed"
        );
        assert!(Path::new(&pooled).is_file(), "pool file must remain untouched");
    }
}
