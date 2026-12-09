//! The own library's test kit: a store in a temporary folder, a library on an in-memory root
//! with its seam, readers and scanner, a manual clock and timer, a scripted extractor and
//! Navidrome's derivation.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use octo_core::settings::OwnLibrarySettings;
use octo_library::LibPath;
use octo_library::derive::NavidromeDeriver;
use octo_library::extract::container_for_name;
use octo_library::ids::OsRandom;
use octo_library::read::{
    AudioProperties, Container, ExtractSource, Extractor, ParseBudget, PictureMark, RawRead, ReadError,
    ReadSeek,
};
use octo_library::rules::{LibraryRules, NavidromeSettings, NavidromeVersion, RULE_TABLES, table_for};
use octo_store::{Store, StoreError};
use parking_lot::Mutex;
use rusqlite::{Connection, ToSql};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::clock::ManualClock;
use super::kinds::PassPhase;
use super::mem_fs::{InodeMode, MemFs};
use super::meta;
use super::scanner::{
    AcceptMode, HookAction, PassError, PassOutcome, PassRequest, PhaseHook, ReadFile, ReaderSet, ScanDeps,
    Scanner, WindowMark, read_one,
};
use super::schema;
use super::seam::{RootSeam, SeamConfig};
use super::seam_types::{RootFs, SlotClass};
use super::skips::SkipRules;
use super::state::LibraryStateCell;
use super::timer::ManualTimer;

/// The kit clock's start: well after every time the in-memory root gives a file, so no file is
/// racy unless a test dates it so.
pub const KIT_START_MS: i64 = 1_800_000_000_000;

/// A scripted body for one song.
pub fn song(title: &str, album: &str, artist: &str, track: u32) -> String {
    format!("title={title};album={album};artist={artist};track={track}")
}

fn tag_name(key: &str) -> String {
    match key {
        "album_artist" | "albumartist" => "albumartist".to_owned(),
        "track" => "tracknumber".to_owned(),
        "disc" => "discnumber".to_owned(),
        "mbz" => "musicbrainz_releasetrackid".to_owned(),
        other => other.to_lowercase(),
    }
}

fn audio_for(fmt: &str, seconds: f64) -> AudioProperties {
    let (codec, bit_rate, bit_depth) = match fmt {
        "mp3" => ("MP3", 320, None),
        "m4a" => ("AAC", 256, None),
        "ogg" => ("Vorbis", 192, None),
        _ => ("FLAC", 900, Some(16)),
    };
    AudioProperties {
        duration_ms: (seconds * 1000.0).round() as i64,
        bit_rate,
        sample_rate: 44_100,
        bit_depth,
        channels: 2,
        codec: codec.to_owned(),
    }
}

/// The scripted extractor; see the table above for the bodies it reads.
#[derive(Debug, Default)]
pub struct ScriptedExtractor {
    versions: Mutex<BTreeMap<Container, u32>>,
    stalls_released: AtomicBool,
    reads: AtomicUsize,
}

impl ScriptedExtractor {
    pub fn new() -> Arc<ScriptedExtractor> {
        Arc::new(ScriptedExtractor::default())
    }

    pub fn set_version(&self, container: Container, version: u32) {
        self.versions.lock().insert(container, version);
    }

    pub fn release_stalls(&self) {
        self.stalls_released.store(true, Ordering::SeqCst);
    }

    /// Parses run (each body read once counts one).
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn parse(
        text: &str,
        name: &LibPath,
    ) -> Result<(BTreeMap<String, Vec<String>>, AudioProperties), ReadError> {
        let ext = name.go_ext();
        let suffix = String::from_utf8_lossy(ext.strip_prefix(b".").unwrap_or(ext)).to_lowercase();
        if text.trim_start().starts_with('{') {
            let step: serde_json::Value =
                serde_json::from_str(text).map_err(|error| ReadError::permanent(error.to_string()))?;
            let fmt = step["fmt"].as_str().unwrap_or(&suffix).to_owned();
            let seconds = step["dur"].as_f64().unwrap_or(180.0);
            let mut tags = BTreeMap::new();
            if !step["notags"].as_bool().unwrap_or(false)
                && let Some(map) = step["tags"].as_object()
            {
                for (key, value) in map {
                    let value = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
                    tags.insert(tag_name(key), vec![value]);
                }
            }
            return Ok((tags, audio_for(&fmt, seconds)));
        }
        let mut tags = BTreeMap::new();
        let mut seconds = 180.0;
        for pair in text.split(';').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| ReadError::permanent(format!("not a scripted body: {text:?}")))?;
            if key == "dur" {
                seconds = value
                    .parse()
                    .map_err(|_| ReadError::permanent("dur is not a number"))?;
            } else {
                tags.insert(tag_name(key), vec![value.to_owned()]);
            }
        }
        Ok((tags, audio_for(&suffix, seconds)))
    }
}

impl Extractor for ScriptedExtractor {
    fn container_of(&self, name: &LibPath) -> Option<Container> {
        Some(container_for_name(name))
    }

    fn extract_version(&self, container: Container) -> u32 {
        self.versions.lock().get(&container).copied().unwrap_or(1)
    }

    fn extract(
        &self,
        file: &mut dyn ReadSeek,
        name: &LibPath,
        _size: u64,
        budget: &ParseBudget,
    ) -> Result<RawRead, ReadError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let mut body = Vec::new();
        if let Err(error) = file.read_to_end(&mut body) {
            if budget.expired() {
                return Err(ReadError::deadline());
            }
            return Err(ReadError::transient(error.to_string()));
        }
        let text = String::from_utf8_lossy(&body).into_owned();
        match text.trim() {
            "unreadable" => return Err(ReadError::permanent("the file is damaged")),
            "transient" => return Err(ReadError::transient("the file could not be read now")),
            "panic" => panic!("a scripted parse panicked"),
            "loop" => loop {
                if budget.expired() {
                    return Err(ReadError::deadline());
                }
                std::thread::yield_now();
            },
            "stall" => {
                while !self.stalls_released.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                return Err(ReadError::deadline());
            }
            _ => {}
        }
        let (mut tags, audio) = ScriptedExtractor::parse(&text, name)?;
        // `v2.<tag>=<value>`: what a version 2 reader of the container reads for that tag in
        // place of the plain one; a version 1 reader passes over it.
        let newer = self.extract_version(container_for_name(name)) >= 2;
        let versioned: Vec<String> = tags
            .keys()
            .filter(|key| key.starts_with("v2."))
            .cloned()
            .collect();
        for key in versioned {
            // `v2.unreadable=1`: a version 2 reader cannot read the file.
            if newer && key == "v2.unreadable" {
                return Err(ReadError::permanent("the file is damaged"));
            }
            if let Some(values) = tags.remove(&key)
                && newer
            {
                tags.insert(key["v2.".len()..].to_owned(), values);
            }
        }
        // `pic=<text>`: one embedded picture of those bytes; `pic=unmarked`: a picture the
        // reader counted but did not mark.
        let picture = tags.remove("pic").and_then(|values| values.into_iter().next());
        let picture_marks = match picture.as_deref() {
            None => Some(Vec::new()),
            Some("unmarked") => None,
            Some(bytes) => Some(vec![PictureMark::of(bytes.as_bytes())]),
        };
        Ok(RawRead {
            container: container_for_name(name),
            source: ExtractSource::Rust,
            tags,
            audio,
            has_picture: picture.is_some(),
            lyrics: BTreeMap::new(),
            picture_marks,
        })
    }
}

#[derive(Clone, Debug)]
pub struct KitOptions {
    pub birth_times: bool,
    /// The Navidrome version whose rules and audio table the root uses (`None`: Octo mode).
    pub version: Option<NavidromeVersion>,
    pub settings: NavidromeSettings,
    pub watchdog_ms: u64,
    pub parse_deadline_ms: u64,
    pub racy_window_ms: u64,
    pub inodes: InodeMode,
    pub scan_threads: i32,
    pub quick_scan_minutes: i32,
    pub watch: bool,
    pub trash: Option<LibPath>,
}

impl Default for KitOptions {
    fn default() -> KitOptions {
        KitOptions {
            birth_times: false,
            version: None,
            settings: NavidromeSettings::default(),
            watchdog_ms: 50,
            parse_deadline_ms: 200,
            racy_window_ms: 2_000,
            inodes: InodeMode::Kept,
            scan_threads: 6,
            quick_scan_minutes: 15,
            watch: false,
            trash: None,
        }
    }
}

/// One library root of the kit's store.
pub struct Root {
    pub lib: i64,
    pub fs: Arc<MemFs>,
    pub seam: Arc<RootSeam>,
    pub readers: Arc<ReaderSet>,
    pub state: LibraryStateCell,
    pub scanner: Scanner,
}

pub struct Kit {
    pub store: Store,
    pub lib: i64,
    pub fs: Arc<MemFs>,
    pub seam: Arc<RootSeam>,
    pub readers: Arc<ReaderSet>,
    pub state: LibraryStateCell,
    pub scanner: Scanner,
    pub clock: Arc<ManualClock>,
    pub timer: Arc<ManualTimer>,
    pub extractor: Arc<ScriptedExtractor>,
    pub settings: watch::Sender<OwnLibrarySettings>,
    pub options: KitOptions,
    _dir: tempfile::TempDir,
}

/// A whole pass held at a phase; `resume` lets it end, `stop` stops it there as a restart would.
pub struct PausedPass {
    release: Arc<Notify>,
    action: Arc<Mutex<HookAction>>,
    task: JoinHandle<Result<PassOutcome, PassError>>,
    scanner: Scanner,
}

impl PausedPass {
    pub async fn resume(self) -> PassOutcome {
        self.finish(HookAction::Continue).await.expect("the pass ends")
    }

    pub async fn stop(self) -> PassError {
        self.finish(HookAction::Stop).await.expect_err("the pass stops")
    }

    pub async fn finish(self, action: HookAction) -> Result<PassOutcome, PassError> {
        *self.action.lock() = action;
        self.release.notify_one();
        let result = self.task.await.expect("the pass task ends");
        self.scanner.set_phase_hook(None);
        result
    }
}

fn config(options: &KitOptions) -> SeamConfig {
    SeamConfig {
        watchdog: Duration::from_millis(options.watchdog_ms),
        parse_deadline: Duration::from_millis(options.parse_deadline_ms),
        racy_window: Duration::from_millis(options.racy_window_ms),
    }
}

/// Readers for a root: the scripted extractor, Navidrome's derivation, the version's rules.
pub fn readers_for(
    extractor: Arc<ScriptedExtractor>,
    options: &KitOptions,
    navidrome_library_id: i64,
) -> ReaderSet {
    let table = table_for(options.version).table().unwrap_or(&RULE_TABLES[0]);
    let mut settings = options.settings.clone();
    settings.pid_album = table.album.to_owned();
    settings.pid_track = table.track.to_owned();
    let skips = SkipRules::new(&settings, options.version, options.trash.clone(), options.watch);
    ReaderSet::new(
        extractor,
        Arc::new(NavidromeDeriver::new()),
        settings,
        LibraryRules::defaults(table),
        options.version,
        skips,
        navidrome_library_id,
        LibPath::root(),
    )
}

impl Kit {
    pub async fn new() -> Kit {
        Kit::with(KitOptions::default()).await
    }

    pub async fn with(options: KitOptions) -> Kit {
        let dir = tempfile::tempdir().expect("a temporary folder");
        let store = Store::open(dir.path().join("library.db"), schema::schema()).expect("the store starts");
        store.opened().await.expect("the store opens");
        let clock = ManualClock::new(KIT_START_MS);
        let timer = ManualTimer::new();
        let own = OwnLibrarySettings {
            scan_threads: options.scan_threads,
            quick_scan_minutes: options.quick_scan_minutes,
            ..Default::default()
        };
        let (settings, _) = watch::channel(own);
        let extractor = ScriptedExtractor::new();
        let lib = add_library(&store, "Music", "/music", 1).await;
        let root = build_root(&store, &clock, &timer, &settings, &extractor, &options, lib, 1);
        Kit {
            store,
            lib,
            fs: root.fs,
            seam: root.seam,
            readers: root.readers,
            state: root.state,
            scanner: root.scanner,
            clock,
            timer,
            extractor,
            settings,
            options,
            _dir: dir,
        }
    }

    /// A second root in the same store (the golden replay's `/music2`).
    pub async fn second_root(&self, name: &str, navidrome_library_id: i64) -> Root {
        let lib = add_library(&self.store, name, &format!("/{name}"), navidrome_library_id).await;
        build_root(
            &self.store,
            &self.clock,
            &self.timer,
            &self.settings,
            &self.extractor,
            &self.options,
            lib,
            navidrome_library_id,
        )
    }

    /// Moves the clock and the timer together.
    pub fn advance(&self, ms: u64) {
        self.clock.advance(i64::try_from(ms).expect("fits"));
        self.timer.advance(Duration::from_millis(ms));
    }

    /// Runs one pass now; each pass starts one millisecond after the last, so rows a pass marks
    /// are never dated with the rows an earlier pass marked.
    pub async fn pass(&self, request: PassRequest) -> Result<PassOutcome, PassError> {
        pass_on(&self.clock, &self.scanner, request).await
    }

    pub async fn whole_pass(&self) -> PassOutcome {
        self.pass(PassRequest::Whole {
            full: false,
            accept: AcceptMode::No,
        })
        .await
        .expect("the whole pass ends")
    }

    pub async fn full_pass(&self) -> PassOutcome {
        self.pass(PassRequest::Whole {
            full: true,
            accept: AcceptMode::No,
        })
        .await
        .expect("the full pass ends")
    }

    pub async fn accept_pass(&self, accept: AcceptMode) -> PassOutcome {
        self.pass(PassRequest::Whole { full: false, accept })
            .await
            .expect("the pass ends")
    }

    pub async fn watcher_pass(&self, targets: &[&str], window: WindowMark) -> PassOutcome {
        self.pass(PassRequest::Watcher {
            targets: targets.iter().map(|t| LibPath::from_text(t)).collect(),
            window,
        })
        .await
        .expect("the watcher pass ends")
    }

    pub async fn reread_pass(&self) -> PassOutcome {
        self.pass(PassRequest::Reread)
            .await
            .expect("the reread pass ends")
    }

    /// Starts a whole pass and returns once it reached `at`.
    pub async fn whole_pass_paused(&self, at: PassPhase) -> PausedPass {
        let reached = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let action = Arc::new(Mutex::new(HookAction::Continue));
        let hook: PhaseHook = {
            let reached = Arc::clone(&reached);
            let release = Arc::clone(&release);
            let action = Arc::clone(&action);
            Arc::new(move |phase: PassPhase| {
                let reached = Arc::clone(&reached);
                let release = Arc::clone(&release);
                let action = Arc::clone(&action);
                Box::pin(async move {
                    if phase != at {
                        return HookAction::Continue;
                    }
                    reached.notify_one();
                    release.notified().await;
                    *action.lock()
                }) as Pin<Box<dyn Future<Output = HookAction> + Send>>
            })
        };
        self.scanner.set_phase_hook(Some(hook));
        self.clock.advance(1);
        let scanner = self.scanner.clone();
        let task = tokio::spawn(async move {
            scanner
                .run_pass(
                    PassRequest::Whole {
                        full: false,
                        accept: AcceptMode::No,
                    },
                    &CancellationToken::new(),
                )
                .await
        });
        reached.notified().await;
        PausedPass {
            release,
            action,
            task,
            scanner: self.scanner.clone(),
        }
    }

    /// A whole pass stopped after every read committed, before its reconcile.
    pub async fn whole_pass_stopped_after_reads(&self) -> PassError {
        self.whole_pass_paused(PassPhase::Reconciling).await.stop().await
    }

    /// Reads one file as ingest does, on the ingest slot.
    pub async fn read_file(&self, path: &str) -> ReadFile {
        let path = LibPath::from_text(path);
        let stat = self.fs.stat_of(&path.display());
        read_one(
            &self.seam,
            &self.readers,
            SlotClass::Ingest,
            self.lib,
            &path,
            stat,
        )
        .await
        .expect("the file reads")
    }

    pub async fn query<T, F>(&self, sql: &str, f: F) -> T
    where
        F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let sql = sql.to_owned();
        self.store
            .read(move |conn| conn.query_row(&sql, [], f))
            .await
            .expect("the query answers")
    }

    pub async fn query_with<T, P, F>(&self, sql: &str, param: P, f: F) -> T
    where
        P: ToSql + Send + 'static,
        F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let sql = sql.to_owned();
        self.store
            .read(move |conn| conn.query_row(&sql, [param], f))
            .await
            .expect("the query answers")
    }

    /// Every song row's `(path, id)` with `path` empty for a missing row, in key order.
    pub async fn songs(&self) -> Vec<(Option<String>, String)> {
        songs_of(&self.store, self.lib).await
    }

    /// The id of the present row at `path`.
    pub async fn id_at(&self, path: &str) -> Option<String> {
        id_at(&self.store, self.lib, path).await
    }

    /// The present paths with their ids.
    pub async fn present(&self) -> BTreeMap<String, String> {
        self.songs()
            .await
            .into_iter()
            .filter_map(|(path, id)| path.map(|path| (path, id)))
            .collect()
    }

    pub async fn missing_ids(&self) -> BTreeSet<String> {
        self.songs()
            .await
            .into_iter()
            .filter(|(path, _)| path.is_none())
            .map(|(_, id)| id)
            .collect()
    }

    /// What an id names now: `Some((live id, present))`, through an alias when it is one.
    pub async fn resolve(&self, id: &str) -> Option<(String, bool)> {
        resolve(&self.store, id).await
    }

    pub async fn close(self) {
        self.store.close().await;
    }
}

async fn add_library(store: &Store, name: &str, root: &str, navidrome_library_id: i64) -> i64 {
    let name = name.to_owned();
    let root = root.to_owned();
    store
        .write(move |ctx| {
            let conn: &Connection = ctx;
            meta::create_library(
                conn,
                &name,
                Path::new(&root),
                navidrome_library_id,
                &LibPath::root(),
                KIT_START_MS,
            )
            .map_err(StoreError::Sql)
        })
        .await
        .expect("the library row")
}

#[allow(clippy::too_many_arguments)]
fn build_root(
    store: &Store,
    clock: &Arc<ManualClock>,
    timer: &Arc<ManualTimer>,
    settings: &watch::Sender<OwnLibrarySettings>,
    extractor: &Arc<ScriptedExtractor>,
    options: &KitOptions,
    lib: i64,
    navidrome_library_id: i64,
) -> Root {
    let fs = Arc::new(MemFs::new());
    fs.set_inode_mode(options.inodes);
    fs.set_birth_times(options.birth_times);
    let state = LibraryStateCell::new();
    let seam = RootSeam::new(
        Arc::clone(&fs) as Arc<dyn RootFs>,
        Arc::clone(clock) as Arc<dyn super::clock::Clock>,
        state.clone(),
        config(options),
    );
    let readers = Arc::new(readers_for(Arc::clone(extractor), options, navidrome_library_id));
    let scanner = Scanner::new(ScanDeps {
        lib,
        store: store.clone(),
        state: state.clone(),
        clock: Arc::clone(clock) as Arc<dyn super::clock::Clock>,
        timer: Arc::clone(timer) as Arc<dyn super::timer::Timer>,
        seam: Arc::clone(&seam),
        readers: Arc::clone(&readers),
        ids: Box::new(OsRandom),
        reserved: Arc::new(|_: &str| false),
        settings: settings.subscribe(),
    });
    Root {
        lib,
        fs,
        seam,
        readers,
        state,
        scanner,
    }
}

impl Root {
    pub async fn whole_pass(&self, clock: &ManualClock) -> PassOutcome {
        self.pass(
            clock,
            PassRequest::Whole {
                full: false,
                accept: AcceptMode::No,
            },
        )
        .await
        .expect("the whole pass ends")
    }

    pub async fn pass(&self, clock: &ManualClock, request: PassRequest) -> Result<PassOutcome, PassError> {
        clock.advance(1);
        self.scanner.run_pass(request, &CancellationToken::new()).await
    }
}

async fn pass_on(
    clock: &ManualClock,
    scanner: &Scanner,
    request: PassRequest,
) -> Result<PassOutcome, PassError> {
    clock.advance(1);
    scanner.run_pass(request, &CancellationToken::new()).await
}

pub async fn songs_of(store: &Store, lib: i64) -> Vec<(Option<String>, String)> {
    store
        .read(move |conn| {
            let mut statement = conn.prepare("SELECT rel_path, id FROM song WHERE lib = ?1 ORDER BY sk")?;
            let rows = statement
                .query_map([lib], |row| {
                    Ok((
                        row.get::<_, Option<Vec<u8>>>(0)?
                            .map(|path| String::from_utf8_lossy(&path).into_owned()),
                        row.get::<_, String>(1)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .expect("the songs read")
}

pub async fn id_at(store: &Store, lib: i64, path: &str) -> Option<String> {
    let path = path.as_bytes().to_vec();
    store
        .read(move |conn| {
            use rusqlite::OptionalExtension;
            conn.query_row(
                "SELECT id FROM song WHERE lib = ?1 AND rel_path = ?2",
                rusqlite::params![lib, path],
                |row| row.get(0),
            )
            .optional()
        })
        .await
        .expect("the id reads")
}

pub async fn resolve(store: &Store, id: &str) -> Option<(String, bool)> {
    let id = id.to_owned();
    store
        .read(move |conn| {
            use rusqlite::OptionalExtension;
            conn.query_row(
                "SELECT s.id, s.rel_path IS NOT NULL FROM song s
                 WHERE s.id = ?1 OR s.sk = (SELECT sk FROM song_alias WHERE id = ?1)",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
        })
        .await
        .expect("the id resolves")
}
