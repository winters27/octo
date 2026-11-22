use std::sync::atomic::{AtomicI64, Ordering};

use chrono::TimeZone;

use super::*;

// ---- helpers ---------------------------------------------------------------------------------

/// A file of `bytes` bytes at `relative` under `dir`; returns its full path.
fn write(dir: &Path, relative: &str, bytes: usize) -> String {
    let full = dir.join(relative);
    std::fs::create_dir_all(full.parent().expect("a folder")).expect("folders");
    std::fs::write(&full, vec![7u8; bytes]).expect("written");
    full.to_string_lossy().into_owned()
}

fn song(id: &str, path: &str) -> ResolvedSongFile {
    ResolvedSongFile {
        navidrome_id: id.into(),
        absolute_path: path.into(),
        size_bytes: 1,
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
        suffix: "flac".into(),
        duration_seconds: Some(330),
        source: PathSource::NativeApi,
        album_artist: Some("Massive Attack".into()),
        raw_path: Some("Massive Attack/Mezzanine/Teardrop.flac".into()),
        library_id: Some(3),
    }
}

/// A row of the song list for the file at `relative`, as Navidrome read it at `size`.
fn row(id: &str, relative: &str, size: i64) -> LibrarySongRow {
    LibrarySongRow {
        id: id.into(),
        path: relative.into(),
        size,
        suffix: "flac".into(),
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        album: Some("Mezzanine".into()),
        library_id: Some(3),
        ..Default::default()
    }
}

/// A clock that moves one second at every look.
fn ticking() -> Clock {
    let seconds = Arc::new(AtomicI64::new(0));
    Clock::new(move || {
        Utc.with_ymd_and_hms(2026, 11, 1, 10, 0, 0).unwrap()
            + TimeDelta::seconds(seconds.fetch_add(1, Ordering::SeqCst))
    })
}

fn memory(dir: &Path) -> (Arc<EditWritten>, Arc<FolderSources>) {
    let written = EditWritten::load(None);
    let sources = FolderSources::new(dir);
    written.bind(sources.clone());
    (written, sources)
}

fn rewrite(path: &str, bytes: usize) {
    // A later write time even on a file system that keeps seconds.
    let before = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .expect("a time");
    std::fs::write(path, vec![9u8; bytes]).expect("written");
    let file = std::fs::OpenOptions::new().write(true).open(path).expect("opens");
    file.set_modified(before + std::time::Duration::from_secs(5))
        .expect("set");
}

// ---- serving what was written ------------------------------------------------------------------

#[test]
fn a_noted_file_is_served_whole_while_it_keeps_its_stamp() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, _) = memory(dir.path());
    let path = write(dir.path(), "Massive Attack/Mezzanine/Teardrop.flac", 4096);

    written.note(&song("nd-1", &path));

    let found = written.find("nd-1").expect("remembered");
    assert_eq!(found.absolute_path, path);
    assert_eq!(
        found.size_bytes, 4096,
        "the size is the file's now, not what the song said"
    );
    assert_eq!(
        found.raw_path.as_deref(),
        Some("Massive Attack/Mezzanine/Teardrop.flac")
    );
    assert_eq!(found.library_id, Some(3));
    assert_eq!(found.album_artist.as_deref(), Some("Massive Attack"));
    assert!(written.holds("nd-1"));
    assert!(written.find("nd-2").is_none(), "another song is never served");
}

#[test]
fn a_copy_of_another_id_is_never_served_for_this_one() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, _) = memory(dir.path());
    let own = write(dir.path(), "Massive Attack/Mezzanine/Teardrop.flac", 4096);
    let copy = write(dir.path(), "manual/Teardrop.flac", 4096);
    written.note(&song("nd-1", &own));
    written.note(&song("nd-2", &copy));

    assert_eq!(written.find("nd-1").expect("its own").absolute_path, own);
    assert_eq!(written.find("nd-2").expect("its own").absolute_path, copy);
    assert!(written.find("nd-3").is_none());
}

#[test]
fn a_hand_edit_ends_the_entry_and_a_note_with_no_file_makes_none() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, _) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    written.note(&song("nd-1", &path));
    assert!(written.find("nd-1").is_some());

    rewrite(&path, 5000);

    assert!(
        written.find("nd-1").is_none(),
        "the file is no longer what Octo left"
    );
    assert!(!written.holds("nd-1"), "and the entry ends with it");

    written.note(&song("nd-2", &format!("{}/missing.flac", dir.path().display())));
    assert!(!written.holds("nd-2"));
    written.note(&song("", &path));
    assert_eq!(written.count(), 0);
}

#[test]
fn a_vanished_file_ends_the_entry_only_while_the_music_folder_can_be_read() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = dir.path().join("music");
    let (written, _) = memory(&root);
    let path = write(&root, "a/One.flac", 4096);
    let other = write(&root, "a/Two.flac", 4096);
    written.note(&song("nd-1", &path));
    written.note(&song("nd-2", &other));

    std::fs::remove_file(&path).expect("gone");
    assert!(written.find("nd-1").is_none());
    assert!(!written.holds("nd-1"), "the folder is there and the file is not");

    // The whole music folder gone (a mount that is down) tells nothing about the file.
    std::fs::remove_dir_all(&root).expect("unmounted");
    assert!(written.find("nd-2").is_none());
    assert!(
        written.holds("nd-2"),
        "the entry waits for the folder to come back"
    );
}

#[test]
fn a_write_older_than_thirty_days_ends() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let now = Arc::new(Mutex::new(Utc.with_ymd_and_hms(2026, 11, 1, 10, 0, 0).unwrap()));
    let clock = {
        let now = Arc::clone(&now);
        Clock::new(move || *now.lock())
    };
    let written = EditWritten::load_with(None, clock);
    written.bind(FolderSources::new(dir.path()));
    let path = write(dir.path(), "a/One.flac", 4096);
    written.note(&song("nd-1", &path));

    *now.lock() += TimeDelta::days(29);
    assert!(written.find("nd-1").is_some());
    *now.lock() += TimeDelta::days(2);
    assert!(written.find("nd-1").is_none());
    assert!(!written.holds("nd-1"));
}

#[test]
fn nothing_is_served_until_the_memory_knows_where_the_library_is() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let written = EditWritten::load(None);
    let path = write(dir.path(), "a/One.flac", 4096);
    written.note(&song("nd-1", &path));
    assert!(written.holds("nd-1"));
    assert!(written.find("nd-1").is_none());
    written.bind(FolderSources::new(dir.path()));
    assert!(written.find("nd-1").is_some());
}

#[test]
fn a_file_outside_the_music_folder_is_never_served() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = dir.path().join("music");
    std::fs::create_dir_all(&root).expect("folder");
    let (written, _) = memory(&root);
    let outside = write(dir.path(), "elsewhere/One.flac", 4096);
    written.note(&song("nd-1", &outside));
    assert!(written.find("nd-1").is_none());
}

#[test]
fn the_oldest_writes_go_first_past_the_cap() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let written = EditWritten::load_with(None, ticking());
    written.bind(FolderSources::new(dir.path()));
    let path = write(dir.path(), "a/One.flac", 64);
    for number in 0..=MAX_ENTRIES {
        written.note(&song(&format!("nd-{number}"), &path));
    }
    assert_eq!(written.count(), MAX_ENTRIES);
    assert!(!written.holds("nd-0"), "the oldest went");
    assert!(written.holds("nd-1"));
    assert!(written.holds(&format!("nd-{MAX_ENTRIES}")));
}

// ---- the reads that end an entry ---------------------------------------------------------------

/// The microsecond a file was last written, as Navidrome's `updatedAt` text.
fn updated_at_of(path: &str) -> String {
    let modified = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .expect("a time");
    DateTime::<Utc>::from(modified).to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

#[test]
fn a_still_read_whose_row_shows_the_write_ends_the_entry_and_one_that_does_not_leaves_it() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, _) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    written.note(&song("nd-1", &path));
    let own_size = 4096;

    let mut shows = row("nd-1", "a/One.flac", own_size);
    // An older read: Navidrome's last read was before the write.
    let mut older = row("nd-1", "a/One.flac", 3000);
    older.updated_at = Some("2020-01-01T00:00:00Z".into());
    written.settle(&LibraryAlbumIndex::new(vec![older]).with_still(true));
    assert!(written.holds("nd-1"), "an older row is no proof");

    // The size is right and the time is not.
    shows.updated_at = Some("2020-01-01T00:00:00Z".into());
    written.settle(&LibraryAlbumIndex::new(vec![shows.clone()]).with_still(true));
    assert!(written.holds("nd-1"));

    // A read a scan touched shows nothing, even with the right row in it.
    let mut right = row("nd-1", "a/One.flac", own_size);
    right.updated_at = Some(updated_at_of(&path));
    written.settle(&LibraryAlbumIndex::new(vec![right]));
    assert!(written.holds("nd-1"), "a read that is not still is no proof");

    // The time is right and the size is not.
    let mut wrong_size = row("nd-1", "a/One.flac", 3000);
    wrong_size.updated_at = Some(updated_at_of(&path));
    written.settle(&LibraryAlbumIndex::new(vec![wrong_size]).with_still(true));
    assert!(written.holds("nd-1"));

    // Another song's row says nothing.
    let mut other = row("nd-2", "a/One.flac", own_size);
    other.updated_at = Some(updated_at_of(&path));
    written.settle(&LibraryAlbumIndex::new(vec![other]).with_still(true));
    assert!(written.holds("nd-1"));

    // The row that shows this write ends it.
    shows.updated_at = Some(updated_at_of(&path));
    written.settle(&LibraryAlbumIndex::new(vec![shows]).with_still(true));
    assert!(!written.holds("nd-1"));
}

#[test]
fn a_still_read_also_ends_an_entry_whose_file_changed_since() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, _) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    let kept = write(dir.path(), "a/Two.flac", 4096);
    written.note(&song("nd-1", &path));
    written.note(&song("nd-2", &kept));
    rewrite(&path, 5000);

    written.settle(&LibraryAlbumIndex::new(Vec::new()).with_still(true));

    assert!(!written.holds("nd-1"));
    assert!(
        written.holds("nd-2"),
        "a file as Octo left it stays until Navidrome has read it"
    );
}

// ---- mapping a write that knows only its path --------------------------------------------------

#[test]
fn a_write_by_path_is_noted_for_the_one_row_that_named_that_file_at_its_size_before() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, sources) = memory(dir.path());
    let path = write(dir.path(), "Massive Attack/Mezzanine/Teardrop.flac", 4096);
    sources.read(vec![
        row("nd-1", "Massive Attack/Mezzanine/Teardrop.flac", 4096),
        row("nd-2", "Massive Attack/Mezzanine/Other.flac", 4096),
    ]);
    // A cover went in: the file is larger than the row says.
    std::fs::write(&path, vec![7u8; 6000]).expect("written");

    written.note_path(&path, 4096);

    let found = written.find("nd-1").expect("noted for the row");
    assert_eq!(found.absolute_path, path);
    assert_eq!(found.size_bytes, 6000);
    assert_eq!(
        found.raw_path.as_deref(),
        Some("Massive Attack/Mezzanine/Teardrop.flac")
    );
    assert_eq!(found.library_id, Some(3));
    assert!(!written.holds("nd-2"));
    assert_eq!(written.count(), 1);
}

#[test]
fn a_write_that_kept_the_size_notes_nothing() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, sources) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    sources.read(vec![row("nd-1", "a/One.flac", 4096)]);

    written.note_path(&path, 4096);

    assert_eq!(written.count(), 0, "the row still proves a file of the same size");
}

#[test]
fn a_write_with_no_row_of_the_size_before_or_two_rows_of_it_notes_nothing() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, sources) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    std::fs::write(&path, vec![7u8; 6000]).expect("written");

    // Before the library is read, nothing maps.
    written.note_path(&path, 4096);
    assert_eq!(written.count(), 0);

    // A row of another size is another file's.
    sources.read(vec![row("nd-1", "a/One.flac", 5000)]);
    written.note_path(&path, 4096);
    assert_eq!(written.count(), 0);

    // Two rows naming the one file (two libraries over one folder): no telling which.
    sources.read(vec![
        row("nd-1", "a/One.flac", 4096),
        row("nd-2", "a/One.flac", 4096),
    ]);
    written.note_path(&path, 4096);
    assert_eq!(written.count(), 0);

    // A row whose path is only the file's name in another folder is not it.
    sources.read(vec![row("nd-3", "b/One.flac", 4096)]);
    written.note_path(&path, 4096);
    assert_eq!(written.count(), 0);

    // The twin: one row, the right size and path.
    sources.read(vec![row("nd-1", "a/One.flac", 4096)]);
    written.note_path(&path, 4096);
    assert_eq!(written.count(), 1);
}

#[test]
fn a_second_write_by_path_before_navidrome_reads_the_first_follows_the_memory() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, sources) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    sources.read(vec![row("nd-1", "a/One.flac", 4096)]);
    std::fs::write(&path, vec![7u8; 6000]).expect("written");
    written.note_path(&path, 4096);
    assert_eq!(written.find("nd-1").expect("first").size_bytes, 6000);

    // Another writer grows the file again; the row still says 4096, as Navidrome has not scanned.
    rewrite(&path, 7000);
    written.note_path(&path, 6000);

    let found = written.find("nd-1").expect("the second write is remembered too");
    assert_eq!(
        (found.size_bytes, found.absolute_path.as_str()),
        (7000, path.as_str())
    );
    assert_eq!(written.count(), 1);

    // The twin: a size before that neither the memory nor a row knows notes nothing new.
    rewrite(&path, 8000);
    written.note_path(&path, 5000);
    assert!(
        written.find("nd-1").is_none(),
        "the entry no longer matches the file"
    );
}

// ---- the file ----------------------------------------------------------------------------------

#[test]
fn a_restart_keeps_the_whole_file_with_its_navidrome_path_and_library() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let state = dir.path().join("config").join("edit-written.json");
    let root = dir.path().join("music");
    let before = EditWritten::load(Some(state.clone()));
    before.bind(FolderSources::new(&root));
    let path = write(&root, "Massive Attack/Mezzanine/Teardrop.flac", 4096);
    before.note(&song("nd-1", &path));
    let served = before.find("nd-1").expect("remembered");
    before.flush();

    let after = EditWritten::load(Some(state));
    after.bind(FolderSources::new(&root));

    assert_eq!(after.find("nd-1"), Some(served));
}

#[test]
fn a_damaged_file_loads_empty_and_is_written_whole_by_the_next_note() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = write(dir.path(), "a/One.flac", 4096);
    for bytes in [b"{ not json".to_vec(), vec![0xff, 0xfe, 0x00, 0x41]] {
        let state = dir.path().join("edit-written.json");
        std::fs::write(&state, &bytes).expect("written");
        let written = EditWritten::load(Some(state.clone()));
        written.bind(FolderSources::new(dir.path()));
        assert_eq!(written.count(), 0);

        written.note(&song("nd-1", &path));
        written.flush();

        let saved: Saved =
            serde_json::from_str(&std::fs::read_to_string(&state).expect("the file")).expect("json");
        assert!(saved.entries.contains_key("nd-1"));
    }
}

#[test]
fn a_file_that_could_not_be_read_at_boot_is_read_again_before_it_is_written_over() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let state = dir.path().join("edit-written.json");
    let path = write(dir.path(), "a/One.flac", 4096);
    let other = write(dir.path(), "a/Two.flac", 4096);
    // The file the first run left, set aside while the second one starts.
    let first = {
        let written = EditWritten::load(Some(state.clone()));
        written.bind(FolderSources::new(dir.path()));
        written.note(&song("nd-1", &path));
        written.flush();
        std::fs::read_to_string(&state).expect("the file")
    };
    std::fs::remove_file(&state).expect("set aside");
    // A folder where the file belongs: reading it is an IO error, not a damaged file.
    std::fs::create_dir(&state).expect("a folder");
    let written = EditWritten::load(Some(state.clone()));
    written.bind(FolderSources::new(dir.path()));
    std::fs::remove_dir(&state).expect("gone");
    std::fs::write(&state, first).expect("back");

    written.note(&song("nd-2", &other));
    written.flush();

    let saved: Saved =
        serde_json::from_str(&std::fs::read_to_string(&state).expect("the file")).expect("json");
    assert!(saved.entries.contains_key("nd-1"), "what was there stays");
    assert!(saved.entries.contains_key("nd-2"));
}

#[test]
fn a_file_that_still_cannot_be_read_is_never_written_over_and_the_memory_still_serves() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let state = dir.path().join("edit-written.json");
    std::fs::create_dir(&state).expect("a folder");
    let written = EditWritten::load(Some(state.clone()));
    written.bind(FolderSources::new(dir.path()));
    let path = write(dir.path(), "a/One.flac", 4096);

    written.note(&song("nd-1", &path));
    written.flush();

    assert!(state.is_dir(), "the folder is still there");
    assert!(written.find("nd-1").is_some());
}

#[test]
fn nothing_is_written_when_nothing_changed_and_a_memory_with_no_file_never_writes() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let state = dir.path().join("edit-written.json");
    let written = EditWritten::load(Some(state.clone()));
    written.flush();
    assert!(!state.exists(), "nothing was noted");

    let path = write(dir.path(), "a/One.flac", 4096);
    written.note(&song("nd-1", &path));
    written.flush();
    let first = std::fs::metadata(&state)
        .and_then(|m| m.modified())
        .expect("written");
    written.flush();
    assert_eq!(
        std::fs::metadata(&state)
            .and_then(|m| m.modified())
            .expect("there"),
        first
    );

    let memory_only = EditWritten::load(None);
    memory_only.note(&song("nd-1", &path));
    memory_only.flush();
    assert_eq!(memory_only.count(), 1);
}
