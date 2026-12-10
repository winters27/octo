use std::path::Path;
use std::time::{Duration, SystemTime};

use octo_media::tags::{FRONT_COVER, TagPicture};

use super::art::*;
use super::artist_images;
use super::candidates::{Candidate, CandidateCache, GONE, PER_ADMIN, TOKEN_TTL_MS, size_from_url};
use super::errors::octo_code;
use crate::services::accounts::vault::AccountVault;

fn candidate(item: &str) -> Candidate {
    Candidate {
        url: format!("https://e-cdns-images.dzcdn.net/images/cover/{item}/1000x1000-000000-80-0-0.jpg"),
        item: item.into(),
        source: "Deezer".into(),
        width: 1000,
        height: 1000,
    }
}

#[test]
fn a_token_is_only_good_for_its_admin_its_id_and_its_half_hour() {
    let cache = CandidateCache::default();
    let token = cache.issue("winters", candidate("al-1"), 1_000);
    assert_eq!(token.len(), 32);
    assert!(
        token
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "{token}"
    );
    assert_eq!(
        cache
            .get("winters", &token, Some("al-1"), 1_000)
            .expect("good")
            .item,
        "al-1"
    );
    assert_eq!(
        cache
            .get("winters", &token, None, 1_000 + TOKEN_TTL_MS)
            .expect("still good")
            .item,
        "al-1"
    );
    for (admin, item, at) in [
        ("winters", Some("al-1"), 1_000 + TOKEN_TTL_MS + 1),
        ("someone", Some("al-1"), 1_000),
        ("winters", Some("al-2"), 1_000),
    ] {
        let error = cache.get(admin, &token, item, at).expect_err("gone");
        assert_eq!(error.message, GONE, "{admin} {item:?} {at}");
        assert_eq!(error.octo_code, octo_code::CANDIDATE_GONE);
        assert_eq!(error.code, 70);
    }
    assert!(
        cache
            .get("winters", "0123456789abcdef0123456789abcdef", None, 1_000)
            .is_err()
    );
}

#[test]
fn an_admin_keeps_at_most_100_tokens() {
    let cache = CandidateCache::default();
    let first = cache.issue("winters", candidate("al-0"), 0);
    let tokens: Vec<String> = (1..=PER_ADMIN)
        .map(|n| cache.issue("winters", candidate(&format!("al-{n}")), 0))
        .collect();
    assert!(
        cache.get("winters", &first, None, 0).is_err(),
        "the oldest went first"
    );
    assert!(cache.get("winters", &tokens[0], None, 0).is_ok());
    assert!(cache.get("winters", &tokens[PER_ADMIN - 1], None, 0).is_ok());
    assert_ne!(tokens[0], tokens[1]);
}

#[test]
fn the_size_comes_from_the_address() {
    assert_eq!(
        size_from_url("https://x/images/cover/abc/1000x1000-000000-80-0-0.jpg"),
        (1000, 1000)
    );
    assert_eq!(
        size_from_url("https://x/images/cover/abc/500x480.jpg"),
        (500, 480)
    );
    assert_eq!(size_from_url("https://x/images/cover/abc/cover.jpg"), (0, 0));
}

#[test]
fn an_artist_link_is_signed_and_a_changed_link_is_refused() {
    let key = [7u8; 32];
    let sig = artist_images::signature(&key, "abc", "00ff", 300);
    assert!(artist_images::check(&key, "abc", "00ff", 300, &sig));
    assert!(!artist_images::check(&key, "abd", "00ff", 300, &sig));
    assert!(!artist_images::check(&key, "abc", "00fe", 300, &sig));
    assert!(!artist_images::check(&key, "abc", "00ff", 600, &sig));
    assert!(!artist_images::check(&[8u8; 32], "abc", "00ff", 300, &sig));
    assert!(!artist_images::check(&key, "abc", "00ff", 300, "zz"));
    let url = artist_images::signed_url(&key, "abc", "00ff", 300);
    assert!(url.starts_with("/rest/getArtistImage?"), "{url}");
    assert!(url.contains(&format!("sig={sig}")), "{url}");
    for secret in ["t=", "s=", "apiKey=", "u=", "p="] {
        assert!(
            !url.contains(&format!("?{secret}")) && !url.contains(&format!("&{secret}")),
            "{url} carries {secret}"
        );
    }
    assert!(artist_images::valid_id("ab-C_9"));
    for bad in ["", "../x", "a/b", "a.b", &"x".repeat(65)] {
        assert!(!artist_images::valid_id(bad), "{bad}");
    }
    assert_eq!(artist_images::clamp_size(9000), 3000);
}

#[test]
fn the_link_key_is_derived_and_stays_the_same() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let vault = AccountVault::open(dir.path());
    assert!(
        vault.derived_key(artist_images::IMAGE_URL_LABEL).is_none(),
        "no key yet"
    );
    vault.create_key_if_missing().expect("a key");
    let first = vault.derived_key(artist_images::IMAGE_URL_LABEL).expect("a key");
    assert_ne!(first, vault.derived_key("another-label").expect("a key"));
    let reopened = AccountVault::open(dir.path());
    assert_eq!(reopened.derived_key(artist_images::IMAGE_URL_LABEL), Some(first));
}

#[test]
fn only_cover_named_pictures_are_sidecars() {
    let names: Vec<String> = [
        "Cover.JPG",
        "folder.png",
        "front.webp",
        "back.jpg",
        "cover.txt",
        "01 Song.flac",
        "album.jpeg",
        "thumb.gif",
        "artwork.bmp",
        "scan-cover.jpg",
    ]
    .iter()
    .map(|name| (*name).to_string())
    .collect();
    assert_eq!(
        cover_sidecars(&names),
        vec![
            "Cover.JPG",
            "album.jpeg",
            "artwork.bmp",
            "folder.png",
            "front.webp",
            "thumb.gif"
        ]
    );
}

/// The folder operations straight on disk.
struct PlainFs;

impl FolderFs for PlainFs {
    type Error = std::io::Error;
    fn names(&self, dir: &Path) -> std::io::Result<Vec<String>> {
        Ok(std::fs::read_dir(dir)?
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect())
    }
    fn exists(&self, path: &Path) -> std::io::Result<bool> {
        Ok(path.exists())
    }
    fn make_dirs(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::rename(from, to)
    }
    fn write_atomic(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        std::fs::write(path, bytes)
    }
    fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        std::fs::read(path)
    }
    fn remove(&self, path: &Path) -> std::io::Result<()> {
        std::fs::remove_file(path)
    }
}

fn album_folder(root: &Path) -> ArtFolder {
    let dir = root.join("Artist").join("Album");
    std::fs::create_dir_all(&dir).expect("a folder");
    std::fs::write(dir.join("Folder.jpg"), b"old folder").expect("written");
    std::fs::write(dir.join("front.png"), b"old front").expect("written");
    std::fs::write(dir.join("back.jpg"), b"the back").expect("written");
    std::fs::write(dir.join("01.flac"), b"music").expect("written");
    ArtFolder {
        fk: 4,
        lib: 1,
        root: path_bytes(root),
        rel: path_bytes(Path::new("Artist").join("Album").as_path()),
        exclusive: true,
    }
}

#[test]
fn a_cover_moves_the_sidecars_aside_and_undo_puts_them_back() {
    let root = tempfile::tempdir().expect("a temp dir");
    let folder = album_folder(root.path());
    let dir = folder.dir();
    let jpeg = b"new cover".to_vec();
    let record = plan_folder(&PlainFs, "run-1", &folder, true, &short_hash(&jpeg)).expect("a plan");
    assert_eq!(record.moved.len(), 2);
    act_folder(&PlainFs, &record, Some(&jpeg)).expect("acted");
    assert_eq!(std::fs::read(dir.join(COVER_NAME)).expect("a cover"), jpeg);
    assert!(!dir.join("Folder.jpg").exists() && !dir.join("front.png").exists());
    assert_eq!(
        std::fs::read(folder.trash("run-1").join("Folder.jpg")).expect("moved"),
        b"old folder"
    );
    assert!(
        dir.join("back.jpg").exists(),
        "a picture that is not a cover stays"
    );
    // Acting again after a stop changes nothing more.
    act_folder(&PlainFs, &record, Some(&jpeg)).expect("acted again");
    let changed = undo_folder(&PlainFs, &record).expect("undone");
    assert!(!changed);
    assert!(!dir.join(COVER_NAME).exists());
    assert_eq!(
        std::fs::read(dir.join("Folder.jpg")).expect("back"),
        b"old folder"
    );
    assert_eq!(std::fs::read(dir.join("front.png")).expect("back"), b"old front");
}

#[test]
fn a_cover_changed_since_is_left_and_said() {
    let root = tempfile::tempdir().expect("a temp dir");
    let folder = album_folder(root.path());
    let dir = folder.dir();
    let jpeg = b"new cover".to_vec();
    let record = plan_folder(&PlainFs, "run-2", &folder, true, &short_hash(&jpeg)).expect("a plan");
    act_folder(&PlainFs, &record, Some(&jpeg)).expect("acted");
    std::fs::write(dir.join(COVER_NAME), b"someone else's cover").expect("written");
    // Someone also put a new Folder.jpg in place.
    std::fs::write(dir.join("Folder.jpg"), b"newer folder").expect("written");
    let changed = undo_folder(&PlainFs, &record).expect("undone");
    assert!(changed);
    assert_eq!(
        std::fs::read(dir.join(COVER_NAME)).expect("kept"),
        b"someone else's cover"
    );
    assert_eq!(
        std::fs::read(dir.join("Folder.jpg")).expect("kept"),
        b"newer folder"
    );
    assert_eq!(std::fs::read(dir.join("front.png")).expect("back"), b"old front");
}

#[test]
fn a_removal_writes_no_cover() {
    let root = tempfile::tempdir().expect("a temp dir");
    let folder = album_folder(root.path());
    let record = plan_folder(&PlainFs, "run-3", &folder, false, "").expect("a plan");
    assert!(record.added.is_none());
    act_folder(&PlainFs, &record, None).expect("acted");
    assert!(
        PlainFs
            .names(&folder.dir())
            .expect("names")
            .iter()
            .all(|name| name != COVER_NAME)
    );
    assert!(cover_sidecars(&PlainFs.names(&folder.dir()).expect("names")).is_empty());
}

fn picture(kind: u8, data: &[u8]) -> TagPicture {
    TagPicture {
        picture_type: kind,
        mime_type: "image/png".into(),
        description: format!("kind {kind}"),
        data: data.to_vec(),
    }
}

#[test]
fn a_new_cover_replaces_only_the_front() {
    let old = vec![
        picture(FRONT_COVER, b"front"),
        picture(4, b"back"),
        picture(FRONT_COVER, b"front 2"),
    ];
    let after = pictures_after(&old, Some(b"new"));
    assert_eq!(after.len(), 2);
    assert_eq!(
        (after[0].picture_type, after[0].data.as_slice()),
        (FRONT_COVER, &b"new"[..])
    );
    assert_eq!(after[1].data, b"back");
    assert!(pictures_after(&old, None).is_empty());
    assert_eq!(front_hash(&after), short_hash(b"new"));
    assert_eq!(front_hash(&[picture(4, b"back")]), short_hash(b"back"));
    assert_eq!(front_hash(&[]), "");
}

#[test]
fn saved_pictures_come_back_as_they_were_and_the_first_save_wins() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let covers = covers_dir(dir.path(), "run-4");
    std::fs::create_dir_all(&covers).expect("a folder");
    let before = vec![picture(FRONT_COVER, b"front"), picture(4, b"back")];
    save_pictures(&covers, 9, &before).expect("saved");
    save_pictures(&covers, 9, &[picture(FRONT_COVER, b"later")]).expect("kept");
    assert_eq!(load_pictures(&covers, 9).expect("loaded"), before);
    save_pictures(&covers, 10, &[]).expect("saved");
    assert!(load_pictures(&covers, 10).expect("loaded").is_empty());
    assert!(
        load_pictures(&covers, 11).is_err(),
        "nothing saved, nothing to put back"
    );
}

#[test]
fn art_runs_are_told_apart_from_the_rest() {
    assert!(handles("cover", None));
    assert!(handles("artist_image", None));
    let undo_cover = serde_json::to_string(&ArtPlan::UndoCover { target: "r".into() }).expect("json");
    let undo_image = serde_json::to_string(&ArtPlan::UndoArtistImage { target: "r".into() }).expect("json");
    assert!(handles("undo", Some(&undo_cover)));
    assert!(handles("undo", Some(&undo_image)));
    assert!(!handles("undo", Some(r#"{"target":"r"}"#)));
    assert!(!handles("undo", None));
    assert!(!handles("tags", None));
    assert!(!handles("merge", None));
}

#[tokio::test]
async fn a_picture_step_counts_one_change_so_the_run_can_be_put_back() {
    let fixture = super::test_fixture::Fixture::start().await;
    fixture
        .exec(
            "INSERT INTO edit_run (run, kind, state, label, started_by, total, created_at) \
             VALUES ('ai-1', 'artist_image', 'done', 'Picture of A', 'owner', 0, 1000)",
        )
        .await;
    fixture
        .store
        .write(|tx| {
            insert_changed_step(tx, "ai-1", 0, 2000)?;
            // A resumed run notes the same step again: it still counts once.
            insert_changed_step(tx, "ai-1", 0, 3000)?;
            insert_changed_step(tx, "ai-1", -7, 3000)?;
            Ok(())
        })
        .await
        .expect("the steps");
    let (counts, total) = fixture
        .store
        .read(|conn| {
            let counts = super::ledger::counts(conn, "ai-1")?;
            let total: i64 = conn.query_row("SELECT total FROM edit_run WHERE run = 'ai-1'", [], |row| {
                row.get(0)
            })?;
            Ok((counts, total))
        })
        .await
        .expect("the counts");
    assert_eq!(
        (counts.done, counts.changed),
        (2, 2),
        "one change per step, each once"
    );
    assert_eq!((counts.total, total), (2, 2), "the run's total names its steps");
    assert_eq!(counts.open, 0);
}

#[tokio::test]
async fn an_artist_picture_is_set_only_on_an_artist_the_caller_sees() {
    let fixture = super::test_fixture::Fixture::start().await;
    let one = fixture.add_library("One").await;
    let two = fixture.add_library("Two").await;
    let sk = fixture
        .add_song(super::test_fixture::SongSpec::new(two, "so-two", "Elsewhere"))
        .await;
    fixture
        .exec(&format!(
            "INSERT INTO artist (rk, id, name_key, name, created_utc, updated_utc) \
             VALUES (900, 'artist-two', 'far', 'Far', 1, 1); \
             INSERT INTO song_artist (sk, rk, role, position) VALUES ({sk}, 900, 'artist', 0);"
        ))
        .await;
    let lee = fixture.user("lee", false, &[one]).await;
    let refused = fixture
        .service
        .set_artist_image(&lee, "lee", "artist-two", None)
        .await
        .expect_err("an artist outside the caller's libraries");
    assert_eq!(refused.code, 70);
    assert_eq!(refused.message, super::merge::ARTIST_NOT_FOUND);
    let sam = fixture.user("sam", false, &[one, two]).await;
    fixture
        .service
        .set_artist_image(&sam, "sam", "artist-two", None)
        .await
        .expect("an artist in the caller's libraries: the run is made");
}

#[test]
fn saved_pictures_go_after_30_days() {
    let dir = tempfile::tempdir().expect("a temp dir");
    for run in ["old", "new"] {
        let covers = covers_dir(dir.path(), run);
        std::fs::create_dir_all(&covers).expect("a folder");
        std::fs::write(covers.join("1.json"), b"[]").expect("written");
    }
    let now = SystemTime::now();
    prune_saved(dir.path(), now + Duration::from_secs(29 * 86_400));
    assert!(covers_dir(dir.path(), "old").exists() && covers_dir(dir.path(), "new").exists());
    prune_saved(dir.path(), now + Duration::from_secs(31 * 86_400));
    assert!(!covers_dir(dir.path(), "old").exists());
    assert!(
        dir.path().join("edit-runs").join("old").exists(),
        "only the pictures go"
    );
}

#[test]
fn the_prune_never_touches_what_a_remove_run_trashed() {
    let data = tempfile::tempdir().expect("a temp dir");
    let root = tempfile::tempdir().expect("a library root");
    // A remove run keeps its files in the library's own trash; its run folder may hold backups.
    let trashed = root
        .path()
        .join(".octo-trash")
        .join("rm-1")
        .join("Artist")
        .join("01.flac");
    std::fs::create_dir_all(trashed.parent().expect("a parent")).expect("a folder");
    std::fs::write(&trashed, b"music").expect("written");
    let run_dir = data.path().join("edit-runs").join("rm-1");
    std::fs::create_dir_all(&run_dir).expect("a folder");
    std::fs::write(run_dir.join("7.orig"), b"backup").expect("written");
    let covers = covers_dir(data.path(), "cv-1");
    std::fs::create_dir_all(&covers).expect("a folder");
    prune_saved(data.path(), SystemTime::now() + Duration::from_secs(31 * 86_400));
    assert!(
        trashed.is_file(),
        "a 31-day-old trashed file stays until Empty trash"
    );
    assert!(
        run_dir.join("7.orig").is_file(),
        "only `covers` folders are pruned"
    );
    assert!(!covers.exists(), "the cover run's saved pictures went");
}

#[test]
fn the_prune_takes_only_covers_from_an_old_cover_runs_folder() {
    let data = tempfile::tempdir().expect("a temp dir");
    let covers = covers_dir(data.path(), "cv-1");
    std::fs::create_dir_all(&covers).expect("a folder");
    std::fs::write(covers.join("1.json"), b"[]").expect("written");
    let backup = data.path().join("edit-runs").join("cv-1").join("f7.orig");
    std::fs::write(&backup, b"the file before the cover").expect("written");
    prune_saved(data.path(), SystemTime::now() + Duration::from_secs(31 * 86_400));
    assert!(!covers.exists(), "the old run's saved pictures went");
    assert!(
        backup.is_file(),
        "a crash backup of the run stays for its recovery"
    );
}

#[test]
fn a_put_back_whose_saved_pictures_were_pruned_answers_gone() {
    let data = tempfile::tempdir().expect("a temp dir");
    let cover = ArtPlan::Cover {
        remove: false,
        album: None,
        songs: Vec::new(),
        folders: Vec::new(),
    };
    let replaced = ArtPlan::ArtistImage {
        artist: "ar-1".into(),
        remove: false,
        had: true,
        after: "00ff".into(),
    };
    let added = ArtPlan::ArtistImage {
        artist: "ar-1".into(),
        remove: false,
        had: false,
        after: "00ff".into(),
    };
    let covers = covers_dir(data.path(), "cv-2");
    std::fs::create_dir_all(&covers).expect("a folder");
    std::fs::write(covers.join("artist.jpg"), b"old picture").expect("written");
    assert!(saved_kept(data.path(), "cv-2", &cover));
    assert!(saved_kept(data.path(), "cv-2", &replaced));
    prune_saved(data.path(), SystemTime::now() + Duration::from_secs(31 * 86_400));
    assert!(
        !saved_kept(data.path(), "cv-2", &cover),
        "the pruned cover run has nothing to put back"
    );
    assert!(!saved_kept(data.path(), "cv-2", &replaced));
    assert!(
        saved_kept(data.path(), "cv-2", &added),
        "a picture added where none was needs nothing saved"
    );
    let refused = saved_gone();
    assert_eq!((refused.code, refused.octo_code), (70, octo_code::SAVED_GONE));
    assert_eq!(
        refused.message,
        "The saved copy is gone, so this can't be undone."
    );
}

fn put_picture(data: &Path, id: &str, bytes: &[u8]) {
    artist_images::store(data, id, bytes).expect("stored");
}

fn picture_of(data: &Path, id: &str) -> Option<Vec<u8>> {
    std::fs::read(artist_images::image_path(data, id)).ok()
}

#[test]
fn an_undone_merge_moves_the_picture_back_to_its_artist() {
    let data = tempfile::tempdir().expect("a temp dir");
    put_picture(data.path(), "ar-from", b"from picture");
    let record =
        artist_images::merge_pictures(data.path(), "mg-1", &["ar-from".into()], "ar-into").expect("merges");
    assert_eq!(record.moved.as_ref().map(|(id, _)| id.as_str()), Some("ar-from"));
    assert_eq!(
        picture_of(data.path(), "ar-into").as_deref(),
        Some(&b"from picture"[..])
    );
    assert!(picture_of(data.path(), "ar-from").is_none());
    assert!(artist_images::put_back_merge(data.path(), "mg-1").expect("puts back"));
    assert_eq!(
        picture_of(data.path(), "ar-from").as_deref(),
        Some(&b"from picture"[..])
    );
    assert!(
        picture_of(data.path(), "ar-into").is_none(),
        "the target is as it was: no picture"
    );
}

#[test]
fn an_undone_merge_gives_back_a_picture_the_target_already_had_one_for() {
    let data = tempfile::tempdir().expect("a temp dir");
    put_picture(data.path(), "ar-into", b"into picture");
    put_picture(data.path(), "ar-from", b"from picture");
    let record =
        artist_images::merge_pictures(data.path(), "mg-2", &["ar-from".into()], "ar-into").expect("merges");
    assert_eq!(
        (record.moved.clone(), record.kept.clone()),
        (None, vec!["ar-from".to_string()])
    );
    // The source artist's picture is lost while its songs are merged away.
    std::fs::remove_file(artist_images::image_path(data.path(), "ar-from")).expect("gone");
    assert!(artist_images::put_back_merge(data.path(), "mg-2").expect("puts back"));
    assert_eq!(
        picture_of(data.path(), "ar-from").as_deref(),
        Some(&b"from picture"[..]),
        "from the run's copy"
    );
    assert_eq!(
        picture_of(data.path(), "ar-into").as_deref(),
        Some(&b"into picture"[..])
    );
}

#[test]
fn a_picture_uploaded_after_the_merge_stays_and_the_source_gets_its_copy() {
    let data = tempfile::tempdir().expect("a temp dir");
    put_picture(data.path(), "ar-from", b"from picture");
    artist_images::merge_pictures(data.path(), "mg-3", &["ar-from".into()], "ar-into").expect("merges");
    put_picture(data.path(), "ar-into", b"a newer upload");
    assert!(artist_images::put_back_merge(data.path(), "mg-3").expect("puts back"));
    assert_eq!(
        picture_of(data.path(), "ar-into").as_deref(),
        Some(&b"a newer upload"[..])
    );
    assert_eq!(
        picture_of(data.path(), "ar-from").as_deref(),
        Some(&b"from picture"[..])
    );
    assert!(
        !artist_images::put_back_merge(data.path(), "mg-none").expect("no record"),
        "a run that moved nothing has no record"
    );
}

#[test]
fn covers_from_both_sources_are_merged_once_each_and_labeled() {
    let found = |url: &str, source: &'static str| Found {
        url: url.into(),
        source,
        width: 0,
        height: 0,
    };
    let archive = vec![found(
        "https://coverartarchive.org/release/r1/front-1200",
        COVER_ART_ARCHIVE,
    )];
    let deezer = vec![
        found("https://e-cdns-images.dzcdn.net/a/1000x1000.jpg", DEEZER),
        found("https://coverartarchive.org/release/r1/front-1200", DEEZER),
    ];
    let merged = merge_found(vec![archive, deezer.clone()]);
    assert_eq!(merged.len(), 2, "an address found twice is kept once");
    assert_eq!((merged[0].source, merged[1].source), (COVER_ART_ARCHIVE, DEEZER));
    assert_eq!(
        (source_key(COVER_ART_ARCHIVE), source_key(DEEZER)),
        ("coverartarchive", "deezer")
    );
    assert_eq!(
        merge_found(vec![Vec::new(), deezer]).len(),
        2,
        "an unreached archive leaves Deezer's covers"
    );
    let many: Vec<Found> = (0..20)
        .map(|n| found(&format!("https://x/{n}.jpg"), DEEZER))
        .collect();
    assert_eq!(merge_found(vec![many]).len(), super::candidates::MOST_FOUND);
    let doc = serde_json::json!({"releases": [
        {"id": "r1", "release-group": {"id": "g1"}},
        {"id": "r2"},
        {"id": "r3", "release-group": {"id": "g3"}},
        {"id": "r4", "release-group": {"id": "g4"}},
    ]});
    assert_eq!(
        release_ids(&doc),
        vec![
            ("r1".into(), "g1".into()),
            ("r2".into(), String::new()),
            ("r3".into(), "g3".into())
        ]
    );
}

mod family_covers {
    use std::path::{Path, PathBuf};

    use crate::services::family::test_support::World;
    use crate::services::gate::{GateCancel, PointOneOutcome, TargetSet, TestGate};
    use crate::services::manage::art::family_targets;

    const SONG: &str = "Artist/Album/01 Song.flac";

    /// A FLAC file whose audio is `audio` bytes of `fill`.
    fn flac(fill: u8, audio: usize) -> Vec<u8> {
        let mut bytes = b"fLaC".to_vec();
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x22, 0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0, 0, 0]);
        let packed = (44100u64 << 44) | (1u64 << 41) | (15u64 << 36) | 88200u64;
        bytes.extend_from_slice(&packed.to_be_bytes());
        bytes.extend_from_slice(&[0u8; 16]);
        bytes.push(0x81);
        bytes.extend_from_slice(&64u32.to_be_bytes()[1..]);
        bytes.resize(bytes.len() + 64, 0);
        bytes.extend(std::iter::repeat_n(fill, audio));
        bytes
    }

    #[tokio::test]
    async fn a_cover_on_a_pooled_song_writes_the_pool_and_each_matching_copy_and_tells_each_member() {
        let world = World::new(None);
        let pooled = world.pool_file(SONG, 10);
        std::fs::write(&pooled, flac(0x55, 4096)).expect("a pool song");
        world.pool.link(&pooled, "alex").await.expect("alex links it");
        // Sam holds a copy of their own with the same audio.
        let sam = world.pool.link_path(&pooled, "sam").expect("a place");
        std::fs::create_dir_all(Path::new(&sam).parent().expect("a folder")).expect("folders");
        std::fs::write(&sam, flac(0x55, 4096)).expect("a copy");
        world.pool.store().add_ref(&pooled, "sam");
        let alex = PathBuf::from(world.pool.link_path(&pooled, "alex").expect("alex's place"));
        let (pool, sam) = (PathBuf::from(&pooled), PathBuf::from(&sam));

        let gate = TestGate::new(Path::new(&world.music()), Path::new(&world.members()));
        let mut unlocked = gate.mint_unlocked();
        let passes = match gate
            .gate
            .point_one(&mut unlocked, TargetSet::both(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Pass(pass) => pass.into_passes(),
            other => panic!("expected passes, got {other:?}"),
        };

        let family = Some(world.pool.as_ref());
        let from_alex = family_targets(&passes, family, &alex);
        assert_eq!(
            from_alex.write,
            vec![pool.clone(), sam.clone()],
            "the pool file Alex's link names, then Sam's copy"
        );
        assert_eq!(
            from_alex.refresh,
            vec![sam.clone()],
            "Sam's library is told; Alex's own folder commit covers Alex"
        );
        assert_eq!(from_alex.left, 0);

        let from_sam = family_targets(&passes, family, &sam);
        assert_eq!(
            from_sam.write,
            vec![sam.clone(), pool.clone()],
            "Sam's copy first, then the pool file"
        );
        assert_eq!(from_sam.refresh, vec![alex.clone()], "Alex's library is told");

        std::fs::write(&sam, flac(0x66, 4096)).expect("other audio");
        let changed = family_targets(&passes, family, &alex);
        assert_eq!(
            changed.write,
            vec![pool.clone()],
            "a copy whose audio changed keeps its own art"
        );
        assert_eq!(
            (changed.refresh.len(), changed.left),
            (0, 1),
            "and is counted, not told"
        );
        assert_eq!(
            family_targets(&passes, family, &sam).write,
            vec![sam.clone()],
            "a changed copy is written alone"
        );

        let outside = PathBuf::from(world.music()).join("Other/02.flac");
        assert_eq!(family_targets(&passes, family, &outside).write, vec![outside]);
        assert_eq!(
            family_targets(&passes, None, &alex).write,
            vec![alex],
            "Family off: the file alone"
        );
    }
}

mod closed_root {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use octo_core::settings::{AppSettings, ServerMode};
    use octo_gate_ticket::Guarded;
    use octo_library::LibPath;
    use octo_media::tags::TagFile;
    use octo_store::Store;
    use rusqlite::params;
    use tempfile::TempDir;
    use tokio::sync::Semaphore;
    use tokio_util::sync::CancellationToken;

    use crate::app::{AppState, TestServices};
    use crate::services::gate::file_lock::{file_locks, streams};
    use crate::services::gate::gated_fs::{FileStat, MusicEvent, MusicReports, WriteHooks};
    use crate::services::gate::tag_commit::{CopyCheck, ReadSeek, RealFreeSpace, RetagDoor, TagCommitEnv};
    use crate::services::gate::tag_journal::FileTagJournal;
    use crate::services::gate::test_kit::ScriptedChecker;
    use crate::services::gate::{Target, TargetChecker};
    use crate::services::manage::image_in::Picture;
    use crate::services::manage::ledger::run_state;
    use crate::services::manage::service::{ManageClock, ManageService, TestClock};
    use crate::services::manage::test_fixture::START_MS;
    use crate::services::own_library::{meta, schema};
    use crate::services::user_data::rule_fns::library_open_options;

    const WAITING: &str = "Waiting for its folder to be reachable again.";

    /// A FLAC file with no pictures: STREAMINFO, padding, then a little audio.
    fn flac() -> Vec<u8> {
        let mut bytes = b"fLaC".to_vec();
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x22, 0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0, 0, 0]);
        let packed = (44100u64 << 44) | (1u64 << 41) | (15u64 << 36) | 88200u64;
        bytes.extend_from_slice(&packed.to_be_bytes());
        bytes.extend_from_slice(&[0u8; 16]);
        bytes.push(0x81);
        bytes.extend_from_slice(&64u32.to_be_bytes()[1..]);
        bytes.resize(bytes.len() + 64, 0);
        bytes.extend(std::iter::repeat_n(0x55, 4096));
        bytes
    }

    /// A present song row of library `lib` at `Album/<id>.flac`.
    async fn add_song(store: &Store, lib: i64, id: &str) {
        let id = id.to_string();
        store
            .write(move |tx| {
                let path = format!("Album/{id}.flac");
                tx.execute(
                    "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc,
                         created_source, updated_utc, title, artist, album, album_artist, year, genre,
                         explicit_status, duration, size, mtime_ns, suffix)
                     VALUES (?1, 'minted', ?2, ?3, ?3, ?4, ?4, 'first-sight', ?4, ?1, 'Artist', 'Album', 'Artist',
                         2020, 'Pop', '', 180.0, 1000, 7, 'flac')",
                    params![id, lib, path.as_bytes(), START_MS],
                )?;
                Ok(())
            })
            .await
            .expect("the song row");
    }

    /// A Manage service over a real `library.db` and a temp music folder holding one FLAC file per
    /// song, whose gate the test closes and opens. Fields drop in order: the folder goes last.
    struct Rig {
        service: Arc<ManageService>,
        state: Guarded<AppState>,
        checker: Arc<ScriptedChecker>,
        changes: Arc<Semaphore>,
        store: Store,
        music: PathBuf,
        _dir: TempDir,
    }

    impl Rig {
        /// The songs `ids` in library 1, the music folder's disk not reachable.
        async fn new(ids: &[&str]) -> Rig {
            let dir = tempfile::tempdir().expect("a temp folder");
            let music = dir.path().join("music");
            let config = dir.path().join("config");
            std::fs::create_dir_all(music.join("Album")).expect("the album folder");
            std::fs::create_dir_all(&config).expect("the config folder");
            for id in ids {
                std::fs::write(music.join("Album").join(format!("{id}.flac")), flac()).expect("a song file");
            }
            let store = Store::open_with(
                dir.path().join("library.db"),
                schema::schema(),
                library_open_options(),
            )
            .expect("the library store");
            store.opened().await.expect("the library store opens");
            let checker = Arc::new(ScriptedChecker::new(music.clone(), dir.path().join("members")));
            checker.set_wait(Target::MusicRoot, "The disk is not reachable.", false);
            let mut settings = AppSettings::default();
            settings.server.mode = ServerMode::Octo;
            let library = store.clone();
            let state = AppState::for_tests_with(
                settings,
                TestServices {
                    config_dir: Some(config),
                    raw_settings: vec![(
                        "Library:DownloadPath".to_string(),
                        music.to_string_lossy().into_owned(),
                    )],
                    gate_checker: Some(Arc::clone(&checker) as Arc<dyn TargetChecker>),
                    manage_library: Some(Arc::new(move || Some(library.clone()))),
                    manage_clock: Some(TestClock::new(START_MS) as Arc<dyn ManageClock>),
                    ..TestServices::default()
                },
            );
            let service: Arc<ManageService> =
                state.manage.clone().expect("Octo mode builds the manage service");
            let root = music.clone();
            let lib = store
                .write(move |tx| {
                    Ok(meta::create_library(
                        tx,
                        "Music",
                        &root,
                        1,
                        &LibPath::root(),
                        START_MS,
                    )?)
                })
                .await
                .expect("the library row");
            for id in ids {
                add_song(&store, lib, id).await;
            }
            let changes = Arc::new(Semaphore::new(0));
            let signal = Arc::clone(&changes);
            service.on_change(Arc::new(move || signal.add_permits(1)));
            Rig {
                service,
                state,
                checker,
                changes,
                store,
                music,
                _dir: dir,
            }
        }

        /// Starts a cover run on song `id`.
        async fn cover(&self, id: &str) -> String {
            let picture = Picture {
                jpeg: vec![0xFF, 0xD8, 0xFF, 0xD9],
                width: 1,
                height: 1,
            };
            self.service
                .set_app_cover("owner", id, picture)
                .await
                .expect("a cover run starts")
        }

        /// Waits for the next change of any run, as the service's `on_change` hook reports it.
        async fn next_change(&self) {
            self.changes.acquire().await.expect("the hook's permits").forget();
        }

        /// The gate opens the music folder, as a disk that is back does.
        fn open(&self) {
            self.checker.set_pass(Target::MusicRoot);
            self.state.placement_gate.watch_event(Target::MusicRoot);
        }

        fn has_stop(&self, run: &str) -> bool {
            self.service.engine.stops.lock().contains_key(run)
        }

        /// Waits until run `run`'s turn has let go of its Stop.
        async fn until_stop_let_go(&self, run: &str) {
            while self.has_stop(run) {
                self.next_change().await;
            }
        }

        async fn state_of(&self, run: &str) -> String {
            self.service.engine.view(run).await.expect("view").state
        }

        /// The run that put `run` back, as its row says.
        async fn undone_by(&self, run: &str) -> Option<String> {
            let run = run.to_string();
            self.store
                .read(move |conn| {
                    conn.query_row("SELECT undone_by FROM edit_run WHERE run = ?1", [&run], |row| {
                        row.get(0)
                    })
                })
                .await
                .expect("the run row")
        }

        fn song(&self, id: &str) -> Vec<u8> {
            std::fs::read(self.music.join("Album").join(format!("{id}.flac"))).expect("reads")
        }
    }

    #[tokio::test]
    async fn a_cover_run_on_a_closed_folder_waits_holding_nothing_and_finishes_when_it_opens() {
        let ids = ["one", "two", "three"];
        let rig = Rig::new(&ids).await;
        let (service, checker, music, changes, state) =
            (&rig.service, &rig.checker, &rig.music, &rig.changes, &rig.state);

        let mut runs = Vec::new();
        for id in ids {
            let picture = Picture {
                jpeg: vec![0xFF, 0xD8, 0xFF, 0xD9],
                width: 1,
                height: 1,
            };
            runs.push(
                service
                    .set_app_cover("owner", id, picture)
                    .await
                    .expect("a cover run starts"),
            );
        }
        // Each run takes the art lock in turn, finds the folder closed and is set aside.
        while runs.iter().any(|run| service.engine.waiting_words(run).is_none()) {
            changes.acquire().await.expect("the hook's permits").forget();
        }
        for run in &runs {
            let view = service.engine.view(run).await.expect("view");
            assert_eq!(
                view.waiting.as_deref(),
                Some(WAITING),
                "{run}: the run row says why it waits"
            );
            assert_eq!(
                view.failed_count, 0,
                "{run}: a song that waits is never failed as gone"
            );
        }
        assert!(
            service.art_runs.try_lock().is_ok(),
            "no waiting run holds the art lock"
        );

        // Stop answers at once for a waiting run, and its song is never written.
        assert_eq!(
            service.engine.cancel(&runs[2]).await.expect("stops"),
            1,
            "the waiting song is left unchanged"
        );
        let view = service.engine.view(&runs[2]).await.expect("view");
        assert_eq!((view.state.as_str(), view.waiting), (run_state::CANCELLED, None));

        // The disk is back: the gate opens the music folder and the waiting runs go on.
        checker.set_pass(Target::MusicRoot);
        state.placement_gate.watch_event(Target::MusicRoot);
        loop {
            let mut ended = 0;
            for run in &runs[..2] {
                if service.engine.view(run).await.expect("view").state == run_state::DONE {
                    ended += 1;
                }
            }
            if ended == 2 {
                break;
            }
            changes.acquire().await.expect("the hook's permits").forget();
        }
        for run in &runs[..2] {
            let view = service.engine.view(run).await.expect("view");
            assert_eq!(
                (view.changed, view.failed_count, view.waiting),
                (1, 0, None),
                "{run}: the song took its cover once the folder opened"
            );
        }
        assert_eq!(
            std::fs::read(music.join("Album").join("three.flac")).expect("reads"),
            flac(),
            "the stopped run's song is unchanged"
        );
        assert_eq!(
            service.engine.view(&runs[2]).await.expect("view").state,
            run_state::CANCELLED
        );
    }

    #[tokio::test]
    async fn a_stop_while_a_cover_run_waits_for_the_art_lock_ends_it_cancelled_and_marks_nothing_put_back() {
        let rig = Rig::new(&["one"]).await;
        rig.open();
        // A cover run that ends done, to put back below.
        let first = rig.cover("one").await;
        while rig.state_of(&first).await != run_state::DONE {
            rig.next_change().await;
        }
        let covered = rig.song("one");

        // The art lock is held, so each run below waits for it when Stop lands.
        let held = rig.service.art_runs.lock().await;
        let undo = rig
            .service
            .undo_art("owner", &first)
            .await
            .expect("a put back starts");
        assert_eq!(
            rig.service.engine.cancel(&undo).await.expect("stops"),
            1,
            "the song not reached is left"
        );
        let again = rig.cover("one").await;
        assert_eq!(rig.service.engine.cancel(&again).await.expect("stops"), 1);
        drop(held);
        rig.until_stop_let_go(&undo).await;
        rig.until_stop_let_go(&again).await;

        for run in [&undo, &again] {
            assert_eq!(
                rig.state_of(run).await,
                run_state::CANCELLED,
                "{run}: a stopped run never ends done"
            );
        }
        assert_eq!(
            rig.undone_by(&first).await,
            None,
            "a stopped put back marks nothing put back"
        );
        assert_eq!(rig.song("one"), covered, "neither stopped run wrote the song");
    }

    #[tokio::test]
    async fn a_stop_while_a_cover_run_waits_on_a_closed_folder_ends_it_cancelled_and_keeps_no_stop() {
        let rig = Rig::new(&["one"]).await;
        let run = rig.cover("one").await;
        while rig.service.engine.waiting_words(&run).is_none() {
            rig.next_change().await;
        }
        assert!(rig.has_stop(&run), "the waiting run keeps its Stop");

        assert_eq!(
            rig.service.engine.cancel(&run).await.expect("stops"),
            1,
            "the waiting song is left"
        );
        rig.until_stop_let_go(&run).await;
        let view = rig.service.engine.view(&run).await.expect("view");
        assert_eq!((view.state.as_str(), view.waiting), (run_state::CANCELLED, None));
        assert_eq!(rig.song("one"), flac(), "the stopped run never wrote the song");
    }

    #[tokio::test]
    async fn a_stop_and_the_folder_opening_at_once_still_end_the_run_cancelled() {
        let rig = Rig::new(&["one"]).await;
        let run = rig.cover("one").await;
        while rig.service.engine.waiting_words(&run).is_none() {
            rig.next_change().await;
        }
        // The disk comes back and Stop lands before the run's waiting task runs again: the root
        // opening and the Stop are both ready when it does.
        rig.open();
        assert_eq!(rig.service.engine.cancel(&run).await.expect("stops"), 1);
        rig.until_stop_let_go(&run).await;
        let view = rig.service.engine.view(&run).await.expect("view");
        assert_eq!((view.state.as_str(), view.waiting), (run_state::CANCELLED, None));
        assert_eq!(rig.song("one"), flac(), "the stopped run never wrote the song");
    }

    struct Quiet;

    impl MusicReports for Quiet {
        fn report(&self, _event: MusicEvent) {}
    }

    struct AnyAudio;

    impl CopyCheck for AnyAudio {
        fn same_audio(
            &self,
            _original: &mut dyn ReadSeek,
            _copy: &mut dyn ReadSeek,
            _path: &Path,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    struct BusyLibrary;

    impl RetagDoor for BusyLibrary {
        fn links_of(&self, _path: &Path, _dev: u64, _ino: u64) -> Vec<PathBuf> {
            Vec::new()
        }

        fn mark(&self, _path: &Path, _stat: &FileStat) {}

        fn retagged(&self, _paths: &[PathBuf], _before: &FileStat) -> Result<(), String> {
            Err("the library's store is busy".to_string())
        }
    }

    impl Rig {
        fn library_busy(&self) {
            let data = self._dir.path().join("tag-data");
            std::fs::create_dir_all(&data).expect("the tag journal folder");
            self.state.placement_gate.set_write_hooks(WriteHooks {
                sink: Arc::new(Quiet),
                tags: Some(Arc::new(TagCommitEnv {
                    journal: Arc::new(FileTagJournal::open(&data).expect("the tag journal")),
                    locks: file_locks(),
                    streams: streams(),
                    check: Arc::new(AnyAudio),
                    space: Arc::new(RealFreeSpace),
                    door: Some(Arc::new(BusyLibrary)),
                    stream_wait: Duration::from_secs(10),
                    cancel: CancellationToken::new(),
                })),
            });
        }

        async fn until_ended(&self, run: &str) -> String {
            loop {
                let state = self.state_of(run).await;
                if state != run_state::QUEUED && state != run_state::RUNNING {
                    return state;
                }
                self.next_change().await;
            }
        }
    }

    #[tokio::test]
    async fn a_cover_saved_while_the_library_was_busy_ends_done_and_puts_back() {
        let rig = Rig::new(&["one"]).await;
        rig.library_busy();
        rig.open();
        let song = rig.music.join("Album").join("one.flac");
        let first = rig.cover("one").await;
        assert_eq!(rig.until_ended(&first).await, run_state::DONE);
        let view = rig.service.engine.view(&first).await.expect("view");
        assert_eq!(
            (view.changed, view.failed_count),
            (1, 0),
            "a cover saved before the library took it counts as changed"
        );
        assert_eq!(
            TagFile::open(&song).expect("reads").pictures().len(),
            1,
            "the file holds the cover"
        );
        let undo = rig
            .service
            .undo_art("owner", &first)
            .await
            .expect("a put back starts");
        assert_eq!(rig.until_ended(&undo).await, run_state::DONE);
        assert_eq!(
            rig.undone_by(&first).await,
            Some(undo),
            "the cover run is put back"
        );
        assert!(
            TagFile::open(&song).expect("reads").pictures().is_empty(),
            "the song holds the pictures it had before: none"
        );
    }

    #[tokio::test]
    async fn art_error_removes_stop_token_and_preserves_concurrent_finish_token() {
        let rig = Rig::new(&["one"]).await;
        rig.open();

        let _hold = rig.service.art_runs.lock().await;
        let run = rig.cover("one").await;
        assert!(rig.has_stop(&run));

        let saved_new = super::covers_dir(&rig.service.parts.data_dir, &run).join("new.jpg");
        std::fs::remove_file(&saved_new).expect("remove saved cover to force Err");
        drop(_hold);

        rig.until_stop_let_go(&run).await;
        assert!(
            !rig.has_stop(&run),
            "stop token must be removed after work_art returns Err"
        );

        let old_token = rig.service.engine.stop_handle("concurrent-run");
        rig.service.engine.stops.lock().remove("concurrent-run");
        let fresh_token = rig.service.engine.stop_handle("concurrent-run");
        assert!(!Arc::ptr_eq(&old_token, &fresh_token));

        rig.service.forget_stop("concurrent-run", &old_token);
        assert!(
            rig.has_stop("concurrent-run"),
            "stale turn must not remove a concurrent Finish's fresh token"
        );

        rig.service.forget_stop("concurrent-run", &fresh_token);
        assert!(
            !rig.has_stop("concurrent-run"),
            "matching token must be removed cleanly"
        );
    }
}
