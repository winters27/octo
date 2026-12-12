//! Radio start speed on the real Octo Music Graph: graph lookups alone, matching picks to an
//! Octo-mode library (20,000 songs, or `OCTO_RADIO_BENCH_SONGS`), radio start with the network
//! sources answering at measured latencies (one of them hung) before and after, answering at a
//! soft deadline, and the bounds on what two-part radios keep. Runs only by name, on a release
//! test build, with `OCTO_RADIO_BENCH_GRAPH` naming the graph file:
//! `cargo test --release -p octo --lib radio_speed_bench_tests -- --ignored --nocapture --test-threads 1`.
//! `OCTO_RADIO_BENCH_SECTIONS` (graph, match, radio, deadline, bounds), `OCTO_RADIO_BENCH_SEEDS`
//! and `OCTO_RADIO_BENCH_SCENARIOS` narrow a run; `OCTO_RADIO_BENCH_OWNED_ONE_IN` (3) is how
//! many of each seed's neighbors the library owns one of; `OCTO_RADIO_BENCH_BEFORE_TWICE=1` also
//! builds every radio the old way twice, to see whether it repeats itself;
//! `OCTO_RADIO_BENCH_OUT` names a folder for the picks and the report, which are written nowhere
//! without it.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use indexmap::IndexMap;
use octo_core::last_fm::SimilarTrack;
use octo_core::last_fm::last_fm_radio_recommendation_service::{IgnoreCaseKeys, seeded_randomizer};
use octo_core::models::domain::Song;
use octo_core::radio::radio_provider::{LAST_FM, LISTEN_BRAINZ, YOU_TUBE_MUSIC};
use octo_core::radio::{RadioAnswer, RadioMatch, RadioSeed};
use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use octo_media::tags::TagFile;
use rusqlite::params;
use tokio_util::sync::CancellationToken;

use super::song_radio_service::{FollowUpAnswer, SourceAsk};
use super::{
    GraphTrackHit, IRadioSource, OpenMusicGraphRadioSource, OpenMusicGraphStore, RadioSourceSet,
    SongRadioService,
};
use crate::app::{AppState, TestServices};
use crate::services::last_fm::LastFmRadioTrackResolver;

const OWNER: &str = "owner";
const OWNER_PASSWORD: &str = "OwnerPass123!";

struct Stats {
    name: String,
    samples: Vec<f64>,
}

impl Stats {
    fn new(name: &str) -> Stats {
        Stats {
            name: name.to_string(),
            samples: Vec::new(),
        }
    }

    fn add(&mut self, elapsed: Duration) {
        self.samples.push(elapsed.as_secs_f64() * 1000.0);
    }

    fn at(sorted: &[f64], pct: f64) -> f64 {
        if sorted.is_empty() {
            return 0.0;
        }
        let index = ((pct / 100.0) * (sorted.len() - 1) as f64).round() as usize;
        sorted[index.min(sorted.len() - 1)]
    }

    fn report(&self) -> String {
        let mut sorted = self.samples.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mean = if sorted.is_empty() {
            0.0
        } else {
            sorted.iter().sum::<f64>() / sorted.len() as f64
        };
        let line = format!(
            "BENCH|{}|n={}|p50={:.3}ms|p95={:.3}ms|p99={:.3}ms|mean={:.3}ms|max={:.3}ms",
            self.name,
            sorted.len(),
            Stats::at(&sorted, 50.0),
            Stats::at(&sorted, 95.0),
            Stats::at(&sorted, 99.0),
            mean,
            sorted.last().copied().unwrap_or(0.0),
        );
        println!("{line}");
        line
    }
}

fn env_number(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

fn wanted(list: &str, name: &str) -> bool {
    match std::env::var(list) {
        Ok(names) => names.split(',').any(|wanted| name.contains(wanted.trim())),
        Err(_) => true,
    }
}

fn rest_songs(answer: FollowUpAnswer) -> Vec<Song> {
    match answer {
        FollowUpAnswer::Rest(songs) => songs,
        FollowUpAnswer::Gone | FollowUpAnswer::Late => Vec::new(),
    }
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmRSS:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|kb| kb.parse().ok())
        })
        .unwrap_or(0)
}

fn note_rss(label: &str, lines: &mut Vec<String>) {
    let line = format!(
        "RSS|{label}|{} kB|tasks alive={}",
        rss_kb(),
        tokio::runtime::Handle::try_current()
            .map(|runtime| runtime.metrics().num_alive_tasks())
            .unwrap_or(0)
    );
    println!("{line}");
    lines.push(line);
}

fn stable_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[derive(Clone, Copy)]
enum Latency {
    After(Duration),
    Hung,
}

struct TimedSource {
    provider: &'static str,
    latency: Latency,
    store: Arc<OpenMusicGraphStore>,
    cap: usize,
    keep_one_in: usize,
    names_videos: bool,
    answers_tags: bool,
    calls: AtomicUsize,
}

impl TimedSource {
    fn new(provider: &'static str, latency: Latency, store: Arc<OpenMusicGraphStore>) -> TimedSource {
        let (cap, keep_one_in, names_videos, answers_tags) = match provider {
            YOU_TUBE_MUSIC => (50, 3, true, false),
            LISTEN_BRAINZ => (100, 4, false, true),
            _ => (100, 5, false, true),
        };
        TimedSource {
            provider,
            latency,
            store,
            cap,
            keep_one_in,
            names_videos,
            answers_tags,
            calls: AtomicUsize::new(0),
        }
    }

    async fn wait(&self) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.latency {
            Latency::After(delay) => tokio::time::sleep(delay).await,
            Latency::Hung => std::future::pending::<()>().await,
        }
    }

    fn shaped(&self, hits: Vec<GraphTrackHit>, salt: &str, count: i32) -> Vec<SimilarTrack> {
        let wanted = (count.max(0) as usize).min(self.cap);
        let turn = (stable_hash(self.provider) as usize) % hits.len().max(1);
        let mut rotated = hits;
        rotated.rotate_left(turn);
        let mut tracks: Vec<SimilarTrack> = rotated
            .into_iter()
            .enumerate()
            .filter(|(index, _)| index % self.keep_one_in != 0)
            .map(|(index, hit)| {
                let score = 1.0 / (1.0 + index as f64 / 25.0);
                self.track(hit.artist, hit.title, score, salt)
            })
            .collect();
        let invented = (wanted / 4).max(1);
        for index in 0..invented {
            let at = (index * 4 + 1).min(tracks.len());
            let track = self.track(
                format!("{} Outside {:x}", self.provider, stable_hash(salt) % 997),
                format!("Not In Any Library {index}"),
                0.5,
                salt,
            );
            tracks.insert(at, track);
        }
        tracks.truncate(wanted);
        tracks
    }

    fn track(&self, artist: String, title: String, score: f64, salt: &str) -> SimilarTrack {
        let mut track = SimilarTrack::new(artist, title, score);
        if self.names_videos {
            track.you_tube_id = Some(format!(
                "v{:x}",
                stable_hash(&format!("{salt}{}", track.title)) % 1_000_000
            ));
            track.you_tube_seconds = Some(215);
        }
        track
    }
}

#[async_trait]
impl IRadioSource for TimedSource {
    fn provider(&self) -> &'static str {
        self.provider
    }

    fn available(&self) -> bool {
        true
    }

    async fn songs_like(
        &self,
        seed: &RadioSeed,
        count: i32,
        _auth: &IndexMap<String, String>,
    ) -> anyhow::Result<RadioAnswer> {
        self.wait().await;
        let hits = if seed.is_artist() {
            self.store.artist_songs(&seed.artist, None, 200)
        } else {
            self.store.songs_like(&seed.artist, &seed.title, None, None, 200)
        };
        let salt = format!("{}{}", seed.artist, seed.title);
        Ok(RadioAnswer::new(
            self.provider,
            if seed.is_artist() {
                RadioMatch::ArtistsTrusted
            } else {
                RadioMatch::Song
            },
            self.shaped(hits, &salt, count),
            Vec::new(),
        ))
    }

    async fn tag(&self, tag: &str, count: i32) -> anyhow::Result<RadioAnswer> {
        if !self.answers_tags {
            return Ok(RadioAnswer::nothing(self.provider));
        }
        self.wait().await;
        let hits = self.store.tag_songs(tag, 200);
        Ok(RadioAnswer::new(
            self.provider,
            RadioMatch::Genre,
            self.shaped(hits, tag, count),
            Vec::new(),
        ))
    }
}

fn write_silent_mp3(path: &Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create audio dir");
    }
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(path, bytes).expect("write mp3");
    let mut file = TagFile::open(path).expect("open mp3 tags");
    file.set_title(Some("Scanned"));
    file.set_performers(&["Bench Scanner".to_string()]);
    file.set_album_artists(&["Bench Scanner".to_string()]);
    file.set_album(Some("Scanned"));
    file.set_track(1);
    file.set_genres(&["Rock".to_string()]);
    file.save_fixture().expect("save mp3 tags");
}

struct Library {
    _temp: tempfile::TempDir,
    state: octo_gate_ticket::Guarded<AppState>,
    stop: CancellationToken,
    runner: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl Library {
    #[allow(
        clippy::disallowed_methods,
        reason = "waits once for the first scan of this bench's own library; the wait never crosses a gate root"
    )]
    async fn start() -> Library {
        let temp = tempfile::tempdir().expect("temp dir");
        let config_dir = temp.path().join("config");
        let music_dir = temp.path().join("music");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        write_silent_mp3(&music_dir.join("Bench Scanner").join("Scanned").join("01.mp3"));
        let settings = AppSettings {
            server: ServerSettings {
                mode: ServerMode::Octo,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                url: Some(String::new()),
                auto_detect_download_path: false,
                enable_search_discovery: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let overrides = TestServices {
            config_dir: Some(config_dir),
            deezer_base_url: Some("http://127.0.0.1:1".to_string()),
            last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
            raw_settings: vec![(
                "Library:DownloadPath".to_string(),
                music_dir.to_string_lossy().into_owned(),
            )],
            ..Default::default()
        };
        let state = AppState::for_tests_with(settings, overrides);
        state
            .accounts
            .bootstrap_owner(OWNER, OWNER_PASSWORD, Some("Owner"), Some("owner@octo.local"))
            .await
            .expect("bootstrap owner");
        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        tokio::time::timeout(
            Duration::from_secs(60),
            state
                .own_library
                .state()
                .wait_for(|s| s.counts.present >= 1 && s.pass.is_none()),
        )
        .await
        .expect("the first scan ends");
        Library {
            _temp: temp,
            state,
            stop,
            runner: Some(runner),
        }
    }

    fn auth(&self) -> IndexMap<String, String> {
        IndexMap::from([
            ("u".to_string(), OWNER.to_string()),
            ("p".to_string(), OWNER_PASSWORD.to_string()),
            ("v".to_string(), "1.16.1".to_string()),
            ("c".to_string(), "bench".to_string()),
        ])
    }

    fn resolver(&self) -> LastFmRadioTrackResolver {
        LastFmRadioTrackResolver::new(
            self.state.subsonic_proxy.clone(),
            self.state.metadata_service.clone(),
            self.state.external_id_registry.clone(),
        )
    }

    async fn fill(&self, rows: Vec<(String, String, String)>) {
        let store = self.state.own_library.live_store().expect("library.db is open");
        let lib: i64 = store
            .read(|conn| conn.query_row("SELECT lib FROM song LIMIT 1", [], |row| row.get(0)))
            .await
            .expect("the scanned song's library");
        store
            .write(move |tx| {
                let mut insert = tx.prepare(
                    "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, size, mtime_ns, title,
                         artist, album, suffix, duration, lyrics, explicit_status, album_id, birth_utc,
                         created_utc, created_source, updated_utc)
                     VALUES (?1, 'minted', ?2, ?3, ?3, 1000, 1000, ?4, ?5, ?6, 'flac', 240.0, '', '', ?7,
                         1000, 1000, 'first-sight', 1000)",
                )?;
                for (index, (id, artist, title)) in rows.iter().enumerate() {
                    let rel = format!("bench/{index}.flac");
                    insert.execute(params![
                        id,
                        lib,
                        rel.as_bytes(),
                        title,
                        artist,
                        format!("{artist} Album"),
                        format!("bench-album-{}", index / 12)
                    ])?;
                }
                Ok(())
            })
            .await
            .expect("the library rows");
    }

    async fn stop(mut self) {
        self.stop.cancel();
        if let Some(runner) = self.runner.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
        }
    }
}

struct Seeds {
    songs: Vec<(String, String)>,
    artists: Vec<String>,
    tags: Vec<String>,
}

fn graph_seeds(store: &OpenMusicGraphStore) -> Seeds {
    let tags = [
        "rock",
        "pop",
        "hip hop",
        "electronic",
        "jazz",
        "indie",
        "soul",
        "metal",
        "folk",
        "house",
        "punk",
        "techno",
        "country",
        "ambient",
        "funk",
        "blues",
        "trap",
        "classical",
        "reggae",
        "disco",
    ];
    let mut songs = Vec::new();
    let mut seen = HashSet::new();
    let mut artists = Vec::new();
    let mut found_tags = Vec::new();
    for tag in tags {
        let hits = store.tag_songs(tag, 60);
        if hits.is_empty() {
            continue;
        }
        found_tags.push(tag.to_string());
        for hit in hits.into_iter().step_by(3) {
            if seen.insert((hit.artist.to_lowercase(), hit.title.to_lowercase())) {
                if !artists.contains(&hit.artist) && artists.len() < 120 {
                    artists.push(hit.artist.clone());
                }
                songs.push((hit.artist, hit.title));
            }
        }
    }
    Seeds {
        songs,
        artists,
        tags: found_tags,
    }
}

fn library_rows(
    store: &OpenMusicGraphStore,
    seeds: &[(String, String)],
    songs: usize,
) -> Vec<(String, String, String)> {
    let owned_one_in = env_number("OCTO_RADIO_BENCH_OWNED_ONE_IN", 3).max(1);
    let mut rows = Vec::with_capacity(songs);
    let mut seen = HashSet::new();
    for (index, (artist, title)) in seeds.iter().enumerate() {
        if seen.insert((artist.to_lowercase(), title.to_lowercase())) {
            rows.push((format!("bench-seed-{index}"), artist.clone(), title.clone()));
        }
        for (rank, hit) in store
            .songs_like(artist, title, None, None, 150)
            .into_iter()
            .enumerate()
        {
            if rank % owned_one_in == 0 && seen.insert((hit.artist.to_lowercase(), hit.title.to_lowercase()))
            {
                rows.push((format!("bench-own-{}", rows.len()), hit.artist, hit.title));
            }
        }
    }
    let words = [
        "Midnight", "River", "Golden", "Echo", "Static", "Velvet", "Paper", "Neon", "Silver", "Harbor",
        "Winter", "Glass", "Wild", "Hollow", "Signal", "Ember", "Ocean", "Lantern", "Copper", "Drift",
    ];
    let mut filler = 0usize;
    while rows.len() < songs {
        let artist = format!(
            "{} {} Band {}",
            words[filler % 20],
            words[(filler / 20) % 20],
            filler % 700
        );
        let title = format!(
            "{} {} {}",
            words[(filler * 7) % 20],
            words[(filler * 3 + 1) % 20],
            filler
        );
        rows.push((format!("bench-fill-{filler}"), artist, title));
        filler += 1;
    }
    rows
}

fn library_seed(index: usize, artist: &str, title: &str) -> RadioSeed {
    RadioSeed {
        artist: artist.to_string(),
        title: title.to_string(),
        duration: Some(240),
        library_song: Some(Song {
            id: format!("bench-seed-{index}"),
            artist: artist.to_string(),
            title: title.to_string(),
            album: format!("{artist} Album"),
            genre: Some("Rock".to_string()),
            duration: Some(240),
            is_local: true,
            ..Default::default()
        }),
        you_tube_id: None,
    }
}

struct Scenario {
    name: &'static str,
    latencies: [Latency; 3],
    network: bool,
    count: i32,
    client_order: bool,
    discovery: Option<i32>,
    seeds: usize,
    unknown_outside_song: bool,
}

fn scenarios() -> Vec<Scenario> {
    let ms = |value| Latency::After(Duration::from_millis(value));
    let usual = [ms(300), ms(800), ms(500)];
    vec![
        Scenario {
            name: "octo-app-default(count100,discovery50)",
            latencies: usual,
            network: true,
            count: 100,
            client_order: true,
            discovery: Some(50),
            seeds: 40,
            unknown_outside_song: false,
        },
        Scenario {
            name: "other-apps(count50,no-discovery)",
            latencies: usual,
            network: true,
            count: 50,
            client_order: false,
            discovery: None,
            seeds: 40,
            unknown_outside_song: false,
        },
        Scenario {
            name: "octo-app-default-listenbrainz-hung",
            latencies: [ms(300), ms(800), Latency::Hung],
            network: true,
            count: 100,
            client_order: true,
            discovery: Some(50),
            seeds: 6,
            unknown_outside_song: false,
        },
        Scenario {
            name: "graph-only-no-network(count100,discovery50)",
            latencies: usual,
            network: false,
            count: 100,
            client_order: true,
            discovery: Some(50),
            seeds: 40,
            unknown_outside_song: false,
        },
        Scenario {
            name: "outside-song-the-graph-lacks(count100,discovery50)",
            latencies: usual,
            network: true,
            count: 100,
            client_order: true,
            discovery: Some(50),
            seeds: 40,
            unknown_outside_song: true,
        },
    ]
}

fn radio_service(
    library: &Library,
    graph: &Arc<OpenMusicGraphStore>,
    scenario: &Scenario,
) -> SongRadioService {
    let settings = library.state.settings.clone();
    let mut sources: Vec<Arc<dyn IRadioSource>> = Vec::new();
    if scenario.network {
        for (provider, latency) in [LAST_FM, YOU_TUBE_MUSIC, LISTEN_BRAINZ]
            .into_iter()
            .zip(scenario.latencies)
        {
            sources.push(Arc::new(TimedSource::new(provider, latency, graph.clone())));
        }
    }
    sources.push(Arc::new(OpenMusicGraphRadioSource::new(
        graph.clone(),
        settings.clone(),
    )));
    let set = Arc::new(RadioSourceSet::new(sources, settings.clone(), None));
    let service = SongRadioService::new(set, settings, None, None);
    service.set_randomizer(seeded_randomizer(7));
    service
}

fn picks_key(songs: &[Song]) -> Vec<String> {
    songs
        .iter()
        .map(|song| format!("{}|{}|{}", song.is_local, song.artist, song.title))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a benchmark on the real graph: run by name with OCTO_RADIO_BENCH_GRAPH set"]
async fn radio_speed_bench() {
    let Some(graph_file) = std::env::var_os("OCTO_RADIO_BENCH_GRAPH").map(PathBuf::from) else {
        println!("OCTO_RADIO_BENCH_GRAPH is not set; nothing measured");
        return;
    };
    let out_dir = std::env::var_os("OCTO_RADIO_BENCH_OUT").map(PathBuf::from);
    let label = std::env::var("OCTO_RADIO_BENCH_LABEL").unwrap_or_else(|_| "run".to_string());
    let library_songs = env_number("OCTO_RADIO_BENCH_SONGS", 20_000);
    let section = |name: &str| wanted("OCTO_RADIO_BENCH_SECTIONS", name);
    let mut lines = Vec::new();
    note_rss("start", &mut lines);

    let library = Library::start().await;
    note_rss("octo-mode state started", &mut lines);

    let graph_dir = tempfile::tempdir().expect("graph dir");
    let graph = Arc::new(OpenMusicGraphStore::new(graph_dir.path()));
    let mount_started = Instant::now();
    graph
        .mount_readonly_path(&graph_file)
        .expect("mount the real graph");
    let mount_ms = mount_started.elapsed().as_secs_f64() * 1000.0;
    let line = format!("MOUNT|{mount_ms:.1} ms");
    println!("{line}");
    lines.push(line);
    note_rss("graph mounted", &mut lines);

    let seeds = graph_seeds(&graph);
    let line = format!(
        "SEEDS|songs={}|artists={}|tags={}",
        seeds.songs.len(),
        seeds.artists.len(),
        seeds.tags.len()
    );
    println!("{line}");
    lines.push(line);

    let rows = library_rows(&graph, &seeds.songs, library_songs);
    let owned_graph_songs = rows
        .iter()
        .filter(|(id, _, _)| !id.starts_with("bench-fill"))
        .count();
    library.fill(rows).await;
    let line = format!(
        "LIBRARY|songs={library_songs}|from-graph={owned_graph_songs}|runtime-workers={}",
        tokio::runtime::Handle::current().metrics().num_workers()
    );
    println!("{line}");
    lines.push(line);
    note_rss("library filled", &mut lines);

    if section("graph") {
        let fresh = Arc::new(OpenMusicGraphStore::new(graph_dir.path()));
        fresh.mount_readonly_path(&graph_file).expect("mount again");
        for (limit, name) in [
            (60usize, "graph.songs_like(limit60,cold)"),
            (150, "graph.songs_like(limit150,cold)"),
        ] {
            let mut stats = Stats::new(name);
            for (artist, title) in &seeds.songs {
                let started = Instant::now();
                let found = fresh.songs_like_detailed(artist, title, None, None, limit);
                stats.add(started.elapsed());
                std::hint::black_box(found);
            }
            lines.push(stats.report());
        }
        let mut warm = Stats::new("graph.songs_like(limit150,lru-hit)");
        for (artist, title) in &seeds.songs {
            let started = Instant::now();
            std::hint::black_box(fresh.songs_like_detailed(artist, title, None, None, 150));
            warm.add(started.elapsed());
        }
        lines.push(warm.report());
        let mut artists = Stats::new("graph.artist_songs(limit150,cold)");
        for artist in &seeds.artists {
            let started = Instant::now();
            std::hint::black_box(fresh.artist_songs(artist, None, 150));
            artists.add(started.elapsed());
        }
        lines.push(artists.report());
        let mut tags = Stats::new("graph.tag_songs(limit150,cold)");
        for tag in &seeds.tags {
            let started = Instant::now();
            std::hint::black_box(fresh.tag_songs(tag, 150));
            tags.add(started.elapsed());
        }
        lines.push(tags.report());
        let mut norm = Stats::new("norm_text+fnv(1000 names)");
        for chunk in seeds.songs.chunks(1000.min(seeds.songs.len()).max(1)).take(1) {
            for _ in 0..50 {
                let started = Instant::now();
                for (artist, title) in chunk {
                    std::hint::black_box(super::open_music_graph_store::fnv1a64(
                        &super::open_music_graph_store::norm_text(&format!("{artist}\0{title}")),
                    ));
                }
                norm.add(started.elapsed());
            }
        }
        lines.push(norm.report());
        note_rss("after graph lookups", &mut lines);
    }

    let resolver = library.resolver();
    let auth = library.auth();
    if section("match") {
        let mut single = Stats::new("library.match(one pick, octo mode)");
        let mut per_radio = Stats::new("library.match(75 graph picks, 10 at a time)");
        let mut owned_hits = 0usize;
        let mut lookups = 0usize;
        for (artist, title) in seeds.songs.iter().take(30) {
            let picks = graph.songs_like(artist, title, None, None, 75);
            let gate = tokio::sync::Semaphore::new(10);
            let started = Instant::now();
            let timed: Vec<(Duration, bool)> = futures::future::join_all(picks.iter().map(|pick| {
                let gate = &gate;
                let resolver = &resolver;
                let auth = &auth;
                async move {
                    let _permit = gate.acquire().await.expect("open gate");
                    let one = Instant::now();
                    let owned = resolver
                        .try_find_local_match(&pick.artist, &pick.title, auth)
                        .await
                        .is_some();
                    (one.elapsed(), owned)
                }
            }))
            .await;
            per_radio.add(started.elapsed());
            for (elapsed, owned) in timed {
                single.add(elapsed);
                lookups += 1;
                owned_hits += usize::from(owned);
            }
        }
        lines.push(single.report());
        lines.push(per_radio.report());
        let line = format!("MATCH|lookups={lookups}|owned={owned_hits}");
        println!("{line}");
        lines.push(line);
    }

    fn adjacent_repeats(songs: &[Song]) -> usize {
        songs
            .windows(2)
            .filter(|pair| pair[0].artist.eq_ignore_ascii_case(&pair[1].artist))
            .count()
    }

    fn distinct_artists(songs: &[Song]) -> usize {
        songs
            .iter()
            .map(|song| song.artist.to_lowercase())
            .collect::<HashSet<_>>()
            .len()
    }

    let ms = |value| Latency::After(Duration::from_millis(value));
    let request_for = |index: usize, scenario: &Scenario| {
        let (artist, title) = &seeds.songs[index % seeds.songs.len()];
        SourceAsk {
            seed: if scenario.unknown_outside_song {
                RadioSeed::new(artist, format!("Not In The Graph {index}"), Some(240), None)
            } else {
                library_seed(index % seeds.songs.len(), artist, title)
            },
            count: scenario.count,
            listener: Some(OWNER.to_string()),
            auth: auth.clone(),
            bans: IgnoreCaseKeys::default(),
            resolver: resolver.clone(),
            client_order: scenario.client_order,
            discovery_target: scenario.discovery,
        }
    };
    let seeds_per_scenario = env_number("OCTO_RADIO_BENCH_SEEDS", 40);
    let before_twice = env_number("OCTO_RADIO_BENCH_BEFORE_TWICE", 0) > 0;
    let mut picks_by_scenario: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
    if section("radio") {
        for scenario in scenarios() {
            if !wanted("OCTO_RADIO_BENCH_SCENARIOS", scenario.name) {
                continue;
            }
            let seeds_here = if scenario.seeds > 6 {
                seeds_per_scenario
            } else {
                scenario.seeds
            };
            let one_part = radio_service(&library, &graph, &scenario);
            let baseline = radio_service(&library, &graph, &scenario);
            let two_part = Arc::new(radio_service(&library, &graph, &scenario));
            let mut after = Stats::new(&format!("radio.one-part[{}]", scenario.name));
            let mut before = Stats::new(&format!("radio.waiting-for-all(before)[{}]", scenario.name));
            let mut head_stats = Stats::new(&format!("radio.two-part-first-list[{}]", scenario.name));
            let mut rest_stats = Stats::new(&format!("radio.two-part-full-queue[{}]", scenario.name));
            let mut sizes = Vec::new();
            let mut picks = Vec::new();
            let mut same_as_before = 0usize;
            let mut before_same_twice = 0usize;
            let mut led = 0usize;
            let mut moved = 0usize;
            let mut not_in_one_part = 0usize;
            let mut queued = 0usize;
            let mut seam_repeats = 0usize;
            let variants = if scenario.client_order { 3 } else { 2 };
            for index in 0..seeds_here {
                let request = request_for(index, &scenario);
                let mut now = Vec::new();
                let mut then = Vec::new();
                let mut queue: Option<(Vec<Song>, usize)> = None;
                for turn in 0..variants {
                    let started = Instant::now();
                    match (turn + index) % variants {
                        0 => {
                            now = one_part
                                .build(
                                    &request.seed,
                                    request.count,
                                    request.listener.as_deref(),
                                    &request.auth,
                                    &request.bans,
                                    &request.resolver,
                                    request.client_order,
                                    request.discovery_target,
                                )
                                .await;
                            after.add(started.elapsed());
                        }
                        1 => {
                            then = baseline.build_waiting_for_all(&request).await;
                            before.add(started.elapsed());
                        }
                        _ => {
                            let (head, token) = two_part.start(request.clone()).await;
                            head_stats.add(started.elapsed());
                            let head_len = head.len();
                            let mut all = head;
                            if let Some(token) = token {
                                led += 1;
                                all.extend(rest_songs(two_part.follow_up(&token, Some(OWNER)).await));
                            }
                            rest_stats.add(started.elapsed());
                            queue = Some((all, head_len));
                        }
                    }
                }
                same_as_before += usize::from(picks_key(&now) == picks_key(&then));
                if before_twice {
                    let again = baseline.build_waiting_for_all(&request).await;
                    before_same_twice += usize::from(picks_key(&again) == picks_key(&then));
                }
                if let Some((all, head_len)) = queue {
                    let whole: HashSet<String> = picks_key(&now).into_iter().collect();
                    let got = picks_key(&all);
                    not_in_one_part += got.iter().filter(|key| !whole.contains(*key)).count();
                    queued += got.len();
                    moved += usize::from(got != picks_key(&now));
                    if head_len > 0
                        && all.len() > head_len
                        && all[head_len - 1]
                            .artist
                            .eq_ignore_ascii_case(&all[head_len].artist)
                    {
                        seam_repeats += 1;
                    }
                }
                sizes.push(now.len());
                picks.push(picks_key(&now));
            }
            lines.push(before.report());
            lines.push(after.report());
            let line = format!(
                "SAME|{}|one-part radios with the same songs in the same order as waiting for all={same_as_before}/{seeds_here}",
                scenario.name
            );
            println!("{line}");
            lines.push(line);
            if before_twice {
                let line = format!(
                    "BEFORE-TWICE|{}|waiting-for-all radios that came out the same when built again={before_same_twice}/{seeds_here}",
                    scenario.name
                );
                println!("{line}");
                lines.push(line);
            }
            if scenario.client_order {
                lines.push(head_stats.report());
                lines.push(rest_stats.report());
                let line = format!(
                    "TWO-PART|{}|led-by-local={led}/{seeds_here}|queues-differing-from-one-part={moved}|songs-not-in-one-part={not_in_one_part}/{queued}|same-artist-across-the-seam={seam_repeats}",
                    scenario.name
                );
                println!("{line}");
                lines.push(line);
            }
            let line = format!(
                "SIZES|{}|min={}|max={}|mean={:.1}",
                scenario.name,
                sizes.iter().min().copied().unwrap_or(0),
                sizes.iter().max().copied().unwrap_or(0),
                sizes.iter().sum::<usize>() as f64 / sizes.len().max(1) as f64
            );
            println!("{line}");
            lines.push(line);
            picks_by_scenario.insert(scenario.name.to_string(), picks);
        }
        note_rss("after radio starts", &mut lines);
    }

    if section("deadline") {
        let scenario = Scenario {
            name: "other-apps(count50,no-discovery)",
            latencies: [ms(300), ms(800), ms(500)],
            network: true,
            count: 50,
            client_order: false,
            discovery: None,
            seeds: 0,
            unknown_outside_song: false,
        };
        let whole = radio_service(&library, &graph, &scenario);
        let early = radio_service(&library, &graph, &scenario);
        for deadline_ms in [400u64, 600] {
            let mut whole_stats = Stats::new(&format!("deadline.every-source[{}]", scenario.name));
            let mut early_stats =
                Stats::new(&format!("deadline.answer-at-{deadline_ms}ms[{}]", scenario.name));
            let mut filled = (0usize, 0usize);
            let mut changed = 0usize;
            let mut same = 0usize;
            let mut adjacent = (0usize, 0usize);
            let mut artists = (0usize, 0usize);
            for index in 0..seeds_per_scenario {
                let request = request_for(index, &scenario);
                let mut full = Vec::new();
                let mut soon = Vec::new();
                for turn in 0..2 {
                    let started = Instant::now();
                    if (turn + index) % 2 == 0 {
                        full = whole
                            .build(
                                &request.seed,
                                request.count,
                                request.listener.as_deref(),
                                &request.auth,
                                &request.bans,
                                &request.resolver,
                                request.client_order,
                                request.discovery_target,
                            )
                            .await;
                        whole_stats.add(started.elapsed());
                    } else {
                        soon = early
                            .build_by_deadline(&request, Duration::from_millis(deadline_ms))
                            .await;
                        early_stats.add(started.elapsed());
                    }
                }
                let in_full: HashSet<String> = picks_key(&full).into_iter().collect();
                changed += picks_key(&soon)
                    .iter()
                    .filter(|key| !in_full.contains(*key))
                    .count();
                same += usize::from(picks_key(&soon) == picks_key(&full));
                filled = (filled.0 + full.len(), filled.1 + soon.len());
                adjacent = (
                    adjacent.0 + adjacent_repeats(&full),
                    adjacent.1 + adjacent_repeats(&soon),
                );
                artists = (
                    artists.0 + distinct_artists(&full),
                    artists.1 + distinct_artists(&soon),
                );
            }
            lines.push(whole_stats.report());
            lines.push(early_stats.report());
            let radios = seeds_per_scenario.max(1);
            let line = format!(
                "DEADLINE|{deadline_ms}ms|{}|fill every-source={}/{} at-deadline={}/{}|songs not in the every-source radio={changed}/{}|identical radios={same}/{radios}|same artist back to back every-source={} at-deadline={}|distinct artists per radio every-source={:.1} at-deadline={:.1}",
                scenario.name,
                filled.0,
                radios * scenario.count as usize,
                filled.1,
                radios * scenario.count as usize,
                filled.1,
                adjacent.0,
                adjacent.1,
                artists.0 as f64 / radios as f64,
                artists.1 as f64 / radios as f64,
            );
            println!("{line}");
            lines.push(line);
        }
    }

    if section("bounds") {
        let bounded = Scenario {
            name: "bounds",
            latencies: [ms(300), ms(800), ms(500)],
            network: true,
            count: 30,
            client_order: true,
            discovery: None,
            seeds: 0,
            unknown_outside_song: false,
        };
        let service = Arc::new(radio_service(&library, &graph, &bounded));
        let mut most_kept = 0usize;
        for (start, end) in [(0, 1000), (1000, 2000)] {
            for index in start..end {
                let _ = service.start(request_for(index, &bounded)).await;
                most_kept = most_kept.max(service.follow_ups_kept());
            }
            let line = format!(
                "BOUNDS|{end} two-part radios never followed up|most kept={most_kept}|kept now={}|rest bytes={}",
                service.follow_ups_kept(),
                service.follow_up_bytes()
            );
            println!("{line}");
            lines.push(line);
            note_rss(
                &format!("after {end} two-part radios never followed up"),
                &mut lines,
            );
        }
        for index in 2000..2300 {
            let request = request_for(index, &bounded);
            let _ = service
                .build(
                    &request.seed,
                    request.count,
                    request.listener.as_deref(),
                    &request.auth,
                    &request.bans,
                    &request.resolver,
                    true,
                    None,
                )
                .await;
        }
        note_rss(
            "after 300 more one-part radios (control: no follow-ups)",
            &mut lines,
        );
        let concurrent = futures::future::join_all((0..50).map(|index| {
            let service = Arc::clone(&service);
            let request = request_for(index, &bounded);
            async move {
                let (head, token) = service.start(request).await;
                let rest = match token {
                    Some(token) => rest_songs(service.follow_up(&token, Some(OWNER)).await),
                    None => Vec::new(),
                };
                head.len() + rest.len()
            }
        }))
        .await;
        let line = format!(
            "BOUNDS|50 concurrent two-part radios followed up|songs={}|kept after={}",
            concurrent.iter().sum::<usize>(),
            service.follow_ups_kept()
        );
        println!("{line}");
        lines.push(line);
        note_rss("after 50 concurrent two-part radios", &mut lines);
    }

    if let Some(out_dir) = out_dir {
        std::fs::create_dir_all(&out_dir).expect("out dir");
        std::fs::write(
            out_dir.join(format!("picks-{label}.json")),
            serde_json::to_vec_pretty(&picks_by_scenario).expect("picks json"),
        )
        .expect("write picks");
        std::fs::write(out_dir.join(format!("bench-{label}.txt")), lines.join("\n")).expect("write report");
    }
    library.stop().await;
}
