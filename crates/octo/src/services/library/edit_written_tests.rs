use std::sync::atomic::{AtomicI64, Ordering};

use chrono::TimeZone;

use super::*;

// ---- helpers ---------------------------------------------------------------------------------

/// A note of a file as it stands now, as a writer that stamped it would make.
trait NoteNow {
    fn note_now(&self, file: &ResolvedSongFile);
    fn note_path_now(&self, path: &str, size_before: u64);
}

impl NoteNow for EditWritten {
    fn note_now(&self, file: &ResolvedSongFile) {
        if std::fs::metadata(&file.absolute_path).is_ok_and(|m| m.is_file()) {
            self.note(file, &Stamp::of_file(&file.absolute_path));
        }
    }

    fn note_path_now(&self, path: &str, size_before: u64) {
        if std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
            self.note_path(&Stamp::of_file(path), size_before);
        }
    }
}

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

    written.note_now(&song("nd-1", &path));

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
    written.note_now(&song("nd-1", &own));
    written.note_now(&song("nd-2", &copy));

    assert_eq!(written.find("nd-1").expect("its own").absolute_path, own);
    assert_eq!(written.find("nd-2").expect("its own").absolute_path, copy);
    assert!(written.find("nd-3").is_none());
}

#[test]
fn a_hand_edit_ends_the_entry_and_a_note_with_no_file_makes_none() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, _) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    written.note_now(&song("nd-1", &path));
    assert!(written.find("nd-1").is_some());

    rewrite(&path, 5000);

    assert!(
        written.find("nd-1").is_none(),
        "the file is no longer what Octo left"
    );
    assert!(!written.holds("nd-1"), "and the entry ends with it");

    written.note_now(&song("nd-2", &format!("{}/missing.flac", dir.path().display())));
    assert!(!written.holds("nd-2"));
    written.note_now(&song("", &path));
    assert_eq!(written.count(), 0);
}

#[test]
fn a_vanished_file_ends_the_entry_only_while_the_music_folder_can_be_read() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = dir.path().join("music");
    let (written, _) = memory(&root);
    let path = write(&root, "a/One.flac", 4096);
    let other = write(&root, "a/Two.flac", 4096);
    written.note_now(&song("nd-1", &path));
    written.note_now(&song("nd-2", &other));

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
    written.note_now(&song("nd-1", &path));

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
    written.note_now(&song("nd-1", &path));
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
    written.note_now(&song("nd-1", &outside));
    assert!(written.find("nd-1").is_none());
}

#[test]
fn the_oldest_writes_go_first_past_the_cap() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let written = EditWritten::load_with(None, ticking());
    written.bind(FolderSources::new(dir.path()));
    let path = write(dir.path(), "a/One.flac", 64);
    for number in 0..=MAX_ENTRIES {
        written.note_now(&song(&format!("nd-{number}"), &path));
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
    written.note_now(&song("nd-1", &path));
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
fn an_entry_whose_file_changed_since_waits_for_a_find_when_no_row_says_navidrome_read_it() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, _) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    let kept = write(dir.path(), "a/Two.flac", 4096);
    written.note_now(&song("nd-1", &path));
    written.note_now(&song("nd-2", &kept));
    rewrite(&path, 5000);

    written.settle(&LibraryAlbumIndex::new(Vec::new()).with_still(true));

    assert!(
        written.holds("nd-1"),
        "a read with no row for it looks at no file"
    );
    assert!(written.find("nd-1").is_none(), "a find ends it");
    assert!(!written.holds("nd-1"));
    assert!(
        written.holds("nd-2"),
        "a file as Octo left it stays until Navidrome has read it"
    );
}

#[test]
fn a_stamp_made_for_another_file_is_refused() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, _) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    let other = write(dir.path(), "a/Two.flac", 4096);

    written.note(&song("nd-1", &path), &Stamp::of_file(&other));
    assert!(!written.holds("nd-1"));

    // The twin: its own file's stamp is taken.
    written.note(&song("nd-1", &path), &Stamp::of_file(&path));
    assert!(written.holds("nd-1"));
}

#[test]
fn a_write_whose_time_the_mount_cut_to_the_second_still_stands_as_octo_left_it() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, _) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    let with_fraction = std::time::UNIX_EPOCH + std::time::Duration::new(1_795_760_551, 570_150_111);
    let set = |time| {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("opens")
            .set_modified(time)
            .expect("set")
    };
    set(with_fraction);
    written.note(&song("nd-1", &path), &Stamp::of_file(&path));
    // pCloud keeps whole seconds: once uploaded, the file shows the second without its fraction.
    set(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_795_760_551));

    assert!(
        written.find("nd-1").is_some(),
        "the same file, its time cut to the second"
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

    written.note_path_now(&path, 4096);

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

    written.note_path_now(&path, 4096);

    assert_eq!(written.count(), 0, "the row still proves a file of the same size");
}

#[test]
fn a_write_with_no_row_of_the_size_before_or_two_rows_of_it_notes_nothing() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, sources) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    std::fs::write(&path, vec![7u8; 6000]).expect("written");

    // Before the library is read, nothing maps.
    written.note_path_now(&path, 4096);
    assert_eq!(written.count(), 0);

    // A row of another size is another file's.
    sources.read(vec![row("nd-1", "a/One.flac", 5000)]);
    written.note_path_now(&path, 4096);
    assert_eq!(written.count(), 0);

    // Two rows naming the one file (two libraries over one folder): no telling which.
    sources.read(vec![
        row("nd-1", "a/One.flac", 4096),
        row("nd-2", "a/One.flac", 4096),
    ]);
    written.note_path_now(&path, 4096);
    assert_eq!(written.count(), 0);

    // A row whose path is only the file's name in another folder is not it.
    sources.read(vec![row("nd-3", "b/One.flac", 4096)]);
    written.note_path_now(&path, 4096);
    assert_eq!(written.count(), 0);

    // The twin: one row, the right size and path.
    sources.read(vec![row("nd-1", "a/One.flac", 4096)]);
    written.note_path_now(&path, 4096);
    assert_eq!(written.count(), 1);
}

#[test]
fn a_second_write_by_path_before_navidrome_reads_the_first_follows_the_memory() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, sources) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    sources.read(vec![row("nd-1", "a/One.flac", 4096)]);
    std::fs::write(&path, vec![7u8; 6000]).expect("written");
    written.note_path_now(&path, 4096);
    assert_eq!(written.find("nd-1").expect("first").size_bytes, 6000);

    // Another writer grows the file again; the row still says 4096, as Navidrome has not scanned.
    rewrite(&path, 7000);
    written.note_path_now(&path, 6000);

    let found = written.find("nd-1").expect("the second write is remembered too");
    assert_eq!(
        (found.size_bytes, found.absolute_path.as_str()),
        (7000, path.as_str())
    );
    assert_eq!(written.count(), 1);

    // The twin: a size before that neither the memory nor a row knows notes nothing new.
    rewrite(&path, 8000);
    written.note_path_now(&path, 5000);
    assert!(
        written.find("nd-1").is_none(),
        "the entry no longer matches the file"
    );
}

#[test]
fn a_write_by_path_finds_its_row_by_file_name_among_namesakes_in_other_folders() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, sources) = memory(dir.path());
    let path = write(dir.path(), "Massive Attack/Mezzanine/Teardrop.flac", 4096);
    sources.read(vec![
        row("nd-2", "Other Artist\\Other Album\\Teardrop.flac", 4096),
        row("nd-1", "Massive Attack/Mezzanine/Teardrop.flac", 4096),
        row("nd-3", "Massive Attack/Mezzanine/Angel.flac", 4096),
    ]);
    let index = sources.rows().expect("read");
    let named: Vec<&str> = index
        .rows_named("Teardrop.flac")
        .map(|row| row.id.as_str())
        .collect();
    assert_eq!(named.len(), 2, "{named:?}");
    assert!(named.contains(&"nd-1") && named.contains(&"nd-2"), "{named:?}");
    assert_eq!(
        index.row_by_id("nd-3").map(|row| row.path.as_str()),
        Some("Massive Attack/Mezzanine/Angel.flac")
    );
    assert!(index.row_by_id("nd-4").is_none());
    std::fs::write(&path, vec![7u8; 6000]).expect("written");

    written.note_path_now(&path, 4096);

    assert_eq!(written.find("nd-1").expect("noted").absolute_path, path);
    assert_eq!(written.count(), 1);
}

#[test]
fn a_write_by_path_looks_only_at_the_rows_of_its_file_name() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().expect("a temp dir");
    let (written, sources) = memory(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    let mut rows: Vec<LibrarySongRow> = (0..200_000)
        .map(|at| row(&format!("nd-{at}"), &format!("f{at}/Song {at}.flac"), 4096))
        .collect();
    rows.push(row("nd-one", "a/One.flac", 4096));
    rows.push(row("nd-other", "b/One.flac", 4096));
    sources.read(rows);
    std::fs::write(&path, vec![7u8; 6000]).expect("written");

    written.note_path_now(&path, 4096);

    assert!(written.holds("nd-one"));
    assert_eq!(written.examined.load(Ordering::SeqCst), 2);
}

// ---- the file ----------------------------------------------------------------------------------

#[test]
fn a_restart_keeps_the_whole_file_with_its_navidrome_path_and_library() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let state = dir.path().join("config").join("edit-written-v2.json");
    let root = dir.path().join("music");
    let before = EditWritten::load(Some(state.clone()));
    before.bind(FolderSources::new(&root));
    let path = write(&root, "Massive Attack/Mezzanine/Teardrop.flac", 4096);
    before.note_now(&song("nd-1", &path));
    let served = before.find("nd-1").expect("remembered");
    before.flush();

    let after = EditWritten::load(Some(state));
    after.bind(FolderSources::new(&root));

    assert_eq!(after.find("nd-1"), Some(served));
}

/// A clock the test moves by hand.
fn manual() -> (Clock, Arc<Mutex<DateTime<Utc>>>) {
    let now = Arc::new(Mutex::new(Utc.with_ymd_and_hms(2026, 11, 1, 10, 0, 0).unwrap()));
    let read = Arc::clone(&now);
    (Clock::new(move || *read.lock()), now)
}

/// Past the longest back-off.
fn later(now: &Mutex<DateTime<Utc>>) {
    *now.lock() += BACKOFF_MOST + TimeDelta::seconds(1);
}

fn json_path(dir: &Path) -> PathBuf {
    dir.join("config").join("edit-written-v2.json")
}

fn log_text(json: &Path) -> String {
    std::fs::read_to_string(log_path(json)).unwrap_or_default()
}

fn log_lines(json: &Path) -> usize {
    log_text(json).lines().count()
}

fn saved_entry(id: &str, path: &str) -> SavedEntry {
    Entry {
        file: song(id, path),
        size: 4096,
        write_ticks: 1,
        written_utc: Utc.with_ymd_and_hms(2026, 11, 1, 9, 0, 0).unwrap(),
    }
    .saved()
}

fn json_of(ids: &[&str]) -> String {
    serde_json::to_string(&Saved {
        entries: ids
            .iter()
            .map(|id| (id.to_string(), saved_entry(id, "/m/x.flac")))
            .collect(),
    })
    .expect("json")
}

fn put_line(id: &str) -> String {
    LogLine::Put {
        id: id.into(),
        entry: saved_entry(id, "/m/x.flac"),
    }
    .text()
}

fn end_line(id: &str) -> String {
    LogLine::End(id.into()).text()
}

fn put_files(json: &Path, text: &str) {
    std::fs::create_dir_all(json.parent().expect("a folder")).expect("folders");
    std::fs::write(json, text).expect("written");
}

/// A memory over `json` whose music is under `dir`.
fn kept(dir: &Path, json: &Path, clock: Clock) -> Arc<EditWritten> {
    let written = EditWritten::load_with(Some(json.to_path_buf()), clock);
    written.bind(FolderSources::new(dir));
    written
}

/// Enough changes of one song that the next save compacts.
fn many_notes(written: &EditWritten, id: &str, path: &str) {
    for _ in 0..=LOG_FLOOR {
        written.note_now(&song(id, path));
    }
}

#[test]
fn a_damaged_json_loads_empty_and_the_next_note_is_kept() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = write(dir.path(), "a/One.flac", 4096);
    for bytes in [b"{ not json".to_vec(), vec![0xff, 0xfe, 0x00, 0x41]] {
        let json = json_path(dir.path());
        let _ = std::fs::remove_file(log_path(&json));
        put_files(&json, "");
        std::fs::write(&json, &bytes).expect("written");
        let written = kept(dir.path(), &json, Clock::system());
        assert_eq!(written.count(), 0);

        written.note_now(&song("nd-1", &path));
        written.flush();

        assert!(kept(dir.path(), &json, Clock::system()).holds("nd-1"));
    }
}

#[test]
fn nothing_is_appended_when_nothing_changed_and_a_memory_with_no_file_never_writes() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let written = kept(dir.path(), &json, Clock::system());
    written.flush();
    assert!(!json.exists(), "nothing was noted");

    let path = write(dir.path(), "a/One.flac", 4096);
    written.note_now(&song("nd-1", &path));
    written.flush();
    written.flush();
    assert_eq!(log_lines(&json), 1);

    let memory_only = EditWritten::load(None);
    memory_only.note_now(&song("nd-1", &path));
    memory_only.flush();
    assert_eq!(memory_only.count(), 1);
    assert_eq!(memory_only.state.lock().pending.len(), 0);
}

// ---- the json and the log ----------------------------------------------------------------------

#[test]
fn a_compaction_serializes_with_the_memory_free() {
    use std::sync::mpsc::channel;
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let written = kept(dir.path(), &json, Clock::system());
    let path = write(dir.path(), "a/One.flac", 4096);
    let (entered, began) = channel();
    let (release, go) = channel::<()>();
    let go = Mutex::new(go);
    written.hooks.lock().before_serialize = Some(Arc::new(move || {
        let _ = entered.send(());
        let _ = go.lock().recv_timeout(std::time::Duration::from_secs(30));
    }));
    many_notes(&written, "nd-1", &path);
    let flusher = {
        let written = Arc::clone(&written);
        std::thread::spawn(move || written.flush())
    };
    began
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the compaction began");

    let (done, finished) = channel();
    {
        let written = Arc::clone(&written);
        let path = path.clone();
        std::thread::spawn(move || {
            written.note_now(&song("nd-2", &path));
            let _ = done.send(written.find("nd-1").is_some());
        });
    }
    let found = finished
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("a note and a find while the compaction serializes");
    release.send(()).expect("released");
    flusher.join().expect("the flush");
    assert!(found);
}

#[test]
fn a_note_made_while_a_compaction_runs_is_kept() {
    use std::sync::mpsc::channel;
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let written = kept(dir.path(), &json, Clock::system());
    let path = write(dir.path(), "a/One.flac", 4096);
    let other = write(dir.path(), "a/Two.flac", 4096);
    let (entered, began) = channel();
    let (release, go) = channel::<()>();
    let go = Mutex::new(go);
    written.hooks.lock().before_serialize = Some(Arc::new(move || {
        let _ = entered.send(());
        let _ = go.lock().recv_timeout(std::time::Duration::from_secs(30));
    }));
    many_notes(&written, "nd-1", &path);
    let flusher = {
        let written = Arc::clone(&written);
        std::thread::spawn(move || written.flush())
    };
    began
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the compaction began");
    written.note_now(&song("nd-2", &other));
    release.send(()).expect("released");
    flusher.join().expect("the flush");
    written.hooks.lock().before_serialize = None;
    written.flush();

    let after = kept(dir.path(), &json, Clock::system());
    assert!(after.holds("nd-1") && after.holds("nd-2"));
}

#[test]
fn a_save_after_one_note_among_twenty_thousand_appends_one_line_and_leaves_the_json() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let ids: Vec<String> = (0..MAX_ENTRIES).map(|at| format!("nd-{at}")).collect();
    let text = json_of(&ids.iter().map(String::as_str).collect::<Vec<_>>());
    put_files(&json, &text);
    let written = kept(dir.path(), &json, Clock::system());
    assert_eq!(written.count(), MAX_ENTRIES);
    let path = write(dir.path(), "a/One.flac", 4096);

    written.note_now(&song("nd-0", &path));
    written.flush();

    assert_eq!(log_lines(&json), 1);
    assert_eq!(std::fs::read_to_string(&json).expect("the json"), text);
}

#[test]
fn a_replay_restores_what_the_lines_say_past_a_bad_line_and_a_torn_tail() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    put_files(&log_path(&json), "");
    let torn = format!(
        "{}\n{}\nnot a line\n{}\n{}\n{{\"put\":{{\"id\":\"nd-d\"",
        put_line("nd-a"),
        put_line("nd-b"),
        end_line("nd-a"),
        put_line("nd-c")
    );
    std::fs::write(log_path(&json), &torn).expect("written");

    let written = kept(dir.path(), &json, Clock::system());

    assert!(!written.holds("nd-a"));
    assert!(written.holds("nd-b") && written.holds("nd-c"));
    assert!(!written.holds("nd-d"));
    assert_eq!(written.count(), 2);
    assert!(log_text(&json).ends_with('\n'), "the torn tail is cut off");
}

#[test]
fn a_json_of_the_first_shape_and_no_log_keeps_a_note_over_a_restart() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let pretty = serde_json::to_string_pretty(&Saved {
        entries: [("nd-0".to_string(), saved_entry("nd-0", "/m/x.flac"))].into(),
    })
    .expect("json");
    put_files(&json, &pretty);
    let written = kept(dir.path(), &json, Clock::system());
    let path = write(dir.path(), "a/One.flac", 4096);

    written.note_now(&song("nd-1", &path));
    written.flush();

    let after = kept(dir.path(), &json, Clock::system());
    assert!(after.holds("nd-0") && after.holds("nd-1"));
}

#[test]
fn a_crash_after_the_json_and_before_the_log_is_emptied_keeps_every_entry() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let path = write(dir.path(), "a/One.flac", 4096);
    let other = write(dir.path(), "a/Two.flac", 4096);
    {
        let written = kept(dir.path(), &json, Clock::system());
        written.note_now(&song("nd-0", &other));
        many_notes(&written, "nd-1", &path);
        written.hooks.lock().after_json_saved = Some(Arc::new(|| true));
        written.flush();
        assert!(log_lines(&json) > LOG_FLOOR, "the log was not emptied");
    }

    let after = kept(dir.path(), &json, Clock::system());
    assert_eq!(after.count(), 2);
    assert!(after.holds("nd-0") && after.holds("nd-1"));
    let third = write(dir.path(), "a/Three.flac", 4096);
    after.note_now(&song("nd-2", &third));
    after.flush();
    drop(after);
    let again = kept(dir.path(), &json, Clock::system());
    assert_eq!(again.count(), 3);
}

#[test]
fn a_half_written_append_then_a_good_save_keeps_every_entry() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let written = kept(dir.path(), &json, Clock::system());
    let path = write(dir.path(), "a/One.flac", 4096);
    let other = write(dir.path(), "a/Two.flac", 4096);
    written.note_now(&song("nd-0", &path));
    written.flush();
    written.hooks.lock().append = Some(Arc::new(|file: &mut File, bytes: &[u8]| {
        // Torn inside the first line, so nothing whole is left of the append.
        file.write_all(&bytes[..10])?;
        Err(std::io::Error::other("the disk filled"))
    }));
    written.note_now(&song("nd-1", &path));
    written.note_now(&song("nd-2", &other));
    written.flush();
    written.hooks.lock().append = None;
    written.flush();

    let after = kept(dir.path(), &json, Clock::system());
    assert!(after.holds("nd-0") && after.holds("nd-1") && after.holds("nd-2"));
}

#[test]
fn a_json_that_cannot_be_read_is_never_written_and_reads_back_as_itself_and_the_log() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    std::fs::create_dir_all(&json).expect("a folder where the json belongs");
    let (clock, now) = manual();
    let written = kept(dir.path(), &json, clock);
    let path = write(dir.path(), "a/One.flac", 4096);

    written.note_now(&song("nd-1", &path));
    written.flush();
    assert!(json.is_dir(), "the json is left alone");
    assert_eq!(log_lines(&json), 1);

    // The json reads again; until the back-off is over it is still left alone.
    std::fs::remove_dir(&json).expect("gone");
    let text = json_of(&["nd-0"]);
    std::fs::write(&json, &text).expect("back");
    written.flush();
    assert_eq!(std::fs::read_to_string(&json).expect("the json"), text);
    assert!(!written.holds("nd-0"));

    later(&now);
    written.flush();
    assert!(written.holds("nd-0") && written.holds("nd-1"));
    assert_eq!(written.count(), 2);
    let after = kept(dir.path(), &json, Clock::system());
    assert!(after.holds("nd-0") && after.holds("nd-1"));
}

#[test]
fn a_log_that_cannot_be_read_gets_no_append_and_no_compaction_until_it_reads() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    std::fs::create_dir_all(log_path(&json)).expect("a folder where the log belongs");
    let (clock, now) = manual();
    let written = kept(dir.path(), &json, clock);
    let path = write(dir.path(), "a/One.flac", 4096);

    many_notes(&written, "nd-1", &path);
    written.flush();
    later(&now);
    written.flush();
    assert!(!json.exists(), "no compaction");
    assert!(log_path(&json).is_dir());

    std::fs::remove_dir(log_path(&json)).expect("gone");
    std::fs::write(log_path(&json), format!("{}\n", put_line("nd-0"))).expect("back");
    later(&now);
    written.flush();

    assert!(written.holds("nd-0") && written.holds("nd-1"));
    let after = kept(dir.path(), &json, Clock::system());
    assert!(after.holds("nd-0") && after.holds("nd-1"));
}

#[test]
fn a_failing_append_keeps_the_waiting_changes_capped_and_after_they_overflow_nothing_is_appended_until_a_compaction()
 {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let (clock, now) = manual();
    let written = kept(dir.path(), &json, clock);
    let path = write(dir.path(), "a/One.flac", 4096);
    let other = write(dir.path(), "a/Two.flac", 4096);
    written.hooks.lock().append = Some(Arc::new(|_: &mut File, _: &[u8]| {
        Err(std::io::Error::other("no space"))
    }));
    written.hooks.lock().save_json = Some(Arc::new(|| Err(std::io::Error::other("read only"))));
    for at in 0..50_000 {
        written.note_now(&song("nd-1", &path));
        if at % 1_000 == 0 {
            written.flush();
        }
        assert!(written.state.lock().pending.len() <= PENDING_CAP);
    }
    assert!(written.state.lock().overflowed);

    // Appends work again, but the compaction still fails: nothing is appended.
    written.hooks.lock().append = None;
    later(&now);
    written.flush();
    written.note_now(&song("nd-2", &other));
    written.flush();
    assert_eq!(log_lines(&json), 0);

    written.hooks.lock().save_json = None;
    later(&now);
    written.flush();
    assert!(!written.state.lock().overflowed);
    written.note_now(&song("nd-3", &other));
    written.flush();
    assert_eq!(log_lines(&json), 1);
    let after = kept(dir.path(), &json, Clock::system());
    assert!(after.holds("nd-1") && after.holds("nd-2") && after.holds("nd-3"));
}

#[tokio::test]
async fn the_shutdown_save_appends_while_compaction_backs_off() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let (clock, _now) = manual();
    let written = kept(dir.path(), &json, clock);
    let path = write(dir.path(), "a/One.flac", 4096);
    let other = write(dir.path(), "a/Two.flac", 4096);
    written.hooks.lock().save_json = Some(Arc::new(|| Err(std::io::Error::other("read only"))));
    many_notes(&written, "nd-1", &path);
    written.flush();
    assert!(
        written.saving.lock().next_try.is_some(),
        "the compaction backs off"
    );

    written.note_now(&song("nd-2", &other));
    let token = CancellationToken::new();
    token.cancel();
    Arc::clone(&written)
        .run_flusher(token)
        .await
        .expect("the flusher");

    assert!(
        log_text(&json)
            .lines()
            .last()
            .is_some_and(|line| line.contains("nd-2"))
    );
}

#[test]
fn a_note_made_after_the_appends_is_in_the_log_before_the_json_is_saved() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let written = kept(dir.path(), &json, Clock::system());
    let path = write(dir.path(), "a/One.flac", 4096);
    let other = write(dir.path(), "a/Two.flac", 4096);
    let late = {
        let written = Arc::downgrade(&written);
        let once = AtomicBool::new(false);
        Arc::new(move || {
            if !once.swap(true, Ordering::SeqCst)
                && let Some(written) = written.upgrade()
            {
                written.note_now(&song("nd-2", &other));
            }
        })
    };
    written.hooks.lock().after_append = Some(late);
    let seen = Arc::new(AtomicBool::new(false));
    {
        let seen = Arc::clone(&seen);
        let log = log_path(&json);
        written.hooks.lock().before_serialize = Some(Arc::new(move || {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            seen.store(text.contains("\"nd-2\""), Ordering::SeqCst);
        }));
    }
    many_notes(&written, "nd-1", &path);

    written.flush();

    assert!(seen.load(Ordering::SeqCst));
}

#[test]
fn a_log_read_late_never_undoes_a_note_of_this_run() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    std::fs::create_dir_all(log_path(&json)).expect("a folder where the log belongs");
    let (clock, now) = manual();
    let written = kept(dir.path(), &json, clock);
    let path = write(dir.path(), "a/One.flac", 4096);
    written.note_now(&song("nd-1", &path));

    std::fs::remove_dir(log_path(&json)).expect("gone");
    let older = format!("{}\n{}\n", put_line("nd-0"), end_line("nd-1"));
    std::fs::write(log_path(&json), older).expect("back");
    later(&now);
    written.flush();

    assert!(
        written.holds("nd-1"),
        "the log's end is older than this run's note"
    );
    assert!(written.holds("nd-0"));
}

#[test]
fn a_json_read_late_keeps_a_change_still_waiting_for_the_log() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    std::fs::create_dir_all(&json).expect("a folder where the json belongs");
    let (clock, now) = manual();
    let written = kept(dir.path(), &json, clock);
    let path = write(dir.path(), "a/One.flac", 4096);
    written.hooks.lock().append = Some(Arc::new(|_: &mut File, _: &[u8]| {
        Err(std::io::Error::other("no space"))
    }));
    written.note_now(&song("nd-1", &path));
    written.flush();
    assert_eq!(written.state.lock().pending.len(), 1);

    std::fs::remove_dir(&json).expect("gone");
    std::fs::write(&json, json_of(&["nd-0"])).expect("back");
    written.hooks.lock().append = None;
    later(&now);
    written.flush();

    assert!(written.holds("nd-0") && written.holds("nd-1"));
    let after = kept(dir.path(), &json, Clock::system());
    assert!(after.holds("nd-0") && after.holds("nd-1"));
}

#[test]
fn the_first_boot_after_the_first_build_carries_its_writes_over_and_leaves_its_file() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let first = json.with_file_name("edit-written.json");
    let pretty = serde_json::to_string_pretty(&Saved {
        entries: [("nd-0".to_string(), saved_entry("nd-0", "/m/x.flac"))].into(),
    })
    .expect("json");
    put_files(&first, &pretty);

    let written = kept(dir.path(), &json, Clock::system());
    assert!(written.holds("nd-0"));
    written.flush();

    assert!(json.is_file() && log_path(&json).is_file());
    assert_eq!(std::fs::read_to_string(&first).expect("the first file"), pretty);
    assert!(kept(dir.path(), &json, Clock::system()).holds("nd-0"));
}

#[test]
fn a_first_file_that_cannot_be_read_is_not_carried_over_and_the_memory_starts_empty() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    let first = json.with_file_name("edit-written.json");
    std::fs::create_dir_all(&first).expect("a folder where the first file belongs");

    let written = kept(dir.path(), &json, Clock::system());
    assert_eq!(written.count(), 0);
    {
        let state = written.state.lock();
        assert!(!state.json_failed && !state.log_failed && !state.overflowed);
    }
    let path = write(dir.path(), "a/One.flac", 4096);
    written.note_now(&song("nd-1", &path));
    written.flush();
    assert_eq!(log_lines(&json), 1);
    assert!(first.is_dir());
}

#[test]
fn ends_survive_a_long_json_failure_and_its_recovery_even_ones_dropped_with_the_waiting_changes() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    std::fs::create_dir_all(&json).expect("a folder where the json belongs");
    std::fs::write(log_path(&json), format!("{}\n", end_line("nd-a"))).expect("an older run's end");
    let (clock, now) = manual();
    let written = kept(dir.path(), &json, clock);
    let b = write(dir.path(), "a/B.flac", 4096);
    let c = write(dir.path(), "a/C.flac", 4096);
    // This run ends nd-b, then so many changes follow that the end is dropped.
    written.note_now(&song("nd-b", &b));
    rewrite(&b, 5000);
    assert!(written.find("nd-b").is_none());
    for _ in 0..=PENDING_CAP {
        written.note_now(&song("nd-c", &c));
    }
    assert!(written.state.lock().overflowed);
    later(&now);
    written.flush();
    assert_eq!(written.hooks.lock().rewrites, 1);

    // The json reads again: it still holds both ended songs.
    std::fs::remove_dir(&json).expect("gone");
    std::fs::write(&json, json_of(&["nd-a", "nd-b"])).expect("back");
    later(&now);
    written.flush();

    assert!(!written.holds("nd-a"), "the older run's end");
    assert!(!written.holds("nd-b"), "this run's dropped end");
    assert!(written.holds("nd-c"));
    let after = kept(dir.path(), &json, Clock::system());
    assert!(!after.holds("nd-a") && !after.holds("nd-b") && after.holds("nd-c"));
}

#[test]
fn a_rewrite_full_of_ends_does_not_rewrite_again_at_the_next_save() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let json = json_path(dir.path());
    std::fs::create_dir_all(&json).expect("a folder where the json belongs");
    let ids: Vec<String> = (0..2_500).map(|at| format!("nd-{at}")).collect();
    let log: String = ids
        .iter()
        .map(|id| format!("{}\n{}\n", put_line(id), end_line(id)))
        .collect();
    std::fs::write(log_path(&json), log).expect("an older run's log");
    let (clock, now) = manual();
    let written = kept(dir.path(), &json, clock);
    assert_eq!(written.count(), 0);

    later(&now);
    written.flush();
    assert_eq!(written.hooks.lock().rewrites, 1);
    assert_eq!(log_lines(&json), 2_500);
    later(&now);
    written.flush();
    later(&now);
    written.flush();
    assert_eq!(written.hooks.lock().rewrites, 1);
}

// ---- what a still read settles -----------------------------------------------------------------

/// The second after a file's last write, as Navidrome's `updatedAt` text.
fn second_after(path: &str) -> String {
    let modified = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .expect("a time");
    (DateTime::<Utc>::from(modified) + TimeDelta::seconds(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

#[test]
fn a_still_read_looks_at_a_file_only_when_its_row_says_navidrome_read_it_since() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().expect("a temp dir");
    let written = EditWritten::load(None);
    let sources = FolderSources::new(dir.path());
    written.bind(sources.clone());
    let a = write(dir.path(), "a/A.flac", 4096);
    let b = write(dir.path(), "a/B.flac", 4096);
    let c = write(dir.path(), "a/C.flac", 4096);
    let d = write(dir.path(), "a/D.flac", 4096);
    for (id, path) in [("nd-a", &a), ("nd-b", &b), ("nd-c", &c), ("nd-d", &d)] {
        written.note_now(&song(id, path));
    }
    let mut read = row("nd-a", "a/A.flac", 4096);
    read.updated_at = Some(updated_at_of(&a));
    // Navidrome marked it missing a second later, without reading it.
    let mut marked = row("nd-b", "a/B.flac", 3000);
    marked.updated_at = Some(second_after(&b));
    let mut older = row("nd-c", "a/C.flac", 3000);
    older.updated_at = Some("2020-01-01T00:00:00Z".into());
    let rows = vec![read, marked, older];
    let asked = sources.roots_asked.load(Ordering::SeqCst);

    written.settle(&LibraryAlbumIndex::new(rows.clone()).with_still(true));

    assert_eq!(
        sources.roots_asked.load(Ordering::SeqCst) - asked,
        2,
        "only the files of two rows were looked at"
    );
    assert!(!written.holds("nd-a"), "read by Navidrome");
    assert!(written.holds("nd-b"), "a later second alone is no proof");
    assert!(written.holds("nd-c") && written.holds("nd-d"));

    // The file of the later row changed since: that ends it.
    rewrite(&b, 5000);
    written.settle(&LibraryAlbumIndex::new(rows).with_still(true));
    assert!(!written.holds("nd-b"));
    assert!(written.holds("nd-c") && written.holds("nd-d"));
}

#[tokio::test]
async fn standing_watchdog_opens_breaker_skips_later_entries_and_unblocks_snapshot_refresh() {
    use std::sync::mpsc;

    use crate::services::library::library_snapshot::{LibrarySnapshot, ScanMark};

    struct BlockingOps {
        entered: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl StandingOps for BlockingOps {
        fn stat(&self, path: &Path) -> std::io::Result<StatInfo> {
            if let Some(entered) = self.entered.lock().take() {
                let _ = entered.send(());
                if let Some(release) = self.release.lock().take() {
                    let _ = release.recv();
                }
            }
            let metadata = std::fs::metadata(path)?;
            Ok(StatInfo {
                is_file: metadata.is_file(),
                len: metadata.len(),
                write_ticks: ticks_of(&metadata),
            })
        }

        fn root_readable(&self, root: &Path) -> bool {
            std::fs::read_dir(root).is_ok()
        }
    }

    let dir = tempfile::tempdir().expect("temp dir");
    let written = EditWritten::load(None);
    let sources = FolderSources::new(dir.path());
    written.bind(sources.clone());

    let a = write(dir.path(), "a/A.flac", 4096);
    let b = write(dir.path(), "a/B.flac", 4096);
    let c = write(dir.path(), "a/C.flac", 4096);
    for (id, path) in [("nd-a", &a), ("nd-b", &b), ("nd-c", &c)] {
        written.note_now(&song(id, path));
    }

    let mut row_a = row("nd-a", "a/A.flac", 4096);
    row_a.updated_at = Some(updated_at_of(&a));
    let mut row_b = row("nd-b", "a/B.flac", 4096);
    row_b.updated_at = Some(updated_at_of(&b));
    let mut row_c = row("nd-c", "a/C.flac", 4096);
    row_c.updated_at = Some(updated_at_of(&c));
    let rows = vec![row_a, row_b, row_c];

    let rows_for_snap = rows.clone();
    let snapshot = LibrarySnapshot::with(
        Arc::new(move |start, _| {
            let page = if start == 0 {
                rows_for_snap.clone()
            } else {
                Vec::new()
            };
            let count = page.len();
            Box::pin(async move { Some((page, count)) })
        }),
        Clock::system(),
    )
    .with_scan_probe(Arc::new(|| {
        Box::pin(async {
            Some(ScanMark {
                scanning: false,
                last_scan: Some("2026-12-05T00:00:00Z".into()),
                folder_count: Some(1),
            })
        })
    }));
    let observer_written = Arc::clone(&written);
    snapshot.on_still_read(Arc::new(move |index| {
        observer_written.settle(index);
    }));

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    written.standing_seam().set_ops(Arc::new(BlockingOps {
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
    }));
    let watchdog = written.standing_seam().arm_watchdog();

    // Start refresh: the observer enters the first entry's stat and hangs on the simulated mount.
    let refreshing = tokio::spawn({
        let snapshot = snapshot.clone();
        async move { snapshot.refresh().await }
    });
    tokio::task::spawn_blocking(move || entered_rx.recv().expect("entered stat"))
        .await
        .expect("joined");

    // Fire the injected watchdog: entry 1 reads Unsure, breaker opens, entries 2 and 3 make 0
    // stat calls, and refresh() returns the index immediately.
    tokio::task::spawn_blocking(move || watchdog.fire())
        .await
        .expect("fired");
    let index = refreshing.await.expect("refresh task").expect("index returned");
    assert_eq!(index.song_count(), 3);
    assert!(
        written.standing_seam().breaker_open(),
        "timeout opens the breaker"
    );
    assert_eq!(
        written.standing_seam().stat_calls(),
        1,
        "later entries must make zero stat calls while the breaker is open"
    );
    assert!(written.holds("nd-a") && written.holds("nd-b") && written.holds("nd-c"));

    // Release the hung stat: breaker closes once the late call finishes, and Same/Changed resume.
    release_tx.send(()).expect("release");
    let seam = Arc::clone(written.standing_seam());
    tokio::task::spawn_blocking(move || seam.wait_late_done())
        .await
        .expect("late done");
    assert!(
        !written.standing_seam().breaker_open(),
        "breaker closes after late call returns"
    );

    rewrite(&b, 5000);
    assert!(written.find("nd-a").is_some(), "unchanged file reads Same");
    assert!(
        written.find("nd-b").is_none(),
        "modified file reads Changed and ends"
    );
    assert!(!written.holds("nd-b"));
}
