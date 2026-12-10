//! Long-Horizon Own-Server Memory, FD, and Table-Plateau DST.
//!
//! Default `cargo test` runs a fast 500-op deterministic smoke (`OCTO_SOAK_OPS=500`).
//! EPYC marathon certification runs 10,000 ops single-threaded (`OCTO_SOAK_OPS=10000`) and
//! measures Linux `/proc/self/status` `VmRSS` and `/proc/self/fd` count after 20% warmup versus
//! end-of-soak to prove a flat memory/FD plateau with zero leaks.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use octo::app::AppState;
use octo::services::common::music_folder::MusicFolder;
use octo::services::gate::check::{
    CheckVerdict, GateOptions, PlacementGate, TargetChecker,
};
use octo::services::gate::gated_fs::{HandleTracker, RootDir, Target};
use octo::services::gate::tag_journal::{FileTagJournal, Step as JournalStep, TagIntent, TagJournal, Tier};
use octo::services::gate::{GateParts, Locks, RootSpawner};
use octo::services::library::own_library_api::LibraryStore;
use octo::services::library_server::cover::{
    MAX_CONCURRENT_COVER_EXTRACTS, available_cover_extract_permits, extract_cover,
};
use octo::services::library_server::query::{CoverTarget, LibraryQuery, LibraryScope};
use octo::services::manage::io::{Also, Expanded, FileOutcome, FileTask, Place, RunIo, SongAt};
use octo::services::manage::ledger::{run_kind, run_state};
use octo::services::manage::runs::{EngineParts, RunEngine, SongRun};
use octo::services::manage::service::ManageClock;
use octo::services::manage::tag_write::TagValues;
use octo::services::manage::wanted_hearts::{HELD_TTL, LiveHeartCheck, MAX_HELD_HEARTS};
use octo::services::manage::worker::Step as WorkerStep;
use octo::services::own_library::carry::{CarryWake, CarryWorker, HISTORY_RETENTION_MS};
use octo::services::own_library::clock::Clock as OwnClock;
use octo::services::own_library::id_moves::Origin;
use octo::services::own_library::meta;
use octo::services::own_library::report::Held;
use octo::services::own_library::root_change::PARKED_LIBRARIES;
use octo::services::own_library::scanner::{ReaderSet, reread_candidates};
use octo::services::own_library::service::{Extracting, Mode, OwnLibraryService, Seams, ServiceParts};
use octo::services::own_library::skips::SkipRules;
use octo::services::user_data::{
    ItemType, MigrationJobItemError, MigrationJobRecord, UserDataService, format_utc,
};
use octo_core::common::Clock as UtcClock;
use octo_core::settings::{AppSettings, ServerMode, SettingsStore};
use octo_library::LibPath;
use octo_library::derive::NavidromeDeriver;
use octo_library::extract::RustExtractor;
use octo_library::rules::{LibraryRules, NavidromeSettings, table_for};
use octo_media::cover::cover_image;
use octo_media::tags::{TagFile, embed_cover};
use octo_store::Store;
use rusqlite::params;
use serde_json::json;
use tokio_util::sync::CancellationToken;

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
}

struct SoakClock {
    now_ms: AtomicI64,
}

impl SoakClock {
    fn new(start_ms: i64) -> Arc<Self> {
        Arc::new(Self {
            now_ms: AtomicI64::new(start_ms),
        })
    }

    fn advance_ms(&self, delta_ms: i64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }

    fn current_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    fn to_utc_clock(self: &Arc<Self>) -> UtcClock {
        let clock = Arc::clone(self);
        UtcClock::new(move || {
            DateTime::<Utc>::from_timestamp_millis(clock.current_ms()).unwrap_or_else(Utc::now)
        })
    }
}

impl OwnClock for SoakClock {
    fn now_ms(&self) -> i64 {
        self.current_ms()
    }
}

impl ManageClock for SoakClock {
    fn now_ms(&self) -> i64 {
        self.current_ms()
    }

    fn wait(&self, _for_ms: u64, stop: &CancellationToken) -> bool {
        !stop.is_cancelled()
    }
}

struct OpenChecker {
    music: PathBuf,
    pool: PathBuf,
}

#[async_trait]
impl TargetChecker for OpenChecker {
    fn root_path(&self, target: Target) -> PathBuf {
        match target {
            Target::MusicRoot => self.music.clone(),
            Target::Pool => self.pool.clone(),
        }
    }

    async fn check_target(
        &self,
        _target: Target,
        root: &Path,
        tracker: Option<Arc<HandleTracker>>,
    ) -> CheckVerdict {
        let opened = match tracker {
            Some(t) => RootDir::open_tracked(root, t),
            None => RootDir::open(root),
        };
        match opened {
            Ok(dir) => CheckVerdict::Pass {
                root: root.to_path_buf(),
                root_dir: Arc::new(dir),
                ensure_top_dirs: Vec::new(),
            },
            Err(err) => CheckVerdict::Wait {
                root: root.to_path_buf(),
                line: err.to_string(),
                ask_proof: false,
            },
        }
    }
}

struct SoakRunIo {
    root: PathBuf,
}

#[async_trait]
impl RunIo for SoakRunIo {
    fn root_of(&self, lib: i64) -> Option<PathBuf> {
        (lib == 1).then(|| self.root.clone())
    }

    async fn expand(&self, songs: Vec<SongAt>, _groups: bool) -> Vec<Expanded> {
        songs.into_iter().map(Expanded::Song).collect()
    }

    async fn work(&self, _task: FileTask) -> FileOutcome {
        FileOutcome::Done {
            changed: true,
            before: Some(json!({"album": "Soak Alpha"})),
            after: Some(json!({"album": "Soak Beta"})),
            message: None,
            trash: None,
        }
    }

    async fn commit_batch(
        &self,
        _lib: i64,
        _held: Vec<Held>,
        _origin: Origin,
        _also: Also,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn settle(&self, _run: &str, _pks: &[i64]) {}

    async fn recover(&self) {}

    async fn read_now(&self, _abs: PathBuf) -> Result<TagValues, String> {
        Ok(TagValues::default())
    }

    async fn purge(&self, _place: Place, _trash: LibPath, _song_id: Option<String>) -> Result<(), String> {
        Ok(())
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "ServiceParts::kick requires Arc<tokio::sync::Notify>"
)]
fn build_own_library(
    settings: Arc<SettingsStore>,
    config_dir: PathBuf,
    music_dir: PathBuf,
    pool_dir: PathBuf,
    clock: Arc<SoakClock>,
    stopping: CancellationToken,
) -> Arc<OwnLibraryService> {
    let locks = Locks::new();
    let spawner = RootSpawner::new(locks.clone(), stopping.clone());
    let music_folder = MusicFolder::new(&settings);
    let music_for_seam = music_dir.clone();
    let checker = Arc::new(OpenChecker {
        music: music_dir,
        pool: pool_dir,
    });
    let gate = PlacementGate::with_options(
        Arc::clone(&settings),
        music_folder.clone(),
        locks.clone(),
        spawner.clone(),
        stopping,
        GateOptions {
            checker: Some(checker),
            ..Default::default()
        },
    );
    let mut seams = Seams::real();
    seams.mode = Mode::Octo;
    seams.folder_known = true;
    seams.music_root = Some(Arc::new(move || Some(music_for_seam.clone())));
    seams.clock = clock;
    seams.extractor = Arc::new(|| {
        let rust = RustExtractor::new(None);
        let stop = Arc::clone(&rust);
        Extracting {
            extractor: rust,
            shutdown: Arc::new(move || stop.shutdown()),
        }
    });

    OwnLibraryService::new(ServiceParts {
        settings,
        config_dir,
        navidrome: None,
        reserved: Arc::new(|_| false),
        kick: Arc::new(tokio::sync::Notify::new()),
        music_folder,
        gate: GateParts::new(gate, locks, spawner),
        seams,
    })
}

#[cfg(target_os = "linux")]
fn read_rss_kb_and_fds() -> (u64, usize) {
    let status = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    let rss_kb = status
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("VmRSS:")?.trim();
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })
        .expect("VmRSS line in /proc/self/status");
    let fds = fs::read_dir("/proc/self/fd")
        .expect("read /proc/self/fd")
        .count();
    (rss_kb, fds)
}

#[cfg(not(target_os = "linux"))]
fn read_rss_kb_and_fds() -> (u64, usize) {
    (0, 0)
}

fn seed_library_fixtures(music_dir: &Path, count: usize) -> (Vec<PathBuf>, PathBuf) {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let tag_input = repo_root.join("docs/rust-migration/fixtures/tags/input");
    let flac_bytes = fs::read(tag_input.join("input.flac")).expect("input.flac");
    let cover_bytes = fs::read(tag_input.join("cover.png")).expect("cover.png");
    let cover_mime = cover_image::mime_type(&cover_bytes).to_string();

    let album_dir = music_dir.join("SoakArtist/SoakAlbum");
    fs::create_dir_all(&album_dir).expect("album dir");
    fs::write(album_dir.join("cover.png"), &cover_bytes).expect("write sidecar cover");

    let mut paths = Vec::with_capacity(count);
    for i in 0..count {
        let p = album_dir.join(format!("track_{i:02}.flac"));
        fs::write(&p, &flac_bytes).expect("seed flac");
        let mut tf = TagFile::open(&p).expect("open seeded flac");
        tf.set_title(Some(&format!("Soak Track {i:02}")));
        tf.set_performers(&["SoakArtist".to_string()]);
        tf.set_album(Some("SoakAlbum"));
        tf.set_track((i + 1) as u32);
        if i % 2 == 0 {
            embed_cover(&mut tf, cover_bytes.clone(), &cover_mime);
        }
        tf.save_fixture().expect("save seeded flac");
        paths.push(p);
    }
    (paths, album_dir)
}

async fn settle_and_prune(
    library: &Store,
    user_data: &UserDataService,
    engine: &RunEngine,
    carry: &CarryWorker,
    heart_check: &LiveHeartCheck,
    app_state: &AppState,
    clock: &SoakClock,
    heart_clock: &mut Instant,
) {
    let day_ms: i64 = 24 * 60 * 60 * 1_000;
    clock.advance_ms(95 * day_ms);
    let _ = engine.prune_if_due().await;
    carry.prune_history().await.expect("prune_history");

    *heart_clock += HELD_TTL + Duration::from_secs(60);
    let _ = heart_check.held_of_at("u0", *heart_clock);
    app_state
        .wanted_wake
        .person_asks
        .replace(&[], clock.current_ms() + 1_000_000);

    let _ = library
        .write(|tx| {
            tx.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            Ok(())
        })
        .await;
    if let Some(ud_store) = user_data.live_store() {
        let _ = ud_store
            .write(|tx| {
                tx.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
                Ok(())
            })
            .await;
    }

    for _ in 0..100 {
        if available_cover_extract_permits() == MAX_CONCURRENT_COVER_EXTRACTS {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn assert_no_stray_temps(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".octo-tmp-")
                && !name.contains(".octo-edit-")
                && !name.starts_with(".octo-keep-")
                && !name.ends_with(".tmp"),
            "stray temp left behind at {}",
            p.display()
        );
        if p.is_dir() {
            assert_no_stray_temps(&p);
        }
    }
}

#[tokio::test]
async fn memory_soak_dst_suite() {
    let ops: usize = std::env::var("OCTO_SOAK_OPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);
    let seed: u64 = std::env::var("OCTO_SOAK_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1337);
    let warmup = (ops / 5).max(1);

    let tmp = tempfile::tempdir().expect("soak tempdir");
    let config_dir = tmp.path().join("config");
    let music_dir = tmp.path().join("music");
    let secondary_dir = tmp.path().join("secondary");
    let pool_dir = tmp.path().join("pool");
    fs::create_dir_all(&config_dir).expect("config dir");
    fs::create_dir_all(&music_dir).expect("music dir");
    fs::create_dir_all(&secondary_dir).expect("secondary dir");
    fs::create_dir_all(&pool_dir).expect("pool dir");

    let (track_paths, album_dir) = seed_library_fixtures(&music_dir, 12);
    let secondary_album = secondary_dir.join("SecArtist/SecAlbum");
    fs::create_dir_all(&secondary_album).expect("secondary album dir");
    fs::copy(&track_paths[0], secondary_album.join("sec_01.flac")).expect("seed secondary track");

    let mut app_settings = AppSettings::default();
    app_settings.server.mode = ServerMode::Octo;
    app_settings.own_library.enabled = true;
    app_settings.own_library.watch = true;
    let settings = Arc::new(SettingsStore::for_tests_in(
        app_settings.clone(),
        &[(
            "Library__DownloadPath".to_string(),
            music_dir.to_string_lossy().into_owned(),
        )],
    ));

    let start_ms = Utc::now().timestamp_millis();
    let clock = SoakClock::new(start_ms);
    let stopping = CancellationToken::new();

    let own_library = build_own_library(
        Arc::clone(&settings),
        config_dir.clone(),
        music_dir.clone(),
        pool_dir.clone(),
        Arc::clone(&clock),
        stopping.clone(),
    );
    let service_task = tokio::spawn(Arc::clone(&own_library).run(stopping.clone()));

    let library = {
        let mut found = None;
        for _ in 0..400 {
            if let Some(store) = own_library.live_store() {
                let songs = own_library.state().get().counts.present;
                if songs >= track_paths.len() as u64 {
                    found = Some(store);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        found.unwrap_or_else(|| {
            panic!(
                "OwnLibraryService did not scan seeded tracks; state={:?}",
                own_library.state().get()
            )
        })
    };

    let song_ids: Vec<String> = library
        .read(|conn| {
            let mut stmt = conn.prepare("SELECT id FROM song WHERE rel_path IS NOT NULL ORDER BY sk ASC")?;
            stmt.query_map([], |r| r.get(0))?.collect()
        })
        .await
        .expect("read song ids");
    assert_eq!(song_ids.len(), track_paths.len());

    let user_data = UserDataService::new(&config_dir, clock.to_utc_clock());
    user_data.open_store().await.expect("open userdata.db");
    let query = LibraryQuery::new(library.clone());

    let carry = CarryWorker::new(
        library.clone(),
        Arc::clone(&user_data),
        CarryWake::new(),
        Arc::clone(&clock) as Arc<dyn OwnClock>,
    );
    let lib_for_engine = library.clone();
    let engine_store: LibraryStore = Arc::new(move || Some(lib_for_engine.clone()));
    let engine = RunEngine::new(EngineParts {
        library: engine_store,
        io: Arc::new(SoakRunIo {
            root: music_dir.clone(),
        }),
        clock: Arc::clone(&clock) as Arc<dyn ManageClock>,
        data_dir: Some(config_dir.clone()),
        lifetime: CancellationToken::new(),
    });
    let tag_journal = FileTagJournal::open(&config_dir).expect("open FileTagJournal");

    let app_state = AppState::for_tests(app_settings);
    let heart_check = LiveHeartCheck::new(&app_state);
    let nd_settings = NavidromeSettings::default();
    let readers = Arc::new(ReaderSet::new(
        RustExtractor::new(None),
        Arc::new(NavidromeDeriver::new()),
        nd_settings.clone(),
        LibraryRules::defaults(table_for(None).table().expect("default rule table")),
        None,
        SkipRules::new(&nd_settings, None, None, true),
        1,
        LibPath::root(),
    ));

    let mut rng = SplitMix64::new(seed);
    let mut heart_clock = Instant::now();
    let mut secondary_mounted = false;
    let mut playlist_ids: Vec<String> = Vec::new();
    let mut cover_tasks = Vec::new();
    let mut np_seq: usize = 0;
    let mut np_per_user_cap_hit = false;
    let mut np_global_cap_hit = false;
    let np_batch = ((4_608 / (ops / 10).max(1)) + 1).max(24);
    let mut heart_cap_hit = false;
    let mut heart_evicted_user_verified = false;
    let mut heart_seq: usize = 0;

    let mut rss_warm_kb = 0u64;
    let mut fd_warm = 0usize;

    for op in 0..ops {
        if op == warmup {
            for handle in cover_tasks.drain(..) {
                let _ = handle.await;
            }
            if secondary_mounted {
                library
                    .write(|tx| {
                        meta::set_json(tx, PARKED_LIBRARIES, &[2i64]).expect("park secondary");
                        Ok(())
                    })
                    .await
                    .expect("park secondary library");
                own_library.sync_secondary_libraries().await;
                secondary_mounted = false;
            }
            settle_and_prune(
                &library,
                &user_data,
                &engine,
                &carry,
                &heart_check,
                &app_state,
                &clock,
                &mut heart_clock,
            )
            .await;
            let (rss, fds) = read_rss_kb_and_fds();
            rss_warm_kb = rss;
            fd_warm = fds;
        }

        match op % 10 {
            0 => {
                let user = format!("user_{:02}", rng.usize_below(32));
                let song_id = &song_ids[rng.usize_below(song_ids.len())];
                let now_str = format_utc(
                    DateTime::<Utc>::from_timestamp_millis(clock.current_ms()).unwrap_or_else(Utc::now),
                );
                user_data
                    .store()
                    .set_starred(&user, &[(ItemType::Song, song_id.clone())], op % 2 == 0, &now_str)
                    .await
                    .expect("set_starred");
                user_data
                    .store()
                    .set_rating(&user, ItemType::Song, song_id, (op % 5 + 1) as i32)
                    .await
                    .expect("set_rating");
                user_data
                    .store()
                    .record_scrobble(&user, song_id, None, None, &now_str)
                    .await
                    .expect("record_scrobble");
            }
            1 => {
                let user = format!("user_{:02}", rng.usize_below(16));
                let now_str = format_utc(
                    DateTime::<Utc>::from_timestamp_millis(clock.current_ms()).unwrap_or_else(Utc::now),
                );
                let subset: Vec<String> = song_ids
                    .iter()
                    .take((op % song_ids.len()).max(1))
                    .cloned()
                    .collect();
                let created = user_data
                    .store()
                    .create_manual_playlist(
                        &user,
                        &format!("Soak PL {op}"),
                        "soak",
                        false,
                        subset.clone(),
                        &now_str,
                    )
                    .await
                    .expect("create playlist");
                let summary = query
                    .summarize_local_playlist_tracks(&subset, LibraryScope::All)
                    .await
                    .expect("summarize_local_playlist_tracks");
                assert_eq!(summary.song_count, subset.len());
                let map = query
                    .summarize_songs_by_ids(subset, LibraryScope::All)
                    .await
                    .expect("summarize_songs_by_ids");
                assert!(!map.is_empty());
                playlist_ids.push(created.id);
                if playlist_ids.len() > 8 {
                    let old_id = playlist_ids.remove(0);
                    let _ = user_data.store().delete_playlist_any(&old_id).await;
                }
            }
            2 => {
                let now_dt =
                    DateTime::<Utc>::from_timestamp_millis(clock.current_ms()).unwrap_or_else(Utc::now);
                for sub in 0..2usize {
                    let now_str = format_utc(now_dt + TimeDelta::milliseconds((op * 2 + sub) as i64));
                    let job = MigrationJobRecord {
                        job_id: format!("mig-{op}-{sub}"),
                        source_kind: "navidrome".to_string(),
                        source_label: "soak".to_string(),
                        status: "completed".to_string(),
                        phase: "done".to_string(),
                        total_items: 10,
                        processed_items: 10,
                        pre_snapshot_id: None,
                        report_json: Some("{}".to_string()),
                        started_utc: now_str.clone(),
                        updated_utc: now_str.clone(),
                        finished_utc: Some(now_str),
                    };
                    let errs = [MigrationJobItemError {
                        phase: "playlist".to_string(),
                        item_key: format!("k-{op}-{sub}"),
                        item_label: "track".to_string(),
                        error_message: "missing".to_string(),
                    }];
                    user_data
                        .store()
                        .record_migration_job(job, &errs)
                        .await
                        .expect("record_migration_job");
                }
                let jobs = user_data
                    .store()
                    .list_migration_jobs(100)
                    .await
                    .expect("list_migration_jobs");
                assert!(jobs.len() <= 50, "migration_job exceeded 50-row cap: {}", jobs.len());

                let ephemeral = format!("ephemeral_{op}");
                user_data
                    .store()
                    .set_rating(&ephemeral, ItemType::Song, &song_ids[0], 4)
                    .await
                    .expect("ephemeral rating");
                user_data.purge_user(&ephemeral).await.expect("purge ephemeral");
            }
            3 => {
                let np = user_data.now_playing();
                if op == 3 || op % 250 == 3 {
                    let burst_user = "np_burst_user";
                    for p in 0..40usize {
                        let player = format!("burst_p_{op}_{p}");
                        let s = &song_ids[(op + p) % song_ids.len()];
                        np.set_playing(burst_user, &player, "Client", s);
                    }
                    let active = np.list_active();
                    let burst_count = active
                        .iter()
                        .filter(|entry| entry.username == burst_user)
                        .count();
                    assert_eq!(
                        burst_count, 32,
                        "per-user 32-player cap must hold on >32-player burst: got {burst_count}"
                    );
                    np_per_user_cap_hit = true;
                }
                for _ in 0..np_batch {
                    let u = format!("np_u_{}", np_seq % 256);
                    let p = format!("player_{}", np_seq / 256);
                    let s = &song_ids[np_seq % song_ids.len()];
                    np.set_playing(&u, &p, "Client", s);
                    np_seq += 1;
                }
                if op % 40 == 3 || op + 10 >= ops {
                    let active = np.list_active();
                    assert!(
                        active.len() <= 4_096,
                        "now_playing exceeded 4096 global cap: {}",
                        active.len()
                    );
                    if active.len() == 4_096 {
                        np_global_cap_hit = true;
                    }
                    let mut per_user: HashMap<&str, usize> = HashMap::new();
                    for entry in &active {
                        let count = per_user.entry(&entry.username).or_insert(0);
                        *count += 1;
                        assert!(
                            *count <= 32,
                            "now_playing exceeded 32 per-user cap for {}: {}",
                            entry.username,
                            *count
                        );
                    }
                }
            }
            4 => {
                let chosen_id = song_ids[rng.usize_below(song_ids.len())].clone();
                let run_id = engine
                    .start_songs(SongRun {
                        run_id: None,
                        kind: run_kind::EDIT,
                        label: format!("Soak edit {op}"),
                        by: "admin".to_string(),
                        set: Some(json!({"album": format!("Soak-{op}")})),
                        songs: vec![chosen_id],
                        stamps: BTreeMap::new(),
                        groups: false,
                    })
                    .await
                    .expect("start_songs");
                match op % 30 {
                    4 => {
                        let _ = engine.cancel(&run_id).await.expect("cancel active run");
                        while !matches!(engine.step().await, WorkerStep::Idle) {}
                    }
                    14 => {
                        let target_run = run_id.clone();
                        library
                            .write(move |tx| {
                                tx.execute(
                                    "UPDATE edit_run SET state = ?2 WHERE run = ?1",
                                    params![target_run, run_state::INTERRUPTED],
                                )?;
                                Ok(())
                            })
                            .await
                            .expect("mark interrupted");
                        let _ = engine.cancel(&run_id).await.expect("cancel interrupted");
                        assert_eq!(engine.stops_len(), 0, "cancel interrupted must clear stops");
                        engine.keep(&run_id).await.expect("keep interrupted");
                        while !matches!(engine.step().await, WorkerStep::Idle) {}
                    }
                    _ => {
                        while !matches!(engine.step().await, WorkerStep::Idle) {}
                    }
                }

                let key = tag_journal
                    .begin(&TagIntent {
                        tier: Tier::Region,
                        run: format!("tj-{op}"),
                        path: track_paths[0].clone(),
                        dev: 1,
                        ino: (op as u64) + 1,
                        size: 1024,
                        temp: None,
                        links: vec![],
                        runs: vec![(0, 16)],
                        step: JournalStep::Begun,
                        temp_dev: None,
                        temp_ino: None,
                    })
                    .expect("journal begin");
                let backup = [0xABu8; 16];
                tag_journal
                    .write_backup(key, "region", &mut &backup[..])
                    .expect("journal write_backup");
                tag_journal
                    .step(key, JournalStep::BackedUp)
                    .expect("journal step");
                tag_journal.done(key).expect("journal done");
            }
            5 => {
                let old_ms = clock.current_ms() - HISTORY_RETENTION_MS - 60_000;
                let seq: i64 = library
                    .write(move |tx| {
                        tx.execute(
                            "INSERT INTO id_merge (kind, old_id, new_id, origin, at, carried)
                             VALUES ('song', ?1, ?2, 'scan', ?3, 1)",
                            params![format!("old-{op}"), format!("new-{op}"), old_ms],
                        )?;
                        let seq = tx.last_insert_rowid();
                        tx.execute(
                            "INSERT INTO purge_log (song_id, at, cleaned) VALUES (?1, ?2, 1)",
                            params![format!("p-{op}"), old_ms],
                        )?;
                        tx.execute(
                            "INSERT INTO album_moved (from_id, to_id, pass, at_utc, created_utc)
                             VALUES (?1, ?2, 1, ?3, ?3)",
                            params![format!("am-f-{op}"), format!("am-t-{op}"), old_ms],
                        )?;
                        Ok(seq)
                    })
                    .await
                    .expect("seed carry history");
                if let Some(ud_store) = user_data.live_store() {
                    ud_store
                        .write(move |tx| {
                            tx.execute(
                                "INSERT INTO carry_log (seq, user, item_type, old_row, new_row)
                                 VALUES (?1, 'user_00', 'song', '{}', '{}')",
                                [seq],
                            )?;
                            Ok(())
                        })
                        .await
                        .expect("seed carry_log");
                }
                if op % 100 == 5 {
                    clock.advance_ms(95 * 24 * 60 * 60 * 1_000);
                    let _ = engine.prune_if_due().await;
                    carry.prune_history().await.expect("prune_history");
                }
            }
            6 => {
                if op == 6 || op % 250 == 6 {
                    let victim = format!("heart_victim_{op}");
                    heart_clock += Duration::from_micros(1);
                    heart_check.hold_at(&victim, "deezer", &format!("al-v-{op}"), true, heart_clock);
                    for i in 0..(MAX_HELD_HEARTS + 32) {
                        let user = format!("heart_u_{}", i % 256);
                        heart_clock += Duration::from_micros(1);
                        heart_check.hold_at(&user, "deezer", &format!("al-{op}-{i}"), true, heart_clock);
                    }
                    assert_eq!(
                        heart_check.held_total_len(),
                        MAX_HELD_HEARTS,
                        "LiveHeartCheck must hit MAX_HELD_HEARTS cap and evict oldest"
                    );
                    assert!(
                        app_state.wanted_wake.person_asks.take_due(&victim, 0).is_none(),
                        "evicted user {victim} must be cleared from person_asks"
                    );
                    assert_eq!(
                        app_state.wanted_wake.person_asks.len(),
                        256,
                        "person_asks must track only the 256 surviving users after eviction"
                    );
                    heart_cap_hit = true;
                    heart_evicted_user_verified = true;
                } else {
                    for _ in 0..16 {
                        let user = format!("heart_u_{}", heart_seq % 256);
                        heart_clock += Duration::from_millis(1);
                        heart_check.hold_at(&user, "deezer", &format!("al-s-{heart_seq}"), true, heart_clock);
                        heart_seq += 1;
                    }
                    if op % 100 == 86 {
                        heart_clock += HELD_TTL + Duration::from_secs(1);
                        let _ = heart_check.held_of_at("heart_u_0", heart_clock);
                        app_state
                            .wanted_wake
                            .person_asks
                            .replace(&[], clock.current_ms() + 1_000_000);
                        assert_eq!(heart_check.held_total_len(), 0);
                        assert_eq!(app_state.wanted_wake.person_asks.len(), 0);
                    }
                }
                assert!(
                    heart_check.held_total_len() <= MAX_HELD_HEARTS,
                    "LiveHeartCheck exceeded MAX_HELD_HEARTS cap"
                );
            }
            7 => {
                let target = CoverTarget {
                    audio_path: Some(track_paths[op % track_paths.len()].clone()),
                    folder_dir: Some(album_dir.clone()),
                    folder_images: vec!["cover.png".to_string()],
                    folder_indexed: true,
                    prefer_embedded: op % 2 == 0,
                };
                let size = if op % 3 == 0 { Some(128) } else { None };
                let task = tokio::spawn(extract_cover(target, size));
                if op % 20 == 7 {
                    tokio::task::yield_now().await;
                    task.abort();
                    let _ = task.await;
                } else {
                    cover_tasks.push(task);
                    if cover_tasks.len() >= 8 {
                        for h in cover_tasks.drain(..) {
                            let res = h.await.expect("cover task joined");
                            assert!(res.is_some(), "expected cover bytes");
                        }
                    }
                }
                assert!(available_cover_extract_permits() <= MAX_CONCURRENT_COVER_EXTRACTS);
            }
            8 => {
                let idx = op % track_paths.len();
                let rel = LibPath::from_bytes(
                    format!("SoakArtist/SoakAlbum/track_{idx:02}.flac").into_bytes(),
                );
                if let Some(ingest) = own_library.ingest() {
                    let _ = ingest.ingest(&rel).await;
                }
                let now_ms = clock.current_ms();
                let readers_clone = Arc::clone(&readers);
                let picked = library
                    .read(move |conn| {
                        reread_candidates(conn, 1, now_ms, Duration::from_secs(2), &readers_clone, 16)
                    })
                    .await
                    .expect("reread_candidates");
                assert!(picked.len() <= 16);
                if op % 80 == 8 {
                    let mut dirs = BTreeSet::new();
                    dirs.insert(LibPath::from_bytes(b"SoakArtist/SoakAlbum".to_vec()));
                    own_library.scoped_pass(1, dirs);
                }
            }
            _ => {
                if op % 150 == 9 {
                    if !secondary_mounted {
                        let sec_root = secondary_dir.to_string_lossy().as_bytes().to_vec();
                        let created_ms = clock.current_ms();
                        library
                            .write(move |tx| {
                                tx.execute(
                                    "INSERT OR IGNORE INTO library (lib, name, root, navidrome_library_id, navidrome_prefix, created_utc)
                                     VALUES (2, 'Secondary', ?1, 2, X'', ?2)",
                                    params![sec_root, created_ms],
                                )?;
                                meta::set_json(tx, PARKED_LIBRARIES, &Vec::<i64>::new()).expect("unpark secondary");
                                Ok(())
                            })
                            .await
                            .expect("enable secondary library");
                        own_library.sync_secondary_libraries().await;
                        secondary_mounted = true;
                    } else {
                        library
                            .write(|tx| {
                                meta::set_json(tx, PARKED_LIBRARIES, &[2i64]).expect("park secondary");
                                Ok(())
                            })
                            .await
                            .expect("park secondary library");
                        own_library.sync_secondary_libraries().await;
                        secondary_mounted = false;
                    }
                }
            }
        }
    }

    for handle in cover_tasks.drain(..) {
        let _ = handle.await;
    }
    if secondary_mounted {
        library
            .write(|tx| {
                meta::set_json(tx, PARKED_LIBRARIES, &[2i64]).expect("park secondary");
                Ok(())
            })
            .await
            .expect("park secondary library at end");
        own_library.sync_secondary_libraries().await;
    }
    for pl_id in playlist_ids.drain(..) {
        let _ = user_data.store().delete_playlist_any(&pl_id).await;
    }

    settle_and_prune(
        &library,
        &user_data,
        &engine,
        &carry,
        &heart_check,
        &app_state,
        &clock,
        &mut heart_clock,
    )
    .await;

    let (rss_end_kb, fd_end) = read_rss_kb_and_fds();
    let rss_delta_kb = rss_end_kb as i64 - rss_warm_kb as i64;
    println!(
        "memory_soak_dst: {ops} ops | VmRSS warm={rss_warm_kb}kB end={rss_end_kb}kB delta={rss_delta_kb}kB | FDs warm={fd_warm} end={fd_end}"
    );

    assert!(
        np_per_user_cap_hit,
        "now_playing per-user 32-player cap was never reached"
    );
    assert!(
        np_global_cap_hit,
        "now_playing global 4096 cap was never reached"
    );
    let now_playing_len = user_data.now_playing().list_active().len();
    assert_eq!(
        now_playing_len, 4_096,
        "now_playing must plateau at 4096: {now_playing_len}"
    );

    let mig_count: i64 = user_data
        .live_store()
        .expect("userdata store")
        .read(|conn| conn.query_row("SELECT COUNT(*) FROM migration_job", [], |r| r.get(0)))
        .await
        .expect("migration_job count");
    assert_eq!(mig_count, 50, "migration_job must enforce 50-row cap: {mig_count}");

    let tracked_users = user_data.tracked_annotation_users_len();
    assert!(
        tracked_users <= 64,
        "versions.users leaked purged ephemeral users: {tracked_users}"
    );
    assert_eq!(engine.stops_len(), 0, "RunEngine stops map leaked entries");
    assert!(
        heart_cap_hit,
        "LiveHeartCheck MAX_HELD_HEARTS cap was never reached"
    );
    assert!(
        heart_evicted_user_verified,
        "LiveHeartCheck eviction clearing person_asks was never verified"
    );
    assert_eq!(
        heart_check.held_total_len(),
        0,
        "LiveHeartCheck held must drain to 0 after TTL expiry"
    );
    assert_eq!(
        app_state.wanted_wake.person_asks.len(),
        0,
        "PersonAsks must drain to 0 after TTL expiry"
    );

    let (edit_run_count, id_merge_count, purge_log_count, album_moved_count): (i64, i64, i64, i64) =
        library
            .read(|conn| {
                Ok((
                    conn.query_row("SELECT COUNT(*) FROM edit_run", [], |r| r.get(0))?,
                    conn.query_row("SELECT COUNT(*) FROM id_merge", [], |r| r.get(0))?,
                    conn.query_row("SELECT COUNT(*) FROM purge_log", [], |r| r.get(0))?,
                    conn.query_row("SELECT COUNT(*) FROM album_moved", [], |r| r.get(0))?,
                ))
            })
            .await
            .expect("library table counts");
    let carry_log_count: i64 = user_data
        .live_store()
        .expect("userdata store")
        .read(|conn| conn.query_row("SELECT COUNT(*) FROM carry_log", [], |r| r.get(0)))
        .await
        .expect("carry_log count");
    assert_eq!(edit_run_count, 0, "edit_run failed to prune to 0: {edit_run_count}");
    assert_eq!(id_merge_count, 0, "id_merge failed to prune to 0: {id_merge_count}");
    assert_eq!(carry_log_count, 0, "carry_log failed to prune to 0: {carry_log_count}");
    assert_eq!(purge_log_count, 0, "purge_log failed to prune to 0: {purge_log_count}");
    assert_eq!(
        album_moved_count, 0,
        "album_moved failed to prune to 0: {album_moved_count}"
    );
    assert_eq!(
        available_cover_extract_permits(),
        MAX_CONCURRENT_COVER_EXTRACTS,
        "cover extract semaphore leaked permits"
    );

    #[cfg(target_os = "linux")]
    {
        assert!(
            fd_end <= fd_warm + 8,
            "FD leak detected: warm={fd_warm} end={fd_end}"
        );
        assert!(
            rss_end_kb <= rss_warm_kb + 32_768,
            "RSS grew beyond 32 MiB plateau: warm={rss_warm_kb}kB end={rss_end_kb}kB delta={rss_delta_kb}kB"
        );
    }

    assert_no_stray_temps(&music_dir);
    assert_no_stray_temps(&config_dir);

    stopping.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), service_task).await;
    user_data.close().await;
    library.close().await;
}
