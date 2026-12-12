//! The library action trash. Nothing in library actions deletes a file except the retention
//! sweep. These actions remove files Octo did NOT create, on one tap in a music client with no
//! confirmation dialog, and the whole point of the feature is that the user is correcting a
//! mistake, which means they can make one.

use std::sync::mpsc;
use std::time::Duration;

use octo_core::settings::{AppSettings, LibraryActionSettings};
use octo_media::tags::TagFile;

use super::*;
use crate::services::library::kept_notes::NoteReader;
use crate::services::library::{LibraryActionEntry, PathSource, StoredActionState};

struct Fixture {
    _dir: tempfile::TempDir,
    root: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("music").to_string_lossy().into_owned();
        std::fs::create_dir_all(&root).expect("music root");
        Fixture { _dir: dir, root }
    }

    fn write_track(&self, relative: &str, bytes: usize) -> ResolvedSongFile {
        let full = format!("{}/{relative}", self.root);
        std::fs::create_dir_all(Path::new(&full).parent().expect("a folder")).expect("folders");
        std::fs::write(&full, vec![0u8; bytes]).expect("written");
        track(&full, bytes as i64)
    }
}

fn track(full: &str, bytes: i64) -> ResolvedSongFile {
    ResolvedSongFile {
        navidrome_id: "song-id".into(),
        absolute_path: full.into(),
        size_bytes: bytes,
        title: "Title".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        suffix: Path::new(full)
            .extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default(),
        duration_seconds: Some(180),
        source: PathSource::NativeApi,
        album_artist: None,
        raw_path: None,
        library_id: None,
    }
}

fn quarantine(settings: LibraryActionSettings) -> LibraryActionQuarantine {
    LibraryActionQuarantine::new(Arc::new(SettingsStore::for_tests(AppSettings {
        library_actions: settings,
        ..Default::default()
    })))
}

fn default_quarantine() -> LibraryActionQuarantine {
    quarantine(LibraryActionSettings::default())
}

fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

#[test]
fn move_takes_the_file_out_of_the_library_without_deleting_it() {
    let f = Fixture::new();
    let track = f.write_track("Artist/Album/Song.flac", 1024);

    let result = default_quarantine().move_file(&track, &f.root, LibraryAction::Delete, "alice");

    assert!(result.moved);
    assert!(!exists(&track.absolute_path));
    assert!(exists(result.quarantine_path.as_deref().expect("a path")));
}

/// The layout is preserved so a restore is a straight move back.
#[test]
fn move_preserves_the_relative_layout_under_a_dated_folder() {
    let f = Fixture::new();
    let track = f.write_track("Artist/Album/Song.flac", 1024);

    let result = default_quarantine().move_file(&track, &f.root, LibraryAction::Delete, "alice");

    let path = result.quarantine_path.expect("a path");
    assert!(path.contains("Artist/Album/Song.flac"), "{path}");
    assert!(
        path.contains(&Utc::now().format("%Y-%m-%d").to_string()),
        "{path}"
    );
}

#[test]
fn restore_puts_the_file_back_where_it_came_from() {
    let f = Fixture::new();
    let track = f.write_track("Artist/Album/Song.flac", 1024);
    let quarantine = default_quarantine();

    let moved = quarantine.move_file(&track, &f.root, LibraryAction::Delete, "alice");
    let moved_to = moved.quarantine_path.expect("a path");
    let restored = quarantine.restore(&moved_to, None);

    assert!(restored.moved);
    assert!(exists(&track.absolute_path));
    assert!(!exists(&moved_to));
}

/// The manifest is written next to the quarantined file so a restore works even if the
/// journal is lost.
#[test]
fn restore_works_from_the_sidecar_manifest_alone() {
    let f = Fixture::new();
    let track = f.write_track("Artist/Album/Song.flac", 1024);
    let moved = default_quarantine().move_file(&track, &f.root, LibraryAction::Delete, "alice");
    let moved_to = moved.quarantine_path.expect("a path");

    assert!(exists(&format!("{moved_to}.octo-action.json")));

    // A completely separate instance, with no shared state at all.
    assert!(default_quarantine().restore(&moved_to, None).moved);
    assert!(exists(&track.absolute_path));
}

#[test]
fn restore_something_already_at_the_original_path_refuses_rather_than_overwriting() {
    let f = Fixture::new();
    let track = f.write_track("Artist/Album/Song.flac", 1024);
    let quarantine = default_quarantine();
    let moved = quarantine.move_file(&track, &f.root, LibraryAction::Delete, "alice");
    let moved_to = moved.quarantine_path.expect("a path");

    // A replacement arrived in the meantime.
    f.write_track("Artist/Album/Song.flac", 2048);

    let restored = quarantine.restore(&moved_to, None);
    assert!(!restored.moved);
    assert!(exists(&moved_to));
}

#[test]
fn move_collision_keeps_both_rather_than_overwriting() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    let first = f.write_track("Artist/Album/Song.flac", 1024);
    let first_moved = quarantine.move_file(&first, &f.root, LibraryAction::Delete, "alice");

    let second = f.write_track("Artist/Album/Song.flac", 2048);
    let second_moved = quarantine.move_file(&second, &f.root, LibraryAction::Delete, "alice");

    assert_ne!(first_moved.quarantine_path, second_moved.quarantine_path);
    assert!(exists(first_moved.quarantine_path.as_deref().expect("a path")));
    let second_path = second_moved.quarantine_path.expect("a path");
    assert!(exists(&second_path));
    assert!(second_path.ends_with("Song (2).flac"), "{second_path}");
}

#[test]
fn move_file_outside_the_music_root_is_refused() {
    let f = Fixture::new();
    let outside = f
        ._dir
        .path()
        .join(format!("octo-outside-{}.flac", uuid::Uuid::new_v4()));
    std::fs::write(&outside, [0u8; 16]).expect("written");
    let outside = outside.to_string_lossy().into_owned();

    let result =
        default_quarantine().move_file(&track(&outside, 16), &f.root, LibraryAction::Delete, "alice");

    assert!(!result.moved);
    assert!(exists(&outside));
}

/// The only code in this feature that really deletes, and it goes on age.
#[test]
fn sweep_removes_only_folders_past_the_retention_window() {
    let f = Fixture::new();
    let quarantine = quarantine(LibraryActionSettings {
        quarantine_retention_days: 30,
        ..Default::default()
    });
    let root = quarantine.root_for(&f.root);

    let old_day = format!("{root}/{}", (Utc::now() - TimeDelta::days(40)).format("%Y-%m-%d"));
    let recent = format!(
        "{root}/{}/b",
        (Utc::now() - TimeDelta::days(2)).format("%Y-%m-%d")
    );
    std::fs::create_dir_all(format!("{old_day}/a")).expect("old");
    std::fs::create_dir_all(&recent).expect("recent");
    std::fs::write(format!("{old_day}/a/gone.flac"), [0u8; 8]).expect("written");
    std::fs::write(format!("{old_day}/a/gone.flac.octo-action.json"), "{}").expect("written");
    std::fs::write(format!("{recent}/kept.flac"), [0u8; 8]).expect("written");

    assert_eq!(quarantine.sweep(&f.root), 1);
    assert!(!exists(&old_day));
    assert!(exists(&format!("{recent}/kept.flac")));
}

/// The sweep names the Navidrome ids of what it deleted for good, each once, from the notes in
/// every folder it removed; a note that names none, or cannot be read, adds nothing, and what
/// stays in the trash is not named.
#[test]
fn sweep_gone_names_the_navidrome_ids_of_the_files_it_deleted() {
    let f = Fixture::new();
    let quarantine = quarantine(LibraryActionSettings {
        quarantine_retention_days: 30,
        ..Default::default()
    });
    let root = quarantine.root_for(&f.root);
    let day = |ago: i64| (Utc::now() - TimeDelta::days(ago)).format("%Y-%m-%d").to_string();
    let note =
        |id: &str| format!(r#"{{"OriginalPath":"/music/x.flac","NavidromeId":"{id}","Action":"Delete"}}"#);
    let put = |file: &str, body: &str| {
        let path = format!("{root}/{file}");
        std::fs::create_dir_all(Path::new(&path).parent().expect("folder")).expect("folders");
        std::fs::write(path, body).expect("written");
    };
    put(&format!("{}/A - One.flac", day(40)), "audio");
    put(
        &format!("{}/A - One.flac.octo-action.json", day(40)),
        &note("nd-one"),
    );
    put(&format!("{}/Album/02 - Two.flac", day(40)), "audio");
    put(
        &format!("{}/Album/02 - Two.flac.octo-action.json", day(40)),
        &note("nd-two"),
    );
    put(
        &format!("{}/Album/03 - Again.flac.octo-action.json", day(40)),
        &note("nd-one"),
    );
    put(
        &format!("{}/B - Blank.flac.octo-action.json", day(50)),
        &note(" "),
    );
    put(
        &format!("{}/B - Broken.flac.octo-action.json", day(50)),
        "not json",
    );
    put(&format!("{}/C - Kept.flac", day(2)), "audio");
    put(
        &format!("{}/C - Kept.flac.octo-action.json", day(2)),
        &note("nd-kept"),
    );

    let swept = quarantine.sweep_gone(&f.root);

    let mut ids = swept.navidrome_ids.clone();
    ids.sort();
    assert_eq!(ids, ["nd-one", "nd-two"]);
    assert_eq!(swept.files, 2);
    assert!(exists(&format!("{root}/{}/C - Kept.flac", day(2))));
}

/// Retention 0 means never sweep, for anyone who would rather manage the space by hand.
#[test]
fn sweep_retention_zero_deletes_nothing_ever() {
    let f = Fixture::new();
    let quarantine = quarantine(LibraryActionSettings {
        quarantine_retention_days: 0,
        ..Default::default()
    });
    let ancient = format!(
        "{}/{}",
        quarantine.root_for(&f.root),
        (Utc::now() - TimeDelta::days(5 * 365)).format("%Y-%m-%d")
    );
    std::fs::create_dir_all(&ancient).expect("ancient");
    std::fs::write(format!("{ancient}/kept.flac"), [0u8; 8]).expect("written");

    assert_eq!(quarantine.sweep(&f.root), 0);
    assert!(exists(&format!("{ancient}/kept.flac")));
}

#[test]
fn root_for_uses_the_configured_directory() {
    let f = Fixture::new();
    assert_eq!(
        quarantine(LibraryActionSettings {
            quarantine_directory: "my-bin".into(),
            ..Default::default()
        })
        .root_for(&f.root),
        format!("{}/my-bin", f.root)
    );
}

// ---- The manifest ------------------------------------------------------------------------

fn fixture_manifest() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "../../docs/rust-migration/fixtures/state/music/.octo-trash/2026-10-03/Sigur Rós/Ágætis byrjun/02 - Svefn-g-englar.flac.octo-action.json",
    )
}

/// The manifest reads and writes back byte for byte.
#[test]
fn the_manifest_fixture_round_trips_byte_for_byte() {
    let original = std::fs::read_to_string(fixture_manifest()).expect("the fixture");
    let manifest: QuarantineManifest = serde_json::from_str(&original).expect("a manifest");
    assert_eq!(
        manifest.original_path,
        "/music/Sigur Rós/Ágætis byrjun/02 - Svefn-g-englar.flac"
    );
    assert_eq!(manifest.action, "Delete");
    assert_eq!(octo_core::json::to_string(&manifest), original);
}

/// What `move_file` writes has the fixture's shape: the action by name, the time with its `Z`.
#[test]
fn a_move_writes_the_manifest_in_the_fixture_shape() {
    let f = Fixture::new();
    let track = f.write_track("Sigur Rós/Ágætis byrjun/02 - Svefn-g-englar.flac", 64);
    let moved = default_quarantine().move_file(&track, &f.root, LibraryAction::WrongSong, "brandon");
    let moved_to = moved.quarantine_path.expect("a path");

    let written = std::fs::read_to_string(format!("{moved_to}.octo-action.json")).expect("a manifest");
    let manifest = default_quarantine().read_manifest(&moved_to).expect("readable");
    assert_eq!(manifest.action, "WrongSong");
    assert_eq!(manifest.navidrome_id, "song-id");
    assert!(written.starts_with(r#"{"OriginalPath":""#), "{written}");
    assert!(written.contains(r#"Sigur R\u00F3s"#), "{written}");
    // The sidecars and links follow, both null here, then the song's own words.
    assert!(
        written.ends_with(
            r#"Z","Sidecars":null,"Mappings":null,"Title":"Title","Artist":"Artist","Album":"Album"}"#
        ),
        "{written}"
    );
    assert!(written.contains(r#","Action":"WrongSong","Username":"brandon","AtUtc":""#));
}

/// A manifest that cannot be read refuses the restore rather than guessing.
#[test]
fn a_restore_without_a_readable_manifest_is_refused() {
    let f = Fixture::new();
    let lost = f.write_track(".octo-trash/2026-01-01/Song.flac", 8);
    let restored = default_quarantine().restore(&lost.absolute_path, None);
    assert_eq!(
        restored.error.as_deref(),
        Some("no manifest, so the original path is unknown")
    );
    assert!(!default_quarantine().restore("/nonexistent/x.flac", None).moved);
}

#[test]
fn days_parse_strictly_and_relative_paths_climb_with_dots() {
    assert!(parse_day("2026-10-03").is_some());
    assert!(parse_day("2026-1-03").is_none());
    assert!(parse_day("not-a-day").is_none());
    assert!(parse_day("2026-13-01").is_none());
    assert_eq!(get_relative_path("/music", "/music/A/B.flac"), "A/B.flac");
    assert_eq!(get_relative_path("/music", "/other/B.flac"), "../other/B.flac");
    // A `..` prefix check also refuses a top folder whose name starts with two dots.
    assert!(get_relative_path("/music", "/music/..odd/B.flac").starts_with(".."));
}

// ---- Containment: the last check before a file leaves the library: inside the music folder,
// not in the trash already, and a real file. -------------------------------------------------

#[test]
fn a_folder_that_only_starts_with_the_music_folders_name_is_outside() {
    let f = Fixture::new();
    let full = format!("{}-old/Song.flac", f.root);
    std::fs::create_dir_all(Path::new(&full).parent().expect("a folder")).expect("folders");
    std::fs::write(&full, [1u8, 2, 3]).expect("written");

    let moved = default_quarantine().move_file(&track(&full, 3), &f.root, LibraryAction::Delete, "alice");

    assert!(!moved.moved);
    assert_eq!(
        moved.error.as_deref(),
        Some("the file is not under the music root")
    );
    assert!(exists(&full));
}

#[test]
fn a_path_that_climbs_out_is_outside() {
    let f = Fixture::new();
    let real = f._dir.path().join("elsewhere").join("Song.flac");
    std::fs::create_dir_all(real.parent().expect("a folder")).expect("folders");
    std::fs::write(&real, [1u8, 2, 3]).expect("written");
    let climbing = format!("{}/../elsewhere/Song.flac", f.root);

    assert!(
        !default_quarantine()
            .move_file(&track(&climbing, 3), &f.root, LibraryAction::Delete, "alice")
            .moved
    );
    assert!(real.exists());
}

#[test]
fn a_file_in_the_trash_already_is_not_moved_again() {
    let f = Fixture::new();
    let file = f.write_track(".octo-trash/2026-10-01/Song.flac", 3);

    let moved = default_quarantine().move_file(&file, &f.root, LibraryAction::Delete, "alice");

    assert!(!moved.moved);
    assert_eq!(moved.error.as_deref(), Some("the file is in the trash already"));
    assert!(exists(&file.absolute_path));
}

#[test]
fn a_song_inside_the_music_folder_goes_to_the_trash() {
    let f = Fixture::new();
    let file = f.write_track("A/B/Song.flac", 3);

    let moved = default_quarantine().move_file(&file, &f.root, LibraryAction::Delete, "alice");

    assert!(moved.moved);
    assert!(!exists(&file.absolute_path));
    assert!(
        moved
            .quarantine_path
            .as_deref()
            .expect("a place in the trash")
            .starts_with(&format!("{}/.octo-trash", f.root))
    );
}

/// A link inside the music folder is not a song file, whatever it points at.
#[cfg(unix)]
#[test]
fn a_link_is_not_moved() {
    let f = Fixture::new();
    let target = f.write_track("A/B/Real.flac", 3);
    let link = format!("{}/A/B/Link.flac", f.root);
    std::os::unix::fs::symlink(&target.absolute_path, &link).expect("a link");

    let moved = default_quarantine().move_file(&track(&link, 3), &f.root, LibraryAction::Delete, "alice");

    assert!(!moved.moved);
    assert_eq!(
        moved.error.as_deref(),
        Some("the file is a link, not a song file")
    );
    assert!(Path::new(&link).exists());
}

/// The sidecars go with the song into the trash and come back with it, and a song with another
/// copy beside it keeps the lyrics they share.
#[test]
fn sidecars_go_to_the_trash_with_the_song_and_come_back() {
    let f = Fixture::new();
    let file = f.write_track("Daft Punk/Discovery/03 - Digital Love.flac", 3);
    let folder = format!("{}/Daft Punk/Discovery", f.root);
    for name in [
        "03 - Digital Love.lrc",
        "03 - Digital Love.TXT",
        "cover.jpg",
        "04 - Other.lrc",
    ] {
        std::fs::write(format!("{folder}/{name}"), name).expect("written");
    }
    let mut sidecars = LibraryActionQuarantine::sidecars_of(&file.absolute_path);
    sidecars.sort();
    assert_eq!(
        sidecars,
        [
            format!("{folder}/03 - Digital Love.TXT"),
            format!("{folder}/03 - Digital Love.lrc")
        ]
    );

    let quarantine = default_quarantine();
    let moved = quarantine.move_file_with_sidecars(&file, &f.root, LibraryAction::Delete, "alice", true);
    assert!(moved.moved);
    let trashed = moved.quarantine_path.expect("a place in the trash");
    let mut names = quarantine.sidecar_names(&trashed);
    names.sort();
    assert_eq!(names, ["03 - Digital Love.TXT", "03 - Digital Love.lrc"]);
    assert!(!exists(&format!("{folder}/03 - Digital Love.lrc")));
    assert!(exists(&format!("{folder}/cover.jpg")));

    // Back only into the music folder.
    assert!(!quarantine.restore(&trashed, Some("/elsewhere")).moved);
    let restored = quarantine.restore(&trashed, Some(&f.root));
    assert!(restored.moved);
    assert_eq!(
        std::fs::read_to_string(format!("{folder}/03 - Digital Love.lrc")).expect("back"),
        "03 - Digital Love.lrc"
    );
    assert!(quarantine.sidecar_names(&trashed).is_empty());

    std::fs::write(format!("{folder}/03 - Digital Love.mp3"), "the other copy").expect("written");
    assert!(LibraryActionQuarantine::sidecars_of(&file.absolute_path).is_empty());
}

/// The trash folder is on another disk, so every rename between it and the library fails as it
/// does across devices: the removal lands by a copy, and Put back copies the song and its lyrics
/// home, removes the trash copies and deletes the note, as after a rename. Fails if a restore
/// only renames.
#[test]
fn a_restore_across_devices_copies_the_song_and_its_sidecars_back_and_settles_the_note() {
    let f = Fixture::new();
    let file = f.write_track("Daft Punk/Discovery/03 - Digital Love.flac", 3);
    let lyrics = format!("{}/Daft Punk/Discovery/03 - Digital Love.lrc", f.root);
    std::fs::write(&lyrics, "lyrics").expect("written");
    let quarantine = default_quarantine();
    quarantine.fill_index(&f.root, &LibraryActionJournal::new());
    quarantine.renames_cross_devices();

    let moved = quarantine.move_file_with_sidecars(&file, &f.root, LibraryAction::Delete, "alice", true);
    assert!(moved.moved, "{:?}", moved.error);
    let trashed = moved.quarantine_path.expect("in the trash");
    let trashed_lyrics = format!("{}.lrc", trashed.strip_suffix(".flac").expect("a flac"));
    assert!(exists(&trashed) && exists(&trashed_lyrics) && !exists(&lyrics));
    assert_eq!(listed(&quarantine), std::slice::from_ref(&trashed));

    let restored = quarantine.restore(&trashed, Some(&f.root));

    assert!(restored.moved, "{:?}", restored.error);
    assert_eq!(std::fs::read(&file.absolute_path).expect("back"), [0u8; 3]);
    assert_eq!(std::fs::read_to_string(&lyrics).expect("back"), "lyrics");
    assert!(
        !exists(&trashed) && !exists(&trashed_lyrics),
        "the trash copies are gone"
    );
    assert!(!exists(&note_path(&trashed)), "the note is deleted");
    assert!(listed(&quarantine).is_empty());
}

/// Put back never makes a second name that Windows and SMB read as one already there: a file of
/// the song's name in other capitals, or (on a disk that tells capitals apart) its folder by
/// another spelling.
#[test]
fn restore_refuses_a_case_twin() {
    let f = Fixture::new();
    let track = f.write_track("Artist/Album/Song.flac", 1024);
    let quarantine = default_quarantine();
    let trashed = quarantine
        .move_file(&track, &f.root, LibraryAction::Delete, "alice")
        .quarantine_path
        .expect("a path");
    f.write_track("Artist/Album/SONG.flac", 2048);

    let restored = quarantine.restore(&trashed, None);
    assert!(!restored.moved);
    assert!(exists(&trashed), "it stays in the trash");
    assert!(!restored.error.unwrap_or_default().is_empty());

    #[cfg(unix)]
    {
        let track = f.write_track("Other/Album/Song.flac", 1024);
        let trashed = quarantine
            .move_file(&track, &f.root, LibraryAction::Delete, "alice")
            .quarantine_path
            .expect("a path");
        let _ = std::fs::remove_dir_all(format!("{}/Other", f.root));
        f.write_track("other/Album/Else.flac", 10);

        let restored = quarantine.restore(&trashed, None);
        assert!(!restored.moved);
        assert!(!exists(&format!("{}/Other", f.root)), "no twin folder made");
        assert_eq!(
            restored.error.as_deref(),
            Some("something of the same name in other capitals is already at the original path")
        );
    }
}

// ---- Test seams: steps held, failed or counted where a test asks ------------------------------

/// Picks the notes a seam acts on: the trash path and the note about to be written.
type NoteTest = Arc<dyn Fn(&str, &QuarantineManifest) -> bool + Send + Sync>;

/// A step held where a test asked: `wait_reached` hears it get there, `release` lets it go on.
pub(crate) struct Paused {
    reached: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

impl Paused {
    /// Waits until the held step is there, at most a minute.
    pub(crate) fn wait_reached(&self) {
        self.reached
            .recv_timeout(Duration::from_secs(60))
            .expect("the held step was reached");
    }

    /// Lets the held step go on.
    pub(crate) fn release(&self) {
        let _ = self.release.send(());
    }
}

/// The held side of a [`Paused`].
struct Hold {
    reached: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

impl Hold {
    fn pair() -> (Hold, Paused) {
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let hold = Hold {
            reached: reached_tx,
            release: release_rx,
        };
        let paused = Paused {
            reached: reached_rx,
            release: release_tx,
        };
        (hold, paused)
    }

    fn hold(self) {
        let _ = self.reached.send(());
        let _ = self.release.recv_timeout(Duration::from_secs(60));
    }
}

#[derive(Default)]
pub(super) struct Seams {
    state: Mutex<SeamState>,
}

#[derive(Default)]
struct SeamState {
    walks: usize,
    fill_walks: usize,
    fill_pause: Option<(String, Hold)>,
    tag_reads: Vec<String>,
    note_writes: Vec<String>,
    fail_writes: Option<NoteTest>,
    fail_after_temp: Option<NoteTest>,
    stats: HashMap<String, io::ErrorKind>,
    fail_restored_rename: bool,
    fail_file_moves: usize,
    renames_cross_devices: bool,
    stops_after_note: usize,
    note_pause: Option<Hold>,
    failing_sidecars: HashSet<String>,
    update_pause: Option<Hold>,
}

impl LibraryActionQuarantine {
    pub(super) fn hook_walked(&self, fill: bool) {
        let mut state = self.seams.state.lock();
        state.walks += 1;
        if fill {
            state.fill_walks += 1;
        }
    }

    pub(super) fn hook_fill_folder(&self, folder: &Path) {
        let held = {
            let mut state = self.seams.state.lock();
            let named = folder.file_name().map(|name| name.to_string_lossy().into_owned());
            let here = state
                .fill_pause
                .as_ref()
                .is_some_and(|(name, _)| named.as_deref() == Some(name.as_str()));
            if here {
                state.fill_pause.take().map(|(_, hold)| hold)
            } else {
                None
            }
        };
        if let Some(hold) = held {
            hold.hold();
        }
    }

    pub(super) fn hook_tag_read(&self, options: &ParseOptions) {
        self.seams.state.lock().tag_reads.push(format!("{options:?}"));
    }

    pub(super) fn hook_note_write(&self, trash_path: &str, note: &QuarantineManifest) -> io::Result<bool> {
        let (fail, after_temp) = {
            let mut state = self.seams.state.lock();
            state.note_writes.push(trash_path.to_string());
            (state.fail_writes.clone(), state.fail_after_temp.clone())
        };
        if fail.is_some_and(|fail| fail(trash_path, note)) {
            return Err(io::Error::other("the test refused this note write"));
        }
        Ok(after_temp.is_some_and(|fail| fail(trash_path, note)))
    }

    pub(super) fn hook_stat(&self, path: &str) -> Option<io::ErrorKind> {
        self.seams.state.lock().stats.get(path).copied()
    }

    pub(super) fn hook_restored_rename(&self) -> io::Result<()> {
        if self.seams.state.lock().fail_restored_rename {
            return Err(io::Error::other("the test refused this rename"));
        }
        Ok(())
    }

    pub(super) fn hook_file_move(&self) -> io::Result<()> {
        let mut state = self.seams.state.lock();
        if state.fail_file_moves == 0 {
            return Ok(());
        }
        state.fail_file_moves -= 1;
        Err(io::Error::other("the test refused this move"))
    }

    pub(super) fn hook_rename(&self, _from: &str) -> Option<io::Error> {
        self.seams
            .state
            .lock()
            .renames_cross_devices
            .then(|| io::Error::from(io::ErrorKind::CrossesDevices))
    }

    pub(super) fn hook_after_note_write(&self) -> bool {
        let held = {
            let mut state = self.seams.state.lock();
            if state.stops_after_note > 0 {
                state.stops_after_note -= 1;
                return true;
            }
            state.note_pause.take()
        };
        if let Some(hold) = held {
            hold.hold();
        }
        false
    }

    pub(super) fn hook_sidecar_move(&self, from: &str) -> bool {
        !self.seams.state.lock().failing_sidecars.contains(from)
    }

    pub(super) fn hook_update_read(&self) {
        let held = self.seams.state.lock().update_pause.take();
        if let Some(hold) = held {
            hold.hold();
        }
    }

    /// Every trash walk so far: fills, the keep-marks walk, forgetting unmoved notes, following a
    /// tidy, and each trash folder a sweep reads.
    pub(crate) fn walks(&self) -> usize {
        self.seams.state.lock().walks
    }

    /// The fills' walks so far.
    pub(crate) fn fill_walks(&self) -> usize {
        self.seams.state.lock().fill_walks
    }

    pub(crate) fn reset_walks(&self) {
        let mut state = self.seams.state.lock();
        state.walks = 0;
        state.fill_walks = 0;
    }

    /// Holds the next fill right after it has read the folder whose last part is `folder_name`.
    pub(crate) fn pause_fill_after(&self, folder_name: &str) -> Paused {
        let (hold, paused) = Hold::pair();
        self.seams.state.lock().fill_pause = Some((folder_name.to_string(), hold));
        paused
    }

    /// Each tag read's options so far, as their debug text.
    pub(crate) fn tag_reads(&self) -> Vec<String> {
        self.seams.state.lock().tag_reads.clone()
    }

    /// Every note and restored-note write tried so far.
    pub(crate) fn note_writes(&self) -> usize {
        self.seams.state.lock().note_writes.len()
    }

    /// The note and restored-note writes tried so far for one trash path.
    pub(crate) fn note_writes_at(&self, trash_path: &str) -> usize {
        self.seams
            .state
            .lock()
            .note_writes
            .iter()
            .filter(|written| *written == trash_path)
            .count()
    }

    /// Refuses, before anything is written, every note write `when` picks.
    pub(crate) fn fail_note_writes_when(
        &self,
        when: impl Fn(&str, &QuarantineManifest) -> bool + Send + Sync + 'static,
    ) {
        self.seams.state.lock().fail_writes = Some(Arc::new(when));
    }

    /// Writes the temporary file of every note write `when` picks, then fails before the rename.
    pub(crate) fn fail_note_writes_after_temp_when(
        &self,
        when: impl Fn(&str, &QuarantineManifest) -> bool + Send + Sync + 'static,
    ) {
        self.seams.state.lock().fail_after_temp = Some(Arc::new(when));
    }

    pub(crate) fn clear_note_write_failures(&self) {
        let mut state = self.seams.state.lock();
        state.fail_writes = None;
        state.fail_after_temp = None;
    }

    /// `file_state(path)` answers as if `symlink_metadata` gave `kind`.
    pub(crate) fn answer_stat(&self, path: &str, kind: io::ErrorKind) {
        self.seams.state.lock().stats.insert(path.to_string(), kind);
    }

    pub(crate) fn clear_stat_answers(&self) {
        self.seams.state.lock().stats.clear();
    }

    /// Fails every rename of a note to its restored note while set.
    pub(crate) fn fail_restored_rename(&self, fail: bool) {
        self.seams.state.lock().fail_restored_rename = fail;
    }

    /// Fails the next move's file move, after its note was written.
    /// Every rename between the library and the trash fails as it does across devices.
    pub(crate) fn renames_cross_devices(&self) {
        self.seams.state.lock().renames_cross_devices = true;
    }

    pub(crate) fn fail_next_file_move(&self) {
        self.seams.state.lock().fail_file_moves += 1;
    }

    /// Ends the next move right after its note write, as a server stopped there.
    pub(crate) fn stop_after_next_note_write(&self) {
        self.seams.state.lock().stops_after_note += 1;
    }

    /// Holds the next move right after its note write, before its file moves.
    pub(crate) fn pause_after_next_note_write(&self) -> Paused {
        let (hold, paused) = Hold::pair();
        self.seams.state.lock().note_pause = Some(hold);
        paused
    }

    /// The sidecar at `original_path` does not move.
    pub(crate) fn fail_sidecar_move(&self, original_path: &str) {
        self.seams
            .state
            .lock()
            .failing_sidecars
            .insert(original_path.to_string());
    }

    /// Holds the next note change after its read, with the note lock held.
    pub(crate) fn pause_next_update_note(&self) -> Paused {
        let (hold, paused) = Hold::pair();
        self.seams.state.lock().update_pause = Some(hold);
        paused
    }

    pub(crate) fn moving_len(&self) -> usize {
        self.moving.lock().len()
    }

    pub(crate) fn index_len(&self) -> usize {
        self.index.lock().entries.len()
    }
}

// ---- Helpers for the notes, the sweep and the index -------------------------------------------

fn day_name(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d").to_string()
}

fn day_folder(trash: &str, at: DateTime<Utc>) -> String {
    let folder = format!("{trash}/{}", day_name(at));
    std::fs::create_dir_all(&folder).expect("a day folder");
    folder
}

/// A trashed song and its note in `folder`, as a removal leaves them.
fn put_note(folder: &str, name: &str) -> String {
    let trashed = format!("{folder}/{name}");
    std::fs::write(&trashed, b"audio").expect("written");
    std::fs::write(
        format!("{trashed}.octo-action.json"),
        r#"{"OriginalPath":"/music/x.flac","NavidromeId":"nd-1","Action":"Delete"}"#,
    )
    .expect("written");
    trashed
}

/// Every trash note under `dir`.
fn notes_under(dir: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![PathBuf::from(dir)];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.to_string_lossy().into_owned();
            if path.is_dir() {
                folders.push(path);
            } else if name.ends_with(LibraryActionQuarantine::MANIFEST_SUFFIX) {
                found.push(name);
            }
        }
    }
    found
}

fn trash_of(result: QuarantineResult) -> String {
    result.quarantine_path.expect("in the trash")
}

fn mapping() -> LocalSongMapping {
    LocalSongMapping {
        external_provider: "deezer".into(),
        external_id: "dz-1".into(),
        local_path: "/music/A/B/Song.flac".into(),
        ..Default::default()
    }
}

fn plain_mp3(path: &Path) {
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::create_dir_all(path.parent().expect("a folder")).expect("folders");
    std::fs::write(path, bytes).expect("written");
}

fn mp3_titled(path: &Path, title: &str, album: &str) {
    plain_mp3(path);
    let mut file = TagFile::open(path).expect("an MP3");
    file.set_title(Some(title));
    file.set_album(Some(album));
    file.save_fixture().expect("saved");
}

/// A trashed MP3 and a note written the way builds before the song's words were kept wrote it.
fn older_note(trash: &str, root: &str, name: &str, title: Option<&str>) -> String {
    let folder = day_folder(trash, Utc::now() - TimeDelta::days(1));
    let trashed = format!("{folder}/Massive Attack/Mezzanine/{name}");
    match title {
        Some(title) => mp3_titled(Path::new(&trashed), title, "Mezzanine"),
        None => plain_mp3(Path::new(&trashed)),
    }
    std::fs::write(
        format!("{trashed}.octo-action.json"),
        format!(
            r#"{{"OriginalPath":"{root}/Massive Attack/Mezzanine/{name}","NavidromeId":"nd-{name}","Action":"Delete","Username":"alice","AtUtc":"2026-10-01T00:00:00Z","Sidecars":null,"Mappings":null}}"#
        ),
    )
    .expect("written");
    trashed
}

/// A removal's journal row naming `trash_path` as where its file went.
fn row_naming(trash_path: &str, title: &str) -> LibraryActionEntry {
    LibraryActionEntry {
        key: LibraryActionJournal::make_key(LibraryAction::Delete, "nd-row", "1:2"),
        action: LibraryAction::Delete,
        navidrome_id: "nd-row".into(),
        username: "alice".into(),
        title: title.into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
        source_path: Some("/music/Massive Attack/Mezzanine/Angel.mp3".into()),
        quarantine_path: Some(trash_path.into()),
        resolution: Some(PathSource::NativeApi),
        state: StoredActionState::Applied,
        detail: None,
        dry_run: false,
        via: None,
        at_utc: Utc::now(),
        history_kept: None,
        revealed_path: None,
        copy: false,
        download_allowed: false,
        denied_source: None,
        ..Default::default()
    }
}

fn listed(quarantine: &LibraryActionQuarantine) -> Vec<String> {
    let mut paths: Vec<String> = quarantine
        .trashed_notes()
        .into_iter()
        .map(|note| note.trash_path)
        .collect();
    paths.sort();
    paths
}

// ---- The sweep: only Octo's day folders, in every trash folder ---------------------------------

#[test]
fn the_cutoff_follows_the_retention_setting() {
    let f = Fixture::new();
    let quarantine = quarantine(LibraryActionSettings {
        quarantine_retention_days: 30,
        ..Default::default()
    });
    let now = Utc::now();
    let trash = quarantine.root_for(&f.root);
    let younger = day_folder(&trash, now - TimeDelta::days(29));
    let older = day_folder(&trash, now - TimeDelta::days(31));
    put_note(&younger, "Kept.flac");
    put_note(&older, "Gone.flac");

    let swept = quarantine.sweep_gone_at(&f.root, now);

    assert!(exists(&format!("{younger}/Kept.flac")));
    assert!(!exists(&older));
    assert_eq!(swept.folders, [older]);
    assert!(swept.failed.is_empty());
}

#[test]
fn only_day_folders_holding_an_octo_note_are_swept() {
    let f = Fixture::new();
    let quarantine = quarantine(LibraryActionSettings {
        quarantine_retention_days: 30,
        ..Default::default()
    });
    let trash = quarantine.root_for(&f.root);
    let octos = day_folder(&trash, Utc::now() - TimeDelta::days(40));
    put_note(&octos, "Gone.flac");
    let persons = day_folder(&trash, Utc::now() - TimeDelta::days(41));
    std::fs::write(format!("{persons}/mine.flac"), b"mine").expect("written");

    let swept = quarantine.sweep_gone_at(&f.root, Utc::now());

    assert!(!exists(&octos));
    assert!(exists(&format!("{persons}/mine.flac")));
    assert_eq!(swept.folders, [octos]);
}

#[test]
fn a_day_folder_holding_only_a_restored_note_is_octos() {
    let f = Fixture::new();
    let quarantine = quarantine(LibraryActionSettings {
        quarantine_retention_days: 30,
        ..Default::default()
    });
    let old = day_folder(&quarantine.root_for(&f.root), Utc::now() - TimeDelta::days(40));
    std::fs::write(
        format!("{old}/Song.flac.octo-restored.json"),
        r#"{"OriginalPath":"/music/Song.flac","NavidromeId":"nd-1","Action":"Delete"}"#,
    )
    .expect("written");

    let swept = quarantine.sweep_gone_at(&f.root, Utc::now());

    assert!(!exists(&old));
    assert_eq!(swept.files, 0);
    assert!(swept.navidrome_ids.is_empty());
    assert_eq!(swept.folders, [old]);
}

#[test]
fn the_sweep_names_each_day_folder_it_deleted() {
    let f = Fixture::new();
    let quarantine = quarantine(LibraryActionSettings {
        quarantine_retention_days: 30,
        ..Default::default()
    });
    let trash = quarantine.root_for(&f.root);
    let first = day_folder(&trash, Utc::now() - TimeDelta::days(40));
    let second = day_folder(&trash, Utc::now() - TimeDelta::days(50));
    put_note(&first, "One.flac");
    put_note(&second, "Two.flac");

    let swept = quarantine.sweep_gone_at(&f.root, Utc::now());

    let mut folders = swept.folders.clone();
    folders.sort();
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(folders, expected);
    assert_eq!(swept.files, 2);
    assert_eq!(swept.navidrome_ids, ["nd-1"]);
}

/// The trash folder setting is renamed after a song went to the trash, and the server restarts:
/// both folders are listed and swept, and a day-named folder elsewhere is never read.
#[test]
fn trash_in_a_folder_an_earlier_setting_named_is_listed_and_swept_and_a_persons_folder_is_not() {
    let f = Fixture::new();
    let list = f._dir.path().join("config").join("trash-folders.json");
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        library_actions: LibraryActionSettings {
            quarantine_directory: "old-bin".into(),
            ..Default::default()
        },
        ..Default::default()
    }));
    let first = LibraryActionQuarantine::new(Arc::clone(&settings)).with_trash_folders_file(list.clone());
    let song = f.write_track("Artist/Album/Song.flac", 64);
    let kept_in_old_bin = trash_of(first.move_file(&song, &f.root, LibraryAction::Delete, "alice"));
    assert!(kept_in_old_bin.starts_with(&format!("{}/old-bin/", f.root)));
    drop(first);

    settings.set(AppSettings::default());
    let quarantine =
        LibraryActionQuarantine::new(Arc::clone(&settings)).with_trash_folders_file(list.clone());
    let old = Utc::now() - TimeDelta::days(40);
    let in_old_bin = day_folder(&format!("{}/old-bin", f.root), old);
    let in_today = day_folder(&format!("{}/.octo-trash", f.root), old);
    put_note(&in_old_bin, "A.flac");
    put_note(&in_today, "B.flac");
    let persons = day_folder(&format!("{}/Artist", f.root), old);
    std::fs::write(format!("{persons}/mine.flac"), b"mine").expect("written");

    quarantine.fill_index(&f.root, &LibraryActionJournal::new());
    assert!(listed(&quarantine).contains(&kept_in_old_bin));
    let swept = quarantine.sweep_gone_at(&f.root, Utc::now());

    let mut folders = swept.folders.clone();
    folders.sort();
    let mut expected = vec![in_old_bin, in_today];
    expected.sort();
    assert_eq!(folders, expected);
    assert!(exists(&format!("{persons}/mine.flac")));
    assert!(exists(&kept_in_old_bin), "younger than the retention");
    // Today's folder is read and swept, but only a removal records a name.
    assert_eq!(
        std::fs::read_to_string(&list).expect("the kept list"),
        r#"["old-bin"]"#
    );
}

/// The trash folder setting names a folder of songs (`Beatles`) for a while, with no removal, and
/// is set back: walking and sweeping never recorded it, so its songs can still be removed. An
/// earlier name recorded by an older server is trash only while it holds a day folder with an
/// Octo note. Fails if reading the names records today's, or if every recorded name is trash.
#[test]
fn a_trash_name_set_and_set_back_with_no_removal_is_not_recorded_and_its_songs_still_go() {
    let f = Fixture::new();
    let list = f._dir.path().join("trash-folders.json");
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    let named_beatles = AppSettings {
        library_actions: LibraryActionSettings {
            quarantine_directory: "Beatles".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let quarantine =
        LibraryActionQuarantine::new(Arc::clone(&settings)).with_trash_folders_file(list.clone());
    let song = f.write_track("Beatles/Abbey Road/Something.flac", 8);

    settings.set(named_beatles);
    quarantine.sweep_gone_at(&f.root, Utc::now());
    quarantine.fill_index(&f.root, &LibraryActionJournal::new());
    settings.set(AppSettings::default());

    assert_eq!(quarantine.trash_folder_names(), [".octo-trash"]);
    assert!(!list.exists(), "nothing recorded");
    assert_eq!(quarantine.outside(&song.absolute_path, &f.root), None);
    assert_eq!(quarantine.library_path_ok(&song.absolute_path, &f.root), Ok(()));

    // An older server recorded `Beatles` on a read.
    std::fs::write(&list, r#"["Beatles"]"#).expect("written");
    let quarantine =
        LibraryActionQuarantine::new(Arc::clone(&settings)).with_trash_folders_file(list.clone());
    assert_eq!(quarantine.outside(&song.absolute_path, &f.root), None);
    let trashed = trash_of(quarantine.move_file(&song, &f.root, LibraryAction::Delete, "alice"));
    assert!(trashed.starts_with(&format!("{}/.octo-trash/", f.root)));

    // Once it holds Octo's trash, it is a trash folder.
    let kept = f.write_track("Beatles/Abbey Road/Because.flac", 8);
    put_note(
        &day_folder(&format!("{}/Beatles", f.root), Utc::now()),
        "Old.flac",
    );
    assert_eq!(
        quarantine.outside(&kept.absolute_path, &f.root),
        Some("the file is in the trash already")
    );
}

/// The trash folder is a link to a folder elsewhere: a removal lands in it, the walk lists it, the
/// sweep clears its old day folders, and the song is put back. A day folder that is a link is
/// still refused and never swept. Fails if a linked trash folder is skipped or refused.
#[cfg(unix)]
#[test]
fn a_linked_trash_folder_is_walked_swept_and_restored_from_and_a_linked_day_folder_is_not() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    let elsewhere = f._dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("a folder");
    let trash = quarantine.root_for(&f.root);
    std::os::unix::fs::symlink(&elsewhere, &trash).expect("a linked trash folder");
    let song = f.write_track("A/B/Song.flac", 8);

    let trashed = trash_of(quarantine.move_file(&song, &f.root, LibraryAction::Delete, "alice"));
    assert!(trashed.starts_with(&format!("{trash}/")));
    assert!(exists(&trashed) && !exists(&song.absolute_path));

    quarantine.fill_index(&f.root, &LibraryActionJournal::new());
    assert!(listed(&quarantine).contains(&trashed));
    let note = quarantine.read_note(&trashed).expect("readable").expect("a note");
    assert_eq!(quarantine.note_paths_ok(&trashed, &note, &f.root), Ok(()));

    let old = Utc::now() - TimeDelta::days(40);
    let old_day = day_folder(&trash, old);
    put_note(&old_day, "Old.flac");
    let real_day = f._dir.path().join("real-day");
    std::fs::create_dir_all(&real_day).expect("a folder");
    let real_day = real_day.to_string_lossy().into_owned();
    put_note(&real_day, "Linked.flac");
    let linked_day = format!("{trash}/{}", day_name(old - TimeDelta::days(1)));
    std::os::unix::fs::symlink(&real_day, &linked_day).expect("a linked day folder");

    let swept = quarantine.sweep_gone_at(&f.root, Utc::now());
    assert_eq!(swept.folders, [old_day]);
    assert!(
        exists(&format!("{real_day}/Linked.flac")),
        "a linked day folder is never swept"
    );

    assert!(quarantine.restore(&trashed, Some(&f.root)).moved);
    assert!(exists(&song.absolute_path));

    let linked = format!("{linked_day}/Linked.flac");
    assert_eq!(
        quarantine.note_paths_ok(&linked, &note, &f.root),
        Err(format!(
            "Octo will not touch {linked}: its note names a place outside the server's trash."
        ))
    );
}

#[test]
fn an_unreadable_trash_folder_list_is_never_written_over() {
    let f = Fixture::new();
    let list = f._dir.path().join("trash-folders.json");
    std::fs::write(&list, "not json").expect("written");
    let quarantine = default_quarantine().with_trash_folders_file(list.clone());

    let song = f.write_track("A/B/Song.flac", 8);
    assert!(
        quarantine
            .move_file(&song, &f.root, LibraryAction::Delete, "alice")
            .moved
    );

    assert_eq!(std::fs::read_to_string(&list).expect("the list"), "not json");
    assert_eq!(quarantine.trash_folder_names(), [".octo-trash"]);
}

// ---- The note: written first, atomically, with everything it held ----------------------------

#[test]
fn a_note_keeps_the_songs_words_and_its_parts_and_an_older_note_still_restores() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    let song = f.write_track("A/B/Song.flac", 8);
    let kept = KeptMove {
        target_id: "marked".into(),
        finished: true,
        owner: "owner-1".into(),
        ..Default::default()
    };
    let trashed = trash_of(quarantine.move_file_with_part(
        &song,
        &f.root,
        LibraryAction::Delete,
        "alice",
        false,
        Some(NotePart::Move(kept.clone())),
    ));
    let revealed = format!("{}/A/B/Song.mp3", f.root);
    quarantine
        .update_note(&trashed, |note| {
            note.kept_carry = Some(KeptCarry {
                into: "marked".into(),
                ..Default::default()
            });
            note.revealed_path = Some(revealed.clone());
        })
        .expect("updated");

    let note = quarantine.read_note(&trashed).expect("readable").expect("a note");
    assert_eq!(
        (note.title.as_str(), note.artist.as_str(), note.album.as_str()),
        ("Title", "Artist", "Album")
    );
    assert_eq!(note.kept_move, Some(kept));
    assert_eq!(note.kept_carry.map(|carry| carry.into).as_deref(), Some("marked"));
    assert_eq!(note.revealed_path, Some(revealed));

    let older = f.write_track(".octo-trash/2026-10-01/A/B/Older.flac", 8);
    std::fs::write(
        format!("{}.octo-action.json", older.absolute_path),
        format!(
            r#"{{"OriginalPath":"{}/A/B/Older.flac","NavidromeId":"nd-older","Action":"Delete","Username":"alice","AtUtc":"2026-10-01T00:00:00Z","Sidecars":null,"Mappings":null}}"#,
            f.root
        ),
    )
    .expect("written");
    let read = quarantine
        .read_note(&older.absolute_path)
        .expect("readable")
        .expect("a note");
    assert!(read.title.is_empty());
    assert!(read.kept_move.is_none());
    assert!(read.other.is_empty());
    assert!(quarantine.restore(&older.absolute_path, Some(&f.root)).moved);
    assert!(exists(&format!("{}/A/B/Older.flac", f.root)));
}

#[test]
fn two_changes_to_one_note_at_once_both_land_and_a_torn_write_leaves_the_old_note() {
    let f = Fixture::new();
    let quarantine = Arc::new(default_quarantine());
    let song = f.write_track("A/B/Song.flac", 64);
    let trashed = trash_of(quarantine.move_file(&song, &f.root, LibraryAction::Delete, "alice"));

    let paused = quarantine.pause_next_update_note();
    let updating = {
        let (quarantine, trashed) = (Arc::clone(&quarantine), trashed.clone());
        std::thread::spawn(move || {
            quarantine.update_note(&trashed, |note| {
                note.revealed_path = Some("/music/A/B/New.flac".into())
            })
        })
    };
    paused.wait_reached();
    let (done, recorded) = mpsc::channel();
    let recording = {
        let (quarantine, trashed) = (Arc::clone(&quarantine), trashed.clone());
        std::thread::spawn(move || {
            quarantine.record_mappings(&trashed, &[mapping()]);
            let _ = done.send(());
        })
    };
    // The mappings wait for the change held between its read and its write.
    let _ = recorded.recv_timeout(Duration::from_millis(500));
    paused.release();
    updating.join().expect("joined").expect("updated");
    recording.join().expect("joined");

    let note = quarantine.read_note(&trashed).expect("readable").expect("a note");
    assert_eq!(note.revealed_path.as_deref(), Some("/music/A/B/New.flac"));
    assert_eq!(note.mappings.map(|mappings| mappings.len()), Some(1));

    let before = std::fs::read(format!("{trashed}.octo-action.json")).expect("the note");
    quarantine.fail_note_writes_after_temp_when(|_, _| true);
    assert!(
        quarantine
            .update_note(&trashed, |note| note.title = "Other".into())
            .is_err()
    );
    quarantine.clear_note_write_failures();
    assert_eq!(
        std::fs::read(format!("{trashed}.octo-action.json")).expect("the note"),
        before
    );
}

#[test]
fn a_note_change_is_refused_when_its_file_is_gone_or_cannot_be_read() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    let song = f.write_track("A/B/Song.flac", 8);
    let trashed = trash_of(quarantine.move_file(&song, &f.root, LibraryAction::Delete, "alice"));

    quarantine.answer_stat(&trashed, io::ErrorKind::PermissionDenied);
    let refused = quarantine
        .update_note(&trashed, |note| note.title = "Changed".into())
        .expect_err("refused");
    assert!(
        refused.starts_with(&format!("could not read {trashed} (")),
        "{refused}"
    );
    assert!(matches!(
        quarantine.file_state(&trashed),
        FileState::Unreadable(_)
    ));

    quarantine.answer_stat(&trashed, io::ErrorKind::NotFound);
    assert_eq!(
        quarantine.update_note(&trashed, |note| note.title = "Changed".into()),
        Err("the file is no longer in the trash".to_string())
    );
    assert_eq!(quarantine.file_state(&trashed), FileState::Gone);

    quarantine.clear_stat_answers();
    quarantine
        .update_note(&trashed, |note| note.title = "Changed".into())
        .expect("changed");
    let note = quarantine.read_note(&trashed).expect("readable").expect("a note");
    assert_eq!(note.title, "Changed");
}

#[test]
fn a_newer_builds_fields_survive_every_rewrite() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    let song = f.write_track("A/B/Song.flac", 64);
    let trashed = trash_of(quarantine.move_file(&song, &f.root, LibraryAction::Delete, "alice"));
    let note_file = format!("{trashed}.octo-action.json");
    let mut raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&note_file).expect("the note")).expect("json");
    raw["FutureField"] = serde_json::json!({ "A": 1 });
    std::fs::write(&note_file, raw.to_string()).expect("written");
    let future = |path: &str| -> serde_json::Value {
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).expect("the note")).expect("json");
        raw["FutureField"].clone()
    };

    quarantine.record_mappings(&trashed, &[mapping()]);
    assert_eq!(future(&note_file), serde_json::json!({ "A": 1 }));
    quarantine
        .update_note(&trashed, |note| {
            note.revealed_path = Some("/music/A/B/New.flac".into())
        })
        .expect("updated");
    assert_eq!(future(&note_file), serde_json::json!({ "A": 1 }));
    let tidied = [(format!("{}/A", f.root), format!("{}/Z", f.root))];
    assert_eq!(quarantine.move_paths_batch(&f.root, &tidied), 1);
    assert_eq!(future(&note_file), serde_json::json!({ "A": 1 }));
    quarantine
        .update_note(&trashed, |note| {
            note.kept_carry = Some(KeptCarry {
                into: "kept".into(),
                stars: vec![NoteReader::Admin],
                ..Default::default()
            })
        })
        .expect("a carry");
    assert!(quarantine.restore(&trashed, Some(&f.root)).moved);
    assert!(exists(&format!("{}/Z/B/Song.flac", f.root)));
    assert_eq!(
        future(&LibraryActionQuarantine::restored_note_path(&trashed)),
        serde_json::json!({ "A": 1 })
    );
}

#[test]
fn the_note_goes_first_and_never_outlives_a_move_that_did_not_happen() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    let trash = quarantine.root_for(&f.root);

    // A file move that fails after the note was written takes the note with it.
    let one = f.write_track("A/B/One.flac", 64);
    quarantine.fail_next_file_move();
    assert!(
        !quarantine
            .move_file(&one, &f.root, LibraryAction::Delete, "alice")
            .moved
    );
    assert!(exists(&one.absolute_path));
    assert!(notes_under(&trash).is_empty());
    assert_eq!(quarantine.moving_len(), 0);

    // A server stopped between the note and the move leaves a note the next start forgets.
    let two = f.write_track("A/B/Two.flac", 64);
    quarantine.stop_after_next_note_write();
    assert!(
        !quarantine
            .move_file(&two, &f.root, LibraryAction::Delete, "alice")
            .moved
    );
    assert_eq!(notes_under(&trash).len(), 1);
    std::thread::sleep(Duration::from_millis(5));
    let restarted = default_quarantine();
    assert_eq!(restarted.forget_unmoved(&f.root, Utc::now()), 1);
    assert!(notes_under(&trash).is_empty());
    assert!(exists(&two.absolute_path));

    // A move that landed keeps its note.
    let three = f.write_track("A/B/Three.flac", 64);
    let trashed = trash_of(restarted.move_file(&three, &f.root, LibraryAction::Delete, "alice"));
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(restarted.forget_unmoved(&f.root, Utc::now()), 0);
    assert!(exists(&format!("{trashed}.octo-action.json")));
}

#[test]
fn a_move_whose_part_cannot_be_written_moves_nothing() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    let part = NotePart::Aside(KeptAside {
        audio_id: "best".into(),
        ..Default::default()
    });

    let marked = f.write_track("A/B/Marked.flac", 64);
    quarantine.fail_note_writes_when(|_, note| note.kept_aside.is_some());
    let refused = quarantine.move_file_with_part(
        &marked,
        &f.root,
        LibraryAction::BetterQuality,
        "alice",
        false,
        Some(part.clone()),
    );
    assert!(!refused.moved);
    assert_eq!(
        refused.error.as_deref(),
        Some("Octo could not write its note (the test refused this note write)")
    );
    assert!(exists(&marked.absolute_path));
    assert!(notes_under(&f.root).is_empty());
    assert_eq!(quarantine.moving_len(), 0);

    // Without a part a note that cannot be written still lets the move go on, as before.
    quarantine.fail_note_writes_when(|_, _| true);
    assert!(
        quarantine
            .move_file(&marked, &f.root, LibraryAction::Delete, "alice")
            .moved
    );
    quarantine.clear_note_write_failures();

    let other = f.write_track("A/B/Other.flac", 64);
    let trashed = trash_of(quarantine.move_file_with_part(
        &other,
        &f.root,
        LibraryAction::BetterQuality,
        "alice",
        false,
        Some(part),
    ));
    let note = quarantine.read_note(&trashed).expect("readable").expect("a note");
    assert_eq!(
        note.kept_aside.map(|aside| aside.audio_id).as_deref(),
        Some("best")
    );
}

#[test]
fn a_sidecar_that_did_not_move_stays_listed_and_the_rest_come_back() {
    let f = Fixture::new();
    let song = f.write_track("Daft Punk/Discovery/03 - Digital Love.flac", 3);
    let folder = format!("{}/Daft Punk/Discovery", f.root);
    let lrc = format!("{folder}/03 - Digital Love.lrc");
    let txt = format!("{folder}/03 - Digital Love.txt");
    std::fs::write(&lrc, "lrc").expect("written");
    std::fs::write(&txt, "txt").expect("written");
    let quarantine = default_quarantine();
    quarantine.fail_sidecar_move(&txt);

    let trashed =
        trash_of(quarantine.move_file_with_sidecars(&song, &f.root, LibraryAction::Delete, "alice", true));

    assert_eq!(quarantine.note_writes_at(&trashed), 1);
    assert_eq!(quarantine.note_writes(), 1);
    let note = quarantine.read_note(&trashed).expect("readable").expect("a note");
    let mut listed: Vec<String> = note
        .sidecars
        .unwrap_or_default()
        .into_iter()
        .map(|sidecar| sidecar.original_path)
        .collect();
    listed.sort();
    assert_eq!(listed, [lrc.clone(), txt.clone()]);
    assert!(exists(&txt), "the sidecar that could not move stayed");

    assert!(quarantine.restore(&trashed, Some(&f.root)).moved);
    assert!(exists(&song.absolute_path));
    assert_eq!(std::fs::read_to_string(&lrc).expect("back"), "lrc");
    assert_eq!(std::fs::read_to_string(&txt).expect("there"), "txt");
}

#[test]
fn forgetting_unmoved_notes_spares_every_live_move() {
    let f = Fixture::new();
    let quarantine = Arc::new(default_quarantine());

    // A note a stopped move left before the walk began.
    let stale = f.write_track("A/B/Stale.flac", 64);
    quarantine.stop_after_next_note_write();
    assert!(
        !quarantine
            .move_file(&stale, &f.root, LibraryAction::Delete, "alice")
            .moved
    );

    // A live move held just after its note write, stamped before the walk began.
    let early = f.write_track("A/B/Early.flac", 64);
    let paused = quarantine.pause_after_next_note_write();
    let moving_early = {
        let (quarantine, root) = (Arc::clone(&quarantine), f.root.clone());
        std::thread::spawn(move || quarantine.move_file(&early, &root, LibraryAction::Delete, "alice"))
    };
    paused.wait_reached();
    std::thread::sleep(Duration::from_millis(5));
    let walk_began = Utc::now();
    assert_eq!(
        quarantine.forget_unmoved(&f.root, walk_began),
        1,
        "only the stale note goes"
    );
    paused.release();
    let early_trash = trash_of(moving_early.join().expect("joined"));
    assert!(exists(&format!("{early_trash}.octo-action.json")));

    // A live move whose note is stamped after the walk began, seen by another instance with no
    // `moving` entry for it: the stamp alone spares it.
    let late = f.write_track("A/B/Late.flac", 64);
    let paused = quarantine.pause_after_next_note_write();
    let moving_late = {
        let (quarantine, root) = (Arc::clone(&quarantine), f.root.clone());
        std::thread::spawn(move || quarantine.move_file(&late, &root, LibraryAction::Delete, "alice"))
    };
    paused.wait_reached();
    assert_eq!(default_quarantine().forget_unmoved(&f.root, walk_began), 0);
    paused.release();
    let late_trash = trash_of(moving_late.join().expect("joined"));
    assert!(quarantine.restore(&late_trash, Some(&f.root)).moved);
    assert_eq!(quarantine.moving_len(), 0);
}

#[test]
fn a_restore_with_undo_work_left_keeps_it_in_a_restored_note() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    let carry = KeptCarry {
        into: "kept".into(),
        stars: vec![NoteReader::Admin],
        ..Default::default()
    };

    let one = trash_of(quarantine.move_file(
        &f.write_track("A/B/One.flac", 8),
        &f.root,
        LibraryAction::Delete,
        "alice",
    ));
    quarantine
        .update_note(&one, |note| note.kept_carry = Some(carry.clone()))
        .expect("a carry");
    assert!(quarantine.restore(&one, Some(&f.root)).moved);
    assert!(!exists(&format!("{one}.octo-action.json")));
    let restored = quarantine
        .read_restored(&one)
        .expect("readable")
        .expect("a restored note");
    assert_eq!(restored.kept_carry, Some(carry.clone()));
    let walked = quarantine.walk_kept(&f.root);
    assert_eq!(walked.restored.len(), 1);
    assert_eq!(walked.restored[0].trash_path, one);
    assert!(walked.notes.is_empty());

    // A rename that fails keeps the note in the trash, and no start pass forgets it.
    let two = trash_of(quarantine.move_file(
        &f.write_track("A/B/Two.flac", 8),
        &f.root,
        LibraryAction::Delete,
        "alice",
    ));
    quarantine
        .update_note(&two, |note| note.kept_carry = Some(carry.clone()))
        .expect("a carry");
    quarantine.fail_restored_rename(true);
    assert!(quarantine.restore(&two, Some(&f.root)).moved);
    quarantine.fail_restored_rename(false);
    assert!(exists(&format!("{two}.octo-action.json")));
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(default_quarantine().forget_unmoved(&f.root, Utc::now()), 0);
    assert!(exists(&format!("{two}.octo-action.json")));
    assert_eq!(quarantine.walk_kept(&f.root).notes.len(), 1);
    quarantine.mark_restored(&two).expect("renamed");
    assert!(quarantine.read_restored(&two).expect("readable").is_some());

    // Nothing left to undo: the note goes, as before.
    let three = trash_of(quarantine.move_file(
        &f.write_track("A/B/Three.flac", 8),
        &f.root,
        LibraryAction::Delete,
        "alice",
    ));
    quarantine
        .update_note(&three, |note| {
            note.kept_carry = Some(KeptCarry {
                into: "kept".into(),
                done: true,
                ..Default::default()
            })
        })
        .expect("an empty carry");
    assert!(quarantine.restore(&three, Some(&f.root)).moved);
    assert!(!exists(&format!("{three}.octo-action.json")));
    assert_eq!(quarantine.read_restored(&three), Ok(None));

    quarantine.delete_restored(&one).expect("deleted");
    assert_eq!(quarantine.read_restored(&one), Ok(None));
}

#[test]
fn a_notes_paths_must_be_where_octo_puts_them() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    let song = f.write_track("A/B/Song.flac", 8);
    let trashed = trash_of(quarantine.move_file(&song, &f.root, LibraryAction::Delete, "alice"));
    let note = quarantine.read_note(&trashed).expect("readable").expect("a note");
    assert_eq!(quarantine.note_paths_ok(&trashed, &note, &f.root), Ok(()));
    let library = |path: &str| -> Result<(), String> {
        Err(format!(
            "Octo will not touch {path}: its note names a place outside the music folder."
        ))
    };
    let trash = |path: &str| -> Result<(), String> {
        Err(format!(
            "Octo will not touch {path}: its note names a place outside the server's trash."
        ))
    };

    let climbing = format!("{}/../elsewhere/Song.flac", f.root);
    let mut bad = note.clone();
    bad.original_path = climbing.clone();
    assert_eq!(
        quarantine.note_paths_ok(&trashed, &bad, &f.root),
        library(&climbing)
    );

    let in_the_trash = format!("{}/.octo-trash/2026-01-01/Song.flac", f.root);
    let mut bad = note.clone();
    bad.kept_aside = Some(KeptAside {
        audio_path: in_the_trash.clone(),
        ..Default::default()
    });
    assert_eq!(
        quarantine.note_paths_ok(&trashed, &bad, &f.root),
        library(&in_the_trash)
    );

    let mut kept = note.clone();
    kept.kept_move = Some(KeptMove {
        target_path: format!("{}/A/B/Marked.flac", f.root),
        target_trash: format!("{}/old-bin/2026-11-01/A/B/Marked.flac", f.root),
        ..Default::default()
    });
    assert_eq!(
        quarantine.note_paths_ok(&trashed, &kept, &f.root),
        Ok(()),
        "a folder an earlier setting named is still the trash"
    );
    for outside in [
        format!("{}/Albums/x.flac", f.root),
        "/elsewhere/.octo-trash/2026-01-01/x.flac".to_string(),
        format!("{}/.octo-trash/x.flac", f.root),
    ] {
        let mut bad = kept.clone();
        if let Some(kept) = bad.kept_move.as_mut() {
            kept.target_trash = outside.clone();
        }
        assert_eq!(quarantine.note_paths_ok(&trashed, &bad, &f.root), trash(&outside));
    }
    assert_eq!(
        quarantine.note_paths_ok(&song.absolute_path, &note, &f.root),
        trash(&song.absolute_path),
        "the note's own trashed file is checked too"
    );
}

#[cfg(unix)]
#[test]
fn a_link_below_the_music_folder_is_refused_and_a_linked_music_folder_is_not() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let real = dir.path().join("real");
    std::fs::create_dir_all(real.join("A").join("B")).expect("folders");
    let root = dir.path().join("music").to_string_lossy().into_owned();
    std::os::unix::fs::symlink(&real, &root).expect("a linked music folder");
    let song = format!("{root}/A/B/Song.flac");
    std::fs::write(&song, [0u8; 8]).expect("written");
    let quarantine = default_quarantine();

    let trashed = trash_of(quarantine.move_file(&track(&song, 8), &root, LibraryAction::Delete, "alice"));
    let note = quarantine.read_note(&trashed).expect("readable").expect("a note");
    assert_eq!(quarantine.note_paths_ok(&trashed, &note, &root), Ok(()));
    assert!(quarantine.restore(&trashed, Some(&root)).moved);

    let outside = dir.path().join("outside");
    std::fs::create_dir_all(outside.join("2026-01-01")).expect("folders");
    std::fs::write(outside.join("2026-01-01").join("x.flac"), [0u8; 8]).expect("written");
    std::os::unix::fs::symlink(&outside, format!("{root}/bin-link")).expect("a linked folder");
    let linked = format!("{root}/bin-link/2026-01-01/x.flac");
    assert_eq!(
        quarantine.note_paths_ok(&linked, &note, &root),
        Err(format!(
            "Octo will not touch {linked}: its note names a place outside the server's trash."
        ))
    );

    let link = format!("{root}/A/B/Link.flac");
    std::os::unix::fs::symlink(&song, &link).expect("a link");
    let mut linking = note.clone();
    linking.original_path = link.clone();
    assert_eq!(
        quarantine.note_paths_ok(&trashed, &linking, &root),
        Err(format!(
            "Octo will not touch {link}: its note names a place outside the music folder."
        ))
    );
}

// ---- The note index ---------------------------------------------------------------------------

#[test]
fn a_quarantine_never_filled_keeps_no_index() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    for n in 0..100 {
        let song = f.write_track(&format!("A/B/{n}.flac"), 8);
        assert!(
            quarantine
                .move_file(&song, &f.root, LibraryAction::Delete, "alice")
                .moved
        );
    }
    assert!(!quarantine.index_filled());
    assert_eq!(quarantine.index_len(), 0);
    assert!(quarantine.trashed_notes().is_empty());
}

#[test]
fn the_index_follows_moves_restores_sweeps_and_notes_deleted_by_hand() {
    let f = Fixture::new();
    let quarantine = quarantine(LibraryActionSettings {
        quarantine_retention_days: 30,
        ..Default::default()
    });
    let journal = LibraryActionJournal::new();
    let first = trash_of(quarantine.move_file(
        &f.write_track("A/B/One.flac", 8),
        &f.root,
        LibraryAction::Delete,
        "alice",
    ));
    quarantine.fill_index(&f.root, &journal);
    quarantine.reset_walks();

    let second = trash_of(quarantine.move_file(
        &f.write_track("A/B/Two.flac", 8),
        &f.root,
        LibraryAction::Delete,
        "alice",
    ));
    let mut both = vec![first.clone(), second.clone()];
    both.sort();
    assert_eq!(listed(&quarantine), both);
    assert_eq!(quarantine.walks(), 0, "a new removal is listed with no walk");

    assert!(quarantine.restore(&second, Some(&f.root)).moved);
    assert_eq!(listed(&quarantine), std::slice::from_ref(&first));

    let old = day_folder(&quarantine.root_for(&f.root), Utc::now() - TimeDelta::days(40));
    let gone = put_note(&old, "Gone.flac");
    quarantine.fill_index(&f.root, &journal);
    assert!(listed(&quarantine).contains(&gone));
    assert_eq!(quarantine.sweep_gone_at(&f.root, Utc::now()).folders, [old]);
    assert_eq!(listed(&quarantine), std::slice::from_ref(&first));

    std::fs::remove_file(format!("{first}.octo-action.json")).expect("deleted by hand");
    assert_eq!(
        listed(&quarantine),
        std::slice::from_ref(&first),
        "listed until the next fill"
    );
    quarantine.fill_index(&f.root, &journal);
    assert!(listed(&quarantine).is_empty());
}

#[test]
fn a_note_written_while_a_fill_walks_is_kept_by_the_swap() {
    let f = Fixture::new();
    let quarantine = Arc::new(default_quarantine());
    let first = f.write_track("Artist/AlbumA/One.flac", 8);
    let first_trash = trash_of(quarantine.move_file(&first, &f.root, LibraryAction::Delete, "alice"));
    let journal = Arc::new(LibraryActionJournal::new());

    let paused = quarantine.pause_fill_after("AlbumA");
    let filling = {
        let (quarantine, journal, root) = (Arc::clone(&quarantine), Arc::clone(&journal), f.root.clone());
        std::thread::spawn(move || quarantine.fill_index(&root, &journal))
    };
    paused.wait_reached();
    let second = f.write_track("Artist/AlbumA/Two.flac", 8);
    let second_trash = trash_of(quarantine.move_file(&second, &f.root, LibraryAction::Delete, "alice"));
    paused.release();
    filling.join().expect("the fill");

    let mut both = vec![first_trash, second_trash];
    both.sort();
    assert_eq!(listed(&quarantine), both);
}

#[test]
fn a_second_fill_waits_for_the_one_walking_and_never_walks_itself() {
    let f = Fixture::new();
    let quarantine = Arc::new(default_quarantine());
    let journal = Arc::new(LibraryActionJournal::new());
    assert!(
        quarantine
            .move_file(
                &f.write_track("A/B/Song.flac", 8),
                &f.root,
                LibraryAction::Delete,
                "alice"
            )
            .moved
    );

    let paused = quarantine.pause_fill_after("B");
    let first = {
        let (quarantine, journal, root) = (Arc::clone(&quarantine), Arc::clone(&journal), f.root.clone());
        std::thread::spawn(move || quarantine.fill_index(&root, &journal))
    };
    paused.wait_reached();
    let (done, finished) = mpsc::channel();
    let second = {
        let (quarantine, journal, root) = (Arc::clone(&quarantine), Arc::clone(&journal), f.root.clone());
        std::thread::spawn(move || {
            quarantine.fill_index(&root, &journal);
            let _ = done.send(());
        })
    };
    assert!(
        finished.recv_timeout(Duration::from_millis(300)).is_err(),
        "the second fill waits for the first"
    );
    paused.release();
    first.join().expect("the first fill");
    finished
        .recv_timeout(Duration::from_secs(60))
        .expect("the second fill ended with the first");
    second.join().expect("the second fill");

    assert_eq!(quarantine.fill_walks(), 1);
    assert_eq!(quarantine.trashed_notes().len(), 1);
}

#[test]
fn a_fill_keeps_unchanged_entries_and_reads_an_older_notes_tags_once() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    let journal = LibraryActionJournal::new();
    let trash = quarantine.root_for(&f.root);
    let trashed = older_note(&trash, &f.root, "Teardrop.mp3", Some("Teardrop"));
    let titles = |quarantine: &LibraryActionQuarantine| -> Vec<String> {
        quarantine
            .trashed_notes()
            .into_iter()
            .map(|note| note.title)
            .collect()
    };

    for _ in 0..3 {
        quarantine.fill_index(&f.root, &journal);
        assert_eq!(titles(&quarantine), ["Teardrop"]);
    }
    assert_eq!(quarantine.tag_reads().len(), 1);

    let note_file = format!("{trashed}.octo-action.json");
    let text = std::fs::read_to_string(&note_file).expect("the note");
    std::fs::write(
        &note_file,
        text.replace(r#""Username":"alice""#, r#""Username":"alice-again""#),
    )
    .expect("written");
    quarantine.fill_index(&f.root, &journal);
    assert_eq!(quarantine.tag_reads().len(), 2);
    assert_eq!(titles(&quarantine), ["Teardrop"]);
}

#[test]
fn an_older_note_takes_its_words_from_its_journal_row_else_its_tags_else_its_name() {
    let f = Fixture::new();
    let quarantine = default_quarantine();
    let trash = quarantine.root_for(&f.root);
    let tagged = older_note(&trash, &f.root, "Teardrop.mp3", Some("Teardrop"));
    let untagged = older_note(&trash, &f.root, "Plain.mp3", None);
    let in_the_journal = older_note(&trash, &f.root, "Angel.mp3", Some("A tag nobody reads"));
    let journal = LibraryActionJournal::new();
    journal.record(row_naming(&in_the_journal, "Angel"));

    quarantine.fill_index(&f.root, &journal);

    let words = |trash_path: &str| {
        let note = quarantine
            .trashed_notes()
            .into_iter()
            .find(|note| note.trash_path == trash_path)
            .expect("listed");
        (note.title, note.artist, note.album)
    };
    assert_eq!(
        words(&tagged),
        ("Teardrop".to_string(), String::new(), "Mezzanine".to_string())
    );
    assert_eq!(
        words(&untagged),
        ("Plain.mp3".to_string(), String::new(), String::new())
    );
    assert_eq!(
        words(&in_the_journal),
        (
            "Angel".to_string(),
            "Massive Attack".to_string(),
            "Mezzanine".to_string()
        )
    );
    let reads = quarantine.tag_reads();
    assert_eq!(reads.len(), 2, "the note its journal row names reads no tags");
    let cover_free = format!("{:?}", ParseOptions::new().read_cover_art(false));
    assert!(reads.iter().all(|read| *read == cover_free), "{reads:?}");
    assert_ne!(cover_free, format!("{:?}", ParseOptions::new()));
}

#[tokio::test]
async fn quarantine_with_pass_stamps_action_id_and_revealing_to_and_refuses_stale_pass() {
    use crate::services::gate::{GateCancel, PointOneOutcome, Target, TargetSet, TestGate};

    let f = Fixture::new();
    let pool = f._dir.path().join("pool");
    std::fs::create_dir_all(&pool).expect("pool");
    let quarantine = default_quarantine();
    let song = f.write_track("Artist/Song.flac", 11);

    let gate = TestGate::new(Path::new(&f.root), &pool);
    let mut unlocked = gate.mint_unlocked();
    let pass = match gate
        .gate
        .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(p) => p.into_passes(),
        other => panic!("expected fresh pass, got {other:?}"),
    };

    let moved = quarantine
        .move_file_with_pass(
            &pass,
            &song,
            &f.root,
            LibraryAction::WrongSong,
            "alice",
            Some("act-test-123"),
        )
        .expect("move_file_with_pass");
    assert!(moved.moved, "{:?}", moved.error);
    let trashed = moved.quarantine_path.expect("quarantine path");

    let note = quarantine
        .read_note_with_pass(&pass, &trashed)
        .expect("read_note")
        .expect("parse")
        .expect("present");
    assert_eq!(note.action_id.as_deref(), Some("act-test-123"));
    assert_eq!(note.revealing_to, None);

    let reveal_target = combine(&f.root, "Artist/Song.flac");
    quarantine
        .write_revealing_to_with_pass(&pass, &trashed, &reveal_target)
        .expect("write_revealing_to");
    let updated = quarantine
        .read_note_with_pass(&pass, &trashed)
        .expect("read_note")
        .expect("parse")
        .expect("present");
    assert_eq!(updated.revealing_to.as_deref(), Some(reveal_target.as_str()));

    gate.gate.bump_epoch_for_tests(Target::MusicRoot);
    let err = quarantine
        .restore_with_pass(&pass, &trashed, Some(&f.root))
        .expect_err("stale pass refused");
    assert!(err.is_stale(), "{err:?}");

    let fresh = match gate
        .gate
        .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(p) => p.into_passes(),
        other => panic!("expected fresh pass 2, got {other:?}"),
    };
    let restored = quarantine
        .restore_with_pass(&fresh, &trashed, Some(&f.root))
        .expect("restored");
    assert!(restored.moved, "{:?}", restored.error);
    assert!(Path::new(&song.absolute_path).exists());
}
