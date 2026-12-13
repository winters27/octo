use std::collections::{BTreeMap, HashMap};
use std::fs::{self, Permissions};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use base64::Engine as _;
use lofty::file::AudioFile;
use lofty::probe::Probe;
use octo::app::{AppState, TestServices};
use octo::services::accounts::{AccountAuthOutcome, CreateUserInput, UserRoles};
use octo::services::migration::aes_gcm::{DEFAULT_NAVIDROME_KEY, encode_navidrome_password};
use octo::services::migration::model::SourceFilePayload;
use octo::services::migration::normalizer::{normalize_file_path, path_without_extension};
use octo::services::migration::{
    ConnectionProbeRequest, MigrationOptions, MusicFilesStatus, PreflightInput, PreflightLibraryRoot,
    PreflightSampleTrack, SourceKind, UniversalInspectRequest, UniversalRunRequest,
    drive_migration_reconciler_loop, inspect_navidrome_db_with_music_folder, inspect_universal,
    probe_connection, probe_music_files_preflight, reconcile_pending_source_aliases,
    reconcile_unbound_tracks, reconcile_unbound_tracks_with, run_navidrome_migration,
    run_universal_migration,
};
use octo::services::own_library::service::{Extracting, Mode, Seams};
use octo::services::own_library::state::{Mounted, StoreState};
use octo::services::user_data::{
    ExternalTrackRecord, ItemType, PendingSourceAliasRecord, RekeyOutcome, UserAnnotation,
};
use octo_core::settings::{AppSettings, ServerMode};
use octo_gate_ticket::Guarded;
use octo_library::extract::RustExtractor;
use octo_media::tags::TagFile;
use octo_media::tags::tag_writer_extras::{self, TagFields};
use octo_store::Store;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const ARTISTS: [&str; 12] = [
    "Radiohead",
    "Daft Punk",
    "Portishead",
    "Boards of Canada",
    "Massive Attack",
    "Aphex Twin",
    "Four Tet",
    "Bonobo",
    "Burial",
    "Caribou",
    "Moderat",
    "Tycho",
];

const ALBUMS: [&str; 12] = [
    "Kid A",
    "Discovery",
    "Dummy",
    "Geogaddi",
    "Mezzanine",
    "Syro",
    "Rounds",
    "Migration",
    "Untrue",
    "Swim",
    "Moderat II",
    "Dive",
];

const TITLES: [&str; 12] = [
    "Idioteque",
    "Voyager",
    "Sour Times",
    "Roygbiv",
    "Teardrop",
    "Windowlicker",
    "She Moves She",
    "Cirrus",
    "Archangel",
    "Odessa",
    "Bad Kingdom",
    "Awake",
];

struct AudioFixtures {
    flac: Vec<u8>,
    mp3: Vec<u8>,
    flac_secs: i32,
    mp3_secs: i32,
}

static AUDIO_FIXTURES: LazyLock<AudioFixtures> = LazyLock::new(|| {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest.parent().and_then(Path::parent).expect("workspace root");
    let tag_input = repo_root.join("docs/rust-migration/fixtures/tags/input");
    let flac_path = tag_input.join("input.flac");
    let mp3_path = tag_input.join("input.mp3");
    let flac_secs = Probe::open(&flac_path)
        .expect("open input.flac")
        .read()
        .expect("read input.flac")
        .properties()
        .duration()
        .as_secs()
        .max(1) as i32;
    let mp3_secs = Probe::open(&mp3_path)
        .expect("open input.mp3")
        .read()
        .expect("read input.mp3")
        .properties()
        .duration()
        .as_secs()
        .max(1) as i32;
    AudioFixtures {
        flac: fs::read(&flac_path).expect("read input.flac bytes"),
        mp3: fs::read(&mp3_path).expect("read input.mp3 bytes"),
        flac_secs,
        mp3_secs,
    }
});

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn usize_below(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }

    fn coin(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    fn i32_range(&mut self, low: i32, high: i32) -> i32 {
        let span = (high - low + 1) as usize;
        low + self.usize_below(span) as i32
    }

    fn i64_range(&mut self, low: i64, high: i64) -> i64 {
        let span = (high - low + 1) as usize;
        low + self.usize_below(span) as i64
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeSnapshot {
    files: BTreeMap<String, (u64, [u8; 32])>,
}

impl TreeSnapshot {
    fn capture(root: &Path) -> Self {
        let mut files = BTreeMap::new();
        if root.is_dir() {
            Self::walk(root, root, &mut files);
        }
        Self { files }
    }

    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, (u64, [u8; 32])>) {
        let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {} failed: {e}", dir.display()));
        for entry in entries {
            let entry = entry.unwrap_or_else(|e| panic!("dir entry in {}: {e}", dir.display()));
            let ft = entry
                .file_type()
                .unwrap_or_else(|e| panic!("file_type {}: {e}", entry.path().display()));
            let path = entry.path();
            if ft.is_dir() {
                Self::walk(base, &path, out);
            } else if ft.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .expect("strip snapshot base")
                    .to_string_lossy()
                    .replace('\\', "/");
                let digest = hash_file(&path);
                let size = fs::metadata(&path)
                    .unwrap_or_else(|e| panic!("metadata {}: {e}", path.display()))
                    .len();
                out.insert(rel, (size, digest));
            }
        }
    }

    fn assert_unchanged(&self, root: &Path, context: &str) {
        let after = Self::capture(root);
        if self.files != after.files {
            let added: Vec<&String> = after
                .files
                .keys()
                .filter(|k| !self.files.contains_key(*k))
                .collect();
            let removed: Vec<&String> = self
                .files
                .keys()
                .filter(|k| !after.files.contains_key(*k))
                .collect();
            let modified: Vec<&String> = self
                .files
                .iter()
                .filter_map(|(k, v)| after.files.get(k).filter(|av| *av != v).map(|_| k))
                .collect();
            panic!(
                "immutability violated during {context} in {}: added={added:?} removed={removed:?} modified={modified:?}",
                root.display()
            );
        }
    }
}

fn hash_file(path: &Path) -> [u8; 32] {
    let mut file = fs::File::open(path).unwrap_or_else(|e| panic!("open {} for sha256: {e}", path.display()));
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file
            .read(&mut buf)
            .unwrap_or_else(|e| panic!("read {} for sha256: {e}", path.display()));
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    hasher.finalize().into()
}

fn assert_no_sqlite_sidecars(dir: &Path, context: &str) {
    if !dir.is_dir() {
        return;
    }
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {} failed: {e}", dir.display())) {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.ends_with("-wal") && !name.ends_with("-shm") && !name.ends_with("-journal"),
            "unexpected SQLite sidecar '{name}' left behind during {context} in {}",
            dir.display()
        );
    }
}

struct ReadOnlyGuard {
    path: PathBuf,
    original: Permissions,
}

impl ReadOnlyGuard {
    fn lock(path: &Path) -> Self {
        let original = fs::metadata(path)
            .unwrap_or_else(|e| panic!("metadata {} before readonly: {e}", path.display()))
            .permissions();
        let mut ro = original.clone();
        ro.set_readonly(true);
        fs::set_permissions(path, ro)
            .unwrap_or_else(|e| panic!("set_permissions readonly {}: {e}", path.display()));
        Self {
            path: path.to_path_buf(),
            original,
        }
    }
}

impl Drop for ReadOnlyGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, self.original.clone());
    }
}

#[derive(Clone)]
struct TrackSpec {
    rel_path: String,
    source_rel_path: String,
    title: String,
    artist: String,
    album: String,
    album_artist: String,
    nd_album_artist: String,
    track_num: u32,
    year: u32,
    isrc: String,
    use_mp3: bool,
    library_id: i64,
    nd_song_id: String,
    nd_album_id: String,
    nd_artist_id: String,
    starred: bool,
    rating: i32,
    play_count: i64,
}

impl TrackSpec {
    fn duration_secs(&self) -> i32 {
        if self.use_mp3 {
            AUDIO_FIXTURES.mp3_secs
        } else {
            AUDIO_FIXTURES.flac_secs
        }
    }
}

fn write_track_to_disk(music_dir: &Path, track: &TrackSpec) {
    let full = music_dir.join(&track.rel_path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create track parent dir");
    }
    let raw = if track.use_mp3 {
        &AUDIO_FIXTURES.mp3
    } else {
        &AUDIO_FIXTURES.flac
    };
    fs::write(&full, raw).expect("write audio fixture");
    let mut tf = TagFile::open(&full).expect("open audio fixture tags");
    tf.set_title(Some(&track.title));
    tf.set_performers(std::slice::from_ref(&track.artist));
    tf.set_album_artists(std::slice::from_ref(&track.album_artist));
    tf.set_album(Some(&track.album));
    tf.set_track(track.track_num);
    tf.set_disc(1);
    tf.set_year(track.year);
    if !track.isrc.is_empty() {
        tag_writer_extras::set_text(&mut tf, TagFields::ISRC, Some(&track.isrc));
    }
    tf.save_fixture().expect("save fixture tags");
}

fn make_seeded_tracks(
    seed: usize,
    rng: &mut SplitMix64,
    count: usize,
    library_id: i64,
    offset: usize,
) -> Vec<TrackSpec> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let slot = (seed + offset + i) % ARTISTS.len();
        let artist = ARTISTS[slot].to_string();
        let album = ALBUMS[slot].to_string();
        let title = TITLES[slot].to_string();
        let use_mp3 = rng.coin();
        let ext = if use_mp3 { "mp3" } else { "flac" };
        let rel_path = format!("{artist}/{album}/{:02} {title}.{ext}", i + 1);
        let isrc = format!("GBOCT{:07}", (seed * 100 + offset * 10 + i + 1) % 9_999_999);
        out.push(TrackSpec {
            source_rel_path: rel_path.clone(),
            rel_path,
            title,
            artist: artist.clone(),
            album,
            album_artist: artist.clone(),
            nd_album_artist: artist,
            track_num: (i + 1) as u32,
            year: 2000 + ((seed + i) % 25) as u32,
            isrc,
            use_mp3,
            library_id,
            nd_song_id: format!("nd-s-{seed}-{library_id}-{i}"),
            nd_album_id: format!("nd-al-{seed}-{library_id}-{i}"),
            nd_artist_id: format!("nd-ar-{seed}-{library_id}-{i}"),
            starred: true,
            rating: rng.i32_range(3, 5),
            play_count: rng.i64_range(5, 180),
        });
    }
    out
}

fn build_test_state(config_dir: &Path, music_dir: &Path) -> Guarded<AppState> {
    let mut settings = AppSettings::default();
    settings.server.mode = ServerMode::Octo;
    settings.own_library.enabled = true;
    settings.own_library.watch = false;
    settings.subsonic.url = None;
    settings.subsonic.auto_detect_download_path = false;
    settings.subsonic.enable_search_discovery = false;

    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(config_dir.to_path_buf()),
            deezer_base_url: Some("http://127.0.0.1:1".to_string()),
            last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
            raw_settings: vec![(
                "Library:DownloadPath".to_string(),
                music_dir.to_string_lossy().into_owned(),
            )],
            own_library: Some(Arc::new(|| {
                let mut seams = Seams::real();
                seams.mode = Mode::Octo;
                seams.folder_known = true;
                seams.extractor = Arc::new(|| {
                    let rust = RustExtractor::new(None);
                    let stop = Arc::clone(&rust);
                    Extracting {
                        extractor: rust,
                        shutdown: Arc::new(move || stop.shutdown()),
                    }
                });
                seams
            })),
            hold_action_reconcile: true,
            ..Default::default()
        },
    );
    assert_eq!(state.music_folder.current(), music_dir);
    state
}

async fn start_own_library_and_wait(
    state: &AppState,
    expected_present: u64,
) -> (CancellationToken, JoinHandle<anyhow::Result<()>>) {
    let stop = CancellationToken::new();
    let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
    tokio::time::timeout(
        Duration::from_secs(20),
        state
            .own_library
            .state()
            .wait_for(|s| s.counts.present >= expected_present && s.pass.is_none()),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for OwnLibrary scan >= {expected_present}; state={:?}",
            state.own_library.state().get()
        )
    });
    (stop, runner)
}

async fn shutdown_test_state(
    state: &AppState,
    runner: Option<(CancellationToken, JoinHandle<anyhow::Result<()>>)>,
) {
    if let Some((stop, handle)) = runner {
        stop.cancel();
        let _ = handle.await;
    }
    state
        .own_library
        .close_after_drain(std::future::ready(()), Duration::from_secs(5))
        .await;
    state.user_data.close().await;
    state.accounts.close().await;
    state.lifetime.cancel();
    state.action_drivers.shutdown();
}

struct NavidromeDbSpec<'a> {
    libraries: &'a [(i64, &'a str, &'a str)],
    tracks: &'a [TrackSpec],
    password_key: &'a str,
    admin_password: &'a str,
    playlist_id: &'a str,
    playlist_name: &'a str,
    share_id: &'a str,
    include_extras: bool,
}

fn build_navidrome_db(path: &Path, spec: &NavidromeDbSpec<'_>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create navidrome parent dir");
    }
    let conn = Connection::open(path).expect("create navidrome.db");
    conn.execute_batch(
        "
        CREATE TABLE goose_db_version (id INTEGER PRIMARY KEY, version_id INTEGER NOT NULL, is_applied INTEGER NOT NULL);
        CREATE TABLE library (id INTEGER PRIMARY KEY, name TEXT, path TEXT, pid_album TEXT, pid_track TEXT);
        CREATE TABLE user (id TEXT PRIMARY KEY, user_name TEXT, name TEXT, email TEXT, is_admin INTEGER, password TEXT);
        CREATE TABLE library_user (user_id TEXT, library_id INTEGER);
        CREATE TABLE media_file (id TEXT PRIMARY KEY, library_id INTEGER, path TEXT, album_id TEXT, artist_id TEXT, title TEXT, artist TEXT, album TEXT, duration REAL);
        CREATE TABLE album (id TEXT PRIMARY KEY, name TEXT, album_artist TEXT);
        CREATE TABLE artist (id TEXT PRIMARY KEY, name TEXT);
        CREATE TABLE annotation (user_id TEXT, item_type TEXT, item_id TEXT, starred INTEGER, starred_at TEXT, rating INTEGER, play_count INTEGER, play_date TEXT);
        CREATE TABLE playlist (id TEXT PRIMARY KEY, owner_id TEXT, name TEXT, comment TEXT, public INTEGER, rules TEXT);
        CREATE TABLE playlist_tracks (id INTEGER PRIMARY KEY, playlist_id TEXT, media_file_id TEXT);
        CREATE TABLE playqueue (user_id TEXT PRIMARY KEY, current TEXT, position INTEGER, changed_by TEXT, items TEXT);
        CREATE TABLE bookmark (user_id TEXT, item_id TEXT, position INTEGER, comment TEXT);
        CREATE TABLE share (id TEXT PRIMARY KEY, user_id TEXT, description TEXT, resource_ids TEXT, expires_at TEXT, visit_count INTEGER, downloadable INTEGER);
        CREATE TABLE radio (id TEXT PRIMARY KEY, name TEXT, stream_url TEXT, home_page_url TEXT);
        CREATE TABLE player (id TEXT PRIMARY KEY, user_id TEXT, client TEXT, max_bit_rate INTEGER);
        CREATE TABLE user_props (user_id TEXT, key TEXT, value TEXT);
        ",
    )
    .expect("create navidrome tables");

    conn.execute(
        "INSERT INTO goose_db_version (version_id, is_applied) VALUES (20250601000000, 1)",
        [],
    )
    .expect("insert goose version");

    for &(id, name, lib_path) in spec.libraries {
        conn.execute(
            "INSERT INTO library (id, name, path, pid_album, pid_track) VALUES (?1, ?2, ?3, 'default', 'default')",
            params![id, name, lib_path],
        )
        .expect("insert library");
    }

    let admin_pw = encode_navidrome_password(spec.admin_password, spec.password_key, &[7u8; 12]);
    let listener_pw = encode_navidrome_password("ListenerPass123!", spec.password_key, &[9u8; 12]);

    conn.execute(
        "INSERT INTO user (id, user_name, name, email, is_admin, password) VALUES ('u-1', 'brandon', 'Brandon', 'brandon@octo.local', 1, ?1)",
        params![admin_pw],
    )
    .expect("insert admin user");
    conn.execute(
        "INSERT INTO user (id, user_name, name, email, is_admin, password) VALUES ('u-2', 'alex', 'Alex', 'alex@octo.local', 0, ?1)",
        params![listener_pw],
    )
    .expect("insert listener user");

    for &(id, _, _) in spec.libraries {
        conn.execute(
            "INSERT INTO library_user (user_id, library_id) VALUES ('u-1', ?1)",
            params![id],
        )
        .expect("grant admin library");
        conn.execute(
            "INSERT INTO library_user (user_id, library_id) VALUES ('u-2', ?1)",
            params![id],
        )
        .expect("grant listener library");
    }

    let mut inserted_artists = HashMap::new();
    let mut inserted_albums = HashMap::new();
    for tr in spec.tracks {
        if inserted_artists.insert(tr.nd_artist_id.clone(), ()).is_none() {
            conn.execute(
                "INSERT INTO artist (id, name) VALUES (?1, ?2)",
                params![tr.nd_artist_id, tr.artist],
            )
            .expect("insert artist");
            conn.execute(
                "INSERT INTO annotation (user_id, item_type, item_id, starred, starred_at, rating, play_count, play_date)
                 VALUES ('u-1', 'artist', ?1, 1, '2026-12-01T10:00:00Z', 5, ?2, '2026-12-05T18:00:00Z')",
                params![tr.nd_artist_id, tr.play_count + 10],
            )
            .expect("insert artist annotation");
        }
        if inserted_albums.insert(tr.nd_album_id.clone(), ()).is_none() {
            conn.execute(
                "INSERT INTO album (id, name, album_artist) VALUES (?1, ?2, ?3)",
                params![tr.nd_album_id, tr.album, tr.nd_album_artist],
            )
            .expect("insert album");
            conn.execute(
                "INSERT INTO annotation (user_id, item_type, item_id, starred, starred_at, rating, play_count, play_date)
                 VALUES ('u-1', 'album', ?1, 1, '2026-12-01T10:00:00Z', 4, ?2, '2026-12-05T18:00:00Z')",
                params![tr.nd_album_id, tr.play_count + 3],
            )
            .expect("insert album annotation");
        }
        conn.execute(
            "INSERT INTO media_file (id, library_id, path, album_id, artist_id, title, artist, album, duration)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                tr.nd_song_id,
                tr.library_id,
                tr.source_rel_path,
                tr.nd_album_id,
                tr.nd_artist_id,
                tr.title,
                tr.artist,
                tr.album,
                f64::from(tr.duration_secs()),
            ],
        )
        .expect("insert media_file");
        conn.execute(
            "INSERT INTO annotation (user_id, item_type, item_id, starred, starred_at, rating, play_count, play_date)
             VALUES ('u-1', 'media_file', ?1, ?2, '2026-12-01T10:00:00Z', ?3, ?4, '2026-12-05T18:00:00Z')",
            params![
                tr.nd_song_id,
                i64::from(tr.starred),
                tr.rating,
                tr.play_count,
            ],
        )
        .expect("insert song annotation");
    }

    conn.execute(
        "INSERT INTO playlist (id, owner_id, name, comment, public, rules) VALUES (?1, 'u-1', ?2, 'Migrated', 1, NULL)",
        params![spec.playlist_id, spec.playlist_name],
    )
    .expect("insert manual playlist");
    for (idx, tr) in spec.tracks.iter().enumerate() {
        conn.execute(
            "INSERT INTO playlist_tracks (id, playlist_id, media_file_id) VALUES (?1, ?2, ?3)",
            params![(idx + 1) as i64, spec.playlist_id, tr.nd_song_id],
        )
        .expect("insert playlist_tracks");
    }

    if spec.include_extras {
        conn.execute(
            r#"INSERT INTO playlist (id, owner_id, name, comment, public, rules) VALUES ('pl-smart-loved', 'u-1', 'Loved Songs', 'Auto', 0, '{"all":[{"is":{"loved":true}}],"sort":"rating","order":"desc","limit":100}')"#,
            [],
        )
        .expect("insert smart playlist");

        if !spec.tracks.is_empty() {
            let queue_items: String = spec
                .tracks
                .iter()
                .map(|t| t.nd_song_id.as_str())
                .collect::<Vec<_>>()
                .join(",");
            let current_id = &spec.tracks[spec.tracks.len() - 1].nd_song_id;
            conn.execute(
                "INSERT INTO playqueue (user_id, current, position, changed_by, items) VALUES ('u-1', ?1, 42000, 'Symfonium', ?2)",
                params![current_id, queue_items],
            )
            .expect("insert playqueue");

            let bm_song = &spec.tracks[spec.tracks.len().min(2) - 1].nd_song_id;
            conn.execute(
                "INSERT INTO bookmark (user_id, item_id, position, comment) VALUES ('u-1', ?1, 15000, 'Resume here')",
                params![bm_song],
            )
            .expect("insert bookmark");

            let share_items: String = spec
                .tracks
                .iter()
                .take(2)
                .map(|t| t.nd_song_id.as_str())
                .collect::<Vec<_>>()
                .join(",");
            conn.execute(
                "INSERT INTO share (id, user_id, description, resource_ids, expires_at, visit_count, downloadable)
                 VALUES (?1, 'u-1', 'Shared set', ?2, NULL, 3, 1)",
                params![spec.share_id, share_items],
            )
            .expect("insert share");
        }

        conn.execute(
            "INSERT INTO radio (id, name, stream_url, home_page_url) VALUES ('rad-1', 'Groove Salad', 'https://ice.somafm.com/groovesalad', 'https://somafm.com')",
            [],
        )
        .expect("insert radio");
        conn.execute(
            "INSERT INTO player (id, user_id, client, max_bit_rate) VALUES ('p-1', 'u-2', 'Symfonium', 192)",
            [],
        )
        .expect("insert player");
        conn.execute(
            "INSERT INTO user_props (user_id, key, value) VALUES ('u-1', 'listenbrainz_token', 'lb-tok-dst')",
            [],
        )
        .expect("insert user_props");
    }
}

struct PlexTrackEntry {
    title: String,
    artist: String,
    album: String,
    file_path: String,
    duration_ms: i64,
    rating_10: f64,
    view_count: i64,
}

fn build_plex_db(path: &Path, section_roots: &[&str], playlist_name: &str, tracks: &[PlexTrackEntry]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create plex parent dir");
    }
    let conn = Connection::open(path).expect("create plex db");
    conn.execute_batch(
        "
        CREATE TABLE library_sections (id INTEGER PRIMARY KEY, section_type INTEGER);
        CREATE TABLE section_locations (library_section_id INTEGER, root_path TEXT);
        CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT);
        CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, parent_id INTEGER, metadata_type INTEGER, guid TEXT, title TEXT, duration INTEGER);
        CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
        CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id INTEGER, file TEXT);
        CREATE TABLE metadata_item_settings (account_id INTEGER, guid TEXT, rating REAL, view_count INTEGER, last_viewed_at TEXT);
        CREATE TABLE play_queue_generators (playlist_id INTEGER, metadata_item_id INTEGER, \"order\" REAL);
        INSERT INTO library_sections VALUES (1, 8);
        INSERT INTO accounts VALUES (1, 'brandon');
        ",
    )
    .expect("create plex tables");

    for root in section_roots {
        conn.execute("INSERT INTO section_locations VALUES (1, ?1)", params![root])
            .expect("insert section_location");
    }

    let playlist_id: i64 = 9000;
    conn.execute(
        "INSERT INTO metadata_items VALUES (?1, NULL, 15, 'plex://pl/1', ?2, NULL)",
        params![playlist_id, playlist_name],
    )
    .expect("insert plex playlist");

    for (idx, tr) in tracks.iter().enumerate() {
        let base = (idx as i64 + 1) * 100;
        let artist_id = base + 1;
        let album_id = base + 2;
        let track_id = base + 3;
        let media_id = base + 4;
        let part_id = base + 5;
        let guid = format!("plex://track/{track_id}");

        conn.execute(
            "INSERT INTO metadata_items VALUES (?1, NULL, 8, ?2, ?3, NULL)",
            params![artist_id, format!("plex://artist/{artist_id}"), tr.artist],
        )
        .expect("insert plex artist");
        conn.execute(
            "INSERT INTO metadata_items VALUES (?1, ?2, 9, ?3, ?4, NULL)",
            params![album_id, artist_id, format!("plex://album/{album_id}"), tr.album],
        )
        .expect("insert plex album");
        conn.execute(
            "INSERT INTO metadata_items VALUES (?1, ?2, 10, ?3, ?4, ?5)",
            params![track_id, album_id, guid, tr.title, tr.duration_ms],
        )
        .expect("insert plex track");
        conn.execute(
            "INSERT INTO media_items VALUES (?1, ?2)",
            params![media_id, track_id],
        )
        .expect("insert plex media_item");
        conn.execute(
            "INSERT INTO media_parts VALUES (?1, ?2, ?3)",
            params![part_id, media_id, tr.file_path],
        )
        .expect("insert plex media_part");
        conn.execute(
            "INSERT INTO metadata_item_settings VALUES (1, ?1, ?2, ?3, '2026-12-03T12:00:00Z')",
            params![guid, tr.rating_10, tr.view_count],
        )
        .expect("insert plex settings");
        conn.execute(
            "INSERT INTO play_queue_generators VALUES (?1, ?2, ?3)",
            params![playlist_id, track_id, (idx + 1) as f64],
        )
        .expect("insert plex playlist item");
    }
}

fn build_jellyfin_or_emby_db(path: &Path, modern_base_items: bool, tracks: &[(&TrackSpec, String)]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create jellyfin/emby parent dir");
    }
    let table = if modern_base_items {
        "BaseItems"
    } else {
        "TypedBaseItems"
    };
    let conn = Connection::open(path).expect("create jellyfin/emby db");
    let ddl = format!(
        "CREATE TABLE {table} (Type TEXT, Name TEXT, Album TEXT, Artists TEXT, Path TEXT, RunTimeTicks INTEGER);"
    );
    conn.execute_batch(&ddl).expect("create jellyfin/emby table");
    let insert = format!(
        "INSERT INTO {table} (Type, Name, Album, Artists, Path, RunTimeTicks)
         VALUES ('MediaBrowser.Controller.Entities.Audio.Audio', ?1, ?2, ?3, ?4, ?5)"
    );
    for (tr, remapped_path) in tracks {
        conn.execute(
            &insert,
            params![
                tr.title,
                tr.album,
                tr.artist,
                remapped_path,
                i64::from(tr.duration_secs()) * 10_000_000,
            ],
        )
        .expect("insert jellyfin/emby audio row");
    }
}

fn percent_encode_uri_path(rel: &str) -> String {
    let mut out = String::with_capacity(rel.len() + 16);
    for b in rel.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn encode_payload(name: &str, content: &[u8]) -> SourceFilePayload {
    SourceFilePayload {
        name: name.to_string(),
        content_base64: base64::engine::general_purpose::STANDARD.encode(content),
    }
}

struct LibraryCanonicalMaps {
    song_by_norm_path: HashMap<String, String>,
    song_by_stem: HashMap<String, String>,
    album_by_norm_name: HashMap<String, String>,
    artist_by_norm_name: HashMap<String, String>,
}

async fn load_canonical_maps(store: &Store) -> LibraryCanonicalMaps {
    store
        .read(|conn| {
            let mut song_by_norm_path = HashMap::new();
            let mut song_by_stem = HashMap::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT id, COALESCE(rel_path, last_rel_path) FROM song WHERE rel_path IS NOT NULL",
                )?;
                let rows = stmt.query_map([], |r| {
                    let id: String = r.get(0)?;
                    let rel = match r.get_ref(1)? {
                        rusqlite::types::ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                        rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                        _ => String::new(),
                    };
                    Ok((id, rel))
                })?;
                for row in rows {
                    let (id, rel) = row?;
                    let norm = normalize_file_path(&rel);
                    let stem = path_without_extension(&norm).to_string();
                    song_by_norm_path.insert(norm, id.clone());
                    song_by_stem.insert(stem, id);
                }
            }
            let mut album_by_norm_name = HashMap::new();
            {
                let mut stmt = conn.prepare("SELECT id, name FROM album")?;
                let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                for row in rows {
                    let (id, name) = row?;
                    album_by_norm_name.insert(name.trim().to_lowercase(), id);
                }
            }
            let mut artist_by_norm_name = HashMap::new();
            {
                let mut stmt = conn.prepare("SELECT id, name FROM artist")?;
                let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                for row in rows {
                    let (id, name) = row?;
                    artist_by_norm_name.insert(name.trim().to_lowercase(), id);
                }
            }
            Ok(LibraryCanonicalMaps {
                song_by_norm_path,
                song_by_stem,
                album_by_norm_name,
                artist_by_norm_name,
            })
        })
        .await
        .expect("read canonical library maps")
}

impl LibraryCanonicalMaps {
    fn song_id_for(&self, rel_path: &str) -> String {
        let norm = normalize_file_path(rel_path);
        if let Some(id) = self.song_by_norm_path.get(&norm) {
            return id.clone();
        }
        let stem = path_without_extension(&norm);
        self.song_by_stem
            .get(stem)
            .cloned()
            .unwrap_or_else(|| panic!("canonical song id missing for '{rel_path}'"))
    }

    fn album_id_for(&self, album: &str) -> String {
        self.album_by_norm_name
            .get(&album.trim().to_lowercase())
            .cloned()
            .unwrap_or_else(|| panic!("canonical album id missing for '{album}'"))
    }

    fn artist_id_for(&self, artist: &str) -> String {
        self.artist_by_norm_name
            .get(&artist.trim().to_lowercase())
            .cloned()
            .unwrap_or_else(|| panic!("canonical artist id missing for '{artist}'"))
    }
}

async fn assert_aliases_in_library(store: &Store, tracks: &[TrackSpec], context: &str) {
    let song_ids: Vec<String> = tracks.iter().map(|t| t.nd_song_id.clone()).collect();
    let mut album_ids: Vec<String> = tracks.iter().map(|t| t.nd_album_id.clone()).collect();
    album_ids.sort();
    album_ids.dedup();
    let mut artist_ids: Vec<String> = tracks.iter().map(|t| t.nd_artist_id.clone()).collect();
    artist_ids.sort();
    artist_ids.dedup();

    let (missing_songs, missing_albums, missing_artists) = store
        .read(move |conn| {
            let mut ms = Vec::new();
            for id in song_ids {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM song_alias WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                if count != 1 {
                    ms.push(id);
                }
            }
            let mut ma = Vec::new();
            for id in album_ids {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM album_alias WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                if count != 1 {
                    ma.push(id);
                }
            }
            let mut mr = Vec::new();
            for id in artist_ids {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM artist_alias WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                if count != 1 {
                    mr.push(id);
                }
            }
            Ok((ms, ma, mr))
        })
        .await
        .expect("verify alias tables");

    assert!(
        missing_songs.is_empty() && missing_albums.is_empty() && missing_artists.is_empty(),
        "{context}: missing aliases songs={missing_songs:?} albums={missing_albums:?} artists={missing_artists:?}"
    );
}

#[derive(Clone, Copy, Debug)]
enum RemapStyle {
    DockerDataMedia,
    WindowsDrive,
    WindowsUnc,
    MacOsAppleMusicDeep,
    WindowsItunesDeep,
    UnraidDeep,
}

impl RemapStyle {
    const ALL: [RemapStyle; 6] = [
        RemapStyle::DockerDataMedia,
        RemapStyle::WindowsDrive,
        RemapStyle::WindowsUnc,
        RemapStyle::MacOsAppleMusicDeep,
        RemapStyle::WindowsItunesDeep,
        RemapStyle::UnraidDeep,
    ];

    fn expected_prefix(self) -> &'static str {
        match self {
            RemapStyle::DockerDataMedia => "/data/media/music",
            RemapStyle::WindowsDrive => "D:/Music",
            RemapStyle::WindowsUnc => "NAS/Audio",
            RemapStyle::MacOsAppleMusicDeep => "/Users/alex/Music/Music/Media.localized/Music",
            RemapStyle::WindowsItunesDeep => "C:/Users/alex/Music/iTunes/iTunes Media/Music",
            RemapStyle::UnraidDeep => "/mnt/user/data/media/music",
        }
    }

    fn format_path(self, rel_path: &str) -> String {
        match self {
            RemapStyle::DockerDataMedia => format!("/data/media/music/{rel_path}"),
            RemapStyle::WindowsDrive => format!(r"D:\Music\{}", rel_path.replace('/', r"\")),
            RemapStyle::WindowsUnc => format!(r"\\NAS\Audio\{}", rel_path.replace('/', r"\")),
            RemapStyle::MacOsAppleMusicDeep => {
                format!(
                    "file://localhost/Users/alex/Music/Music/Media.localized/Music/{}",
                    percent_encode_uri_path(rel_path)
                )
            }
            RemapStyle::WindowsItunesDeep => {
                format!(
                    "file://localhost/C:/Users/alex/Music/iTunes/iTunes%20Media/Music/{}",
                    percent_encode_uri_path(rel_path)
                )
            }
            RemapStyle::UnraidDeep => format!("/mnt/user/data/media/music/{rel_path}"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Topology {
    SharedBindMount,
    RemappedContainerPaths,
    MultiLibraryPartialMount,
    CloudFuseReadOnlyAndMountDrop,
    TrappedInContainerUnmounted,
    BareMetalCrossOsAndStreamingMerge,
}

impl Topology {
    const ALL: [Topology; 6] = [
        Topology::SharedBindMount,
        Topology::RemappedContainerPaths,
        Topology::MultiLibraryPartialMount,
        Topology::CloudFuseReadOnlyAndMountDrop,
        Topology::TrappedInContainerUnmounted,
        Topology::BareMetalCrossOsAndStreamingMerge,
    ];
}

async fn run_topology_shared_bind_mount(seed: usize, rng: &mut SplitMix64) {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    let nd_dir = dir.path().join("navidrome");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&music_dir).expect("create music_dir");
    fs::create_dir_all(&nd_dir).expect("create nd_dir");
    fs::create_dir_all(&config_dir).expect("create config_dir");

    let count = 2 + rng.usize_below(3);
    let tracks = make_seeded_tracks(seed, rng, count, 1, 0);
    for tr in &tracks {
        write_track_to_disk(&music_dir, tr);
    }

    let use_custom_key = rng.coin();
    let pw_key = if use_custom_key {
        "custom-dst-key-2026"
    } else {
        DEFAULT_NAVIDROME_KEY
    };
    let admin_pw = "AdminPass123!";
    let nd_db = nd_dir.join("navidrome.db");
    build_navidrome_db(
        &nd_db,
        &NavidromeDbSpec {
            libraries: &[(1, "Music", "/music")],
            tracks: &tracks,
            password_key: pw_key,
            admin_password: admin_pw,
            playlist_id: "pl-shared-1",
            playlist_name: "Shared Bind Mix",
            share_id: "sh-shared-1",
            include_extras: true,
        },
    );

    let music_snap = TreeSnapshot::capture(&music_dir);
    let nd_snap = TreeSnapshot::capture(&nd_dir);

    let opts = MigrationOptions {
        db_path: nd_db.to_string_lossy().into_owned(),
        password_key: use_custom_key.then(|| pw_key.to_string()),
        admin_username: Some("brandon".to_string()),
        admin_password: Some(admin_pw.to_string()),
        switch_to_octo_mode: true,
        ..Default::default()
    };

    let preview =
        inspect_navidrome_db_with_music_folder(&opts, Some(&music_dir)).expect("preflight inspect navidrome");
    let pf = preview.music_files.expect("music_files preflight");
    assert_eq!(pf.status, MusicFilesStatus::Verified, "seed {seed}");
    assert_eq!(pf.found_count, tracks.len(), "seed {seed}");
    assert!(!pf.do_not_delete_source_warning, "seed {seed}");
    assert!(preview.password_key_verified, "seed {seed}");
    music_snap.assert_unchanged(&music_dir, "shared_bind preflight");
    nd_snap.assert_unchanged(&nd_dir, "shared_bind preflight");
    assert_no_sqlite_sidecars(&nd_dir, "shared_bind preflight");

    let state = build_test_state(&config_dir, &music_dir);
    let own_library_already_on = rng.coin();
    let runner = if own_library_already_on {
        Some(start_own_library_and_wait(&state, tracks.len() as u64).await)
    } else {
        assert!(state.own_library.live_store().is_none(), "seed {seed}");
        None
    };

    let report1 = run_navidrome_migration(&state, &opts)
        .await
        .expect("run navidrome migration 1");
    assert_eq!(report1.users_created, 2, "seed {seed}");
    assert_eq!(report1.playlists_imported, 2, "seed {seed}");
    assert_eq!(report1.smart_playlists_imported, 1, "seed {seed}");
    assert_eq!(report1.play_queues_imported, 1, "seed {seed}");
    assert_eq!(report1.bookmarks_imported, 1, "seed {seed}");
    assert_eq!(report1.shares_imported, 1, "seed {seed}");
    assert_eq!(report1.internet_radios_imported, 1, "seed {seed}");
    assert_eq!(report1.player_caps_imported, 1, "seed {seed}");
    assert_eq!(report1.listen_brainz_tokens_imported, 1, "seed {seed}");
    music_snap.assert_unchanged(&music_dir, "shared_bind migrate 1");
    nd_snap.assert_unchanged(&nd_dir, "shared_bind migrate 1");
    assert_no_sqlite_sidecars(&nd_dir, "shared_bind migrate 1");

    let runner = if own_library_already_on {
        assert_eq!(report1.aliases_recorded, tracks.len() * 3, "seed {seed}");
        assert!(
            state
                .user_data
                .list_unbound_source_aliases()
                .await
                .unwrap()
                .is_empty(),
            "seed {seed}"
        );
        runner
    } else {
        assert_eq!(report1.aliases_recorded, 0, "seed {seed}");
        assert_eq!(report1.pending_aliases_queued, tracks.len() * 3, "seed {seed}");
        let started = start_own_library_and_wait(&state, tracks.len() as u64).await;
        let outcome = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
            .await
            .expect("reconcile pending aliases");
        assert_eq!(outcome.songs_bound, tracks.len(), "seed {seed}");
        assert_eq!(outcome.albums_bound, tracks.len(), "seed {seed}");
        assert_eq!(outcome.artists_bound, tracks.len(), "seed {seed}");
        assert_eq!(outcome.aliases_written, tracks.len() * 3, "seed {seed}");
        Some(started)
    };

    let lib_store = state.own_library.live_store().expect("live library store");
    let canonical = load_canonical_maps(&lib_store).await;
    assert_aliases_in_library(&lib_store, &tracks, "shared_bind").await;

    let song_anns = state
        .user_data
        .annotations_map("brandon", ItemType::Song)
        .await
        .unwrap();
    let album_anns = state
        .user_data
        .annotations_map("brandon", ItemType::Album)
        .await
        .unwrap();
    let artist_anns = state
        .user_data
        .annotations_map("brandon", ItemType::Artist)
        .await
        .unwrap();
    let mut expected_song_ids = Vec::with_capacity(tracks.len());
    for tr in &tracks {
        let octo_song = canonical.song_id_for(&tr.rel_path);
        let octo_album = canonical.album_id_for(&tr.album);
        let octo_artist = canonical.artist_id_for(&tr.artist);
        assert_ne!(octo_song, tr.nd_song_id, "seed {seed}");
        assert!(!song_anns.contains_key(&tr.nd_song_id), "seed {seed}");
        let s_ann = song_anns.get(&octo_song).expect("canonical song annotation");
        assert!(s_ann.starred, "seed {seed}");
        assert_eq!(s_ann.rating, tr.rating, "seed {seed}");
        assert_eq!(s_ann.play_count, tr.play_count, "seed {seed}");
        let al_ann = album_anns.get(&octo_album).expect("canonical album annotation");
        assert_eq!(al_ann.play_count, tr.play_count + 3, "seed {seed}");
        let ar_ann = artist_anns
            .get(&octo_artist)
            .expect("canonical artist annotation");
        assert_eq!(ar_ann.play_count, tr.play_count + 10, "seed {seed}");
        expected_song_ids.push(octo_song);
    }

    let pl = state
        .user_data
        .get_playlist("pl-shared-1")
        .await
        .unwrap()
        .expect("migrated playlist");
    assert_eq!(pl.song_ids, expected_song_ids, "seed {seed}");

    let pq = state
        .user_data
        .get_play_queue("brandon")
        .await
        .unwrap()
        .expect("migrated play queue");
    assert_eq!(pq.song_ids, expected_song_ids, "seed {seed}");
    assert_eq!(
        pq.current_id.as_deref(),
        expected_song_ids.last().map(String::as_str),
        "seed {seed}"
    );

    let bms = state.user_data.list_bookmarks("brandon").await.unwrap();
    assert_eq!(bms.len(), 1, "seed {seed}");
    assert_eq!(
        bms[0].song_id,
        expected_song_ids[expected_song_ids.len().min(2) - 1]
    );

    let share = state
        .user_data
        .get_share("sh-shared-1")
        .await
        .unwrap()
        .expect("migrated share");
    assert_eq!(share.entry_ids.as_slice(), &expected_song_ids[..2], "seed {seed}");

    let auth = state
        .accounts
        .verify_password("brandon", admin_pw, IpAddr::V4(Ipv4Addr::LOCALHOST))
        .await;
    assert!(
        matches!(auth, AccountAuthOutcome::Accepted(u) if u.is_admin),
        "seed {seed}"
    );

    let report2 = run_navidrome_migration(&state, &opts)
        .await
        .expect("idempotent migration 2");
    assert_eq!(report2.users_created, 0, "seed {seed}");
    assert_eq!(report2.playlists_imported, 0, "seed {seed}");
    assert_eq!(report2.shares_imported, 0, "seed {seed}");
    assert_eq!(report2.internet_radios_imported, 0, "seed {seed}");
    let pl_after = state
        .user_data
        .get_playlist("pl-shared-1")
        .await
        .unwrap()
        .expect("playlist after rerun");
    assert_eq!(pl_after.song_ids, expected_song_ids, "seed {seed}");
    let first_ann = state
        .user_data
        .get_annotation("brandon", ItemType::Song, &expected_song_ids[0])
        .await
        .unwrap()
        .expect("first song annotation after rerun");
    assert_eq!(first_ann.play_count, tracks[0].play_count, "seed {seed}");

    let repeat_reconcile =
        reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
            .await
            .expect("repeat reconcile");
    assert_eq!(repeat_reconcile.songs_bound, 0, "seed {seed}");
    assert_eq!(repeat_reconcile.aliases_written, 0, "seed {seed}");

    music_snap.assert_unchanged(&music_dir, "shared_bind final");
    nd_snap.assert_unchanged(&nd_dir, "shared_bind final");
    assert_no_sqlite_sidecars(&nd_dir, "shared_bind final");

    shutdown_test_state(&state, runner).await;
}

async fn run_topology_remapped_container_paths(seed: usize, rng: &mut SplitMix64) {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    let plex_dir = dir.path().join("plex");
    let jf_dir = dir.path().join("jellyfin");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&music_dir).expect("create music_dir");
    fs::create_dir_all(&plex_dir).expect("create plex_dir");
    fs::create_dir_all(&jf_dir).expect("create jf_dir");
    fs::create_dir_all(&config_dir).expect("create config_dir");

    let style = RemapStyle::ALL[(seed / Topology::ALL.len()) % RemapStyle::ALL.len()];
    let expected_prefix = style.expected_prefix();
    let count = 2 + rng.usize_below(2);
    let tracks = make_seeded_tracks(seed, rng, count, 1, 2);
    for tr in &tracks {
        write_track_to_disk(&music_dir, tr);
    }

    let remapped_samples: Vec<PreflightSampleTrack> = tracks
        .iter()
        .map(|tr| PreflightSampleTrack {
            library_id: 1,
            path: style.format_path(&tr.rel_path),
        })
        .collect();

    let plex_entries: Vec<PlexTrackEntry> = tracks
        .iter()
        .map(|tr| PlexTrackEntry {
            title: tr.title.clone(),
            artist: tr.artist.clone(),
            album: tr.album.clone(),
            file_path: style.format_path(&tr.rel_path),
            duration_ms: i64::from(tr.duration_secs()) * 1000,
            rating_10: 10.0,
            view_count: tr.play_count,
        })
        .collect();
    let plex_db = plex_dir.join("com.plexapp.plugins.library.db");
    build_plex_db(&plex_db, &[expected_prefix], "Plex Remapped Mix", &plex_entries);

    let use_emby = rng.coin();
    let jf_kind = if use_emby {
        SourceKind::Emby
    } else {
        SourceKind::Jellyfin
    };
    let jf_db = jf_dir.join(if use_emby { "library.db" } else { "jellyfin.db" });
    let jf_rows: Vec<(&TrackSpec, String)> = tracks
        .iter()
        .map(|tr| (tr, style.format_path(&tr.rel_path)))
        .collect();
    build_jellyfin_or_emby_db(&jf_db, !use_emby, &jf_rows);

    let music_snap = TreeSnapshot::capture(&music_dir);
    let plex_snap = TreeSnapshot::capture(&plex_dir);
    let jf_snap = TreeSnapshot::capture(&jf_dir);

    for kind in [SourceKind::Plex, SourceKind::OpenSubsonic] {
        let pf = probe_music_files_preflight(&PreflightInput {
            source_kind: kind,
            octo_music_folder: Some(&music_dir),
            libraries: &[],
            sample_tracks: &remapped_samples,
            path_prefix_from: None,
            path_prefix_to: None,
        });
        assert_eq!(
            pf.status,
            MusicFilesStatus::RemapSuggested,
            "seed {seed} {kind:?}"
        );
        assert_eq!(
            pf.suggested_prefix_from.as_deref(),
            Some(expected_prefix),
            "seed {seed} {kind:?}"
        );
        assert_eq!(
            pf.suggested_prefix_to.as_deref(),
            Some(""),
            "seed {seed} {kind:?}"
        );
        assert!(!pf.do_not_delete_source_warning, "seed {seed} {kind:?}");

        let verified = probe_music_files_preflight(&PreflightInput {
            source_kind: kind,
            octo_music_folder: Some(&music_dir),
            libraries: &[],
            sample_tracks: &remapped_samples,
            path_prefix_from: pf.suggested_prefix_from.as_deref(),
            path_prefix_to: pf.suggested_prefix_to.as_deref(),
        });
        assert_eq!(
            verified.status,
            MusicFilesStatus::Verified,
            "seed {seed} {kind:?}"
        );
        assert_eq!(verified.found_via_remap_count, 0, "seed {seed} {kind:?}");
    }

    let probe_jf = probe_connection(&ConnectionProbeRequest {
        source_kind: jf_kind,
        db_path: Some(jf_db.to_string_lossy().into_owned()),
        server_url: None,
        api_token: None,
        username: None,
        password: None,
    })
    .await;
    assert!(
        probe_jf.ok,
        "seed {seed} jellyfin/emby probe: {}",
        probe_jf.summary
    );

    let state = build_test_state(&config_dir, &music_dir);
    assert!(state.own_library.live_store().is_none(), "seed {seed}");

    let jf_preview_unmapped = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(jf_kind),
            target_username: Some("brandon".to_string()),
            db_path: Some(jf_db.to_string_lossy().into_owned()),
            ..Default::default()
        },
    )
    .await
    .expect("inspect jellyfin/emby unmapped");
    let jf_pf = jf_preview_unmapped
        .music_files
        .as_ref()
        .expect("jellyfin/emby preflight");
    assert_eq!(jf_pf.status, MusicFilesStatus::RemapSuggested, "seed {seed}");
    assert_eq!(
        jf_pf.suggested_prefix_from.as_deref(),
        Some(expected_prefix),
        "seed {seed}"
    );
    let suggested_from = jf_pf.suggested_prefix_from.clone();
    let suggested_to = jf_pf.suggested_prefix_to.clone();

    let plex_preview = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::Plex),
            target_username: Some("brandon".to_string()),
            db_path: Some(plex_db.to_string_lossy().into_owned()),
            path_prefix_from: suggested_from.clone(),
            path_prefix_to: suggested_to.clone(),
            treat_high_ratings_as_loved: true,
            ..Default::default()
        },
    )
    .await
    .expect("inspect plex before scan");
    assert_eq!(plex_preview.library_song_count, 0, "seed {seed}");
    assert_eq!(
        plex_preview.music_files.as_ref().expect("plex pf").status,
        MusicFilesStatus::Verified,
        "seed {seed}"
    );

    let plex_report = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: plex_preview.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run plex migration pre-scan");
    assert_eq!(plex_report.streaming_hybrid_tracks, tracks.len(), "seed {seed}");
    assert_eq!(plex_report.playlists_imported, 1, "seed {seed}");
    assert_eq!(plex_report.pending_favorites_saved, tracks.len(), "seed {seed}");

    let unbound_before = state.user_data.list_unbound_external_tracks().await.unwrap();
    assert_eq!(unbound_before.len(), tracks.len(), "seed {seed}");
    for ext in &unbound_before {
        assert_eq!(ext.source_kind, "plex", "seed {seed}");
        assert!(ext.source_path.is_some(), "seed {seed}");
        assert!(ext.source_roots_json.is_some(), "seed {seed}");
        assert_eq!(
            ext.path_prefix_from.as_deref(),
            Some(expected_prefix),
            "seed {seed}"
        );
        assert_eq!(ext.path_prefix_to.as_deref(), Some(""), "seed {seed}");
    }

    let runner = start_own_library_and_wait(&state, tracks.len() as u64).await;
    let upgraded = reconcile_unbound_tracks_with(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("reconcile plex tracks");
    assert_eq!(upgraded, tracks.len(), "seed {seed}");
    assert!(
        state
            .user_data
            .list_unbound_external_tracks()
            .await
            .unwrap()
            .is_empty(),
        "seed {seed}"
    );

    let lib_store = state.own_library.live_store().expect("live library store");
    let canonical = load_canonical_maps(&lib_store).await;
    let expected_ids: Vec<String> = tracks
        .iter()
        .map(|tr| canonical.song_id_for(&tr.rel_path))
        .collect();

    let playlists = state
        .user_data
        .list_visible_playlists("brandon", Some("brandon"))
        .await
        .unwrap();
    assert_eq!(playlists.len(), 1, "seed {seed}");
    assert_eq!(playlists[0].song_ids, expected_ids, "seed {seed}");

    for (tr, song_id) in tracks.iter().zip(&expected_ids) {
        let ann = state
            .user_data
            .get_annotation("brandon", ItemType::Song, song_id)
            .await
            .unwrap()
            .expect("promoted plex annotation");
        assert!(ann.starred, "seed {seed}");
        assert_eq!(ann.rating, 5, "seed {seed}");
        assert_eq!(ann.play_count, tr.play_count, "seed {seed}");
    }

    let jf_preview_mapped = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(jf_kind),
            target_username: Some("brandon".to_string()),
            db_path: Some(jf_db.to_string_lossy().into_owned()),
            path_prefix_from: suggested_from,
            path_prefix_to: suggested_to,
            ..Default::default()
        },
    )
    .await
    .expect("inspect jellyfin/emby after scan");
    assert_eq!(
        jf_preview_mapped
            .music_files
            .as_ref()
            .expect("jf mapped pf")
            .status,
        MusicFilesStatus::Verified,
        "seed {seed}"
    );
    assert_eq!(
        jf_preview_mapped.match_summary.exact_file,
        tracks.len(),
        "seed {seed}"
    );
    assert_eq!(
        jf_preview_mapped.match_summary.matched_total,
        tracks.len(),
        "seed {seed}"
    );

    let jf_run = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: jf_preview_mapped.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run jellyfin/emby migration");
    assert_eq!(jf_run.status, "completed", "seed {seed}");
    assert!(jf_run.item_errors.is_empty(), "seed {seed}");

    music_snap.assert_unchanged(&music_dir, "remapped final");
    plex_snap.assert_unchanged(&plex_dir, "remapped final");
    jf_snap.assert_unchanged(&jf_dir, "remapped final");
    assert_no_sqlite_sidecars(&plex_dir, "remapped final");
    assert_no_sqlite_sidecars(&jf_dir, "remapped final");

    shutdown_test_state(&state, Some(runner)).await;
}

async fn run_topology_multi_library_partial_mount(seed: usize, rng: &mut SplitMix64) {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    let archive_dir = dir.path().join("archive");
    let nd_dir = dir.path().join("navidrome");
    let plex_dir = dir.path().join("plex");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&music_dir).expect("create music_dir");
    fs::create_dir_all(&archive_dir).expect("create archive_dir");
    fs::create_dir_all(&nd_dir).expect("create nd_dir");
    fs::create_dir_all(&plex_dir).expect("create plex_dir");
    fs::create_dir_all(&config_dir).expect("create config_dir");

    let mut mounted_tracks = make_seeded_tracks(seed, rng, 2, 1, 0);
    for tr in &mut mounted_tracks {
        write_track_to_disk(&music_dir, tr);
        tr.source_rel_path = format!("/music/{}", tr.rel_path);
    }
    let mut unmounted_tracks = make_seeded_tracks(seed, rng, 2, 2, 6);
    for tr in &mut unmounted_tracks {
        write_track_to_disk(&archive_dir, tr);
        tr.source_rel_path = format!("/archive/{}", tr.rel_path);
    }

    let mut all_tracks = mounted_tracks.clone();
    all_tracks.extend(unmounted_tracks.iter().cloned());

    let nd_db = nd_dir.join("navidrome.db");
    build_navidrome_db(
        &nd_db,
        &NavidromeDbSpec {
            libraries: &[(1, "Main Music", "/music"), (2, "Archive Vault", "/archive")],
            tracks: &all_tracks,
            password_key: DEFAULT_NAVIDROME_KEY,
            admin_password: "AdminPass123!",
            playlist_id: "pl-partial-1",
            playlist_name: "Multi Library Mix",
            share_id: "sh-partial-1",
            include_extras: false,
        },
    );

    let plex_entries: Vec<PlexTrackEntry> = all_tracks
        .iter()
        .map(|tr| PlexTrackEntry {
            title: tr.title.clone(),
            artist: tr.artist.clone(),
            album: tr.album.clone(),
            file_path: tr.source_rel_path.clone(),
            duration_ms: i64::from(tr.duration_secs()) * 1000,
            rating_10: 10.0,
            view_count: tr.play_count + 1,
        })
        .collect();
    let plex_db = plex_dir.join("com.plexapp.plugins.library.db");
    build_plex_db(
        &plex_db,
        &["/music", "/archive"],
        "Plex Partial Mix",
        &plex_entries,
    );

    let music_snap = TreeSnapshot::capture(&music_dir);
    let archive_snap = TreeSnapshot::capture(&archive_dir);
    let nd_snap = TreeSnapshot::capture(&nd_dir);
    let plex_snap = TreeSnapshot::capture(&plex_dir);

    let nd_opts = MigrationOptions {
        db_path: nd_db.to_string_lossy().into_owned(),
        switch_to_octo_mode: true,
        ..Default::default()
    };
    let nd_preview = inspect_navidrome_db_with_music_folder(&nd_opts, Some(&music_dir))
        .expect("preflight partial navidrome");
    let nd_pf = nd_preview.music_files.expect("navidrome partial preflight");
    assert_eq!(nd_pf.status, MusicFilesStatus::Partial, "seed {seed}");
    assert!(nd_pf.do_not_delete_source_warning, "seed {seed}");
    assert_eq!(nd_pf.libraries.len(), 2, "seed {seed}");
    assert_eq!(
        nd_pf.libraries[0].status,
        MusicFilesStatus::Verified,
        "seed {seed}"
    );
    assert_eq!(
        nd_pf.libraries[1].status,
        MusicFilesStatus::NotVisible,
        "seed {seed}"
    );
    assert_eq!(nd_pf.libraries[1].source_path, "/archive", "seed {seed}");

    let state = build_test_state(&config_dir, &music_dir);
    let nd_report = run_navidrome_migration(&state, &nd_opts)
        .await
        .expect("run partial navidrome migration");
    assert_eq!(
        nd_report.pending_aliases_queued,
        all_tracks.len() * 3,
        "seed {seed}"
    );

    let plex_preview = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::Plex),
            target_username: Some("brandon".to_string()),
            db_path: Some(plex_db.to_string_lossy().into_owned()),
            treat_high_ratings_as_loved: true,
            ..Default::default()
        },
    )
    .await
    .expect("inspect partial plex");
    let plex_pf = plex_preview.music_files.as_ref().expect("plex partial pf");
    assert_eq!(plex_pf.status, MusicFilesStatus::Partial, "seed {seed}");
    assert!(plex_pf.do_not_delete_source_warning, "seed {seed}");
    assert_eq!(plex_pf.libraries.len(), 2, "seed {seed}");
    assert_eq!(
        plex_pf.libraries[0].status,
        MusicFilesStatus::Verified,
        "seed {seed}"
    );
    assert_eq!(
        plex_pf.libraries[1].status,
        MusicFilesStatus::NotVisible,
        "seed {seed}"
    );

    let _ = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: plex_preview.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run partial plex migration");

    let runner = start_own_library_and_wait(&state, mounted_tracks.len() as u64).await;
    let alias_out = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("reconcile partial navidrome aliases");
    assert_eq!(alias_out.songs_bound, mounted_tracks.len(), "seed {seed}");
    assert_eq!(alias_out.albums_bound, mounted_tracks.len(), "seed {seed}");
    assert_eq!(alias_out.artists_bound, mounted_tracks.len(), "seed {seed}");

    let remaining_aliases = state.user_data.list_unbound_source_aliases().await.unwrap();
    assert_eq!(remaining_aliases.len(), unmounted_tracks.len() * 3, "seed {seed}");

    let ext_bound = reconcile_unbound_tracks_with(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("reconcile partial plex tracks");
    assert_eq!(ext_bound, mounted_tracks.len(), "seed {seed}");
    let remaining_ext = state.user_data.list_unbound_external_tracks().await.unwrap();
    assert_eq!(remaining_ext.len(), unmounted_tracks.len(), "seed {seed}");

    let lib_store = state.own_library.live_store().expect("live library store");
    let canonical = load_canonical_maps(&lib_store).await;
    let song_anns = state
        .user_data
        .annotations_map("brandon", ItemType::Song)
        .await
        .unwrap();
    for tr in &mounted_tracks {
        let octo_id = canonical.song_id_for(&tr.rel_path);
        let ann = song_anns.get(&octo_id).expect("mounted song bound");
        assert!(ann.starred, "seed {seed}");
        assert!(ann.play_count >= tr.play_count, "seed {seed}");
    }
    for tr in &unmounted_tracks {
        let queued = song_anns
            .get(&tr.nd_song_id)
            .expect("unmounted song annotation stays queued");
        assert_eq!(queued.play_count, tr.play_count, "seed {seed}");
    }

    music_snap.assert_unchanged(&music_dir, "partial final");
    archive_snap.assert_unchanged(&archive_dir, "partial final");
    nd_snap.assert_unchanged(&nd_dir, "partial final");
    plex_snap.assert_unchanged(&plex_dir, "partial final");
    assert_no_sqlite_sidecars(&nd_dir, "partial final");
    assert_no_sqlite_sidecars(&plex_dir, "partial final");

    shutdown_test_state(&state, Some(runner)).await;
}

async fn run_topology_cloud_fuse_readonly_and_mount_drop(seed: usize, rng: &mut SplitMix64) {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    let nd_dir = dir.path().join("navidrome");
    let plex_dir = dir.path().join("plex");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&music_dir).expect("create music_dir");
    fs::create_dir_all(&nd_dir).expect("create nd_dir");
    fs::create_dir_all(&plex_dir).expect("create plex_dir");
    fs::create_dir_all(&config_dir).expect("create config_dir");

    let slot_a = seed % ARTISTS.len();
    let slot_b = (seed + 3) % ARTISTS.len();
    let tracks = vec![
        TrackSpec {
            rel_path: format!("{}/{}/01 Clean.flac", ARTISTS[slot_a], ALBUMS[slot_a]),
            source_rel_path: format!("{}/{}/01 Clean.flac", ARTISTS[slot_a], ALBUMS[slot_a]),
            title: TITLES[slot_a].to_string(),
            artist: ARTISTS[slot_a].to_string(),
            album: ALBUMS[slot_a].to_string(),
            album_artist: ARTISTS[slot_a].to_string(),
            nd_album_artist: ARTISTS[slot_a].to_string(),
            track_num: 1,
            year: 2001,
            isrc: format!("GBCLD{:07}", seed * 10 + 1),
            use_mp3: false,
            library_id: 1,
            nd_song_id: format!("nd-fuse-s0-{seed}"),
            nd_album_id: format!("nd-fuse-al0-{seed}"),
            nd_artist_id: format!("nd-fuse-ar0-{seed}"),
            starred: true,
            rating: 5,
            play_count: rng.i64_range(10, 80),
        },
        TrackSpec {
            rel_path: "Bj\u{00f6}rk/Caf\u{00e9}/01 R\u{00e9}sum\u{00e9}.flac".to_string(),
            source_rel_path: "Bjo\u{0308}rk/Cafe\u{0301}/01 Re\u{0301}sume\u{0301}.flac".to_string(),
            title: "R\u{00e9}sum\u{00e9}".to_string(),
            artist: "Bj\u{00f6}rk".to_string(),
            album: "Caf\u{00e9}".to_string(),
            album_artist: "Bj\u{00f6}rk".to_string(),
            nd_album_artist: "Bj\u{00f6}rk".to_string(),
            track_num: 1,
            year: 2004,
            isrc: format!("GBCLD{:07}", seed * 10 + 2),
            use_mp3: false,
            library_id: 1,
            nd_song_id: format!("nd-fuse-s1-{seed}"),
            nd_album_id: format!("nd-fuse-al1-{seed}"),
            nd_artist_id: format!("nd-fuse-ar1-{seed}"),
            starred: true,
            rating: 4,
            play_count: rng.i64_range(10, 80),
        },
        TrackSpec {
            rel_path: format!("{}/{}/100% Pure.flac", ARTISTS[slot_b], ALBUMS[slot_b]),
            source_rel_path: format!("{}/{}/100% Pure.flac", ARTISTS[slot_b], ALBUMS[slot_b]),
            title: "100% Pure".to_string(),
            artist: ARTISTS[slot_b].to_string(),
            album: ALBUMS[slot_b].to_string(),
            album_artist: ARTISTS[slot_b].to_string(),
            nd_album_artist: ARTISTS[slot_b].to_string(),
            track_num: 1,
            year: 2007,
            isrc: format!("GBCLD{:07}", seed * 10 + 3),
            use_mp3: false,
            library_id: 1,
            nd_song_id: format!("nd-fuse-s2-{seed}"),
            nd_album_id: format!("nd-fuse-al2-{seed}"),
            nd_artist_id: format!("nd-fuse-ar2-{seed}"),
            starred: true,
            rating: 5,
            play_count: rng.i64_range(10, 80),
        },
        TrackSpec {
            rel_path: format!("{}/{}/02 Upgraded.flac", ARTISTS[slot_b], ALBUMS[slot_b]),
            source_rel_path: format!("{}/{}/02 Upgraded.mp3", ARTISTS[slot_b], ALBUMS[slot_b]),
            title: format!("{} Upgraded", TITLES[slot_b]),
            artist: ARTISTS[slot_b].to_string(),
            album: ALBUMS[slot_b].to_string(),
            album_artist: ARTISTS[slot_b].to_string(),
            nd_album_artist: ARTISTS[slot_b].to_string(),
            track_num: 2,
            year: 2007,
            isrc: format!("GBCLD{:07}", seed * 10 + 4),
            use_mp3: false,
            library_id: 1,
            nd_song_id: format!("nd-fuse-s3-{seed}"),
            nd_album_id: format!("nd-fuse-al2-{seed}"),
            nd_artist_id: format!("nd-fuse-ar2-{seed}"),
            starred: true,
            rating: 4,
            play_count: rng.i64_range(10, 80),
        },
    ];

    for tr in &tracks {
        write_track_to_disk(&music_dir, tr);
    }

    let nd_db = nd_dir.join("navidrome.db");
    build_navidrome_db(
        &nd_db,
        &NavidromeDbSpec {
            libraries: &[(1, "Cloud FUSE", "/music")],
            tracks: &tracks,
            password_key: DEFAULT_NAVIDROME_KEY,
            admin_password: "AdminPass123!",
            playlist_id: "pl-fuse-1",
            playlist_name: "Cloud FUSE Mix",
            share_id: "sh-fuse-1",
            include_extras: true,
        },
    );

    let plex_entries: Vec<PlexTrackEntry> = tracks
        .iter()
        .map(|tr| PlexTrackEntry {
            title: tr.title.clone(),
            artist: tr.artist.clone(),
            album: tr.album.clone(),
            file_path: format!("/cloud-fuse/{}", tr.source_rel_path),
            duration_ms: i64::from(tr.duration_secs()) * 1000,
            rating_10: 10.0,
            view_count: tr.play_count + 5,
        })
        .collect();
    let plex_db = plex_dir.join("com.plexapp.plugins.library.db");
    build_plex_db(&plex_db, &["/cloud-fuse"], "Cloud Plex Mix", &plex_entries);

    let music_snap = TreeSnapshot::capture(&music_dir);
    let nd_snap = TreeSnapshot::capture(&nd_dir);
    let plex_snap = TreeSnapshot::capture(&plex_dir);

    let ro_guard = ReadOnlyGuard::lock(&music_dir);

    let nd_opts = MigrationOptions {
        db_path: nd_db.to_string_lossy().into_owned(),
        switch_to_octo_mode: true,
        ..Default::default()
    };
    let preview =
        inspect_navidrome_db_with_music_folder(&nd_opts, Some(&music_dir)).expect("preflight readonly");
    let pf = preview.music_files.expect("readonly preflight");
    assert_eq!(pf.status, MusicFilesStatus::Verified, "seed {seed}");
    assert_eq!(pf.found_count, 4, "seed {seed}");
    assert!(pf.octo_folder_read_only, "seed {seed}");
    assert!(pf.guidance.iter().any(|g| g.contains("read-only")), "seed {seed}");
    music_snap.assert_unchanged(&music_dir, "cloud_fuse preflight");

    let state = build_test_state(&config_dir, &music_dir);
    let _ = run_navidrome_migration(&state, &nd_opts)
        .await
        .expect("run navidrome pre-scan on readonly");

    let plex_preview = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::Plex),
            target_username: Some("brandon".to_string()),
            db_path: Some(plex_db.to_string_lossy().into_owned()),
            path_prefix_from: Some("/cloud-fuse".to_string()),
            path_prefix_to: Some(String::new()),
            treat_high_ratings_as_loved: true,
            ..Default::default()
        },
    )
    .await
    .expect("inspect plex readonly");
    assert!(
        plex_preview
            .music_files
            .as_ref()
            .expect("plex ro pf")
            .octo_folder_read_only,
        "seed {seed}"
    );
    let _ = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: plex_preview.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run plex pre-scan on readonly");

    let runner = start_own_library_and_wait(&state, 4).await;

    let aliases_before_drop = state.user_data.list_unbound_source_aliases().await.unwrap().len();
    let ext_before_drop = state
        .user_data
        .list_unbound_external_tracks()
        .await
        .unwrap()
        .len();
    assert_eq!(aliases_before_drop, 10, "seed {seed}");
    assert_eq!(ext_before_drop, 4, "seed {seed}");

    state
        .own_library
        .state()
        .update(|s| s.mounted = Mounted::Unproven);

    let blocked_nd = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("reconcile during mount drop");
    assert_eq!(blocked_nd.songs_bound, 0, "seed {seed}");
    assert_eq!(blocked_nd.albums_bound, 0, "seed {seed}");
    assert_eq!(blocked_nd.artists_bound, 0, "seed {seed}");
    assert_eq!(blocked_nd.aliases_written, 0, "seed {seed}");
    assert_eq!(blocked_nd.rekey, RekeyOutcome::default(), "seed {seed}");

    let blocked_plex = reconcile_unbound_tracks_with(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("reconcile plex during mount drop");
    assert_eq!(blocked_plex, 0, "seed {seed}");
    assert_eq!(
        state.user_data.list_unbound_source_aliases().await.unwrap().len(),
        aliases_before_drop,
        "seed {seed}"
    );
    assert_eq!(
        state
            .user_data
            .list_unbound_external_tracks()
            .await
            .unwrap()
            .len(),
        ext_before_drop,
        "seed {seed}"
    );

    state.own_library.state().update(|s| s.mounted = Mounted::Proven);

    let bound_nd = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("reconcile after mount recovery");
    assert_eq!(bound_nd.songs_bound, 4, "seed {seed}");
    assert_eq!(bound_nd.albums_bound, 3, "seed {seed}");
    assert_eq!(bound_nd.artists_bound, 3, "seed {seed}");
    assert!(
        state
            .user_data
            .list_unbound_source_aliases()
            .await
            .unwrap()
            .is_empty(),
        "seed {seed}"
    );

    let bound_plex = reconcile_unbound_tracks_with(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("reconcile plex after mount recovery");
    assert_eq!(bound_plex, 4, "seed {seed}");
    assert!(
        state
            .user_data
            .list_unbound_external_tracks()
            .await
            .unwrap()
            .is_empty(),
        "seed {seed}"
    );

    let lib_store = state.own_library.live_store().expect("live library store");
    let canonical = load_canonical_maps(&lib_store).await;
    assert_aliases_in_library(&lib_store, &tracks, "cloud_fuse").await;
    let song_anns = state
        .user_data
        .annotations_map("brandon", ItemType::Song)
        .await
        .unwrap();
    for tr in &tracks {
        let octo_id = canonical.song_id_for(&tr.rel_path);
        let ann = song_anns.get(&octo_id).expect("recovered song annotation");
        assert!(ann.starred, "seed {seed}");
        assert_eq!(ann.play_count, tr.play_count + 5, "seed {seed}");
    }

    drop(ro_guard);
    music_snap.assert_unchanged(&music_dir, "cloud_fuse final");
    nd_snap.assert_unchanged(&nd_dir, "cloud_fuse final");
    plex_snap.assert_unchanged(&plex_dir, "cloud_fuse final");
    assert_no_sqlite_sidecars(&nd_dir, "cloud_fuse final");
    assert_no_sqlite_sidecars(&plex_dir, "cloud_fuse final");

    shutdown_test_state(&state, Some(runner)).await;
}

async fn run_topology_trapped_in_container_unmounted(seed: usize, rng: &mut SplitMix64) {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    let nd_dir = dir.path().join("navidrome");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&nd_dir).expect("create nd_dir");
    fs::create_dir_all(&config_dir).expect("create config_dir");

    let missing_folder_mode = rng.coin();
    if !missing_folder_mode {
        fs::create_dir_all(music_dir.join(".octo-trash")).expect("create empty music_dir");
    }

    let count = 2 + rng.usize_below(2);
    let tracks = make_seeded_tracks(seed, rng, count, 1, 4);
    let nd_db = nd_dir.join("navidrome.db");
    build_navidrome_db(
        &nd_db,
        &NavidromeDbSpec {
            libraries: &[(1, "Music", "/music")],
            tracks: &tracks,
            password_key: DEFAULT_NAVIDROME_KEY,
            admin_password: "AdminPass123!",
            playlist_id: "pl-trapped-1",
            playlist_name: "Trapped In Container Mix",
            share_id: "sh-trapped-1",
            include_extras: true,
        },
    );
    let nd_snap = TreeSnapshot::capture(&nd_dir);

    let expected_unmounted_status = if missing_folder_mode {
        MusicFilesStatus::FolderMissing
    } else {
        MusicFilesStatus::NotVisible
    };
    let sample_tracks: Vec<PreflightSampleTrack> = tracks
        .iter()
        .map(|tr| PreflightSampleTrack {
            library_id: 1,
            path: format!("/music/{}", tr.rel_path),
        })
        .collect();
    let server_libs = [PreflightLibraryRoot {
        id: 1,
        name: "Music".to_string(),
        source_path: "/music".to_string(),
    }];
    for server_kind in [
        SourceKind::Navidrome,
        SourceKind::Plex,
        SourceKind::Jellyfin,
        SourceKind::Emby,
        SourceKind::OpenSubsonic,
    ] {
        let pf = probe_music_files_preflight(&PreflightInput {
            source_kind: server_kind,
            octo_music_folder: Some(&music_dir),
            libraries: &server_libs,
            sample_tracks: &sample_tracks,
            path_prefix_from: None,
            path_prefix_to: None,
        });
        assert_eq!(
            pf.status, expected_unmounted_status,
            "seed {seed} {server_kind:?}"
        );
        assert!(pf.do_not_delete_source_warning, "seed {seed} {server_kind:?}");
        assert_eq!(pf.libraries.len(), 1, "seed {seed} {server_kind:?}");
        assert_eq!(
            pf.libraries[0].status, expected_unmounted_status,
            "seed {seed} {server_kind:?}"
        );
    }

    let nd_opts = MigrationOptions {
        db_path: nd_db.to_string_lossy().into_owned(),
        switch_to_octo_mode: true,
        ..Default::default()
    };
    let pre_copy =
        inspect_navidrome_db_with_music_folder(&nd_opts, Some(&music_dir)).expect("inspect before copy");
    let pre_pf = pre_copy.music_files.expect("pre_copy pf");
    assert_eq!(pre_pf.status, expected_unmounted_status, "seed {seed}");
    assert!(pre_pf.do_not_delete_source_warning, "seed {seed}");

    let state = build_test_state(&config_dir, &music_dir);
    let report = run_navidrome_migration(&state, &nd_opts)
        .await
        .expect("migrate before files mounted");
    assert_eq!(report.pending_aliases_queued, tracks.len() * 3, "seed {seed}");
    assert_eq!(report.aliases_recorded, 0, "seed {seed}");

    fs::create_dir_all(&music_dir).expect("create music_dir on mount");
    for tr in &tracks {
        write_track_to_disk(&music_dir, tr);
    }
    let music_snap = TreeSnapshot::capture(&music_dir);

    let post_copy =
        inspect_navidrome_db_with_music_folder(&nd_opts, Some(&music_dir)).expect("inspect after copy");
    let post_pf = post_copy.music_files.expect("post_copy pf");
    assert_eq!(post_pf.status, MusicFilesStatus::Verified, "seed {seed}");
    assert!(!post_pf.do_not_delete_source_warning, "seed {seed}");

    let runner = start_own_library_and_wait(&state, tracks.len() as u64).await;
    let outcome = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("reconcile after files mounted");
    assert_eq!(outcome.songs_bound, tracks.len(), "seed {seed}");
    assert_eq!(outcome.albums_bound, tracks.len(), "seed {seed}");
    assert_eq!(outcome.artists_bound, tracks.len(), "seed {seed}");
    assert!(
        state
            .user_data
            .list_unbound_source_aliases()
            .await
            .unwrap()
            .is_empty(),
        "seed {seed}"
    );

    let lib_store = state.own_library.live_store().expect("live library store");
    let canonical = load_canonical_maps(&lib_store).await;
    assert_aliases_in_library(&lib_store, &tracks, "trapped_in_container").await;

    let expected_ids: Vec<String> = tracks
        .iter()
        .map(|tr| canonical.song_id_for(&tr.rel_path))
        .collect();
    let song_anns = state
        .user_data
        .annotations_map("brandon", ItemType::Song)
        .await
        .unwrap();
    for (tr, octo_id) in tracks.iter().zip(&expected_ids) {
        let ann = song_anns.get(octo_id).expect("bound trapped song annotation");
        assert!(ann.starred, "seed {seed}");
        assert_eq!(ann.rating, tr.rating, "seed {seed}");
        assert_eq!(ann.play_count, tr.play_count, "seed {seed}");
    }
    assert_eq!(
        state
            .user_data
            .get_playlist("pl-trapped-1")
            .await
            .unwrap()
            .expect("playlist")
            .song_ids,
        expected_ids,
        "seed {seed}"
    );
    assert_eq!(
        state
            .user_data
            .get_play_queue("brandon")
            .await
            .unwrap()
            .expect("play queue")
            .song_ids,
        expected_ids,
        "seed {seed}"
    );
    assert_eq!(
        state.user_data.list_bookmarks("brandon").await.unwrap()[0].song_id,
        expected_ids[expected_ids.len().min(2) - 1],
        "seed {seed}"
    );
    assert_eq!(
        state
            .user_data
            .get_share("sh-trapped-1")
            .await
            .unwrap()
            .expect("share")
            .entry_ids
            .as_slice(),
        &expected_ids[..2],
        "seed {seed}"
    );

    music_snap.assert_unchanged(&music_dir, "trapped final");
    nd_snap.assert_unchanged(&nd_dir, "trapped final");
    assert_no_sqlite_sidecars(&nd_dir, "trapped final");

    shutdown_test_state(&state, Some(runner)).await;
}

async fn run_topology_bare_metal_cross_os_and_streaming_merge(seed: usize, rng: &mut SplitMix64) {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    let nd_dir = dir.path().join("navidrome");
    let sources_dir = dir.path().join("sources");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&music_dir).expect("create music_dir");
    fs::create_dir_all(&nd_dir).expect("create nd_dir");
    fs::create_dir_all(&sources_dir).expect("create sources_dir");
    fs::create_dir_all(&config_dir).expect("create config_dir");

    let slot0 = seed % ARTISTS.len();
    let slot2 = (seed + 5) % ARTISTS.len();
    let base_plays = rng.i64_range(8, 20);

    let track0 = TrackSpec {
        rel_path: format!("{}/{}/01 {}.flac", ARTISTS[slot0], ALBUMS[slot0], TITLES[slot0]),
        source_rel_path: format!("{}/{}/01 {}.flac", ARTISTS[slot0], ALBUMS[slot0], TITLES[slot0]),
        title: TITLES[slot0].to_string(),
        artist: ARTISTS[slot0].to_string(),
        album: ALBUMS[slot0].to_string(),
        album_artist: ARTISTS[slot0].to_string(),
        nd_album_artist: ARTISTS[slot0].to_string(),
        track_num: 1,
        year: 2002,
        isrc: format!("USCRS{:07}", seed * 10 + 1),
        use_mp3: false,
        library_id: 1,
        nd_song_id: format!("nd-cross-s0-{seed}"),
        nd_album_id: format!("nd-cross-al0-{seed}"),
        nd_artist_id: format!("nd-cross-ar0-{seed}"),
        starred: true,
        rating: 4,
        play_count: base_plays,
    };
    let track1 = TrackSpec {
        rel_path: "Bj\u{00f6}rk/Caf\u{00e9}/02 R\u{00e9}sum\u{00e9}.flac".to_string(),
        source_rel_path: "Bjo\u{0308}rk/Cafe\u{0301}/02 Re\u{0301}sume\u{0301}.flac".to_string(),
        title: "R\u{00e9}sum\u{00e9}".to_string(),
        artist: "Bj\u{00f6}rk".to_string(),
        album: "Caf\u{00e9}".to_string(),
        album_artist: "Bj\u{00f6}rk".to_string(),
        nd_album_artist: "Bj\u{00f6}rk".to_string(),
        track_num: 2,
        year: 2005,
        isrc: format!("USCRS{:07}", seed * 10 + 2),
        use_mp3: false,
        library_id: 1,
        nd_song_id: format!("nd-cross-s1-{seed}"),
        nd_album_id: format!("nd-cross-al1-{seed}"),
        nd_artist_id: format!("nd-cross-ar1-{seed}"),
        starred: true,
        rating: 3,
        play_count: 6,
    };
    let track2_arriving = TrackSpec {
        rel_path: format!("{}/{}/03 {}.flac", ARTISTS[slot2], ALBUMS[slot2], TITLES[slot2]),
        source_rel_path: format!("{}/{}/03 {}.flac", ARTISTS[slot2], ALBUMS[slot2], TITLES[slot2]),
        title: TITLES[slot2].to_string(),
        artist: ARTISTS[slot2].to_string(),
        album: ALBUMS[slot2].to_string(),
        album_artist: ARTISTS[slot2].to_string(),
        nd_album_artist: ARTISTS[slot2].to_string(),
        track_num: 3,
        year: 2009,
        isrc: format!("USCRS{:07}", seed * 10 + 3),
        use_mp3: false,
        library_id: 1,
        nd_song_id: format!("nd-cross-s2-{seed}"),
        nd_album_id: format!("nd-cross-al2-{seed}"),
        nd_artist_id: format!("nd-cross-ar2-{seed}"),
        starred: true,
        rating: 5,
        play_count: 1,
    };

    write_track_to_disk(&music_dir, &track0);
    write_track_to_disk(&music_dir, &track1);
    let music_snap_initial = TreeSnapshot::capture(&music_dir);

    let nd_db = nd_dir.join("navidrome.db");
    build_navidrome_db(
        &nd_db,
        &NavidromeDbSpec {
            libraries: &[(1, "Music", "/music")],
            tracks: std::slice::from_ref(&track0),
            password_key: DEFAULT_NAVIDROME_KEY,
            admin_password: "AdminPass123!",
            playlist_id: "pl-cross-shared",
            playlist_name: "Cross Source Mix",
            share_id: "sh-cross-1",
            include_extras: false,
        },
    );
    let nd_snap = TreeSnapshot::capture(&nd_dir);

    let apple_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>Tracks</key><dict>
    <key>101</key><dict>
      <key>Track ID</key><integer>101</integer>
      <key>Name</key><string>{t0}</string>
      <key>Artist</key><string>{a0}</string>
      <key>Album</key><string>{al0}</string>
      <key>Total Time</key><integer>{dur0}</integer>
      <key>Rating</key><integer>100</integer>
      <key>Loved</key><true/>
      <key>Play Count</key><integer>{apple_plays}</integer>
      <key>Location</key><string>file://localhost/Users/alex/Music/{loc0}</string>
    </dict>
    <key>102</key><dict>
      <key>Track ID</key><integer>102</integer>
      <key>Name</key><string>{t1}</string>
      <key>Artist</key><string>{a1}</string>
      <key>Album</key><string>{al1}</string>
      <key>Total Time</key><integer>{dur1}</integer>
      <key>Rating</key><integer>80</integer>
      <key>Loved</key><true/>
      <key>Play Count</key><integer>9</integer>
      <key>Location</key><string>file://localhost/Users/alex/Music/{loc1}</string>
    </dict>
  </dict>
  <key>Playlists</key><array>
    <dict>
      <key>Name</key><string>Cross Source Mix</string>
      <key>Playlist Items</key><array>
        <dict><key>Track ID</key><integer>101</integer></dict>
        <dict><key>Track ID</key><integer>102</integer></dict>
      </array>
    </dict>
  </array>
</dict></plist>"#,
        t0 = xml_escape(&track0.title),
        a0 = xml_escape(&track0.artist),
        al0 = xml_escape(&track0.album),
        dur0 = track0.duration_secs() * 1000,
        apple_plays = base_plays + 15,
        loc0 = percent_encode_uri_path(&track0.rel_path),
        t1 = xml_escape(&track1.title),
        a1 = xml_escape(&track1.artist),
        al1 = xml_escape(&track1.album),
        dur1 = track1.duration_secs() * 1000,
        loc1 = percent_encode_uri_path(&track1.source_rel_path),
    );

    let m3u_cross = format!(
        "#EXTM3U\n#PLAYLIST:Cross OS M3U\n#EXTINF:{},{} - {}\nD:\\Music\\{}\n#EXTINF:{},{} - {}\n\\\\NAS\\Audio\\{}\n",
        track0.duration_secs(),
        track0.artist,
        track0.title,
        track0.rel_path.replace('/', "\\"),
        track1.duration_secs(),
        track1.artist,
        track1.title,
        track1.rel_path.replace('/', "\\"),
    );
    let m3u_rel = format!(
        "#EXTM3U\n#PLAYLIST:Relative M3U\n#EXTINF:{},{} - {}\n{}\n",
        track0.duration_secs(),
        track0.artist,
        track0.title,
        track0.rel_path,
    );
    let xspf_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<playlist version="1" xmlns="http://xspf.org/ns/0/">
  <title>XSPF Remap Mix</title>
  <trackList>
    <track>
      <location>file:///data/media/music/{}</location>
      <creator>{}</creator>
      <title>{}</title>
      <album>{}</album>
      <duration>{}</duration>
    </track>
  </trackList>
</playlist>"#,
        percent_encode_uri_path(&track0.rel_path),
        xml_escape(&track0.artist),
        xml_escape(&track0.title),
        xml_escape(&track0.album),
        track0.duration_secs() * 1000,
    );
    let spotify_csv = format!(
        "Track name,Artist name,Album,ISRC\n{},{},{},{}\n{},{},{},{}\n",
        track0.title,
        track0.artist,
        track0.album,
        track0.isrc,
        track2_arriving.title,
        track2_arriving.artist,
        track2_arriving.album,
        track2_arriving.isrc,
    );
    let tidal_csv = format!(
        "Track name,Artist name,Album,ISRC\n{},{},{},{}\n{},{},{},{}\n",
        track0.title,
        track0.artist,
        track0.album,
        track0.isrc,
        track1.title,
        track1.artist,
        track1.album,
        track1.isrc,
    );
    let qobuz_csv = tidal_csv.clone();
    let yt_csv = format!(
        "Track name,Artist name,Album\n{} (Official Video),{} - Topic,{}\n",
        track0.title, track0.artist, track0.album
    );
    let lastfm_csv = format!(
        "artist,album,track,uts\n{},{},{},1733011200\n{},{},{},1733097600\n",
        track0.artist, track0.album, track0.title, track0.artist, track0.album, track0.title
    );
    let listenbrainz_jsonl = format!(
        "{{\"listened_at\":1733184000,\"track_metadata\":{{\"artist_name\":\"{}\",\"track_name\":\"{}\",\"release_name\":\"{}\"}}}}\n",
        track1.artist, track1.title, track1.album
    );

    fs::write(sources_dir.join("Library.xml"), &apple_xml).expect("write Library.xml");
    fs::write(sources_dir.join("cross_os.m3u8"), &m3u_cross).expect("write cross_os.m3u8");
    fs::write(sources_dir.join("relative.m3u8"), &m3u_rel).expect("write relative.m3u8");
    fs::write(sources_dir.join("remap.xspf"), &xspf_xml).expect("write remap.xspf");
    fs::write(sources_dir.join("Liked Songs.csv"), &spotify_csv).expect("write spotify csv");
    fs::write(sources_dir.join("tidal.csv"), &tidal_csv).expect("write tidal csv");
    fs::write(sources_dir.join("qobuz.csv"), &qobuz_csv).expect("write qobuz csv");
    fs::write(sources_dir.join("yt_liked.csv"), &yt_csv).expect("write yt csv");
    fs::write(sources_dir.join("scrobbles.csv"), &lastfm_csv).expect("write lastfm csv");
    fs::write(sources_dir.join("listens.jsonl"), &listenbrainz_jsonl).expect("write lb jsonl");
    let sources_snap = TreeSnapshot::capture(&sources_dir);

    let state = build_test_state(&config_dir, &music_dir);
    let runner = start_own_library_and_wait(&state, 2).await;
    let lib_store = state.own_library.live_store().expect("live library store");
    let canonical = load_canonical_maps(&lib_store).await;
    let octo_id_0 = canonical.song_id_for(&track0.rel_path);
    let octo_id_1 = canonical.song_id_for(&track1.rel_path);

    let nd_opts = MigrationOptions {
        db_path: nd_db.to_string_lossy().into_owned(),
        switch_to_octo_mode: true,
        ..Default::default()
    };
    let _ = run_navidrome_migration(&state, &nd_opts)
        .await
        .expect("navidrome seed merge");
    let nd_rerun = run_navidrome_migration(&state, &nd_opts)
        .await
        .expect("navidrome rerun");
    assert_eq!(nd_rerun.playlists_imported, 0, "seed {seed}");

    let apple_unmapped = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::AppleMusic),
            target_username: Some("brandon".to_string()),
            files: vec![encode_payload("Library.xml", apple_xml.as_bytes())],
            ..Default::default()
        },
    )
    .await
    .expect("inspect apple unmapped");
    let apple_pf = apple_unmapped.music_files.as_ref().expect("apple pf");
    assert_eq!(apple_pf.status, MusicFilesStatus::RemapSuggested, "seed {seed}");
    assert_eq!(
        apple_pf.suggested_prefix_from.as_deref(),
        Some("/Users/alex/Music"),
        "seed {seed}"
    );

    for _ in 0..2 {
        let apple_mapped = inspect_universal(
            &state,
            &UniversalInspectRequest {
                source_kind: Some(SourceKind::AppleMusic),
                target_username: Some("brandon".to_string()),
                path_prefix_from: Some("/Users/alex/Music".to_string()),
                path_prefix_to: Some(String::new()),
                files: vec![encode_payload("Library.xml", apple_xml.as_bytes())],
                ..Default::default()
            },
        )
        .await
        .expect("inspect apple mapped");
        assert_eq!(
            apple_mapped.music_files.as_ref().expect("apple mapped pf").status,
            MusicFilesStatus::Verified,
            "seed {seed}"
        );
        assert_eq!(apple_mapped.match_summary.exact_file, 2, "seed {seed}");

        let apple_report = run_universal_migration(
            &state,
            &UniversalRunRequest {
                session_id: apple_mapped.session_id,
                target_username: Some("brandon".to_string()),
                source_username: None,
                people: Vec::new(),
                selected_playlist_ids: None,
                merge_playlists: true,
                keep_highest_play_count: true,
                keep_existing_ratings: true,
                hybrid_stream_unmatched: false,
                acquire_missing: false,
                track_overrides: HashMap::new(),
                switch_to_octo_mode: false,
            },
        )
        .await
        .expect("run apple migration");
        assert_eq!(apple_report.owned_matched, 2, "seed {seed}");
        assert_eq!(apple_report.playlists_imported, 0, "seed {seed}");
        assert_eq!(apple_report.playlists_merged, 1, "seed {seed}");
    }

    let merged_pl = state
        .user_data
        .get_playlist("pl-cross-shared")
        .await
        .unwrap()
        .expect("merged playlist");
    assert_eq!(
        merged_pl.song_ids,
        vec![octo_id_0.clone(), octo_id_1.clone()],
        "seed {seed}"
    );
    let ann0 = state
        .user_data
        .get_annotation("brandon", ItemType::Song, &octo_id_0)
        .await
        .unwrap()
        .expect("merged song 0 annotation");
    assert_eq!(ann0.play_count, base_plays + 15, "seed {seed}");
    assert_eq!(ann0.rating, 4, "seed {seed}");

    for _ in 0..2 {
        let m3u_preview = inspect_universal(
            &state,
            &UniversalInspectRequest {
                source_kind: Some(SourceKind::PlaylistFiles),
                target_username: Some("brandon".to_string()),
                files: vec![encode_payload("cross_os.m3u8", m3u_cross.as_bytes())],
                ..Default::default()
            },
        )
        .await
        .expect("inspect cross_os m3u8");
        assert_eq!(m3u_preview.match_summary.matched_total, 2, "seed {seed}");
        let _ = run_universal_migration(
            &state,
            &UniversalRunRequest {
                session_id: m3u_preview.session_id,
                target_username: Some("brandon".to_string()),
                source_username: None,
                people: Vec::new(),
                selected_playlist_ids: None,
                merge_playlists: true,
                keep_highest_play_count: true,
                keep_existing_ratings: true,
                hybrid_stream_unmatched: false,
                acquire_missing: false,
                track_overrides: HashMap::new(),
                switch_to_octo_mode: false,
            },
        )
        .await
        .expect("run cross_os m3u8");
    }
    let m3u_pls = state
        .user_data
        .list_visible_playlists("brandon", Some("brandon"))
        .await
        .unwrap();
    let cross_m3u_pl = m3u_pls
        .iter()
        .find(|p| p.name == "Cross OS M3U")
        .expect("Cross OS M3U playlist");
    assert_eq!(
        cross_m3u_pl.song_ids,
        vec![octo_id_0.clone(), octo_id_1.clone()],
        "seed {seed}"
    );

    let rel_m3u_preview = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::PlaylistFiles),
            target_username: Some("brandon".to_string()),
            files: vec![encode_payload("relative.m3u8", m3u_rel.as_bytes())],
            ..Default::default()
        },
    )
    .await
    .expect("inspect relative m3u8");
    assert_eq!(
        rel_m3u_preview.music_files.as_ref().expect("rel m3u pf").status,
        MusicFilesStatus::Verified,
        "seed {seed}"
    );
    assert_eq!(rel_m3u_preview.match_summary.exact_file, 1, "seed {seed}");
    let rel_m3u_run = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: rel_m3u_preview.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run relative m3u8");
    assert_eq!(rel_m3u_run.owned_matched, 1, "seed {seed}");

    let xspf_preview = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::PlaylistFiles),
            target_username: Some("brandon".to_string()),
            files: vec![encode_payload("remap.xspf", xspf_xml.as_bytes())],
            ..Default::default()
        },
    )
    .await
    .expect("inspect xspf");
    let xspf_pf = xspf_preview.music_files.as_ref().expect("xspf pf");
    assert_eq!(xspf_pf.status, MusicFilesStatus::RemapSuggested, "seed {seed}");
    assert_eq!(
        xspf_pf.suggested_prefix_from.as_deref(),
        Some("/data/media/music"),
        "seed {seed}"
    );
    assert_eq!(xspf_preview.match_summary.matched_total, 1, "seed {seed}");
    let xspf_run = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: xspf_preview.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run xspf");
    assert_eq!(xspf_run.owned_matched, 1, "seed {seed}");

    let spotify_preview = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::Spotify),
            target_username: Some("brandon".to_string()),
            files: vec![encode_payload("Liked Songs.csv", spotify_csv.as_bytes())],
            ..Default::default()
        },
    )
    .await
    .expect("inspect spotify");
    assert_eq!(
        spotify_preview.music_files.as_ref().expect("spotify pf").status,
        MusicFilesStatus::NotApplicable,
        "seed {seed}"
    );
    assert!(
        !spotify_preview
            .music_files
            .as_ref()
            .expect("spotify pf")
            .do_not_delete_source_warning,
        "seed {seed}"
    );
    assert_eq!(spotify_preview.match_summary.matched_total, 1, "seed {seed}");
    assert_eq!(spotify_preview.match_summary.unmatched, 1, "seed {seed}");

    let sp_report = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: spotify_preview.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: true,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run spotify hybrid");
    assert_eq!(sp_report.owned_matched, 1, "seed {seed}");
    assert_eq!(sp_report.streaming_hybrid_tracks, 1, "seed {seed}");
    assert_eq!(sp_report.pending_favorites_saved, 1, "seed {seed}");

    for (kind, fname, data, expected_matches) in [
        (SourceKind::Tidal, "tidal.csv", tidal_csv.as_bytes(), 2usize),
        (SourceKind::Qobuz, "qobuz.csv", qobuz_csv.as_bytes(), 2usize),
        (
            SourceKind::YoutubeMusic,
            "yt_liked.csv",
            yt_csv.as_bytes(),
            1usize,
        ),
    ] {
        let prev = inspect_universal(
            &state,
            &UniversalInspectRequest {
                source_kind: Some(kind),
                target_username: Some("brandon".to_string()),
                files: vec![encode_payload(fname, data)],
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|e| panic!("inspect {kind:?}: {e}"));
        let pf = prev.music_files.as_ref().expect("streaming pf");
        assert_eq!(pf.status, MusicFilesStatus::NotApplicable, "seed {seed} {kind:?}");
        assert!(!pf.do_not_delete_source_warning, "seed {seed} {kind:?}");
        assert_eq!(
            prev.match_summary.matched_total, expected_matches,
            "seed {seed} {kind:?}"
        );
        let run = run_universal_migration(
            &state,
            &UniversalRunRequest {
                session_id: prev.session_id,
                target_username: Some("brandon".to_string()),
                source_username: None,
                people: Vec::new(),
                selected_playlist_ids: None,
                merge_playlists: true,
                keep_highest_play_count: true,
                keep_existing_ratings: true,
                hybrid_stream_unmatched: false,
                acquire_missing: false,
                track_overrides: HashMap::new(),
                switch_to_octo_mode: false,
            },
        )
        .await
        .unwrap_or_else(|e| panic!("run {kind:?}: {e}"));
        assert_eq!(run.owned_matched, expected_matches, "seed {seed} {kind:?}");
    }

    let lfm_preview1 = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::LastFm),
            target_username: Some("brandon".to_string()),
            files: vec![encode_payload("scrobbles.csv", lastfm_csv.as_bytes())],
            ..Default::default()
        },
    )
    .await
    .expect("inspect lastfm 1");
    assert_eq!(
        lfm_preview1.music_files.as_ref().expect("lastfm pf").status,
        MusicFilesStatus::NotApplicable,
        "seed {seed}"
    );
    let lfm_run1 = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: lfm_preview1.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run lastfm 1");
    assert_eq!(lfm_run1.play_events_imported, 2, "seed {seed}");

    let lfm_preview2 = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::LastFm),
            target_username: Some("brandon".to_string()),
            files: vec![encode_payload("scrobbles.csv", lastfm_csv.as_bytes())],
            ..Default::default()
        },
    )
    .await
    .expect("inspect lastfm 2");
    let lfm_run2 = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: lfm_preview2.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run lastfm 2");
    assert_eq!(lfm_run2.play_events_imported, 0, "seed {seed}");

    let lb_preview1 = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::ListenBrainz),
            target_username: Some("brandon".to_string()),
            files: vec![encode_payload("listens.jsonl", listenbrainz_jsonl.as_bytes())],
            ..Default::default()
        },
    )
    .await
    .expect("inspect listenbrainz 1");
    assert_eq!(
        lb_preview1.music_files.as_ref().expect("lb pf").status,
        MusicFilesStatus::NotApplicable,
        "seed {seed}"
    );
    let lb_run1 = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: lb_preview1.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run listenbrainz 1");
    assert_eq!(lb_run1.play_events_imported, 1, "seed {seed}");

    let lb_preview2 = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::ListenBrainz),
            target_username: Some("brandon".to_string()),
            files: vec![encode_payload("listens.jsonl", listenbrainz_jsonl.as_bytes())],
            ..Default::default()
        },
    )
    .await
    .expect("inspect listenbrainz 2");
    let lb_run2 = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: lb_preview2.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run listenbrainz 2");
    assert_eq!(lb_run2.play_events_imported, 0, "seed {seed}");

    let os_samples = [PreflightSampleTrack {
        library_id: 1,
        path: format!("/srv/subsonic/music/{}", track0.rel_path),
    }];
    let os_remap = probe_music_files_preflight(&PreflightInput {
        source_kind: SourceKind::OpenSubsonic,
        octo_music_folder: Some(&music_dir),
        libraries: &[],
        sample_tracks: &os_samples,
        path_prefix_from: None,
        path_prefix_to: None,
    });
    assert_eq!(os_remap.status, MusicFilesStatus::RemapSuggested, "seed {seed}");
    assert_eq!(
        os_remap.suggested_prefix_from.as_deref(),
        Some("/srv/subsonic/music"),
        "seed {seed}"
    );
    let empty_probe_dir = dir.path().join("empty-os");
    fs::create_dir_all(&empty_probe_dir).expect("create empty-os");
    let os_empty = probe_music_files_preflight(&PreflightInput {
        source_kind: SourceKind::OpenSubsonic,
        octo_music_folder: Some(&empty_probe_dir),
        libraries: &[],
        sample_tracks: &os_samples,
        path_prefix_from: None,
        path_prefix_to: None,
    });
    assert_eq!(os_empty.status, MusicFilesStatus::NotVisible, "seed {seed}");
    assert!(os_empty.do_not_delete_source_warning, "seed {seed}");

    music_snap_initial.assert_unchanged(&music_dir, "cross_os before track2 arrival");

    write_track_to_disk(&music_dir, &track2_arriving);
    let music_snap_after_arrival = TreeSnapshot::capture(&music_dir);
    state
        .own_library
        .scan(true)
        .expect("trigger scan for arriving track");
    tokio::time::timeout(
        Duration::from_secs(20),
        state
            .own_library
            .state()
            .wait_for(|s| s.counts.present >= 3 && s.pass.is_none()),
    )
    .await
    .expect("scan of newly arrived local track completes");

    let upgraded = reconcile_unbound_tracks(&state)
        .await
        .expect("upgrade spotify hybrid track to local");
    assert_eq!(upgraded, 1, "seed {seed}");
    assert!(
        state
            .user_data
            .list_unbound_external_tracks()
            .await
            .unwrap()
            .is_empty(),
        "seed {seed}"
    );

    let canonical_after = load_canonical_maps(&lib_store).await;
    let octo_id_2 = canonical_after.song_id_for(&track2_arriving.rel_path);
    let all_pls = state
        .user_data
        .list_visible_playlists("brandon", Some("brandon"))
        .await
        .unwrap();
    let liked_pl = all_pls
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case("Liked Songs"))
        .expect("Spotify Liked Songs playlist");
    assert_eq!(
        liked_pl.song_ids,
        vec![octo_id_0.clone(), octo_id_2.clone()],
        "seed {seed}"
    );
    let ann2 = state
        .user_data
        .get_annotation("brandon", ItemType::Song, &octo_id_2)
        .await
        .unwrap()
        .expect("upgraded track 2 favorite");
    assert!(ann2.starred, "seed {seed}");

    music_snap_after_arrival.assert_unchanged(&music_dir, "cross_os final");
    nd_snap.assert_unchanged(&nd_dir, "cross_os final");
    sources_snap.assert_unchanged(&sources_dir, "cross_os final");
    assert_no_sqlite_sidecars(&nd_dir, "cross_os final");

    shutdown_test_state(&state, Some(runner)).await;
}

#[tokio::test]
async fn dst_seeded_all_storage_topologies_and_sources() {
    let seed_count: usize = std::env::var("OCTO_MIG_DST_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(32);
    assert!(seed_count >= 1, "OCTO_MIG_DST_SEEDS must be >= 1");

    for seed in 0..seed_count {
        let mut rng = SplitMix64::new(0xD570_1000_0000_0001u64.wrapping_add(seed as u64));
        let topology = Topology::ALL[seed % Topology::ALL.len()];
        match topology {
            Topology::SharedBindMount => run_topology_shared_bind_mount(seed, &mut rng).await,
            Topology::RemappedContainerPaths => {
                run_topology_remapped_container_paths(seed, &mut rng).await;
            }
            Topology::MultiLibraryPartialMount => {
                run_topology_multi_library_partial_mount(seed, &mut rng).await;
            }
            Topology::CloudFuseReadOnlyAndMountDrop => {
                run_topology_cloud_fuse_readonly_and_mount_drop(seed, &mut rng).await;
            }
            Topology::TrappedInContainerUnmounted => {
                run_topology_trapped_in_container_unmounted(seed, &mut rng).await;
            }
            Topology::BareMetalCrossOsAndStreamingMerge => {
                run_topology_bare_metal_cross_os_and_streaming_merge(seed, &mut rng).await;
            }
        }
    }
}

#[tokio::test]
async fn dst_navidrome_live_bug_regression_pre_scan_orphan_zero() {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    let nd_dir = dir.path().join("navidrome");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&music_dir).expect("create music_dir");
    fs::create_dir_all(&nd_dir).expect("create nd_dir");
    fs::create_dir_all(&config_dir).expect("create config_dir");

    let tracks = vec![
        TrackSpec {
            rel_path: "Radiohead/Kid A/01 Everything.flac".to_string(),
            source_rel_path: "Radiohead/Kid A/01 Everything.flac".to_string(),
            title: "Everything In Its Right Place".to_string(),
            artist: "Radiohead".to_string(),
            album: "Kid A".to_string(),
            album_artist: "Radiohead".to_string(),
            nd_album_artist: "Radiohead feat. Ensemble".to_string(),
            track_num: 1,
            year: 2000,
            isrc: "GBAYE0000801".to_string(),
            use_mp3: false,
            library_id: 1,
            nd_song_id: "nd-lxc111-song-1".to_string(),
            nd_album_id: "nd-lxc111-album-1".to_string(),
            nd_artist_id: "nd-lxc111-artist-1".to_string(),
            starred: true,
            rating: 5,
            play_count: 37,
        },
        TrackSpec {
            rel_path: "Radiohead/Kid A/02 Idioteque.flac".to_string(),
            source_rel_path: "Radiohead/Kid A/02 Idioteque.mp3".to_string(),
            title: "Idioteque".to_string(),
            artist: "Radiohead".to_string(),
            album: "Kid A".to_string(),
            album_artist: "Radiohead".to_string(),
            nd_album_artist: "Radiohead feat. Ensemble".to_string(),
            track_num: 2,
            year: 2000,
            isrc: "GBAYE0000816".to_string(),
            use_mp3: false,
            library_id: 1,
            nd_song_id: "nd-lxc111-song-2".to_string(),
            nd_album_id: "nd-lxc111-album-1".to_string(),
            nd_artist_id: "nd-lxc111-artist-1".to_string(),
            starred: true,
            rating: 5,
            play_count: 54,
        },
        TrackSpec {
            rel_path: "Bj\u{00f6}rk/Caf\u{00e9}/01 R\u{00e9}sum\u{00e9}.flac".to_string(),
            source_rel_path: "Bjo\u{0308}rk/Cafe\u{0301}/01 Re\u{0301}sume\u{0301}.flac".to_string(),
            title: "R\u{00e9}sum\u{00e9}".to_string(),
            artist: "Bj\u{00f6}rk".to_string(),
            album: "Caf\u{00e9}".to_string(),
            album_artist: "Bj\u{00f6}rk".to_string(),
            nd_album_artist: "Bj\u{00f6}rk".to_string(),
            track_num: 1,
            year: 2004,
            isrc: "ISBJ00400001".to_string(),
            use_mp3: false,
            library_id: 1,
            nd_song_id: "nd-lxc111-song-3".to_string(),
            nd_album_id: "nd-lxc111-album-2".to_string(),
            nd_artist_id: "nd-lxc111-artist-2".to_string(),
            starred: true,
            rating: 4,
            play_count: 19,
        },
    ];

    for tr in &tracks {
        write_track_to_disk(&music_dir, tr);
    }

    let nd_db = nd_dir.join("navidrome.db");
    build_navidrome_db(
        &nd_db,
        &NavidromeDbSpec {
            libraries: &[(1, "Music Library", "/music")],
            tracks: &tracks,
            password_key: DEFAULT_NAVIDROME_KEY,
            admin_password: "AdminPass123!",
            playlist_id: "pl-lxc111-manual",
            playlist_name: "LXC 111 Roadtrip",
            share_id: "sh-lxc111-1",
            include_extras: true,
        },
    );

    let music_snap = TreeSnapshot::capture(&music_dir);
    let nd_snap = TreeSnapshot::capture(&nd_dir);

    let opts = MigrationOptions {
        db_path: nd_db.to_string_lossy().into_owned(),
        switch_to_octo_mode: true,
        ..Default::default()
    };

    let preview = inspect_navidrome_db_with_music_folder(&opts, Some(&music_dir)).expect("preflight inspect");
    let pf = preview.music_files.expect("music_files preflight");
    assert_eq!(pf.status, MusicFilesStatus::Verified);
    assert_eq!(pf.found_count, 3);
    assert!(!pf.do_not_delete_source_warning);
    music_snap.assert_unchanged(&music_dir, "lxc111 preflight");
    nd_snap.assert_unchanged(&nd_dir, "lxc111 preflight");
    assert_no_sqlite_sidecars(&nd_dir, "lxc111 preflight");

    let state = build_test_state(&config_dir, &music_dir);
    assert!(state.own_library.live_store().is_none());

    let report1 = run_navidrome_migration(&state, &opts)
        .await
        .expect("pre-scan navidrome migration");
    assert_eq!(report1.pending_aliases_queued, 7);
    assert_eq!(report1.aliases_recorded, 0);
    assert_eq!(
        state.user_data.list_unbound_source_aliases().await.unwrap().len(),
        7
    );
    music_snap.assert_unchanged(&music_dir, "lxc111 migrate 1");
    nd_snap.assert_unchanged(&nd_dir, "lxc111 migrate 1");
    assert_no_sqlite_sidecars(&nd_dir, "lxc111 migrate 1");

    let runner = start_own_library_and_wait(&state, 3).await;
    music_snap.assert_unchanged(&music_dir, "lxc111 scan");

    let outcome = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("reconcile pending aliases");
    assert_eq!(outcome.songs_bound, 3);
    assert_eq!(outcome.albums_bound, 2);
    assert_eq!(outcome.artists_bound, 2);
    assert_eq!(outcome.aliases_written, 7);
    assert_eq!(outcome.rekey.annotations_rekeyed, 7);
    assert_eq!(outcome.rekey.playlist_entries_rekeyed, 3);
    assert_eq!(outcome.rekey.bookmarks_rekeyed, 1);
    assert_eq!(outcome.rekey.play_queues_rekeyed, 1);
    assert_eq!(outcome.rekey.shares_rekeyed, 1);
    assert!(
        state
            .user_data
            .list_unbound_source_aliases()
            .await
            .unwrap()
            .is_empty()
    );

    let lib_store = state.own_library.live_store().expect("live library store");
    let canonical = load_canonical_maps(&lib_store).await;
    assert_aliases_in_library(&lib_store, &tracks, "lxc111").await;

    let octo_song_1 = canonical.song_id_for(&tracks[0].rel_path);
    let octo_song_2 = canonical.song_id_for(&tracks[1].rel_path);
    let octo_song_3 = canonical.song_id_for(&tracks[2].rel_path);
    let octo_album_1 = canonical.album_id_for("Kid A");
    let octo_album_2 = canonical.album_id_for("Caf\u{00e9}");
    let octo_artist_1 = canonical.artist_id_for("Radiohead");
    let octo_artist_2 = canonical.artist_id_for("Bj\u{00f6}rk");

    let song_anns = state
        .user_data
        .annotations_map("brandon", ItemType::Song)
        .await
        .unwrap();
    assert_eq!(song_anns.len(), 3);
    assert_eq!(song_anns.get(&octo_song_1).expect("song 1").play_count, 37);
    assert_eq!(song_anns.get(&octo_song_2).expect("song 2").play_count, 54);
    assert_eq!(song_anns.get(&octo_song_3).expect("song 3").play_count, 19);
    assert!(!song_anns.contains_key("nd-lxc111-song-1"));
    assert!(!song_anns.contains_key("nd-lxc111-song-2"));
    assert!(!song_anns.contains_key("nd-lxc111-song-3"));

    let album_anns = state
        .user_data
        .annotations_map("brandon", ItemType::Album)
        .await
        .unwrap();
    assert_eq!(album_anns.len(), 2);
    assert_eq!(album_anns.get(&octo_album_1).expect("album 1").rating, 4);
    assert_eq!(album_anns.get(&octo_album_2).expect("album 2").rating, 4);

    let artist_anns = state
        .user_data
        .annotations_map("brandon", ItemType::Artist)
        .await
        .unwrap();
    assert_eq!(artist_anns.len(), 2);
    assert_eq!(artist_anns.get(&octo_artist_1).expect("artist 1").rating, 5);
    assert_eq!(artist_anns.get(&octo_artist_2).expect("artist 2").rating, 5);

    let pl = state
        .user_data
        .get_playlist("pl-lxc111-manual")
        .await
        .unwrap()
        .expect("manual playlist");
    assert_eq!(
        pl.song_ids,
        vec![octo_song_1.clone(), octo_song_2.clone(), octo_song_3.clone()]
    );

    let bms = state.user_data.list_bookmarks("brandon").await.unwrap();
    assert_eq!(bms.len(), 1);
    assert_eq!(bms[0].song_id, octo_song_2);

    let pq = state
        .user_data
        .get_play_queue("brandon")
        .await
        .unwrap()
        .expect("play queue");
    assert_eq!(pq.current_id.as_deref(), Some(octo_song_3.as_str()));
    assert_eq!(
        pq.song_ids,
        vec![octo_song_1.clone(), octo_song_2.clone(), octo_song_3.clone()]
    );

    let share = state
        .user_data
        .get_share("sh-lxc111-1")
        .await
        .unwrap()
        .expect("share");
    assert_eq!(share.entry_ids, vec![octo_song_1.clone(), octo_song_2.clone()]);

    let report2 = run_navidrome_migration(&state, &opts)
        .await
        .expect("idempotent rerun");
    assert_eq!(report2.users_created, 0);
    assert_eq!(report2.playlists_imported, 0);
    assert_eq!(report2.shares_imported, 0);
    let reconcile2 = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("idempotent reconcile 2");
    assert_eq!(reconcile2.songs_bound, 0);
    assert_eq!(reconcile2.albums_bound, 0);
    assert_eq!(reconcile2.artists_bound, 0);
    assert_eq!(reconcile2.aliases_written, 0);

    let pl_after = state
        .user_data
        .get_playlist("pl-lxc111-manual")
        .await
        .unwrap()
        .expect("playlist after rerun");
    assert_eq!(pl_after.song_ids.len(), 3);
    let song_anns_after = state
        .user_data
        .annotations_map("brandon", ItemType::Song)
        .await
        .unwrap();
    assert_eq!(song_anns_after.len(), 3);
    assert_eq!(song_anns_after.get(&octo_song_1).expect("s1").play_count, 37);
    assert_eq!(song_anns_after.get(&octo_song_2).expect("s2").play_count, 54);
    assert_eq!(song_anns_after.get(&octo_song_3).expect("s3").play_count, 19);

    music_snap.assert_unchanged(&music_dir, "lxc111 final");
    nd_snap.assert_unchanged(&nd_dir, "lxc111 final");
    assert_no_sqlite_sidecars(&nd_dir, "lxc111 final");

    shutdown_test_state(&state, Some(runner)).await;
}

#[tokio::test]
async fn dst_mount_drop_and_recovery_preserves_every_migrated_record() {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    let nd_dir = dir.path().join("navidrome");
    let plex_dir = dir.path().join("plex");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&music_dir).expect("create music_dir");
    fs::create_dir_all(&nd_dir).expect("create nd_dir");
    fs::create_dir_all(&plex_dir).expect("create plex_dir");
    fs::create_dir_all(&config_dir).expect("create config_dir");

    let tracks = vec![
        TrackSpec {
            rel_path: "Daft Punk/Discovery/01 Voyager.flac".to_string(),
            source_rel_path: "Daft Punk/Discovery/01 Voyager.flac".to_string(),
            title: "Voyager".to_string(),
            artist: "Daft Punk".to_string(),
            album: "Discovery".to_string(),
            album_artist: "Daft Punk".to_string(),
            nd_album_artist: "Daft Punk".to_string(),
            track_num: 1,
            year: 2001,
            isrc: "GBDUW0000067".to_string(),
            use_mp3: false,
            library_id: 1,
            nd_song_id: "nd-drop-s1".to_string(),
            nd_album_id: "nd-drop-al1".to_string(),
            nd_artist_id: "nd-drop-ar1".to_string(),
            starred: true,
            rating: 5,
            play_count: 15,
        },
        TrackSpec {
            rel_path: "Burial/Untrue/02 Archangel.flac".to_string(),
            source_rel_path: "Burial/Untrue/02 Archangel.mp3".to_string(),
            title: "Archangel".to_string(),
            artist: "Burial".to_string(),
            album: "Untrue".to_string(),
            album_artist: "Burial".to_string(),
            nd_album_artist: "Burial".to_string(),
            track_num: 2,
            year: 2007,
            isrc: "GBHDB0700002".to_string(),
            use_mp3: false,
            library_id: 1,
            nd_song_id: "nd-drop-s2".to_string(),
            nd_album_id: "nd-drop-al2".to_string(),
            nd_artist_id: "nd-drop-ar2".to_string(),
            starred: true,
            rating: 4,
            play_count: 22,
        },
        TrackSpec {
            rel_path: "Bj\u{00f6}rk/Caf\u{00e9}/03 R\u{00e9}sum\u{00e9}.flac".to_string(),
            source_rel_path: "Bjo\u{0308}rk/Cafe\u{0301}/03 Re\u{0301}sume\u{0301}.flac".to_string(),
            title: "R\u{00e9}sum\u{00e9}".to_string(),
            artist: "Bj\u{00f6}rk".to_string(),
            album: "Caf\u{00e9}".to_string(),
            album_artist: "Bj\u{00f6}rk".to_string(),
            nd_album_artist: "Bj\u{00f6}rk".to_string(),
            track_num: 3,
            year: 2004,
            isrc: "ISBJ00400003".to_string(),
            use_mp3: false,
            library_id: 1,
            nd_song_id: "nd-drop-s3".to_string(),
            nd_album_id: "nd-drop-al3".to_string(),
            nd_artist_id: "nd-drop-ar3".to_string(),
            starred: true,
            rating: 5,
            play_count: 9,
        },
    ];
    for tr in &tracks {
        write_track_to_disk(&music_dir, tr);
    }

    let nd_db = nd_dir.join("navidrome.db");
    build_navidrome_db(
        &nd_db,
        &NavidromeDbSpec {
            libraries: &[(1, "Music", "/music")],
            tracks: &tracks,
            password_key: DEFAULT_NAVIDROME_KEY,
            admin_password: "AdminPass123!",
            playlist_id: "pl-drop-nd",
            playlist_name: "FUSE Navidrome Mix",
            share_id: "sh-drop-1",
            include_extras: true,
        },
    );

    let plex_entries: Vec<PlexTrackEntry> = tracks
        .iter()
        .map(|tr| PlexTrackEntry {
            title: tr.title.clone(),
            artist: tr.artist.clone(),
            album: tr.album.clone(),
            file_path: format!("/mnt/pcloud/music/{}", tr.source_rel_path),
            duration_ms: i64::from(tr.duration_secs()) * 1000,
            rating_10: 10.0,
            view_count: tr.play_count + 11,
        })
        .collect();
    let plex_db = plex_dir.join("com.plexapp.plugins.library.db");
    build_plex_db(&plex_db, &["/mnt/pcloud/music"], "FUSE Plex Mix", &plex_entries);

    let music_snap = TreeSnapshot::capture(&music_dir);
    let nd_snap = TreeSnapshot::capture(&nd_dir);
    let plex_snap = TreeSnapshot::capture(&plex_dir);

    let state = build_test_state(&config_dir, &music_dir);
    assert!(state.own_library.live_store().is_none());

    let nd_opts = MigrationOptions {
        db_path: nd_db.to_string_lossy().into_owned(),
        switch_to_octo_mode: true,
        ..Default::default()
    };
    let nd_report = run_navidrome_migration(&state, &nd_opts)
        .await
        .expect("migrate navidrome pre-scan");
    assert_eq!(nd_report.pending_aliases_queued, 9);

    let plex_preview = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::Plex),
            target_username: Some("brandon".to_string()),
            db_path: Some(plex_db.to_string_lossy().into_owned()),
            path_prefix_from: Some("/mnt/pcloud/music".to_string()),
            path_prefix_to: Some(String::new()),
            treat_high_ratings_as_loved: true,
            ..Default::default()
        },
    )
    .await
    .expect("inspect plex pre-scan");
    let plex_report = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: plex_preview.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("migrate plex pre-scan");
    assert_eq!(plex_report.streaming_hybrid_tracks, 3);
    assert_eq!(plex_report.pending_favorites_saved, 3);

    let runner = start_own_library_and_wait(&state, 3).await;

    state
        .own_library
        .state()
        .update(|s| s.mounted = Mounted::Unproven);

    for _ in 0..5 {
        let alias_blocked =
            reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
                .await
                .expect("blocked alias reconcile");
        assert_eq!(alias_blocked.songs_bound, 0);
        assert_eq!(alias_blocked.albums_bound, 0);
        assert_eq!(alias_blocked.artists_bound, 0);
        assert_eq!(alias_blocked.aliases_written, 0);
        assert_eq!(alias_blocked.rekey, RekeyOutcome::default());

        let ext_blocked =
            reconcile_unbound_tracks_with(&state.own_library, &state.accounts, &state.user_data)
                .await
                .expect("blocked ext reconcile");
        assert_eq!(ext_blocked, 0);

        assert_eq!(
            state.user_data.list_unbound_source_aliases().await.unwrap().len(),
            9
        );
        assert_eq!(
            state
                .user_data
                .list_unbound_external_tracks()
                .await
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            state
                .user_data
                .list_pending_favorites("brandon")
                .await
                .unwrap()
                .len(),
            3
        );
    }

    state.own_library.state().update(|s| s.mounted = Mounted::Proven);

    let alias_recovered =
        reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
            .await
            .expect("recovered alias reconcile");
    assert_eq!(alias_recovered.songs_bound, 3);
    assert_eq!(alias_recovered.albums_bound, 3);
    assert_eq!(alias_recovered.artists_bound, 3);
    assert_eq!(alias_recovered.aliases_written, 9);

    let ext_recovered = reconcile_unbound_tracks_with(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("recovered ext reconcile");
    assert_eq!(ext_recovered, 3);

    assert!(
        state
            .user_data
            .list_unbound_source_aliases()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        state
            .user_data
            .list_unbound_external_tracks()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        state
            .user_data
            .list_pending_favorites("brandon")
            .await
            .unwrap()
            .is_empty()
    );

    let lib_store = state.own_library.live_store().expect("live library store");
    let canonical = load_canonical_maps(&lib_store).await;
    assert_aliases_in_library(&lib_store, &tracks, "mount_drop_recovery").await;

    let expected_ids: Vec<String> = tracks
        .iter()
        .map(|tr| canonical.song_id_for(&tr.rel_path))
        .collect();
    let song_anns = state
        .user_data
        .annotations_map("brandon", ItemType::Song)
        .await
        .unwrap();
    for (tr, octo_id) in tracks.iter().zip(&expected_ids) {
        let ann = song_anns.get(octo_id).expect("recovered merged annotation");
        assert!(ann.starred);
        assert_eq!(ann.rating, tr.rating);
        assert_eq!(ann.play_count, tr.play_count + 11);
    }

    let all_pls = state
        .user_data
        .list_visible_playlists("brandon", Some("brandon"))
        .await
        .unwrap();
    let nd_pl = all_pls
        .iter()
        .find(|p| p.id == "pl-drop-nd")
        .expect("Navidrome playlist");
    assert_eq!(nd_pl.song_ids, expected_ids);
    let plex_pl = all_pls
        .iter()
        .find(|p| p.name == "FUSE Plex Mix")
        .expect("Plex playlist");
    assert_eq!(plex_pl.song_ids, expected_ids);

    music_snap.assert_unchanged(&music_dir, "mount_drop final");
    nd_snap.assert_unchanged(&nd_dir, "mount_drop final");
    plex_snap.assert_unchanged(&plex_dir, "mount_drop final");
    assert_no_sqlite_sidecars(&nd_dir, "mount_drop final");
    assert_no_sqlite_sidecars(&plex_dir, "mount_drop final");

    shutdown_test_state(&state, Some(runner)).await;
}

#[tokio::test]
async fn dst_auto_reconciler_wakes_on_own_server_state_scan_and_mount_recovery() {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    let nd_dir = dir.path().join("navidrome");
    let plex_dir = dir.path().join("plex");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&music_dir).expect("create music_dir");
    fs::create_dir_all(&nd_dir).expect("create nd_dir");
    fs::create_dir_all(&plex_dir).expect("create plex_dir");
    fs::create_dir_all(&config_dir).expect("create config_dir");

    let tracks = vec![
        TrackSpec {
            rel_path: "Daft Punk/Discovery/01 Voyager.flac".to_string(),
            source_rel_path: "Daft Punk/Discovery/01 Voyager.flac".to_string(),
            title: "Voyager".to_string(),
            artist: "Daft Punk".to_string(),
            album: "Discovery".to_string(),
            album_artist: "Daft Punk".to_string(),
            nd_album_artist: "Daft Punk".to_string(),
            track_num: 1,
            year: 2001,
            isrc: "GBDUW0000101".to_string(),
            use_mp3: false,
            library_id: 1,
            nd_song_id: "nd-auto-s1".to_string(),
            nd_album_id: "nd-auto-al1".to_string(),
            nd_artist_id: "nd-auto-ar1".to_string(),
            starred: true,
            rating: 5,
            play_count: 15,
        },
        TrackSpec {
            rel_path: "Burial/Untrue/02 Archangel.flac".to_string(),
            source_rel_path: "Burial/Untrue/02 Archangel.flac".to_string(),
            title: "Archangel".to_string(),
            artist: "Burial".to_string(),
            album: "Untrue".to_string(),
            album_artist: "Burial".to_string(),
            nd_album_artist: "Burial".to_string(),
            track_num: 2,
            year: 2007,
            isrc: "GBHDB0700102".to_string(),
            use_mp3: false,
            library_id: 1,
            nd_song_id: "nd-auto-s2".to_string(),
            nd_album_id: "nd-auto-al2".to_string(),
            nd_artist_id: "nd-auto-ar2".to_string(),
            starred: true,
            rating: 4,
            play_count: 20,
        },
    ];
    for tr in &tracks {
        write_track_to_disk(&music_dir, tr);
    }

    let nd_db = nd_dir.join("navidrome.db");
    build_navidrome_db(
        &nd_db,
        &NavidromeDbSpec {
            libraries: &[(1, "Music", "/music")],
            tracks: &tracks,
            password_key: DEFAULT_NAVIDROME_KEY,
            admin_password: "AdminPass123!",
            playlist_id: "pl-auto-nd",
            playlist_name: "Auto Wake ND Mix",
            share_id: "sh-auto-1",
            include_extras: true,
        },
    );

    let plex_entries: Vec<PlexTrackEntry> = tracks
        .iter()
        .map(|tr| PlexTrackEntry {
            title: tr.title.clone(),
            artist: tr.artist.clone(),
            album: tr.album.clone(),
            file_path: format!("/data/plex-music/{}", tr.rel_path),
            duration_ms: i64::from(tr.duration_secs()) * 1000,
            rating_10: 10.0,
            view_count: tr.play_count + 11,
        })
        .collect();
    let plex_db = plex_dir.join("com.plexapp.plugins.library.db");
    build_plex_db(
        &plex_db,
        &["/data/plex-music"],
        "Auto Wake Plex Mix",
        &plex_entries,
    );

    let state = build_test_state(&config_dir, &music_dir);
    assert!(state.own_library.live_store().is_none());

    #[allow(
        clippy::disallowed_types,
        reason = "DST test drives the real migration auto-reconciler wake loop"
    )]
    let trickle_notify = Arc::new(tokio::sync::Notify::new());
    let rec_stop = CancellationToken::new();
    let rec_handle = tokio::spawn(drive_migration_reconciler_loop(
        Arc::clone(&state.own_library),
        Arc::clone(&state.accounts),
        Arc::clone(&state.user_data),
        Arc::clone(&trickle_notify),
        rec_stop.clone(),
        Duration::from_millis(20),
    ));

    let nd_opts = MigrationOptions {
        db_path: nd_db.to_string_lossy().into_owned(),
        switch_to_octo_mode: true,
        ..Default::default()
    };
    let nd_report = run_navidrome_migration(&state, &nd_opts)
        .await
        .expect("migrate navidrome before own library start");
    assert_eq!(nd_report.pending_aliases_queued, 6);
    assert_eq!(nd_report.aliases_recorded, 0);

    let plex_preview = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::Plex),
            target_username: Some("brandon".to_string()),
            db_path: Some(plex_db.to_string_lossy().into_owned()),
            path_prefix_from: Some("/data/plex-music".to_string()),
            path_prefix_to: Some(String::new()),
            treat_high_ratings_as_loved: true,
            ..Default::default()
        },
    )
    .await
    .expect("inspect plex before own library start");
    let plex_report = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: plex_preview.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("migrate plex before own library start");
    assert_eq!(plex_report.streaming_hybrid_tracks, 2);

    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        state.user_data.list_unbound_source_aliases().await.unwrap().len(),
        6
    );
    assert_eq!(
        state
            .user_data
            .list_unbound_external_tracks()
            .await
            .unwrap()
            .len(),
        2
    );

    let runner = start_own_library_and_wait(&state, 2).await;

    let initial_bound = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let aliases = state.user_data.list_unbound_source_aliases().await.unwrap();
            let exts = state.user_data.list_unbound_external_tracks().await.unwrap();
            if aliases.is_empty() && exts.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        initial_bound.is_ok(),
        "background auto-reconciler did not wake via own_library.state() after initial scan"
    );

    let lib_store = state.own_library.live_store().expect("live store");
    let canonical = load_canonical_maps(&lib_store).await;
    assert_aliases_in_library(&lib_store, &tracks, "auto_reconciler_initial").await;
    let octo_song_1 = canonical.song_id_for(&tracks[0].rel_path);
    let octo_song_2 = canonical.song_id_for(&tracks[1].rel_path);
    let expected_ids = vec![octo_song_1.clone(), octo_song_2.clone()];

    let nd_pl = state
        .user_data
        .get_playlist("pl-auto-nd")
        .await
        .unwrap()
        .expect("navidrome playlist");
    assert_eq!(nd_pl.song_ids, expected_ids);

    let all_pls = state
        .user_data
        .list_visible_playlists("brandon", Some("brandon"))
        .await
        .unwrap();
    let plex_pl = all_pls
        .iter()
        .find(|p| p.name == "Auto Wake Plex Mix")
        .expect("plex playlist");
    assert_eq!(plex_pl.song_ids, expected_ids);

    let ann_1 = state
        .user_data
        .get_annotation("brandon", ItemType::Song, &octo_song_1)
        .await
        .unwrap()
        .expect("merged song 1 annotation");
    assert!(ann_1.starred);
    assert_eq!(ann_1.play_count, tracks[0].play_count + 11);

    state
        .own_library
        .state()
        .update(|s| s.mounted = Mounted::Unproven);
    tokio::time::sleep(Duration::from_millis(80)).await;

    state
        .user_data
        .upsert_pending_source_aliases(&[PendingSourceAliasRecord {
            source_kind: "navidrome".to_string(),
            item_type: ItemType::Song,
            source_id: "nd-auto-recovery-s1".to_string(),
            library_id: 1,
            rel_path: tracks[0].rel_path.clone(),
            title: tracks[0].title.clone(),
            artist: tracks[0].artist.clone(),
            album: tracks[0].album.clone(),
            duration_secs: Some(tracks[0].duration_secs()),
            bound_id: None,
            bound_utc: None,
            created_utc: "2026-12-10T00:00:00Z".to_string(),
        }])
        .await
        .unwrap();
    state
        .user_data
        .upsert_annotations_batch(
            "brandon",
            ItemType::Song,
            &[UserAnnotation {
                item_id: "nd-auto-recovery-s1".to_string(),
                starred: true,
                starred_utc: Some("2026-12-01T00:00:00Z".to_string()),
                rating: 5,
                play_count: 99,
                last_played_utc: Some("2026-12-10T00:00:00Z".to_string()),
            }],
        )
        .await
        .unwrap();
    state
        .user_data
        .upsert_external_tracks(&[ExternalTrackRecord {
            ext_id: "ext-auto-recovery-s2".to_string(),
            track_key: "key-auto-recovery-s2".to_string(),
            title: tracks[1].title.clone(),
            artist: tracks[1].artist.clone(),
            album: tracks[1].album.clone(),
            duration_secs: Some(tracks[1].duration_secs()),
            isrc: None,
            spotify_uri: None,
            youtube_video_id: None,
            source_kind: "plex".to_string(),
            bound_song_id: None,
            bound_utc: None,
            created_utc: "2026-12-10T00:00:00Z".to_string(),
            source_path: Some(format!("/data/plex-music/{}", tracks[1].rel_path)),
            source_roots_json: Some(r#"["/data/plex-music"]"#.to_string()),
            path_prefix_from: Some("/data/plex-music".to_string()),
            path_prefix_to: Some(String::new()),
        }])
        .await
        .unwrap();
    state
        .user_data
        .upsert_pending_annotation(
            "brandon",
            "ext-auto-recovery-s2",
            true,
            5,
            88,
            Some("2026-12-01T00:00:00Z"),
            Some("2026-12-10T00:00:00Z"),
        )
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        state.user_data.list_unbound_source_aliases().await.unwrap().len(),
        1
    );
    assert_eq!(
        state
            .user_data
            .list_unbound_external_tracks()
            .await
            .unwrap()
            .len(),
        1
    );

    state.own_library.state().update(|s| s.mounted = Mounted::Proven);

    let recovery_bound = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let aliases = state.user_data.list_unbound_source_aliases().await.unwrap();
            let exts = state.user_data.list_unbound_external_tracks().await.unwrap();
            if aliases.is_empty() && exts.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        recovery_bound.is_ok(),
        "background auto-reconciler did not auto-wake on Mounted::Unproven -> Mounted::Proven"
    );

    let recovered_ann_1 = state
        .user_data
        .get_annotation("brandon", ItemType::Song, &octo_song_1)
        .await
        .unwrap()
        .expect("recovered song 1 annotation");
    assert_eq!(recovered_ann_1.play_count, 99);

    let recovered_ann_2 = state
        .user_data
        .get_annotation("brandon", ItemType::Song, &octo_song_2)
        .await
        .unwrap()
        .expect("recovered song 2 annotation");
    assert_eq!(recovered_ann_2.play_count, 88);
    assert!(
        state
            .user_data
            .list_pending_favorites("brandon")
            .await
            .unwrap()
            .is_empty()
    );

    rec_stop.cancel();
    let _ = rec_handle.await;
    shutdown_test_state(&state, Some(runner)).await;
}

#[tokio::test]
async fn dst_private_family_library_never_steals_shared_user_alias() {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&music_dir).expect("create music_dir");
    fs::create_dir_all(&config_dir).expect("create config_dir");

    let state = build_test_state(&config_dir, &music_dir);
    state.accounts.open_store().await.unwrap();
    state.user_data.open_store().await.unwrap();

    state
        .accounts
        .create_user(CreateUserInput {
            username: "alice".to_string(),
            password: "AlicePass123!".to_string(),
            display_name: "Alice".to_string(),
            email: "alice@octo.local".to_string(),
            is_admin: true,
            roles: UserRoles::default(),
            library_ids: vec![1, 2],
        })
        .await
        .expect("create alice");
    state
        .accounts
        .create_user(CreateUserInput {
            username: "bob".to_string(),
            password: "BobPass123!".to_string(),
            display_name: "Bob".to_string(),
            email: "bob@octo.local".to_string(),
            is_admin: false,
            roles: UserRoles::default(),
            library_ids: vec![1],
        })
        .await
        .expect("create bob");

    let stop = CancellationToken::new();
    let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
    tokio::time::timeout(
        Duration::from_secs(20),
        state
            .own_library
            .state()
            .wait_for(|s| s.store == StoreState::Open && s.last_pass.is_some() && s.pass.is_none()),
    )
    .await
    .expect("own library initializes empty library 1");

    let track = TrackSpec {
        rel_path: "Radiohead/Kid A/01 Idioteque.flac".to_string(),
        source_rel_path: "Radiohead/Kid A/01 Idioteque.flac".to_string(),
        title: "Idioteque".to_string(),
        artist: "Radiohead".to_string(),
        album: "Kid A".to_string(),
        album_artist: "Radiohead".to_string(),
        nd_album_artist: "Radiohead".to_string(),
        track_num: 1,
        year: 2000,
        isrc: "GBAYE0000901".to_string(),
        use_mp3: false,
        library_id: 1,
        nd_song_id: "nd-shared-song-path".to_string(),
        nd_album_id: "nd-shared-album-1".to_string(),
        nd_artist_id: "nd-shared-artist-1".to_string(),
        starred: true,
        rating: 5,
        play_count: 42,
    };

    let lib_store = state.own_library.live_store().expect("live library store");
    let priv_rel = track.rel_path.clone();
    let priv_dur = f64::from(track.duration_secs());
    let (priv_song_sk, priv_album_ak): (i64, i64) = lib_store
        .write(move |tx| {
            tx.execute(
                "INSERT OR IGNORE INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                 VALUES (2, 2, x'', 'Alice Private', ?1, 1000)",
                params![b"/alice-private".as_slice()],
            )?;
            tx.execute(
                "INSERT INTO folder (id, lib, rel_path, mtime_ns) VALUES ('fl-priv-2', 2, x'', 1000)",
                [],
            )?;
            let fk = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO artist (id, name_key, name, created_utc, updated_utc)
                 VALUES ('octo-priv-artist-1', 'radiohead', 'Radiohead', 1000, 1000)",
                [],
            )?;
            let rk = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO album (id, lib, rule, name, album_artist_id, album_artist, song_count, created_utc, updated_utc)
                 VALUES ('octo-priv-album-1', 2, 'default', 'Kid A', 'octo-priv-artist-1', 'Radiohead', 1, 1000, 1000)",
                [],
            )?;
            let ak = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO song (
                    id, id_source, lib, folder_fk, album_fk, rel_path, last_rel_path,
                    size, birth_utc, title, album, album_id, artist, artist_id,
                    album_artist, album_artist_id, track_number, disc_number,
                    year, genre, duration, bit_rate, sample_rate, channels, suffix,
                    created_utc, created_source, updated_utc
                ) VALUES (
                    'octo-priv-song-1', 'minted', 2, ?1, ?2, ?3, ?3,
                    128, 1000, 'Idioteque', 'Kid A', 'octo-priv-album-1', 'Radiohead', 'octo-priv-artist-1',
                    'Radiohead', 'octo-priv-artist-1', 1, 1,
                    2000, 'Electronic', ?4, 1411, 44100, 2, 'flac',
                    1000, 'first-sight', 1000
                )",
                params![fk, ak, priv_rel.as_bytes(), priv_dur],
            )?;
            let sk = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO song_artist (sk, rk, role, sub_role, position)
                 VALUES (?1, ?2, 'artist', '', 0)",
                params![sk, rk],
            )?;
            Ok((sk, ak))
        })
        .await
        .expect("seed private library 2");

    state
        .user_data
        .upsert_pending_source_aliases(&[
            PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Song,
                source_id: "nd-shared-song-path".to_string(),
                library_id: 1,
                rel_path: track.rel_path.clone(),
                title: track.title.clone(),
                artist: track.artist.clone(),
                album: track.album.clone(),
                duration_secs: Some(track.duration_secs()),
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
            PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Song,
                source_id: "nd-shared-song-meta".to_string(),
                library_id: 1,
                rel_path: "legacy/different-layout/track.mp3".to_string(),
                title: track.title.clone(),
                artist: track.artist.clone(),
                album: track.album.clone(),
                duration_secs: Some(track.duration_secs()),
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
            PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Album,
                source_id: "nd-shared-album-1".to_string(),
                library_id: 1,
                rel_path: String::new(),
                title: track.album.clone(),
                artist: track.artist.clone(),
                album: track.album.clone(),
                duration_secs: None,
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
            PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Artist,
                source_id: "nd-shared-artist-1".to_string(),
                library_id: 1,
                rel_path: String::new(),
                title: String::new(),
                artist: track.artist.clone(),
                album: String::new(),
                duration_secs: None,
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
        ])
        .await
        .unwrap();

    let bob_pl = state
        .user_data
        .create_manual_playlist(
            "bob",
            "Bob Shared Mix",
            "",
            false,
            vec![
                "nd-shared-song-path".to_string(),
                "nd-shared-song-meta".to_string(),
            ],
        )
        .await
        .expect("create bob playlist");
    state
        .user_data
        .upsert_annotations_batch(
            "bob",
            ItemType::Song,
            &[
                UserAnnotation {
                    item_id: "nd-shared-song-path".to_string(),
                    starred: true,
                    starred_utc: Some("2026-12-01T00:00:00Z".to_string()),
                    rating: 5,
                    play_count: 42,
                    last_played_utc: None,
                },
                UserAnnotation {
                    item_id: "nd-shared-song-meta".to_string(),
                    starred: true,
                    starred_utc: Some("2026-12-02T00:00:00Z".to_string()),
                    rating: 4,
                    play_count: 17,
                    last_played_utc: None,
                },
            ],
        )
        .await
        .unwrap();
    state
        .user_data
        .upsert_annotations_batch(
            "bob",
            ItemType::Album,
            &[UserAnnotation {
                item_id: "nd-shared-album-1".to_string(),
                starred: true,
                starred_utc: None,
                rating: 5,
                play_count: 10,
                last_played_utc: None,
            }],
        )
        .await
        .unwrap();
    state
        .user_data
        .upsert_annotations_batch(
            "bob",
            ItemType::Artist,
            &[UserAnnotation {
                item_id: "nd-shared-artist-1".to_string(),
                starred: true,
                starred_utc: None,
                rating: 5,
                play_count: 55,
                last_played_utc: None,
            }],
        )
        .await
        .unwrap();

    let blocked = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("reconcile while library 1 unscanned");
    assert_eq!(blocked.songs_bound, 0);
    assert_eq!(blocked.albums_bound, 0);
    assert_eq!(blocked.artists_bound, 0);
    assert_eq!(blocked.aliases_written, 0);
    assert_eq!(blocked.rekey, RekeyOutcome::default());
    assert_eq!(
        state.user_data.list_unbound_source_aliases().await.unwrap().len(),
        4
    );

    let bob_pl_blocked = state
        .user_data
        .get_playlist(&bob_pl.id)
        .await
        .unwrap()
        .expect("bob playlist");
    assert_eq!(
        bob_pl_blocked.song_ids,
        vec![
            "nd-shared-song-path".to_string(),
            "nd-shared-song-meta".to_string()
        ]
    );
    assert!(
        state
            .user_data
            .get_annotation("bob", ItemType::Song, "octo-priv-song-1")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        state
            .user_data
            .get_annotation("bob", ItemType::Album, "octo-priv-album-1")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        state
            .user_data
            .get_annotation("bob", ItemType::Artist, "octo-priv-artist-1")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        state
            .user_data
            .get_annotation("bob", ItemType::Song, "nd-shared-song-path")
            .await
            .unwrap()
            .expect("bob song annotation intact")
            .play_count,
        42
    );

    write_track_to_disk(&music_dir, &track);
    let prev_pass = state.own_library.state().get().last_pass.as_ref().map(|p| p.pass);
    state.own_library.scan(true).expect("trigger library 1 scan");
    tokio::time::timeout(
        Duration::from_secs(20),
        state
            .own_library
            .state()
            .wait_for(|s| s.pass.is_none() && s.last_pass.as_ref().map(|p| p.pass) != prev_pass),
    )
    .await
    .expect("library 1 scan finishes");

    let (lib1_song_sk, lib1_song_id, lib1_album_ak, lib1_album_id): (i64, String, i64, String) = lib_store
        .read(|conn| {
            let (sk, sid): (i64, String) = conn.query_row(
                "SELECT sk, id FROM song WHERE lib = 1 AND rel_path IS NOT NULL LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let (ak, aid): (i64, String) = conn.query_row(
                "SELECT ak, id FROM album WHERE lib = 1 AND missing_since IS NULL LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((sk, sid, ak, aid))
        })
        .await
        .expect("read library 1 canonical rows");
    assert_ne!(lib1_song_sk, priv_song_sk);
    assert_ne!(lib1_song_id, "octo-priv-song-1");
    assert_ne!(lib1_album_ak, priv_album_ak);
    assert_ne!(lib1_album_id, "octo-priv-album-1");

    let bound = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
        .await
        .expect("reconcile after library 1 scan");
    assert_eq!(bound.songs_bound, 2);
    assert_eq!(bound.albums_bound, 1);
    assert_eq!(bound.artists_bound, 1);
    assert_eq!(bound.aliases_written, 4);
    assert!(
        state
            .user_data
            .list_unbound_source_aliases()
            .await
            .unwrap()
            .is_empty()
    );

    let (path_alias_sk, meta_alias_sk, album_alias_ak): (i64, i64, i64) = lib_store
        .read(|conn| {
            Ok((
                conn.query_row(
                    "SELECT sk FROM song_alias WHERE id = 'nd-shared-song-path'",
                    [],
                    |r| r.get(0),
                )?,
                conn.query_row(
                    "SELECT sk FROM song_alias WHERE id = 'nd-shared-song-meta'",
                    [],
                    |r| r.get(0),
                )?,
                conn.query_row(
                    "SELECT ak FROM album_alias WHERE id = 'nd-shared-album-1'",
                    [],
                    |r| r.get(0),
                )?,
            ))
        })
        .await
        .expect("read alias targets");
    assert_eq!(path_alias_sk, lib1_song_sk);
    assert_eq!(meta_alias_sk, lib1_song_sk);
    assert_eq!(album_alias_ak, lib1_album_ak);

    let bob_pl_after = state
        .user_data
        .get_playlist(&bob_pl.id)
        .await
        .unwrap()
        .expect("bob playlist after bind");
    assert_eq!(bob_pl_after.song_ids, vec![lib1_song_id.clone()]);

    let bob_song_ann = state
        .user_data
        .get_annotation("bob", ItemType::Song, &lib1_song_id)
        .await
        .unwrap()
        .expect("bob song annotation on library 1");
    assert_eq!(bob_song_ann.play_count, 42);
    assert_eq!(bob_song_ann.rating, 5);
    assert!(
        state
            .user_data
            .get_annotation("bob", ItemType::Song, "octo-priv-song-1")
            .await
            .unwrap()
            .is_none()
    );

    let bob_album_ann = state
        .user_data
        .get_annotation("bob", ItemType::Album, &lib1_album_id)
        .await
        .unwrap()
        .expect("bob album annotation on library 1");
    assert_eq!(bob_album_ann.play_count, 10);
    assert!(
        state
            .user_data
            .get_annotation("bob", ItemType::Album, "octo-priv-album-1")
            .await
            .unwrap()
            .is_none()
    );

    shutdown_test_state(&state, Some((stop, runner))).await;
}
