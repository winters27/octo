//! The resolver is the last thing standing between a Navidrome song id and anything that acts on
//! a file.
//!
//! Navidrome's Subsonic `path` is SYNTHESISED FROM TAGS unless the calling player has
//! ReportRealPath set, which defaults off. Verified against the production library on
//! 2026-09-16: six random tracks, six different answers, because that library is flat
//! (`Artist - Title.flac`) while the API reports `Artist/Album/Title.flac`. On a flat library the
//! fake path resolves to nothing, which fails safe. On an Organized library it can name a real
//! file that is a DIFFERENT recording, and the byte-size check is what catches that.

use super::*;
use crate::services::local::test_support::FakeLocalLibrary;
use octo_core::settings::AppSettings;

struct Fixture {
    _dir: tempfile::TempDir,
    root: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().to_string_lossy().into_owned();
        Fixture { _dir: dir, root }
    }

    fn write_file(&self, relative: &str, bytes: usize) -> String {
        let full = format!("{}/{relative}", self.root);
        if let Some(parent) = Path::new(&full).parent() {
            std::fs::create_dir_all(parent).expect("create dirs");
        }
        std::fs::write(&full, vec![0u8; bytes]).expect("write file");
        full
    }
}

fn candidate(path: Option<&str>, size: i64, suffix: &str, library_path: Option<&str>) -> Candidate {
    Candidate {
        id: "song-id".into(),
        raw_path: path.map(str::to_string),
        library_path: library_path.map(str::to_string),
        size,
        title: "Title".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        suffix: suffix.into(),
        duration: Some(180),
        source: PathSource::SubsonicGetSong,
        missing: false,
        album_artist: None,
        library_id: None,
    }
}

fn resolver() -> NavidromeSongPathResolver {
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    let http = crate::services::http_client_factory::default_client();
    NavidromeSongPathResolver::new(
        NavidromeIdentityService::new(Arc::clone(&settings), http.clone()),
        Arc::new(FakeLocalLibrary::default()),
        http,
        settings,
    )
}

#[test]
fn verify_path_and_size_agree_resolves() {
    let f = Fixture::new();
    f.write_file("Artist/Album/Song.flac", 2048);

    let resolved = resolver()
        .verify(
            &candidate(Some("Artist/Album/Song.flac"), 2048, "flac", None),
            &f.root,
            false,
        )
        .expect("resolved");

    assert_eq!(resolved.size_bytes, 2048);
    assert!(resolved.absolute_path.ends_with("Song.flac"));
}

/// The fakePath case, and the reason the size check exists. The file at the reported path is
/// real; it is simply not the recording that was asked for. Without this check that is a
/// silent action on the wrong file.
#[test]
fn verify_size_mismatch_refuses_even_though_the_file_exists() {
    let f = Fixture::new();
    f.write_file("Artist/Album/Song.flac", 1024);

    assert!(
        resolver()
            .verify(
                &candidate(Some("Artist/Album/Song.flac"), 9999, "flac", None),
                &f.root,
                false
            )
            .is_none()
    );
}

#[test]
fn verify_suffix_mismatch_is_refused() {
    let f = Fixture::new();
    f.write_file("Artist/Album/Song.mp3", 2048);

    assert!(
        resolver()
            .verify(
                &candidate(Some("Artist/Album/Song.mp3"), 2048, "flac", None),
                &f.root,
                false
            )
            .is_none()
    );
}

/// A path from a differently-mounted Navidrome must never reach outside the music root, which
/// is where Octo's own config and the quarantine directory live.
#[test]
fn verify_path_escaping_the_music_root_is_rejected() {
    let f = Fixture::new();
    for path in ["../../etc/passwd", "Artist/../../../outside.flac"] {
        assert!(
            resolver()
                .verify(&candidate(Some(path), 2048, "flac", None), &f.root, false)
                .is_none(),
            "{path}"
        );
    }
}

#[test]
fn verify_no_path_reported_resolves_nothing() {
    let f = Fixture::new();
    assert!(
        resolver()
            .verify(&candidate(None, 2048, "flac", None), &f.root, false)
            .is_none()
    );
    assert!(
        resolver()
            .verify(&candidate(Some(""), 2048, "flac", None), &f.root, false)
            .is_none()
    );
}

/// Navidrome reporting size 0 means it did not say, not that the file is empty. The other three
/// checks still have to hold.
#[test]
fn verify_no_size_reported_falls_back_to_the_other_checks() {
    let f = Fixture::new();
    f.write_file("Artist/Album/Song.flac", 2048);

    assert!(
        resolver()
            .verify(
                &candidate(Some("Artist/Album/Song.flac"), 0, "flac", None),
                &f.root,
                false
            )
            .is_some()
    );
    assert!(
        resolver()
            .verify(
                &candidate(Some("Artist/Album/Missing.flac"), 0, "flac", None),
                &f.root,
                false
            )
            .is_none()
    );
}

/// libraryPath is Navidrome's own root and wins when the two containers share a mount. Octo's
/// root is the fallback, which is what the shipped compose file produces since both mount the
/// same directory at /music.
#[test]
fn candidate_paths_prefers_library_path_then_the_music_root() {
    let f = Fixture::new();
    let paths = NavidromeSongPathResolver::candidate_paths(
        &candidate(Some("Artist/Album/Song.flac"), 1, "flac", Some(&f.root)),
        &f.root,
    );

    assert!(paths.len() >= 2, "{paths:?}");
    assert!(
        paths[..2].iter().all(|p| p.ends_with("Artist/Album/Song.flac")),
        "{paths:?}"
    );
}

/// Navidrome's library root can sit above the music root, so the path it reports carries
/// folders the file does not have under Octo's root (`trending/octo/Artist/x.flac` for a file at
/// `<root>/Artist/x.flac`). That holds even when Navidrome's root also exists in Octo's
/// container, as `/music` does in both.
#[test]
fn a_library_root_above_the_music_root_resolves() {
    let f = Fixture::new();
    f.write_file("Charli xcx/party 4 u.flac", 2048);

    let resolved = resolver()
        .verify(
            &candidate(
                Some("trending/octo/Charli xcx/party 4 u.flac"),
                2048,
                "flac",
                Some(&f.root),
            ),
            &f.root,
            false,
        )
        .expect("resolved");

    assert!(
        resolved.absolute_path.ends_with("/Charli xcx/party 4 u.flac"),
        "{}",
        resolved.absolute_path
    );
}

/// The longest tail that exists wins, a same-named file of another size is refused, and with no
/// size reported no shorter tail is tried at all.
#[test]
fn a_shorter_tail_needs_the_size_to_agree() {
    let f = Fixture::new();
    f.write_file("octo/Artist/Song.flac", 2048);
    f.write_file("Artist/Song.flac", 2048);
    let reported = "trending/octo/Artist/Song.flac";

    let resolved = resolver()
        .verify(&candidate(Some(reported), 2048, "flac", None), &f.root, false)
        .expect("resolved");
    assert!(
        resolved.absolute_path.ends_with("/octo/Artist/Song.flac"),
        "{}",
        resolved.absolute_path
    );

    assert!(
        resolver()
            .verify(&candidate(Some(reported), 9999, "flac", None), &f.root, false)
            .is_none()
    );
    assert!(
        resolver()
            .verify(&candidate(Some(reported), 0, "flac", None), &f.root, false)
            .is_none()
    );
}

/// A pre-0.58 Navidrome stored absolute paths. If the two containers mount the library at
/// different places, the tail is the only part still worth trying.
#[test]
fn candidate_paths_absolute_path_also_tries_the_root_relative_tail() {
    let f = Fixture::new();
    let absolute = "/media/Artist/Album/Song.flac";

    let paths =
        NavidromeSongPathResolver::candidate_paths(&candidate(Some(absolute), 1, "flac", None), &f.root);

    assert!(paths.iter().any(|p| p == absolute), "{paths:?}");
    assert!(
        paths
            .iter()
            .any(|p| p.ends_with("Artist/Album/Song.flac") && p.starts_with(&f.root)),
        "{paths:?}"
    );
}

/// A flat library (`Artist - Title.flac` in the music folder) that Navidrome mounts somewhere
/// else, deeper: only the shortest tail is the file, and it still resolves.
#[test]
fn a_flat_file_on_another_mount_resolves() {
    let f = Fixture::new();
    f.write_file("Massive Attack - Teardrop.flac", 4096);

    let resolved = resolver()
        .verify(
            &candidate(
                Some("/data/media/music/Massive Attack - Teardrop.flac"),
                4096,
                "flac",
                None,
            ),
            &f.root,
            false,
        )
        .expect("resolved");

    assert!(
        resolved
            .absolute_path
            .ends_with("/Massive Attack - Teardrop.flac"),
        "{}",
        resolved.absolute_path
    );
    let paths = NavidromeSongPathResolver::candidate_paths(
        &candidate(Some("/data/media/A/B/Song.flac"), 1, "flac", None),
        &f.root,
    );
    let tails: Vec<&String> = paths.iter().filter(|p| p.starts_with(&f.root)).collect();
    assert_eq!(
        tails,
        [
            &format!("{}/data/media/A/B/Song.flac", f.root),
            &format!("{}/media/A/B/Song.flac", f.root),
            &format!("{}/A/B/Song.flac", f.root),
            &format!("{}/B/Song.flac", f.root),
            &format!("{}/Song.flac", f.root),
        ],
        "longest first"
    );
}

#[test]
fn is_inside_only_accepts_paths_under_the_root() {
    let f = Fixture::new();
    let inside = format!("{}/Artist/Song.flac", f.root);
    let sibling = format!("{}-other", f.root);

    assert!(is_inside(&inside, &f.root));
    assert!(!is_inside(&format!("{sibling}/Song.flac"), &f.root));
    assert!(!is_inside(&f.root, &f.root));
}

#[test]
fn shows_only_a_present_row_at_that_file_with_its_size() {
    let f = Fixture::new();
    let file = f.write_file("Massive Attack - Teardrop.flac", 4096);
    let row = |size: i64, missing: bool, path: &str| Candidate {
        id: "nd-1".into(),
        raw_path: Some(path.into()),
        library_path: None,
        size,
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
        suffix: "flac".into(),
        duration: Some(330),
        source: PathSource::NativeApi,
        missing,
        album_artist: None,
        library_id: None,
    };
    let r = resolver();
    let path = "Massive Attack - Teardrop.flac";
    assert!(r.shows(Some(&row(4096, false, path)), &f.root, &file));
    assert!(!r.shows(Some(&row(4096, true, path)), &f.root, &file));
    assert!(!r.shows(Some(&row(1000, false, path)), &f.root, &file));
    assert!(!r.shows(Some(&row(4096, false, "Other.flac")), &f.root, &file));
    assert!(!r.shows(None, &f.root, &file));

    let json: Value =
        serde_json::from_str(r#"{"path":"a.flac","missing":true,"albumArtist":"Massive Attack"}"#)
            .expect("json");
    let parsed =
        NavidromeSongPathResolver::from_json(&json, "nd-1", PathSource::NativeApi, Some("libraryPath"))
            .expect("parsed")
            .expect("an object");
    assert_eq!(
        (parsed.missing, parsed.album_artist.as_deref()),
        (true, Some("Massive Attack"))
    );
}

/// A resolver whose music folder is `root` and that asks nobody.
fn resolver_over(root: &str) -> NavidromeSongPathResolver {
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: octo_core::settings::SubsonicSettings {
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    }));
    settings.set_raw("Library:DownloadPath", Some(root));
    let http = crate::services::http_client_factory::default_client();
    NavidromeSongPathResolver::new(
        NavidromeIdentityService::new(Arc::clone(&settings), http.clone()),
        Arc::new(FakeLocalLibrary::default()),
        http,
        settings,
    )
}

/// A row of Navidrome's song list for a file `relative` to the music folder.
fn row_of(relative: &str, size: i64) -> LibrarySongRow {
    LibrarySongRow {
        id: "nd-1".into(),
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

#[test]
fn analysis_root_uses_published_copy_even_if_the_reported_library_points_to_staging() {
    use crate::services::library::library_api::{
        LibraryApi, LibraryApiSlot, LibraryKind, NavidromeLibraryApi,
    };

    let staging = Fixture::new();
    let published = Fixture::new();
    let staged = staging.write_file("song.flac", 4096);
    let r = Arc::new(resolver_over(&staging.root));
    let mut row = row_of("song.flac", 4096);
    row.library_path = Some(staging.root.clone());

    assert_eq!(r.verify_row(&row).expect("staged").absolute_path, staged);
    let absolute_row = row_of(&staged, 4096);
    assert!(
        r.verify_row_at_root(&absolute_row, Path::new(&published.root))
            .is_none()
    );
    // A relative analysis root must be rejected (fail closed).
    assert!(
        r.verify_row_at_root(&row, Path::new("relative-published"))
            .is_none()
    );
    // Parent-directory traversal (even resolving back inside root) must be rejected.
    let traversal = row_of("../staging/song.flac", 4096);
    assert!(
        r.verify_row_at_root(&traversal, Path::new(&published.root))
            .is_none()
    );
    let indexed = published.write_file("song.flac", 4096);
    let in_root_traversal = row_of("sub/../song.flac", 4096);
    assert!(
        r.verify_row_at_root(&in_root_traversal, Path::new(&published.root))
            .is_none()
    );

    let resolved = r
        .verify_row_at_root(&row, Path::new(&published.root))
        .expect("published");
    assert_eq!(
        Path::new(&resolved.absolute_path)
            .canonicalize()
            .expect("resolved"),
        Path::new(&indexed).canonicalize().expect("published path")
    );

    // Verify LibraryApiSlot forwards verify_row_at_root to NavidromeLibraryApi.
    let slot = LibraryApiSlot::new(LibraryKind::Navidrome);
    slot.fill(NavidromeLibraryApi::resolver_only(Arc::clone(&r)));
    let via_slot = slot
        .verify_row_at_root(&row, Path::new(&published.root))
        .expect("slot forwards verify_row_at_root");
    assert_eq!(via_slot.absolute_path, resolved.absolute_path);
}

#[cfg(unix)]
#[test]
fn analysis_root_rejects_a_symlink_into_staging() {
    let staging = Fixture::new();
    let published = Fixture::new();
    let staged = staging.write_file("song.flac", 4096);
    std::os::unix::fs::symlink(staged, Path::new(&published.root).join("song.flac")).expect("symlink");
    let row = row_of("song.flac", 4096);

    assert!(
        resolver_over(&staging.root)
            .verify_row_at_root(&row, Path::new(&published.root))
            .is_none()
    );
}

#[cfg(unix)]
#[test]
fn analysis_root_preserves_symlinked_root_prefix_for_sidecar() {
    let staging = Fixture::new();
    let real_published = Fixture::new();
    let mount_parent = Fixture::new();
    let symlink_root = Path::new(&mount_parent.root).join("library");
    std::os::unix::fs::symlink(&real_published.root, &symlink_root).expect("root symlink");
    real_published.write_file("Artist/song.flac", 4096);
    let row = row_of("Artist/song.flac", 4096);

    let resolved = resolver_over(&staging.root)
        .verify_row_at_root(&row, &symlink_root)
        .expect("resolves through symlinked root");
    assert_eq!(
        Path::new(&resolved.absolute_path),
        symlink_root.join("Artist/song.flac")
    );
}

#[test]
fn the_native_answer_hands_back_its_own_path_and_library_and_the_subsonic_one_neither() {
    let f = Fixture::new();
    let file = f.write_file("Massive Attack/Mezzanine/Teardrop.flac", 4096);
    let r = resolver();
    let native = serde_json::json!({
        "id": "nd-1", "path": "Massive Attack/Mezzanine/Teardrop.flac", "libraryPath": f.root,
        "libraryId": 3, "size": 4096, "suffix": "flac", "title": "Teardrop"
    });
    let candidate =
        NavidromeSongPathResolver::from_json(&native, "nd-1", PathSource::NativeApi, Some("libraryPath"))
            .expect("reads")
            .expect("a candidate");
    let found = r.verify(&candidate, &f.root, true).expect("proved");
    assert_eq!(found.absolute_path, file);
    assert_eq!(
        found.raw_path.as_deref(),
        Some("Massive Attack/Mezzanine/Teardrop.flac")
    );
    assert_eq!(found.library_id, Some(3));

    // The Subsonic answer's path is built from tags: it proves the file, and says nothing of Navidrome's own.
    let subsonic = serde_json::json!({
        "id": "nd-1", "path": "Massive Attack/Mezzanine/Teardrop.flac", "libraryId": 3, "size": 4096,
        "suffix": "flac", "title": "Teardrop"
    });
    let candidate =
        NavidromeSongPathResolver::from_json(&subsonic, "nd-1", PathSource::SubsonicGetSong, None)
            .expect("reads")
            .expect("a candidate");
    let found = r.verify(&candidate, &f.root, true).expect("proved");
    assert_eq!(found.raw_path, None);
    assert_eq!(found.library_id, None);

    // A library sent as text reads, and one that is neither a number nor text is none.
    let text =
        serde_json::json!({ "id": "nd-1", "path": "a.flac", "libraryPath": f.root, "libraryId": " 7 " });
    let candidate =
        NavidromeSongPathResolver::from_json(&text, "nd-1", PathSource::NativeApi, Some("libraryPath"))
            .expect("reads")
            .expect("a candidate");
    assert_eq!(candidate.library_id, Some(7));
    let odd = serde_json::json!({ "id": "nd-1", "path": "a.flac", "libraryPath": f.root, "libraryId": [1] });
    let candidate =
        NavidromeSongPathResolver::from_json(&odd, "nd-1", PathSource::NativeApi, Some("libraryPath"))
            .expect("reads")
            .expect("a candidate");
    assert_eq!(candidate.library_id, None);
}

#[test]
fn a_row_is_proved_by_its_path_and_its_size_and_a_row_of_another_size_is_not_the_file() {
    let f = Fixture::new();
    let file = f.write_file("Massive Attack/Mezzanine/Teardrop.flac", 4096);
    let r = resolver_over(&f.root);

    let found = r
        .verify_row(&row_of("Massive Attack/Mezzanine/Teardrop.flac", 4096))
        .expect("the row is that file");
    assert_eq!(found.absolute_path, file);
    assert_eq!(found.navidrome_id, "nd-1");
    assert_eq!(
        found.raw_path.as_deref(),
        Some("Massive Attack/Mezzanine/Teardrop.flac")
    );
    assert_eq!(found.library_id, Some(3));

    assert!(
        r.verify_row(&row_of("Massive Attack/Mezzanine/Teardrop.flac", 4000))
            .is_none(),
        "a row of another size is not the file"
    );
    assert!(
        r.verify_row(&row_of("Massive Attack/Missing.flac", 4096))
            .is_none()
    );
}

#[test]
fn a_rows_path_is_found_whatever_size_the_file_has_now_and_never_by_a_shorter_tail() {
    let f = Fixture::new();
    let file = f.write_file("Massive Attack/Mezzanine/Teardrop.flac", 5000);
    let r = resolver_over(&f.root);

    // The row says 4096 (as Navidrome last read it); the file is 5000 now.
    assert_eq!(
        r.row_path(&row_of("Massive Attack/Mezzanine/Teardrop.flac", 4096))
            .as_deref(),
        Some(file.as_str())
    );
    assert!(
        r.verify_row(&row_of("Massive Attack/Mezzanine/Teardrop.flac", 4096))
            .is_none(),
        "the strict proof still refuses the size"
    );
    // A library root above the music folder is found by shorter tails only with the size to check them.
    assert!(
        r.row_path(&row_of("library/Massive Attack/Mezzanine/Teardrop.flac", 4096))
            .is_none()
    );
    assert!(
        r.row_path(&row_of("Massive Attack/Mezzanine/Other.flac", 4096))
            .is_none()
    );
}

#[test]
fn full_paths_resolve_dots_lexically() {
    assert_eq!(get_full_path("/a/b/../c/./d"), "/a/c/d");
    assert_eq!(get_full_path("/a//b/"), "/a/b/");
    assert_eq!(get_full_path("/../.."), "/");
    assert_eq!(extension("/x/Song.FLAC"), "FLAC");
    assert_eq!(extension("/x.d/Song"), "");
    assert_eq!(extension(r"C:\x.d\Song"), "");
    assert_eq!(extension("/x/Song."), "");
}

/// A song's length is read whether Navidrome sends a fraction or whole seconds: Navidrome's
/// /api/song sends 301.37; Subsonic's getSong sends 301.
#[test]
fn a_songs_length_is_read_whether_navidrome_sends_a_fraction_or_whole_seconds() {
    for (body, seconds) in [
        (r#"{"path":"a.flac","duration":301.37}"#, Some(301)),
        (r#"{"path":"a.flac","duration":247.5}"#, Some(248)),
        (r#"{"path":"a.flac","duration":330}"#, Some(330)),
        (r#"{"path":"a.flac"}"#, None),
    ] {
        let json: Value = serde_json::from_str(body).expect("json");
        let parsed =
            NavidromeSongPathResolver::from_json(&json, "nd-1", PathSource::NativeApi, Some("libraryPath"))
                .expect("parsed")
                .expect("an object");
        assert_eq!(parsed.duration, seconds, "{body}");
    }
}

#[tokio::test]
async fn shows_at_keeps_its_meaning_and_answers_at_tells_no_answer_from_not_there() {
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new();
    let file = fixture.write_file("Massive Attack/Teardrop.flac", 10);
    let elsewhere = fixture.write_file("Massive Attack/Angel.flac", 10);
    let navidrome = MockServer::builder().start().await;
    Mock::given(path("/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"token":"jwt","isAdmin":true,"username":"admin"}"#,
            "application/json",
        ))
        .mount(&navidrome)
        .await;
    Mock::given(path("/api/song/nd-down"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&navidrome)
        .await;
    Mock::given(path("/api/song/nd-gone"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&navidrome)
        .await;
    let song = serde_json::json!({
        "id": "nd-1", "path": "Massive Attack/Teardrop.flac", "libraryPath": fixture.root, "size": 10,
        "suffix": "flac", "title": "Teardrop", "artist": "Massive Attack", "album": "Mezzanine",
        "duration": 2,
    });
    Mock::given(path("/api/song/nd-1"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(song.to_string(), "application/json"))
        .mount(&navidrome)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: octo_core::settings::SubsonicSettings {
            url: Some(navidrome.uri()),
            admin_username: Some("admin".into()),
            admin_password: Some("secret".into()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    }));
    settings.set_raw("Library:DownloadPath", Some(&fixture.root));
    let http = crate::services::http_client_factory::default_client();
    let asking = NavidromeSongPathResolver::new(
        NavidromeIdentityService::new(Arc::clone(&settings), http.clone()),
        Arc::new(FakeLocalLibrary::default()),
        http,
        settings,
    );

    for (id, at, shown, answer) in [
        ("nd-down", &file, false, None),
        ("nd-gone", &file, false, Some(false)),
        ("nd-1", &elsewhere, false, Some(false)),
        ("nd-1", &file, true, Some(true)),
    ] {
        assert_eq!(asking.shows_at(id, at).await, shown, "{id} at {at}");
        assert_eq!(asking.answers_at(id, at).await, answer, "{id} at {at}");
    }
    // No Navidrome to ask is no answer.
    let nobody = resolver_over(&fixture.root);
    assert!(!nobody.shows_at("nd-1", &file).await);
    assert_eq!(nobody.answers_at("nd-1", &file).await, None);
}

#[tokio::test]
async fn candidate_paths_with_pass_routes_library_path_by_root_match() {
    use crate::services::gate::{Target, TargetSet, TestGate};

    let dir = tempfile::tempdir().expect("temp dir");
    let music = dir.path().join("music");
    let pool = dir.path().join("pool");
    let other_mount = dir.path().join("other-mount");
    std::fs::create_dir_all(&music).expect("music");
    std::fs::create_dir_all(&pool).expect("pool");
    std::fs::create_dir_all(&other_mount).expect("other mount");

    let gate = TestGate::new(&music, &pool);
    let mut unlocked = gate.mint_unlocked();
    let pass = match gate
        .gate
        .point_one(
            &mut unlocked,
            TargetSet::music_root(),
            &crate::services::gate::GateCancel::none(),
        )
        .await
    {
        crate::services::gate::PointOneOutcome::Pass(p) => p.into_passes(),
        other => panic!("expected fresh pass, got {other:?}"),
    };

    let root = music.to_string_lossy().into_owned();
    let outside_candidate = Candidate {
        id: "nd-out".into(),
        raw_path: Some("Artist/Song.flac".into()),
        library_path: Some(other_mount.to_string_lossy().into_owned()),
        size: 100,
        title: "Song".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        suffix: "flac".into(),
        duration: Some(120),
        source: PathSource::NativeApi,
        missing: false,
        album_artist: None,
        library_id: None,
    };
    let paths = NavidromeSongPathResolver::candidate_paths_with_pass(&pass, &outside_candidate, &root)
        .await
        .expect("outside libraryPath succeeds through unrooted route");
    assert!(
        paths[0].starts_with(other_mount.to_string_lossy().as_ref()),
        "expected outside libraryPath first: {paths:?}"
    );

    let rooted_candidate = Candidate {
        library_path: Some(root.clone()),
        ..outside_candidate
    };
    let rooted_paths = NavidromeSongPathResolver::candidate_paths_with_pass(&pass, &rooted_candidate, &root)
        .await
        .expect("rooted libraryPath succeeds on fresh pass");
    assert!(!rooted_paths.is_empty());

    // Bumping the MusicRoot epoch makes rooted libraryPath fail as Stale, while an outside
    // libraryPath still routes through the unrooted path without touching MusicRoot.
    gate.gate.bump_epoch_for_tests(Target::MusicRoot);
    let err = NavidromeSongPathResolver::candidate_paths_with_pass(&pass, &rooted_candidate, &root)
        .await
        .expect_err("stale pass must refuse rooted libraryPath");
    assert!(err.is_stale(), "{err:?}");
}
