//! Putting a song back from the trash: found by the history's entry or, once the history no
//! longer keeps it, by the trash's own note; a duplicate fix's moves and carries handed to
//! keep-marks; the trash list read from the note index without walking the trash; and which edits
//! a library-wide run made.

use std::path::PathBuf;

use futures::FutureExt;
use octo_core::settings::{AppSettings, LibraryActionSettings, SubsonicSettings};
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::library::kept_notes::{KeptAside, KeptCarry, KeptMove, NoteReader};
use crate::services::library::library_action_test_support::{slash_root, store};
use crate::services::library::library_api::NavidromeLibraryApi;
use crate::services::library::navidrome_song_path_resolver::NavidromeSongPathResolver;
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::subsonic::NavidromeIdentityService;
use crate::services::test_support::{flac, mp3};

/// A music folder with its trash, the history, the edit journal and the service over them:
/// Library actions on, replaced files kept, 30 days of trash. With `navidrome`, the resolver asks
/// that stand-in Navidrome; without, nobody.
struct Rig {
    root: PathBuf,
    music: String,
    quarantine: Arc<LibraryActionQuarantine>,
    actions: Arc<LibraryActionJournal>,
    tags: Arc<TagEditJournal>,
    rescan: Arc<LibraryRescan>,
    edits: Arc<LibraryEditService>,
    _dir: tempfile::TempDir,
}

impl Rig {
    fn new(navidrome: Option<&MockServer>) -> Rig {
        let dir = tempfile::tempdir().expect("a temp dir");
        let root = dir.path().join("music");
        std::fs::create_dir_all(&root).expect("the music folder");
        let music = slash_root(&root);
        let settings = store(AppSettings {
            library_actions: LibraryActionSettings {
                enabled: true,
                dry_run: false,
                allowed_users: vec!["alice".into()],
                keep_replaced_originals: true,
                quarantine_retention_days: 30,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                url: navidrome.map(MockServer::uri),
                admin_username: Some("admin".into()),
                admin_password: Some("secret".into()),
                auto_detect_download_path: false,
                ..Default::default()
            },
            ..Default::default()
        });
        settings.set_raw("Library:DownloadPath", Some(&music));
        let http = crate::services::http_client_factory::default_client();
        let resolver = NavidromeLibraryApi::resolver_only(Arc::new(NavidromeSongPathResolver::new(
            NavidromeIdentityService::new(Arc::clone(&settings), http.clone()),
            Arc::new(FakeLocalLibrary::default()),
            http,
            Arc::clone(&settings),
        )));
        let quarantine = Arc::new(LibraryActionQuarantine::new(Arc::clone(&settings)));
        let actions = Arc::new(LibraryActionJournal::new());
        let tags = Arc::new(TagEditJournal::new(None));
        let rescan = Arc::new(LibraryRescan::new(None));
        let edits = Arc::new(LibraryEditService::new(
            resolver,
            Arc::clone(&quarantine),
            Arc::clone(&actions),
            Arc::clone(&tags),
            Arc::clone(&rescan),
            settings,
            LibraryEditServices::default(),
        ));
        Rig {
            root,
            music,
            quarantine,
            actions,
            tags,
            rescan,
            edits,
            _dir: dir,
        }
    }

    /// A file in the library at `relative`; answers its path.
    fn file(&self, relative: &str, bytes: &[u8]) -> String {
        let at = self.root.join(relative);
        std::fs::create_dir_all(at.parent().expect("a folder")).expect("the folder");
        std::fs::write(&at, bytes).expect("written");
        slash_root(&at)
    }

    /// `path` moved to the trash as `action` by alice, with its note; answers its trash path.
    fn trash(&self, id: &str, path: &str, action: LibraryAction) -> String {
        let size = std::fs::metadata(path).expect("there").len() as i64;
        let moved = self
            .quarantine
            .move_file(&song(id, path, size), &self.music, action, "alice");
        assert!(moved.moved, "{:?}", moved.error);
        moved.quarantine_path.expect("a trash path")
    }

    /// A song alice removed: its file in the trash with its note and, with `row`, the removal's
    /// entry in the history. Answers its old path and its trash path.
    fn remove(&self, id: &str, row: bool) -> (String, String) {
        let original = self.file(&format!("Daft Punk/{id}.flac"), &flac());
        let trashed = self.trash(id, &original, LibraryAction::Delete);
        if row {
            self.actions
                .record(entry(LibraryAction::Delete, id, &original, Some(&trashed), None));
        }
        (original, trashed)
    }

    /// Two thousand later actions: the history keeps none of the entries before them.
    fn push_out(&self) {
        for n in 0..2000 {
            let id = format!("other-{n}");
            self.actions.record(entry(
                LibraryAction::Keep,
                &id,
                &format!("/elsewhere/{id}.flac"),
                None,
                None,
            ));
        }
    }

    fn fill(&self) {
        self.quarantine.fill_index(&self.music, &self.actions);
    }

    fn row_state(&self, key: &str) -> Option<StoredActionState> {
        self.actions
            .recent(usize::MAX)
            .into_iter()
            .find(|e| e.key == key)
            .map(|e| e.state)
    }
}

fn song(id: &str, path: &str, size: i64) -> ResolvedSongFile {
    ResolvedSongFile {
        navidrome_id: id.into(),
        absolute_path: path.into(),
        size_bytes: size,
        title: "Digital Love".into(),
        artist: "Daft Punk".into(),
        album: "Discovery".into(),
        suffix: Path::new(path)
            .extension()
            .map(|extension| extension.to_string_lossy().into_owned())
            .unwrap_or_default(),
        duration_seconds: Some(298),
        source: PathSource::NativeApi,
        album_artist: None,
        raw_path: None,
        library_id: None,
    }
}

fn entry(
    action: LibraryAction,
    id: &str,
    source: &str,
    trashed: Option<&str>,
    revealed: Option<&str>,
) -> LibraryActionEntry {
    LibraryActionEntry {
        key: LibraryActionJournal::make_key(action, id, "1:2"),
        action,
        navidrome_id: id.into(),
        username: "alice".into(),
        title: "Digital Love".into(),
        artist: "Daft Punk".into(),
        album: "Discovery".into(),
        source_path: Some(source.into()),
        quarantine_path: trashed.map(str::to_string),
        resolution: Some(PathSource::NativeApi),
        state: StoredActionState::Applied,
        detail: Some("Removed.".into()),
        dry_run: false,
        via: None,
        at_utc: Utc::now(),
        history_kept: None,
        revealed_path: revealed.map(str::to_string),
        copy: false,
        download_allowed: false,
        denied_source: None,
        ..Default::default()
    }
}

fn ids(songs: &[TrashedSong]) -> Vec<&str> {
    songs.iter().map(|song| song.id.as_str()).collect()
}

/// Navidrome's admin sign-in, for a resolver that asks the stand-in.
async fn signed_in(navidrome: &MockServer) {
    Mock::given(path("/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"token":"jwt","isAdmin":true,"username":"admin"}"#,
            "application/json",
        ))
        .mount(navidrome)
        .await;
}

/// Navidrome shows the song `id` as the file at `relative` in `music`.
async fn shows(navidrome: &MockServer, id: &str, music: &str, relative: &str) {
    let size = std::fs::metadata(Path::new(music).join(relative))
        .expect("there")
        .len();
    let suffix = Path::new(relative)
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned())
        .unwrap_or_default();
    let body = serde_json::json!({
        "id": id, "path": relative, "libraryPath": music, "size": size, "suffix": suffix,
        "title": "Digital Love", "artist": "Daft Punk", "album": "Discovery", "duration": 2,
    });
    Mock::given(path(format!("/api/song/{id}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json"))
        .mount(navidrome)
        .await;
}

/// Keep-marks as the service sees it: it records what it was asked, and answers each put back
/// as done. While `busy`, every claim is held elsewhere.
#[derive(Default)]
struct Kept {
    busy: AtomicBool,
    claims: Mutex<Vec<String>>,
    put_backs: Mutex<Vec<String>>,
    hand_backs: Mutex<Vec<String>>,
}

impl KeptUndo for Kept {
    fn claim<'a>(&'a self, trash_path: &'a str) -> BoxFuture<'a, Option<KeptClaim>> {
        async move {
            self.claims.lock().push(trash_path.to_string());
            (!self.busy.load(Ordering::SeqCst)).then(|| KeptClaim::new(()))
        }
        .boxed()
    }

    fn put_back<'a>(
        &'a self,
        trash_path: &'a str,
        _claim: KeptClaim,
        _username: &'a str,
    ) -> BoxFuture<'a, LibraryEditOutcome> {
        async move {
            self.put_backs.lock().push(trash_path.to_string());
            LibraryEditOutcome::new("applied", "Put both copies back as they were.")
        }
        .boxed()
    }

    fn hand_back(&self, trash_path: &str) {
        self.hand_backs.lock().push(trash_path.to_string());
    }
}

#[tokio::test]
async fn a_removal_the_history_no_longer_keeps_is_listed_from_its_note_and_put_back() {
    let rig = Rig::new(None);
    let (original, trashed) = rig.remove("nd-1", true);
    rig.push_out();
    rig.fill();

    let listed = rig.edits.trash();
    assert_eq!(ids(&listed), ["nd-1"]);
    let song = &listed[0];
    assert_eq!(
        (song.title.as_str(), song.artist.as_str(), song.album.as_str()),
        ("Digital Love", "Daft Punk", "Discovery")
    );
    assert_eq!(song.username, "alice");
    assert_eq!(song.key, None);
    assert!(!song.blocks_downloads);
    assert!(song.gone_utc.is_some());
    assert!(song.replaced.is_none());

    let outcome = rig.edits.app_restore("nd-1", "admin").await;

    assert_eq!(outcome.state, "applied", "{:?}", outcome.detail);
    assert!(Path::new(&original).exists());
    assert!(!Path::new(&trashed).exists());
    assert!(rig.edits.trash().is_empty());
    assert_eq!(rig.rescan.asked(), 1);
}

/// A removal whose only history row stayed Pending (its file moved, the row never settled): the
/// row is not listed, so the song is listed from its note. Fails if every row's trash path hides
/// its note, listed or not.
#[tokio::test]
async fn a_removal_whose_only_history_row_is_pending_is_listed_from_its_note() {
    let rig = Rig::new(None);
    let (original, trashed) = rig.remove("nd-1", false);
    let mut pending = entry(LibraryAction::Delete, "nd-1", &original, Some(&trashed), None);
    pending.state = StoredActionState::Pending;
    rig.actions.record(pending);
    rig.fill();

    let listed = rig.edits.trash();

    assert_eq!(ids(&listed), ["nd-1"]);
    assert_eq!(listed[0].key, None, "listed from its note");
}

#[tokio::test]
async fn a_restore_with_an_empty_index_fills_it_once_and_looks_again() {
    let rig = Rig::new(None);
    let (original, _) = rig.remove("nd-1", true);
    rig.push_out();
    rig.quarantine.reset_walks();

    let outcome = rig.edits.app_restore("nd-1", "admin").await;

    assert_eq!(outcome.state, "applied", "{:?}", outcome.detail);
    assert!(Path::new(&original).exists());
    assert_eq!(rig.quarantine.fill_walks(), 1);
    let missing = rig.edits.app_restore("nd-2", "admin").await;
    assert_eq!(
        missing.detail.as_deref(),
        Some("This song is not in the server's trash.")
    );
    assert_eq!(rig.quarantine.fill_walks(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_trash_list_never_waits_on_a_fill() {
    let rig = Rig::new(None);
    let _ = rig.remove("nd-1", true);
    let day = Utc::now().format("%Y-%m-%d").to_string();
    let paused = rig.quarantine.pause_fill_after(&day);
    let (quarantine, actions, music) = (
        Arc::clone(&rig.quarantine),
        Arc::clone(&rig.actions),
        rig.music.clone(),
    );
    let filling = tokio::task::spawn_blocking(move || quarantine.fill_index(&music, &actions));
    paused.wait_reached();

    let edits = Arc::clone(&rig.edits);
    let listed = tokio::time::timeout(
        Duration::from_secs(1),
        tokio::task::spawn_blocking(move || edits.trash()),
    )
    .await
    .expect("the list answered while the fill was held")
    .expect("no panic");

    assert_eq!(ids(&listed), ["nd-1"]);
    paused.release();
    filling.await.expect("the fill ended");
}

#[tokio::test]
async fn the_trash_list_follows_new_removals_and_restores_without_walking() {
    let rig = Rig::new(None);
    rig.fill();
    rig.quarantine.reset_walks();

    let _ = rig.remove("nd-1", false);
    assert_eq!(ids(&rig.edits.trash()), ["nd-1"]);
    let outcome = rig.edits.app_restore("nd-1", "admin").await;

    assert_eq!(outcome.state, "applied", "{:?}", outcome.detail);
    assert!(rig.edits.trash().is_empty());
    assert_eq!(rig.quarantine.walks(), 0);
}

#[tokio::test]
async fn a_replacement_listed_from_its_note_says_what_is_in_the_library_now() {
    let rig = Rig::new(None);
    // A Better quality whose newer file is another kind of file, at another path.
    let old = rig.file("Daft Punk/swapped.mp3", &mp3());
    let old_trash = rig.trash("nd-swapped", &old, LibraryAction::BetterQuality);
    let newer = rig.file("Daft Punk/swapped.flac", &flac());
    rig.quarantine
        .update_note(&old_trash, |note| note.revealed_path = Some(newer.clone()))
        .expect("noted");
    // A replacement's note from before notes said which file took their place.
    let older = rig.file("Daft Punk/older.mp3", &mp3());
    rig.trash("nd-older", &older, LibraryAction::WrongVersion);
    rig.file("Daft Punk/older.flac", &flac());
    // A copy a duplicate fix set aside, whose place the moved-in file took.
    let marked = rig.file("Daft Punk/marked.flac", &flac());
    let marked_trash = rig.trash("nd-marked", &marked, LibraryAction::BetterQuality);
    rig.quarantine
        .update_note(&marked_trash, |note| note.kept_aside = Some(KeptAside::default()))
        .expect("noted");
    rig.file("Daft Punk/marked.flac", &flac());
    // A note that names a file outside the music folder as the one in its place.
    let outside = tempfile::tempdir().expect("another folder");
    let elsewhere = slash_root(&outside.path().join("elsewhere.flac"));
    std::fs::write(&elsewhere, flac()).expect("written");
    let far = rig.file("Daft Punk/far.mp3", &mp3());
    let far_trash = rig.trash("nd-far", &far, LibraryAction::BetterQuality);
    rig.quarantine
        .update_note(&far_trash, |note| note.revealed_path = Some(elsewhere.clone()))
        .expect("noted");
    rig.fill();

    let listed = rig.edits.trash();
    let replaced = |id: &str| {
        listed
            .iter()
            .find(|song| song.id == id)
            .and_then(|song| song.replaced.clone())
            .expect("a replacement row")
    };

    let newer_words = AudioSummary::describe(Some(&newer)).0;
    assert!(newer_words.is_some());
    assert_eq!(replaced("nd-swapped").now, newer_words);
    assert_eq!(
        replaced("nd-swapped").was,
        AudioSummary::describe(Some(&old_trash)).0
    );
    assert_eq!(replaced("nd-older").now, None);
    let marked_words = AudioSummary::describe(Some(&marked)).0;
    assert!(marked_words.is_some());
    assert_eq!(replaced("nd-marked").now, marked_words);
    assert_eq!(replaced("nd-far").now, None);
}

#[tokio::test]
async fn a_replacement_the_history_no_longer_keeps_is_swapped_back_never_doubled() {
    let navidrome = MockServer::builder().start().await;
    let rig = Rig::new(Some(&navidrome));
    let old = rig.file("Daft Punk/swapped.mp3", &mp3());
    let old_trash = rig.trash("nd-swapped", &old, LibraryAction::BetterQuality);
    let newer = rig.file("Daft Punk/swapped.flac", &flac());
    rig.quarantine
        .update_note(&old_trash, |note| note.revealed_path = Some(newer.clone()))
        .expect("noted");
    rig.actions.record(entry(
        LibraryAction::BetterQuality,
        "nd-swapped",
        &old,
        Some(&old_trash),
        Some(&newer),
    ));
    rig.push_out();
    signed_in(&navidrome).await;
    shows(&navidrome, "nd-swapped", &rig.music, "Daft Punk/swapped.flac").await;

    let outcome = rig.edits.app_restore("nd-swapped", "admin").await;

    assert_eq!(outcome.state, "applied", "{:?}", outcome.detail);
    assert!(Path::new(&old).exists(), "the old copy is back");
    assert!(!Path::new(&newer).exists(), "the newer copy left the library");
    let swap = rig.actions.recent(1).remove(0);
    let newer_trash = swap.quarantine_path.expect("the newer copy's place in the trash");
    assert!(Path::new(&newer_trash).exists());
    let note = rig
        .quarantine
        .read_note(&newer_trash)
        .expect("read")
        .expect("its note");
    assert_eq!(note.revealed_path.as_deref(), Some(old.as_str()));
}

#[tokio::test]
async fn a_moved_copy_restored_from_either_side_is_put_back_by_keep_marks_and_scanned() {
    let rig = Rig::new(None);
    let kept = Arc::new(Kept::default());
    rig.edits.use_kept_undo(kept.clone());
    // The best-sounding copy, removed with the move's record in its note.
    let (_, audio_trash) = rig.remove("nd-audio", true);
    rig.quarantine
        .update_note(&audio_trash, |note| note.kept_move = Some(KeptMove::default()))
        .expect("noted");
    // The marked copy, set aside as a Better quality whose place the moved-in file took.
    let marked = rig.file("Daft Punk/marked.flac", &flac());
    let marked_trash = rig.trash("nd-marked", &marked, LibraryAction::BetterQuality);
    rig.quarantine
        .update_note(&marked_trash, |note| note.kept_aside = Some(KeptAside::default()))
        .expect("noted");
    rig.file("Daft Punk/marked.flac", &flac());
    rig.actions.record(entry(
        LibraryAction::BetterQuality,
        "nd-marked",
        &marked,
        Some(&marked_trash),
        Some(&marked),
    ));

    for (id, trash) in [("nd-audio", &audio_trash), ("nd-marked", &marked_trash)] {
        let outcome = rig.edits.app_restore(id, "admin").await;
        assert_eq!(
            outcome.detail.as_deref(),
            Some("Put both copies back as they were.")
        );
        assert!(
            Path::new(trash).exists(),
            "keep-marks moves the files, not the service"
        );
    }

    assert_eq!(*kept.claims.lock(), [audio_trash.clone(), marked_trash.clone()]);
    assert_eq!(*kept.put_backs.lock(), [audio_trash, marked_trash]);
    assert_eq!(rig.rescan.asked(), 2);
}

#[tokio::test]
async fn a_restore_whose_undo_is_claimed_answers_busy_and_moves_nothing() {
    let rig = Rig::new(None);
    let kept = Arc::new(Kept::default());
    kept.busy.store(true, Ordering::SeqCst);
    rig.edits.use_kept_undo(kept.clone());
    let (original, trashed) = rig.remove("nd-1", true);
    rig.quarantine
        .update_note(&trashed, |note| {
            note.kept_carry = Some(KeptCarry {
                into: "nd-2".into(),
                stars: vec![NoteReader::Admin],
                ..Default::default()
            })
        })
        .expect("noted");
    let before = rig.quarantine.read_note(&trashed).expect("read");

    let outcome = rig.edits.app_restore("nd-1", "admin").await;

    assert_eq!(outcome.state, "skipped");
    assert_eq!(outcome.detail.as_deref(), Some(BUSY_TEXT));
    assert!(Path::new(&trashed).exists());
    assert!(!Path::new(&original).exists());
    assert_eq!(rig.quarantine.read_note(&trashed).expect("read"), before);
    assert!(kept.hand_backs.lock().is_empty());
}

#[tokio::test]
async fn a_removal_that_carried_marks_is_put_back_plainly_then_handed_back() {
    let rig = Rig::new(None);
    let kept = Arc::new(Kept::default());
    rig.edits.use_kept_undo(kept.clone());
    let (original, trashed) = rig.remove("nd-1", true);
    rig.quarantine
        .update_note(&trashed, |note| {
            note.kept_carry = Some(KeptCarry {
                into: "nd-2".into(),
                stars: vec![NoteReader::Admin],
                ..Default::default()
            })
        })
        .expect("noted");
    let key = LibraryActionJournal::make_key(LibraryAction::Delete, "nd-1", "1:2");

    let outcome = rig.edits.app_restore("nd-1", "admin").await;

    assert_eq!(outcome.state, "applied", "{:?}", outcome.detail);
    assert!(Path::new(&original).exists());
    assert!(!Path::new(&trashed).exists());
    assert_eq!(rig.row_state(&key), Some(StoredActionState::Restored));
    assert_eq!(rig.rescan.asked(), 1);
    assert_eq!(*kept.claims.lock(), std::slice::from_ref(&trashed));
    assert_eq!(*kept.hand_backs.lock(), std::slice::from_ref(&trashed));
    assert!(kept.put_backs.lock().is_empty());
    let restored = rig
        .quarantine
        .read_restored(&trashed)
        .expect("read")
        .expect("its restored note");
    assert!(restored.kept_carry.is_some_and(|carry| carry.has_work()));
}

#[tokio::test]
async fn plain_restores_never_walk_the_trash() {
    let rig = Rig::new(None);
    let kept = Arc::new(Kept::default());
    rig.edits.use_kept_undo(kept.clone());
    let removed: Vec<(String, String)> = (0..50).map(|n| rig.remove(&format!("nd-{n}"), true)).collect();
    rig.fill();
    rig.quarantine.reset_walks();

    for n in 0..50 {
        let outcome = rig.edits.app_restore(&format!("nd-{n}"), "admin").await;
        assert_eq!(outcome.state, "applied", "{:?}", outcome.detail);
    }

    assert!(removed.iter().all(|(original, _)| Path::new(original).exists()));
    assert_eq!(rig.quarantine.walks(), 0);
    assert_eq!(kept.claims.lock().len(), 50);
}

#[tokio::test]
async fn in_trash_answers_what_restore_would_find() {
    let rig = Rig::new(None);
    let _ = rig.remove("nd-1", true);
    let _ = rig.remove("nd-2", false);

    assert!(rig.edits.in_trash("nd-1").await);
    assert!(rig.edits.in_trash("nd-2").await);
    assert!(!rig.edits.in_trash("nd-3").await);
    let outcome = rig.edits.app_restore("nd-1", "admin").await;
    assert_eq!(outcome.state, "applied", "{:?}", outcome.detail);
    assert!(!rig.edits.in_trash("nd-1").await);
}

#[test]
fn has_undo_counts_only_the_runs_own_edit_while_it_is_the_newest_not_undone() {
    let rig = Rig::new(None);
    let edit = |run: Option<&str>| TagEditEntry {
        id: uuid::Uuid::new_v4().simple().to_string(),
        navidrome_id: "nd-1".into(),
        kind: tag_edit_kinds::RETAG.into(),
        at_utc: Utc::now(),
        run_id: run.map(str::to_string),
        ..TagEditEntry::default()
    };
    rig.tags.record(edit(None), false);
    let by_run = edit(Some("run-a"));
    let by_run_id = by_run.id.clone();
    rig.tags.record(by_run, false);

    assert!(rig.edits.has_undo("nd-1", "run-a"));
    assert!(!rig.edits.has_undo("nd-1", "run-b"));
    assert!(!rig.edits.has_undo("nd-2", "run-a"));
    rig.tags.mark_undone(&by_run_id, false);
    assert!(
        !rig.edits.has_undo("nd-1", "run-a"),
        "the edit before the run's is not the run's to undo"
    );
}

#[tokio::test]
async fn an_edit_made_in_a_run_carries_the_runs_id() {
    let navidrome = MockServer::builder().start().await;
    let rig = Rig::new(Some(&navidrome));
    rig.file("Daft Punk/edited.mp3", &mp3());
    signed_in(&navidrome).await;
    shows(&navidrome, "nd-1", &rig.music, "Daft Punk/edited.mp3").await;
    let mut changes = IndexMap::new();
    changes.insert(fields::TITLE.to_string(), Some("Digital Love".to_string()));

    let outcome = rig
        .edits
        .app_retag_in_run("nd-1", "admin", changes, None, "run-a")
        .await;

    assert_eq!(outcome.state, "applied", "{:?}", outcome.detail);
    assert_eq!(
        rig.tags.last("nd-1").and_then(|edit| edit.run_id).as_deref(),
        Some("run-a")
    );
    assert!(rig.edits.has_undo("nd-1", "run-a"));
}
