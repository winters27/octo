use std::error::Error as _;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Local, LocalResult, NaiveDate, TimeDelta, TimeZone, Timelike, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use octo_core::last_fm::{SimilarArtist, SimilarTrack};
use octo_core::radio::radio_provider::OPEN_MUSIC_GRAPH;
use octo_core::radio::{RadioAnswer, RadioMatch, RadioSeed};
use octo_core::settings::{RadioSourceSettings, SettingsStore};
use parking_lot::Mutex;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::open_music_graph_store::{
    GRAPH_HEADER_PEEK_BYTES, GraphTrackHit, MAX_SNAPSHOT_BYTES, OpenMusicGraphStatus, OpenMusicGraphStore,
    SnapshotEncoding, is_update_address_note, peek_built_unix_s, utc_100ns,
};
use super::radio_source::IRadioSource;
use crate::services::gate::gated_fs;
use crate::services::http_client_factory;

const OCTODELTA_MAGIC: &[u8; 8] = b"OCTODL01";
const MAX_DOWNLOAD_BYTES: u64 = MAX_SNAPSHOT_BYTES + 1024 * 1024;
const MAX_DELTA_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_REDIRECT_HOPS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const SCHEDULER_INTERVAL: Duration = Duration::from_secs(15 * 60);
const FAILED_RETRY_BACKOFF: TimeDelta = TimeDelta::hours(6);
const DL_TEMP_FILENAME: &str = ".octo-music-graph.dl.tmp";

const ERR_INVALID_URL: &str = "Catalog update address must be blank or a valid web address.";
const ERR_URL_CREDENTIALS: &str = "Catalog update address cannot include a username or password.";
const ERR_BLOCKED_ADDRESS: &str = "That catalog update address is not allowed.";
const ERR_NO_LOCAL_CATALOG: &str = "No catalog file was found in your server config folder.";
const ERR_READ_LOCAL_CATALOG: &str = "Could not read the catalog file on the server.";
const ERR_SAVE_CATALOG: &str = "Could not save the catalog file on the server.";
const ERR_DOWNLOAD_FAILED: &str = "Could not download the catalog update. Check the address and try again.";
const ERR_DOWNLOAD_TIMEOUT: &str = "The catalog download timed out. Try again later.";
const ERR_FILE_TOO_LARGE: &str = "The catalog file is larger than the 512 MB limit.";
const ERR_UPDATE_TOO_LARGE: &str = "The catalog update is larger than the allowed limit.";
const ERR_CATALOG_CORRUPT: &str = "The catalog file failed its integrity check and was not installed.";
const ERR_UPDATE_FAILED: &str = "Could not update the catalog. Try again later.";

#[derive(Debug)]
struct BlockedGraphUrlError(String);

impl fmt::Display for BlockedGraphUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BlockedGraphUrlError {}

struct SafeDnsResolver;

impl Resolve for SafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            if is_blocked_metadata_host(&host) {
                warn!("Blocked Open Music Graph DNS lookup for metadata host '{host}'");
                let err: Box<dyn std::error::Error + Send + Sync> =
                    Box::new(BlockedGraphUrlError(ERR_BLOCKED_ADDRESS.to_string()));
                return Err(err);
            }
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
                .collect();
            if addrs.is_empty() {
                let err: Box<dyn std::error::Error + Send + Sync> = Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("Host '{host}' did not resolve to any address."),
                ));
                return Err(err);
            }
            for addr in &addrs {
                if is_blocked_ssrf_ip(addr.ip()) {
                    warn!(
                        "Blocked Open Music Graph host '{host}' resolving to {}",
                        addr.ip()
                    );
                    let err: Box<dyn std::error::Error + Send + Sync> =
                        Box::new(BlockedGraphUrlError(ERR_BLOCKED_ADDRESS.to_string()));
                    return Err(err);
                }
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

pub fn build_graph_http_client() -> reqwest::Client {
    http_client_factory::builder()
        .no_gzip()
        .no_deflate()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .dns_resolver(Arc::new(SafeDnsResolver))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() > MAX_REDIRECT_HOPS {
                return attempt.error("too many redirects");
            }
            if let Err(msg) = validate_graph_url(attempt.url().as_str()) {
                warn!("Blocked Open Music Graph redirect to {}: {msg}", attempt.url());
                return attempt.error(BlockedGraphUrlError(msg));
            }
            attempt.follow()
        }))
        .build()
        .expect("open music graph HTTP client builds")
}

pub struct OpenMusicGraphRadioSource {
    store: Arc<OpenMusicGraphStore>,
    settings: Arc<SettingsStore>,
}

impl OpenMusicGraphRadioSource {
    pub fn new(store: Arc<OpenMusicGraphStore>, settings: Arc<SettingsStore>) -> Self {
        Self { store, settings }
    }
}

fn to_similar_tracks(hits: Vec<GraphTrackHit>) -> Vec<SimilarTrack> {
    hits.into_iter()
        .map(|hit| {
            SimilarTrack::new(hit.artist, hit.title, hit.score)
                .with_provider(Some(OPEN_MUSIC_GRAPH.to_string()))
        })
        .collect()
}

#[async_trait]
impl IRadioSource for OpenMusicGraphRadioSource {
    fn provider(&self) -> &'static str {
        OPEN_MUSIC_GRAPH
    }

    fn available(&self) -> bool {
        self.settings.current().radio_sources.open_music_graph && self.store.has_data()
    }

    fn local(&self) -> bool {
        true
    }

    async fn songs_like(
        &self,
        seed: &RadioSeed,
        count: i32,
        _auth: &IndexMap<String, String>,
    ) -> anyhow::Result<RadioAnswer> {
        let limit = count.max(0) as usize;
        if limit == 0 {
            return Ok(RadioAnswer::nothing(OPEN_MUSIC_GRAPH));
        }
        let artist_mbid = seed
            .library_song
            .as_ref()
            .and_then(|song| song.music_brainz_artist_ids.first().map(String::as_str))
            .filter(|id| !id.is_empty());

        if seed.is_artist() {
            let hits = self.store.artist_songs(&seed.artist, artist_mbid, limit);
            let r#match = if hits.is_empty() {
                RadioMatch::None
            } else {
                RadioMatch::ArtistsTrusted
            };
            return Ok(RadioAnswer::new(
                OPEN_MUSIC_GRAPH,
                r#match,
                to_similar_tracks(hits),
                Vec::new(),
            ));
        }

        let rec_mbid = seed
            .library_song
            .as_ref()
            .and_then(|song| song.music_brainz_recording_id.as_deref())
            .filter(|id| !id.is_empty());
        let (hits, direct_song) =
            self.store
                .songs_like_detailed(&seed.artist, &seed.title, rec_mbid, artist_mbid, limit);
        let r#match = if hits.is_empty() {
            RadioMatch::None
        } else if direct_song {
            RadioMatch::Song
        } else {
            RadioMatch::ArtistsTrusted
        };
        Ok(RadioAnswer::new(
            OPEN_MUSIC_GRAPH,
            r#match,
            to_similar_tracks(hits),
            Vec::new(),
        ))
    }

    async fn tag(&self, tag: &str, count: i32) -> anyhow::Result<RadioAnswer> {
        let limit = count.max(0) as usize;
        if limit == 0 {
            return Ok(RadioAnswer::nothing(OPEN_MUSIC_GRAPH));
        }
        let hits = self.store.tag_songs(tag, limit);
        let r#match = if hits.is_empty() {
            RadioMatch::None
        } else {
            RadioMatch::Genre
        };
        Ok(RadioAnswer::new(
            OPEN_MUSIC_GRAPH,
            r#match,
            to_similar_tracks(hits),
            Vec::new(),
        ))
    }

    fn artist_songs(&self, artist: &str, count: usize) -> Vec<SimilarTrack> {
        to_similar_tracks(self.store.artist_top_songs(artist, count))
    }

    fn similar_artists(&self, artist: &str, count: usize) -> Vec<SimilarArtist> {
        self.store
            .similar_artists(artist, None, count)
            .into_iter()
            .map(|(name, r#match)| SimilarArtist { name, r#match })
            .collect()
    }

    fn artist_genres(&self, artist: &str, count: usize) -> Vec<String> {
        self.store.artist_genres(artist, count)
    }
}

type FlightResult = Result<OpenMusicGraphStatus, String>;
type FlightFuture = Shared<BoxFuture<'static, FlightResult>>;

struct ActiveFlight {
    id: u64,
    future: FlightFuture,
}

#[derive(Default)]
struct UpdaterMeta {
    updating: bool,
    next_flight_id: u64,
    active_flight: Option<ActiveFlight>,
    last_updated_utc: Option<DateTime<Utc>>,
    last_checked_utc: Option<DateTime<Utc>>,
    last_failed_utc: Option<DateTime<Utc>>,
    last_error: Option<String>,
}

impl UpdaterMeta {
    fn schedule_base_utc(&self) -> Option<DateTime<Utc>> {
        self.last_updated_utc.max(self.last_checked_utc)
    }
}

struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = gated_fs::unrooted_remove_file(&self.path);
    }
}

struct FlightGuard {
    meta: Arc<Mutex<UpdaterMeta>>,
    flight_id: u64,
    dl_tmp: PathBuf,
    finished: bool,
}

impl FlightGuard {
    fn disarm(mut self) {
        self.finished = true;
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        if !self.finished {
            let _ = gated_fs::unrooted_remove_file(&self.dl_tmp);
            let err = ERR_UPDATE_FAILED.to_string();
            let mut meta = self.meta.lock();
            meta.last_error = Some(err);
            if meta
                .active_flight
                .as_ref()
                .is_some_and(|f| f.id == self.flight_id)
            {
                meta.active_flight = None;
                meta.updating = false;
            }
        }
    }
}

enum DownloadedPayload {
    Delta(Vec<u8>),
    Snapshot(SnapshotEncoding),
    NotNewer,
}

#[derive(Clone)]
struct UpdateWorker {
    store: Arc<OpenMusicGraphStore>,
    settings: Arc<SettingsStore>,
    http: reqwest::Client,
    meta: Arc<Mutex<UpdaterMeta>>,
    request_timeout: Duration,
    chunk_timeout: Duration,
    total_timeout: Duration,
}

impl UpdateWorker {
    async fn run_flight(self, flight_id: u64) -> FlightResult {
        let dl_tmp = self.store.config_dir().join(DL_TEMP_FILENAME);
        let guard = FlightGuard {
            meta: Arc::clone(&self.meta),
            flight_id,
            dl_tmp,
            finished: false,
        };

        let url = self
            .settings
            .current()
            .radio_sources
            .open_music_graph_url
            .trim()
            .to_string();

        let outcome = if url.is_empty() {
            self.reload_local_catalog().await
        } else {
            let repaired =
                self.store.named_file_unusable() && self.reload_local_catalog().await.unwrap_or(false);
            self.download_and_apply(&url)
                .await
                .map(|updated| updated || repaired)
        };

        let result = match outcome {
            Ok(updated) => {
                let radio = self.settings.current().radio_sources.clone();
                let snap = self.store.snapshot_meta();
                let overlay_entries = self.store.overlay_len();
                let note = self.store.notice();
                let status = {
                    let mut meta = self.meta.lock();
                    let checked_at = utc_100ns(Utc::now());
                    meta.last_checked_utc = Some(checked_at);
                    if updated {
                        meta.last_updated_utc = Some(checked_at);
                    }
                    meta.last_error = None;
                    meta.last_failed_utc = None;
                    if meta.active_flight.as_ref().is_some_and(|f| f.id == flight_id) {
                        meta.active_flight = None;
                        meta.updating = false;
                    }
                    build_status(&radio, snap.as_ref(), overlay_entries, &meta, note)
                };
                Ok(status)
            }
            Err(err) => {
                let mut meta = self.meta.lock();
                meta.last_error = Some(err.clone());
                if meta.active_flight.as_ref().is_some_and(|f| f.id == flight_id) {
                    meta.active_flight = None;
                    meta.updating = false;
                }
                Err(err)
            }
        };

        guard.disarm();
        result
    }

    async fn reload_local_catalog(&self) -> Result<bool, String> {
        let store = Arc::clone(&self.store);
        let reloaded = tokio::task::spawn_blocking(move || store.reload_from_disk())
            .await
            .map_err(|err| {
                warn!("Catalog reload task failed: {err}");
                ERR_READ_LOCAL_CATALOG.to_string()
            })??;
        if reloaded {
            return Ok(true);
        }
        if self.store.is_mounted() {
            return Ok(false);
        }
        Err(ERR_NO_LOCAL_CATALOG.to_string())
    }

    async fn download_and_apply(&self, url: &str) -> Result<bool, String> {
        let parsed = validate_graph_url(url)?;
        let mut response =
            match tokio::time::timeout(self.request_timeout, self.http.get(parsed.as_str()).send()).await {
                Ok(Ok(resp)) => resp,
                Ok(Err(err)) => return Err(map_request_error(&err, url)),
                Err(_) => {
                    warn!("Open Music Graph request timed out for {url}");
                    return Err(ERR_DOWNLOAD_TIMEOUT.to_string());
                }
            };

        if !response.status().is_success() {
            warn!(
                "Open Music Graph download returned status {} for {url}",
                response.status()
            );
            return Err(ERR_DOWNLOAD_FAILED.to_string());
        }
        if let Some(len) = response.content_length()
            && len > MAX_DOWNLOAD_BYTES
        {
            warn!("Open Music Graph download content length {len} exceeds limit for {url}");
            return Err(ERR_FILE_TOO_LARGE.to_string());
        }

        let path_lower = response.url().path().to_ascii_lowercase();
        let dl_tmp = self.store.config_dir().join(DL_TEMP_FILENAME);
        let _tmp_guard = TempFileGuard::new(dl_tmp.clone());

        let downloaded = match tokio::time::timeout(self.total_timeout, async {
            let mut initial = Vec::with_capacity(64 * 1024);
            while initial.len() < GRAPH_HEADER_PEEK_BYTES {
                match read_next_chunk(&mut response, self.chunk_timeout, url).await? {
                    Some(chunk) => {
                        if initial.len().saturating_add(chunk.len()) as u64 > MAX_DOWNLOAD_BYTES {
                            warn!("Open Music Graph download exceeded size limit for {url}");
                            return Err(ERR_FILE_TOO_LARGE.to_string());
                        }
                        initial.extend_from_slice(&chunk);
                    }
                    None => break,
                }
            }
            if initial.is_empty() {
                warn!("Open Music Graph download returned empty body for {url}");
                return Err(ERR_CATALOG_CORRUPT.to_string());
            }

            let is_delta = path_lower.ends_with(".octodelta")
                || (initial.len() >= 8 && &initial[..8] == OCTODELTA_MAGIC);

            if is_delta {
                while let Some(chunk) = read_next_chunk(&mut response, self.chunk_timeout, url).await? {
                    if initial.len().saturating_add(chunk.len()) > MAX_DELTA_DOWNLOAD_BYTES {
                        warn!("Open Music Graph update exceeded patch size limit for {url}");
                        return Err(ERR_UPDATE_TOO_LARGE.to_string());
                    }
                    initial.extend_from_slice(&chunk);
                }
                return Ok(DownloadedPayload::Delta(initial));
            }

            if let Some(built) = peek_built_unix_s(&initial)
                && (self.store.has_graph_built_at(built) || self.store.decline_download_not_newer(built))
            {
                return Ok(DownloadedPayload::NotNewer);
            }

            let encoding = if path_lower.ends_with(".br") {
                SnapshotEncoding::Brotli
            } else if path_lower.ends_with(".gz") {
                SnapshotEncoding::Gzip
            } else {
                SnapshotEncoding::Auto
            };

            gated_fs::unrooted_create_dir_all_async(self.store.config_dir())
                .await
                .map_err(|err| {
                    warn!(
                        "Could not create config directory {}: {err}",
                        self.store.config_dir().display()
                    );
                    ERR_SAVE_CATALOG.to_string()
                })?;

            let mut file = gated_fs::unrooted_create_file_async(&dl_tmp)
                .await
                .map_err(|err| {
                    warn!("Could not create download temp file {}: {err}", dl_tmp.display());
                    ERR_SAVE_CATALOG.to_string()
                })?;
            let mut total = initial.len() as u64;
            file.write_all(&initial).await.map_err(|err| {
                warn!("Could not write download temp file {}: {err}", dl_tmp.display());
                ERR_SAVE_CATALOG.to_string()
            })?;
            while let Some(chunk) = read_next_chunk(&mut response, self.chunk_timeout, url).await? {
                total = total.saturating_add(chunk.len() as u64);
                if total > MAX_DOWNLOAD_BYTES {
                    warn!("Open Music Graph download exceeded size limit for {url}");
                    return Err(ERR_FILE_TOO_LARGE.to_string());
                }
                file.write_all(&chunk).await.map_err(|err| {
                    warn!("Could not write download temp file {}: {err}", dl_tmp.display());
                    ERR_SAVE_CATALOG.to_string()
                })?;
            }
            file.flush().await.map_err(|err| {
                warn!("Could not flush download temp file {}: {err}", dl_tmp.display());
                ERR_SAVE_CATALOG.to_string()
            })?;
            drop(file);
            Ok(DownloadedPayload::Snapshot(encoding))
        })
        .await
        {
            Ok(Ok(payload)) => payload,
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                warn!("Open Music Graph download exceeded total timeout for {url}");
                return Err(ERR_DOWNLOAD_TIMEOUT.to_string());
            }
        };

        match downloaded {
            DownloadedPayload::Delta(bytes) => {
                let store = Arc::clone(&self.store);
                tokio::task::spawn_blocking(move || store.apply_delta_bytes(&bytes))
                    .await
                    .map_err(|err| {
                        warn!("Catalog update apply task failed: {err}");
                        ERR_UPDATE_FAILED.to_string()
                    })??;
            }
            DownloadedPayload::NotNewer => return Ok(false),
            DownloadedPayload::Snapshot(encoding) => {
                let before = self.store.snapshot_meta().map(|meta| meta.sha256);
                let store = Arc::clone(&self.store);
                let dl_path = dl_tmp.clone();
                let installed =
                    tokio::task::spawn_blocking(move || store.install_snapshot_from_file(&dl_path, encoding))
                        .await
                        .map_err(|err| {
                            warn!("Catalog install task failed: {err}");
                            ERR_UPDATE_FAILED.to_string()
                        })??;
                return Ok(before != Some(installed.sha256));
            }
        }
        Ok(true)
    }
}

pub struct OpenMusicGraphUpdater {
    store: Arc<OpenMusicGraphStore>,
    settings: Arc<SettingsStore>,
    http: reqwest::Client,
    meta: Arc<Mutex<UpdaterMeta>>,
    request_timeout: Duration,
    chunk_timeout: Duration,
    total_timeout: Duration,
}

impl OpenMusicGraphUpdater {
    pub fn new(store: Arc<OpenMusicGraphStore>, settings: Arc<SettingsStore>, http: reqwest::Client) -> Self {
        let initial_updated = seed_last_updated(&store);
        Self {
            store,
            settings,
            http,
            meta: Arc::new(Mutex::new(UpdaterMeta {
                last_updated_utc: initial_updated,
                ..Default::default()
            })),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            chunk_timeout: DEFAULT_CHUNK_TIMEOUT,
            total_timeout: DEFAULT_TOTAL_TIMEOUT,
        }
    }

    pub fn with_timeouts(
        mut self,
        request_timeout: Duration,
        chunk_timeout: Duration,
        total_timeout: Duration,
    ) -> Self {
        self.request_timeout = request_timeout;
        self.chunk_timeout = chunk_timeout;
        self.total_timeout = total_timeout;
        self
    }

    pub fn store(&self) -> &Arc<OpenMusicGraphStore> {
        &self.store
    }

    fn worker(&self) -> UpdateWorker {
        UpdateWorker {
            store: Arc::clone(&self.store),
            settings: Arc::clone(&self.settings),
            http: self.http.clone(),
            meta: Arc::clone(&self.meta),
            request_timeout: self.request_timeout,
            chunk_timeout: self.chunk_timeout,
            total_timeout: self.total_timeout,
        }
    }

    pub fn status(&self) -> OpenMusicGraphStatus {
        let radio = self.settings.current().radio_sources.clone();
        let snap = self.store.snapshot_meta();
        let overlay_entries = self.store.overlay_len();
        let meta = self.meta.lock();
        build_status(&radio, snap.as_ref(), overlay_entries, &meta, self.store.notice())
    }

    pub async fn update_now(&self) -> Result<OpenMusicGraphStatus, String> {
        let flight = {
            let mut meta = self.meta.lock();
            if let Some(active) = &meta.active_flight {
                active.future.clone()
            } else {
                meta.next_flight_id = meta.next_flight_id.wrapping_add(1);
                let flight_id = meta.next_flight_id;
                let worker = self.worker();
                let handle = tokio::spawn(async move { worker.run_flight(flight_id).await });
                let future: FlightFuture = async move {
                    match handle.await {
                        Ok(result) => result,
                        Err(_) => Err(ERR_UPDATE_FAILED.to_string()),
                    }
                }
                .boxed()
                .shared();
                meta.updating = true;
                meta.active_flight = Some(ActiveFlight {
                    id: flight_id,
                    future: future.clone(),
                });
                future
            }
        };

        flight.await
    }

    pub async fn maybe_run_scheduled(&self, now: DateTime<Utc>) -> bool {
        self.maybe_run_scheduled_in_tz(now, &Local).await
    }

    pub async fn maybe_run_scheduled_in_tz<Tz: TimeZone>(&self, now: DateTime<Utc>, tz: &Tz) -> bool {
        let radio = self.settings.current().radio_sources.clone();
        let schedule = radio.effective_open_music_graph_schedule();
        if schedule == "off" || radio.open_music_graph_url.trim().is_empty() {
            return false;
        }
        let quiet_start = RadioSourceSettings::effective_quiet_hour(radio.open_music_graph_quiet_start);
        let quiet_end = RadioSourceSettings::effective_quiet_hour(radio.open_music_graph_quiet_end);
        let local_now = now.with_timezone(tz);
        if !is_in_quiet_hours(local_now.hour() as u8, quiet_start, quiet_end) {
            return false;
        }
        let (last_updated, last_failed) = {
            let meta = self.meta.lock();
            (meta.schedule_base_utc(), meta.last_failed_utc)
        };
        if let Some(failed_at) = last_failed
            && now < failed_at + FAILED_RETRY_BACKOFF
        {
            return false;
        }
        let Some(due) = next_scheduled_run_in_tz(now, tz, schedule, quiet_start, quiet_end, last_updated)
        else {
            return false;
        };
        if now < due {
            return false;
        }
        if let Err(err) = self.update_now().await {
            self.meta.lock().last_failed_utc = Some(utc_100ns(now));
            warn!("Scheduled Octo Music Graph update failed: {err}");
        }
        true
    }

    pub async fn run_scheduler(self: Arc<Self>, cancel: CancellationToken) -> anyhow::Result<()> {
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + SCHEDULER_INTERVAL,
            SCHEDULER_INTERVAL,
        );
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                _ = ticker.tick() => {
                    let _ = self.maybe_run_scheduled_in_tz(Utc::now(), &Local).await;
                }
            }
        }
    }

    pub fn spawn_scheduler(self: &Arc<Self>, cancel: CancellationToken) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let updater = Arc::clone(self);
        handle.spawn(async move {
            let _ = updater.run_scheduler(cancel).await;
        });
    }
}

fn seed_last_updated(store: &OpenMusicGraphStore) -> Option<DateTime<Utc>> {
    let meta = store.snapshot_meta()?;
    let built_ts = (meta.built_unix_s > 0)
        .then(|| DateTime::<Utc>::from_timestamp(meta.built_unix_s, 0))
        .flatten()
        .map(utc_100ns);
    let mtime_ts = std::fs::metadata(store.graph_path())
        .ok()
        .and_then(|m| m.modified().ok())
        .map(|t| utc_100ns(DateTime::<Utc>::from(t)));
    match (mtime_ts, built_ts) {
        (Some(m), Some(b)) => Some(m.max(b)),
        (Some(m), None) => Some(m),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn build_status(
    radio: &RadioSourceSettings,
    snap: Option<&super::open_music_graph_store::SnapshotMeta>,
    overlay_entries: usize,
    meta: &UpdaterMeta,
    note: Option<&str>,
) -> OpenMusicGraphStatus {
    let schedule = radio.effective_open_music_graph_schedule().to_string();
    let quiet_start = RadioSourceSettings::effective_quiet_hour(radio.open_music_graph_quiet_start);
    let quiet_end = RadioSourceSettings::effective_quiet_hour(radio.open_music_graph_quiet_end);
    let source_url_configured = !radio.open_music_graph_url.trim().is_empty();
    let next_scheduled_utc = if source_url_configured {
        next_scheduled_run_in_tz(
            Utc::now(),
            &Local,
            &schedule,
            quiet_start,
            quiet_end,
            meta.schedule_base_utc(),
        )
    } else {
        None
    };
    OpenMusicGraphStatus {
        enabled: radio.open_music_graph,
        mounted: snap.is_some(),
        source: snap.map(|s| s.source),
        version: snap.map(|s| s.version),
        built_unix_s: snap.map(|s| s.built_unix_s),
        artists: snap.map_or(0, |s| s.artists),
        recordings: snap.map_or(0, |s| s.recordings),
        tags: snap.map_or(0, |s| s.tags),
        artist_edges: snap.map_or(0, |s| s.artist_edges),
        recording_edges: snap.map_or(0, |s| s.recording_edges),
        sha256_prefix: snap.map(|s| s.sha256_prefix.clone()),
        size_bytes: snap.map_or(0, |s| s.size_bytes),
        overlay_entries,
        schedule,
        quiet_start,
        quiet_end,
        source_url_configured,
        last_updated_utc: meta.last_updated_utc,
        next_scheduled_utc,
        updating: meta.updating,
        last_error: meta.last_error.clone(),
        note: note
            .filter(|n| source_url_configured || !is_update_address_note(n))
            .map(str::to_string),
    }
}

async fn read_next_chunk(
    response: &mut reqwest::Response,
    chunk_timeout: Duration,
    url: &str,
) -> Result<Option<bytes::Bytes>, String> {
    match tokio::time::timeout(chunk_timeout, response.chunk()).await {
        Ok(Ok(chunk)) => Ok(chunk),
        Ok(Err(err)) => {
            if err.is_timeout() {
                warn!("Open Music Graph stream timed out for {url}: {err}");
                Err(ERR_DOWNLOAD_TIMEOUT.to_string())
            } else {
                warn!("Open Music Graph stream failed for {url}: {err}");
                Err(ERR_DOWNLOAD_FAILED.to_string())
            }
        }
        Err(_) => {
            warn!("Open Music Graph chunk timed out for {url}");
            Err(ERR_DOWNLOAD_TIMEOUT.to_string())
        }
    }
}

fn map_request_error(err: &reqwest::Error, url: &str) -> String {
    let mut source: Option<&(dyn std::error::Error + 'static)> = err.source();
    while let Some(cause) = source {
        if let Some(blocked) = cause.downcast_ref::<BlockedGraphUrlError>() {
            warn!("Blocked Open Music Graph request for {url}: {err}");
            return blocked.0.clone();
        }
        source = cause.source();
    }
    if err.is_timeout() {
        warn!("Open Music Graph request timed out for {url}: {err}");
        return ERR_DOWNLOAD_TIMEOUT.to_string();
    }
    warn!("Open Music Graph request failed for {url}: {err}");
    ERR_DOWNLOAD_FAILED.to_string()
}

fn is_blocked_metadata_host(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    lower == "metadata.google.internal"
        || lower == "metadata.goog"
        || lower == "instance-data"
        || lower.ends_with(".metadata.google.internal")
}

fn is_blocked_ssrf_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast(),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped()
                && (mapped.is_link_local()
                    || mapped.is_unspecified()
                    || mapped.is_multicast()
                    || mapped.is_broadcast())
            {
                return true;
            }
            let segs = v6.segments();
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            let is_aws_imds = segs == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
            is_link_local || is_aws_imds || v6.is_unspecified() || v6.is_multicast()
        }
    }
}

pub fn validate_graph_url(raw: &str) -> Result<url::Url, String> {
    let trimmed = raw.trim();
    let parsed = url::Url::parse(trimmed).map_err(|_| ERR_INVALID_URL.to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ERR_INVALID_URL.to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ERR_URL_CREDENTIALS.to_string());
    }
    let Some(host) = parsed.host() else {
        return Err(ERR_INVALID_URL.to_string());
    };
    match host {
        url::Host::Ipv4(v4) => {
            if is_blocked_ssrf_ip(IpAddr::V4(v4)) {
                return Err(ERR_BLOCKED_ADDRESS.to_string());
            }
        }
        url::Host::Ipv6(v6) => {
            if is_blocked_ssrf_ip(IpAddr::V6(v6)) {
                return Err(ERR_BLOCKED_ADDRESS.to_string());
            }
        }
        url::Host::Domain(domain) => {
            if is_blocked_metadata_host(domain) {
                return Err(ERR_BLOCKED_ADDRESS.to_string());
            }
            let bare = domain.trim_start_matches('[').trim_end_matches(']');
            if let Ok(ip) = bare.parse::<IpAddr>()
                && is_blocked_ssrf_ip(ip)
            {
                return Err(ERR_BLOCKED_ADDRESS.to_string());
            }
        }
    }
    Ok(parsed)
}

pub fn is_in_quiet_hours(hour: u8, quiet_start: u8, quiet_end: u8) -> bool {
    let h = hour.min(23);
    let start = quiet_start.min(23);
    let end = quiet_end.min(23);
    if start == end {
        return true;
    }
    if start < end {
        (start..end).contains(&h)
    } else {
        h >= start || h < end
    }
}

pub fn next_scheduled_run(
    now: DateTime<Utc>,
    schedule: &str,
    quiet_start: u8,
    quiet_end: u8,
    last_updated: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    next_scheduled_run_in_tz(now, &Utc, schedule, quiet_start, quiet_end, last_updated)
}

pub fn next_scheduled_run_in_tz<Tz: TimeZone>(
    now: DateTime<Utc>,
    tz: &Tz,
    schedule: &str,
    quiet_start: u8,
    quiet_end: u8,
    last_updated: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let normalized = schedule.trim();
    if normalized.eq_ignore_ascii_case("off") {
        return None;
    }
    let interval = if normalized.eq_ignore_ascii_case("daily") {
        TimeDelta::days(1)
    } else if normalized.eq_ignore_ascii_case("monthly") {
        TimeDelta::days(30)
    } else {
        TimeDelta::days(7)
    };

    let base = match last_updated {
        Some(last) => (last + interval).max(now),
        None => now,
    };
    Some(snap_to_quiet_window_in_tz(base, tz, quiet_start, quiet_end))
}

fn resolve_local_quiet_start<Tz: TimeZone>(
    tz: &Tz,
    date: NaiveDate,
    start_hour: u8,
) -> Option<DateTime<Utc>> {
    let mut naive = date.and_hms_opt(u32::from(start_hour), 0, 0)?;
    for _ in 0..24 {
        match tz.from_local_datetime(&naive) {
            LocalResult::Single(dt) | LocalResult::Ambiguous(dt, _) => {
                return Some(utc_100ns(dt.with_timezone(&Utc)));
            }
            LocalResult::None => {
                naive += TimeDelta::hours(1);
            }
        }
    }
    None
}

fn snap_to_quiet_window_in_tz<Tz: TimeZone>(
    candidate: DateTime<Utc>,
    tz: &Tz,
    quiet_start: u8,
    quiet_end: u8,
) -> DateTime<Utc> {
    let start = quiet_start.min(23);
    let end = quiet_end.min(23);
    let local = candidate.with_timezone(tz);
    if is_in_quiet_hours(local.hour() as u8, start, end) {
        return utc_100ns(candidate);
    }
    let local_date = local.date_naive();
    if let Some(ts) = resolve_local_quiet_start(tz, local_date, start)
        && ts >= candidate
    {
        return ts;
    }
    local_date
        .succ_opt()
        .and_then(|date| resolve_local_quiet_start(tz, date, start))
        .unwrap_or_else(|| utc_100ns(candidate))
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::FixedOffset;
    use octo_core::models::domain::Song;
    use octo_core::settings::AppSettings;
    use regex::Regex;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::services::radio::open_music_graph_store::test_support::sample_graph_bytes;
    use crate::services::radio::open_music_graph_store::{
        DeltaPairEntry, GRAPH_FILENAME, GraphDeltaPayload, GraphSource, NOTE_CONFIG_DAMAGED,
        NOTE_CONFIG_DAMAGED_NAMED, NOTE_CONFIG_OLDER, NOTE_CONFIG_OLDER_NAMED, NOTE_DOWNLOAD_NOT_NEWER,
        NOTE_DOWNLOAD_NOT_NEWER_NAMED, NOTE_DOWNLOAD_OLDER, NOTE_NAMED_UNUSABLE, encode_delta_v1,
    };

    fn dt(year: i32, month: u32, day: u32, hour: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, hour, min, 0)
            .single()
            .expect("valid utc datetime")
    }

    fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(raw).expect("gzip write");
        enc.finish().expect("gzip finish")
    }

    fn brotli_bytes(raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut writer = brotli::CompressorWriter::new(&mut out, 4096, 4, 22);
            writer.write_all(raw).expect("brotli write");
            writer.flush().expect("brotli flush");
        }
        out
    }

    #[test]
    fn quiet_hours_handle_daytime_overnight_wrap_and_equal_bounds() {
        assert!(!is_in_quiet_hours(1, 2, 6));
        assert!(is_in_quiet_hours(2, 2, 6));
        assert!(is_in_quiet_hours(5, 2, 6));
        assert!(!is_in_quiet_hours(6, 2, 6));

        assert!(!is_in_quiet_hours(21, 22, 6));
        assert!(is_in_quiet_hours(22, 22, 6));
        assert!(is_in_quiet_hours(23, 22, 6));
        assert!(is_in_quiet_hours(0, 22, 6));
        assert!(is_in_quiet_hours(5, 22, 6));
        assert!(!is_in_quiet_hours(6, 22, 6));

        for hour in 0..=23 {
            assert!(is_in_quiet_hours(hour, 4, 4));
        }
    }

    #[test]
    fn next_scheduled_run_covers_off_daily_weekly_monthly_and_quiet_windows() {
        let now = dt(2026, 12, 11, 14, 30);
        assert_eq!(next_scheduled_run(now, "off", 2, 6, None), None);
        assert_eq!(next_scheduled_run(now, " OFF ", 2, 6, Some(now)), None);

        assert_eq!(
            next_scheduled_run(now, "weekly", 2, 6, None),
            Some(dt(2026, 12, 12, 2, 0))
        );
        let in_window = dt(2026, 12, 11, 3, 15);
        assert_eq!(
            next_scheduled_run(in_window, "weekly", 2, 6, None),
            Some(in_window)
        );

        let last_in_window = dt(2026, 12, 11, 3, 0);
        assert_eq!(
            next_scheduled_run(in_window, "daily", 2, 6, Some(last_in_window)),
            Some(dt(2026, 12, 12, 3, 0))
        );
        assert_eq!(
            next_scheduled_run(in_window, "weekly", 2, 6, Some(last_in_window)),
            Some(dt(2026, 12, 18, 3, 0))
        );
        assert_eq!(
            next_scheduled_run(in_window, "monthly", 2, 6, Some(last_in_window)),
            Some(dt(2027, 1, 10, 3, 0))
        );

        let last_daytime = dt(2026, 12, 10, 15, 0);
        assert_eq!(
            next_scheduled_run(in_window, "daily", 22, 6, Some(last_daytime)),
            Some(dt(2026, 12, 11, 22, 0))
        );
        assert_eq!(
            next_scheduled_run(now, "daily", 4, 4, Some(last_daytime)),
            Some(dt(2026, 12, 11, 15, 0))
        );
    }

    #[tokio::test]
    async fn radio_source_answers_song_artist_tag_and_respects_availability() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(OpenMusicGraphStore::new(dir.path()));
        let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
        let source = OpenMusicGraphRadioSource::new(Arc::clone(&store), Arc::clone(&settings));
        assert_eq!(source.provider(), OPEN_MUSIC_GRAPH);
        assert!(!source.available());

        store
            .install_snapshot_bytes(&sample_graph_bytes(1_765_000_000))
            .expect("install");
        assert!(source.available());

        let song_seed = RadioSeed::new(
            "Unknown Artist",
            "Unknown Title",
            Some(330),
            Some(Song {
                music_brainz_recording_id: Some("aaaaaaaa-1111-2222-3333-444444444444".into()),
                ..Default::default()
            }),
        );
        let song_answer = source
            .songs_like(&song_seed, 10, &IndexMap::new())
            .await
            .expect("song answer");
        assert_eq!(song_answer.provider, OPEN_MUSIC_GRAPH);
        assert_eq!(song_answer.r#match, RadioMatch::Song);
        assert_eq!(song_answer.tracks[0].artist, "Portishead");
        assert_eq!(song_answer.tracks[0].title, "Roads");
        assert_eq!(song_answer.tracks[0].provider.as_deref(), Some(OPEN_MUSIC_GRAPH));

        let artist_seed = RadioSeed::new("Massive Attack", "", None, None);
        let artist_answer = source
            .songs_like(&artist_seed, 10, &IndexMap::new())
            .await
            .expect("artist answer");
        assert_eq!(artist_answer.r#match, RadioMatch::ArtistsTrusted);
        assert!(!artist_answer.tracks.is_empty());

        let tag_answer = source.tag("Trip-Hop", 10).await.expect("tag answer");
        assert_eq!(tag_answer.r#match, RadioMatch::Genre);
        assert!(tag_answer.tracks.len() >= 3);

        let mut disabled = (*settings.current()).clone();
        disabled.radio_sources.open_music_graph = false;
        settings.set(disabled);
        assert!(!source.available());
    }

    #[tokio::test]
    async fn update_now_reloads_local_file_and_errors_cleanly_when_unconfigured() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(OpenMusicGraphStore::new(dir.path()));
        let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
        let updater = OpenMusicGraphUpdater::new(
            Arc::clone(&store),
            Arc::clone(&settings),
            build_graph_http_client(),
        );

        let err = updater.update_now().await.expect_err("no catalog or url");
        assert_eq!(err, ERR_NO_LOCAL_CATALOG);
        assert_eq!(updater.status().last_error.as_deref(), Some(err.as_str()));
        assert!(!updater.status().updating);

        let raw = sample_graph_bytes(1_765_000_000);
        std::fs::write(store.graph_path(), &raw).expect("write local graph");
        let status = updater.update_now().await.expect("reloads local graph");
        assert!(status.mounted);
        assert_eq!(status.artists, 3);
        assert!(status.last_updated_utc.is_some());
        assert!(status.last_error.is_none());
    }

    #[tokio::test]
    async fn update_now_without_an_address_mounts_the_built_in_graph_instead_of_failing() {
        let config = tempfile::tempdir().expect("config dir");
        let image = tempfile::tempdir().expect("image dir");
        let bundled = image.path().join(GRAPH_FILENAME);
        let store = Arc::new(OpenMusicGraphStore::with_bundled(
            config.path(),
            Some(bundled.clone()),
        ));
        let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
        let updater = OpenMusicGraphUpdater::new(
            Arc::clone(&store),
            Arc::clone(&settings),
            build_graph_http_client(),
        );
        assert!(!updater.status().mounted);
        assert_eq!(updater.status().source, None);

        std::fs::write(&bundled, sample_graph_bytes(1_765_000_100)).expect("write built-in graph");
        let status = updater.update_now().await.expect("mounts the built-in graph");
        assert!(status.mounted);
        assert_eq!(status.source, Some(GraphSource::BuiltIn));
        assert_eq!(status.built_unix_s, Some(1_765_000_100));
        assert!(status.last_error.is_none());
        assert!(status.note.is_none());
        assert!(
            !store.graph_path().exists(),
            "nothing is copied into the config folder"
        );

        let again = updater.update_now().await.expect("the same graph again");
        assert_eq!(again.source, Some(GraphSource::BuiltIn));
        assert_eq!(again.last_updated_utc, status.last_updated_utc);

        std::fs::write(store.graph_path(), sample_graph_bytes(1_765_000_200)).expect("write newer graph");
        let newer = updater.update_now().await.expect("mounts the newer config graph");
        assert_eq!(newer.source, Some(GraphSource::ConfigFolder));
        assert_eq!(newer.built_unix_s, Some(1_765_000_200));

        std::fs::write(store.graph_path(), sample_graph_bytes(1_765_000_050)).expect("write older graph");
        let older = updater.update_now().await.expect("the built-in graph is newer");
        assert_eq!(older.source, Some(GraphSource::BuiltIn));
        assert_eq!(older.note.as_deref(), Some(NOTE_CONFIG_OLDER));
        assert!(older.last_error.is_none(), "a note is not an error");

        std::fs::write(store.graph_path(), b"NOT A MUSIC GRAPH").expect("damage the config graph");
        let damaged = updater.update_now().await.expect("the built-in graph takes over");
        assert_eq!(damaged.source, Some(GraphSource::BuiltIn));
        assert_eq!(damaged.note.as_deref(), Some(NOTE_CONFIG_DAMAGED));
        assert!(damaged.last_error.is_none(), "a note is not an error");
        let restarted_damaged = OpenMusicGraphUpdater::new(
            Arc::new(OpenMusicGraphStore::with_bundled(
                config.path(),
                Some(bundled.clone()),
            )),
            Arc::clone(&settings),
            build_graph_http_client(),
        );
        assert_eq!(
            restarted_damaged.status().note.as_deref(),
            Some(NOTE_CONFIG_DAMAGED)
        );

        std::fs::remove_file(store.graph_path()).expect("remove the config graph");
        let back = updater.update_now().await.expect("back to the built-in graph");
        assert_eq!(back.source, Some(GraphSource::BuiltIn));
        assert_eq!(back.built_unix_s, Some(1_765_000_100));
        assert!(back.note.is_none());

        let restarted = OpenMusicGraphUpdater::new(
            Arc::new(OpenMusicGraphStore::with_bundled(config.path(), Some(bundled))),
            settings,
            build_graph_http_client(),
        );
        assert_eq!(
            restarted.status().last_updated_utc,
            DateTime::<Utc>::from_timestamp(1_765_000_100, 0).map(utc_100ns)
        );
        assert!(restarted.status().note.is_none());
    }

    #[tokio::test]
    async fn an_update_address_with_an_older_catalog_keeps_the_built_in_one_and_says_so() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/older-head.octograph"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(sample_graph_bytes(1_765_000_050)[..200].to_vec()),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/older.octograph.gz"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(gzip_bytes(&sample_graph_bytes(1_765_000_060))),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/newer.octograph"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(sample_graph_bytes(1_765_000_300)))
            .mount(&server)
            .await;

        let config = tempfile::tempdir().expect("config dir");
        let image = tempfile::tempdir().expect("image dir");
        let bundled = image.path().join(GRAPH_FILENAME);
        std::fs::write(&bundled, sample_graph_bytes(1_765_000_100)).expect("write built-in graph");
        let store = Arc::new(OpenMusicGraphStore::with_bundled(config.path(), Some(bundled)));
        let mut app_settings = AppSettings::default();
        app_settings.radio_sources.open_music_graph_url = format!("{}/older-head.octograph", server.uri());
        let settings = Arc::new(SettingsStore::for_tests(app_settings));
        let updater = OpenMusicGraphUpdater::new(
            Arc::clone(&store),
            Arc::clone(&settings),
            build_graph_http_client(),
        );
        let point_at = |route: &str| {
            let mut next = (*settings.current()).clone();
            next.radio_sources.open_music_graph_url = if route.is_empty() {
                String::new()
            } else {
                format!("{}{route}", server.uri())
            };
            settings.set(next);
        };

        let head_only = updater
            .update_now()
            .await
            .expect("an older raw graph is declined from its header alone");
        assert_eq!(head_only.source, Some(GraphSource::BuiltIn));
        assert_eq!(head_only.built_unix_s, Some(1_765_000_100));
        assert_eq!(head_only.note.as_deref(), Some(NOTE_DOWNLOAD_NOT_NEWER));
        assert!(head_only.last_error.is_none());
        assert!(!store.graph_path().exists(), "an older download is not kept");
        assert!(!config.path().join(".octo-music-graph.tmp").exists());
        assert!(!config.path().join(DL_TEMP_FILENAME).exists());
        assert_eq!(
            updater.status().note.as_deref(),
            Some(NOTE_DOWNLOAD_NOT_NEWER),
            "the note lasts past the click"
        );

        point_at("");
        assert!(
            updater.status().note.is_none(),
            "the note about the update address goes when the address is cleared"
        );

        point_at("/older.octograph.gz");
        let compressed = updater
            .update_now()
            .await
            .expect("an older compressed graph is checked after staging");
        assert_eq!(compressed.source, Some(GraphSource::BuiltIn));
        assert_eq!(compressed.note.as_deref(), Some(NOTE_DOWNLOAD_NOT_NEWER));
        assert!(!store.graph_path().exists());
        assert!(!config.path().join(".octo-music-graph.tmp").exists());
        assert!(!config.path().join(DL_TEMP_FILENAME).exists());

        point_at("/newer.octograph");
        let newer = updater.update_now().await.expect("a newer download is kept");
        assert_eq!(newer.source, Some(GraphSource::ConfigFolder));
        assert_eq!(newer.built_unix_s, Some(1_765_000_300));
        assert!(newer.note.is_none());
        assert!(newer.last_error.is_none());
        assert!(store.graph_path().is_file());
    }

    #[tokio::test]
    async fn an_update_address_with_the_graph_already_in_use_is_declined_from_its_header() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/same-head.octograph"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(sample_graph_bytes(1_765_000_100)[..200].to_vec()),
            )
            .mount(&server)
            .await;

        let config = tempfile::tempdir().expect("config dir");
        let image = tempfile::tempdir().expect("image dir");
        let bundled = image.path().join(GRAPH_FILENAME);
        std::fs::write(&bundled, sample_graph_bytes(1_765_000_100)).expect("write built-in graph");
        let local = config.path().join(GRAPH_FILENAME);
        std::fs::write(&local, sample_graph_bytes(1_765_000_100)).expect("write config graph");
        let store = Arc::new(OpenMusicGraphStore::with_bundled(config.path(), Some(bundled)));
        assert_eq!(
            store.snapshot_meta().expect("mounted").source,
            GraphSource::ConfigFolder
        );
        let mut app_settings = AppSettings::default();
        app_settings.radio_sources.open_music_graph_url = format!("{}/same-head.octograph", server.uri());
        let settings = Arc::new(SettingsStore::for_tests(app_settings));
        let updater = OpenMusicGraphUpdater::new(Arc::clone(&store), settings, build_graph_http_client());

        let status = updater
            .update_now()
            .await
            .expect("a graph built at the same time as the one in use is declined from its header");
        assert_eq!(status.source, Some(GraphSource::ConfigFolder));
        assert_eq!(status.built_unix_s, Some(1_765_000_100));
        assert!(status.note.is_none());
        assert!(status.last_error.is_none());
        assert!(!config.path().join(DL_TEMP_FILENAME).exists());
        assert!(!config.path().join(".octo-music-graph.tmp").exists());
        assert_eq!(
            std::fs::read(&local).expect("config graph"),
            sample_graph_bytes(1_765_000_100)
        );
    }

    #[tokio::test]
    async fn update_now_with_an_address_picks_up_a_repaired_named_file() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/older.octograph"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(sample_graph_bytes(1_765_000_050)))
            .mount(&server)
            .await;

        let config = tempfile::tempdir().expect("config dir");
        let image = tempfile::tempdir().expect("image dir");
        let owner = tempfile::tempdir().expect("owner dir");
        let built_in = image.path().join(GRAPH_FILENAME);
        std::fs::write(&built_in, sample_graph_bytes(1_765_000_100)).expect("write built-in graph");
        let named = owner.path().join("mine.octograph");
        let store = Arc::new(OpenMusicGraphStore::with_bundled_as(
            config.path(),
            Some(named.clone()),
            GraphSource::Named,
            Some(built_in),
        ));
        assert!(store.named_file_unusable());
        let mut app_settings = AppSettings::default();
        app_settings.radio_sources.open_music_graph_url = format!("{}/older.octograph", server.uri());
        let settings = Arc::new(SettingsStore::for_tests(app_settings));
        let updater = OpenMusicGraphUpdater::new(Arc::clone(&store), settings, build_graph_http_client());
        let seeded = updater.status().last_updated_utc;

        let still_missing = updater
            .update_now()
            .await
            .expect("a named file still missing does not stop the download");
        assert_eq!(still_missing.source, Some(GraphSource::BuiltIn));
        assert_eq!(still_missing.note.as_deref(), Some(NOTE_NAMED_UNUSABLE));
        assert_eq!(still_missing.last_updated_utc, seeded);

        std::fs::write(&named, sample_graph_bytes(1_765_000_200)).expect("repair the named graph");
        let repaired = updater
            .update_now()
            .await
            .expect("Update now reads the disk again");
        assert_eq!(repaired.source, Some(GraphSource::Named));
        assert_eq!(repaired.built_unix_s, Some(1_765_000_200));
        assert_eq!(
            repaired.note.as_deref(),
            Some(NOTE_DOWNLOAD_NOT_NEWER_NAMED),
            "the address still has an older catalog, and the note on the named file is gone"
        );
        assert!(!store.named_file_unusable());
        assert_ne!(
            repaired.last_updated_utc, seeded,
            "a repaired named file counts as an update"
        );
        assert_eq!(server.received_requests().await.map_or(0, |seen| seen.len()), 2);
    }

    #[tokio::test]
    async fn a_catalog_that_is_not_newer_is_no_update_but_counts_as_a_check() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/older.octograph"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(sample_graph_bytes(1_765_000_050)))
            .mount(&server)
            .await;

        let config = tempfile::tempdir().expect("config dir");
        let image = tempfile::tempdir().expect("image dir");
        let bundled = image.path().join(GRAPH_FILENAME);
        std::fs::write(&bundled, sample_graph_bytes(1_765_000_100)).expect("write built-in graph");
        let store = Arc::new(OpenMusicGraphStore::with_bundled(config.path(), Some(bundled)));
        let mut app_settings = AppSettings::default();
        app_settings.radio_sources.open_music_graph_url = format!("{}/older.octograph", server.uri());
        app_settings.radio_sources.open_music_graph_schedule = "daily".into();
        app_settings.radio_sources.open_music_graph_quiet_start = 4;
        app_settings.radio_sources.open_music_graph_quiet_end = 4;
        let settings = Arc::new(SettingsStore::for_tests(app_settings));
        let updater = OpenMusicGraphUpdater::new(Arc::clone(&store), settings, build_graph_http_client());
        let seeded = updater.status().last_updated_utc;
        let server = &server;
        let requests = || async move { server.received_requests().await.map_or(0, |seen| seen.len()) };

        let now = Utc::now();
        assert!(
            updater.maybe_run_scheduled_in_tz(now, &Utc).await,
            "the first check runs"
        );
        let status = updater.status();
        assert_eq!(status.source, Some(GraphSource::BuiltIn));
        assert_eq!(
            status.last_updated_utc, seeded,
            "a catalog that is not newer is not an update"
        );
        assert_eq!(status.note.as_deref(), Some(NOTE_DOWNLOAD_NOT_NEWER));
        assert!(status.last_error.is_none());
        assert!(
            status
                .next_scheduled_utc
                .is_some_and(|next| next > now + TimeDelta::hours(23)),
            "the next check is a day after this one"
        );
        assert_eq!(requests().await, 1);

        assert!(
            !updater
                .maybe_run_scheduled_in_tz(now + TimeDelta::hours(1), &Utc)
                .await,
            "the check is not repeated an hour later"
        );
        assert_eq!(requests().await, 1);

        let clicked = updater.update_now().await.expect("Update now checks again");
        assert_eq!(clicked.last_updated_utc, seeded);
        assert_eq!(requests().await, 2);

        assert!(
            updater
                .maybe_run_scheduled_in_tz(now + TimeDelta::hours(25), &Utc)
                .await,
            "the next day's check runs"
        );
        assert_eq!(requests().await, 3);
        assert!(!store.graph_path().exists(), "an older download is not kept");
    }

    #[tokio::test]
    async fn update_now_downloads_formats_rejects_corrupt_and_coalesces_concurrent_calls() {
        let server = MockServer::start().await;
        let raw = sample_graph_bytes(1_765_000_010);
        let gz = gzip_bytes(&raw);
        let br = brotli_bytes(&raw);

        Mock::given(method("GET"))
            .and(path("/graph.octograph"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(raw.clone()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/graph.octograph.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(gz))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/graph.octograph.br"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(br))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/corrupt.octograph"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"NOT_A_VALID_GRAPH".to_vec()))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(OpenMusicGraphStore::new(dir.path()));
        let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
        let updater = Arc::new(OpenMusicGraphUpdater::new(
            Arc::clone(&store),
            Arc::clone(&settings),
            build_graph_http_client(),
        ));

        let set_url = |url: String| {
            let mut next = (*settings.current()).clone();
            next.radio_sources.open_music_graph_url = url;
            settings.set(next);
        };

        set_url(format!("{}/graph.octograph", server.uri()));
        let s1 = updater.update_now().await.expect("raw download");
        assert!(s1.mounted);
        assert_eq!(s1.artists, 3);
        let base_sha = store.snapshot_meta().expect("meta").sha256;

        set_url(format!("{}/graph.octograph.gz", server.uri()));
        let s2 = updater.update_now().await.expect("gzip download");
        assert_eq!(s2.sha256_prefix, s1.sha256_prefix);

        set_url(format!("{}/graph.octograph.br", server.uri()));
        let s3 = updater.update_now().await.expect("brotli download");
        assert_eq!(s3.sha256_prefix, s1.sha256_prefix);

        let delta = encode_delta_v1(
            &base_sha,
            &GraphDeltaPayload {
                pairs: vec![DeltaPairEntry {
                    seed_artist: "Massive Attack".into(),
                    seed_title: "Teardrop".into(),
                    artist: "Lamb".into(),
                    title: "Gorecki".into(),
                    score: 0.96,
                }],
                artists: Vec::new(),
                tags: Vec::new(),
            },
        )
        .expect("encode delta");
        Mock::given(method("GET"))
            .and(path("/patch.octodelta"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(delta))
            .mount(&server)
            .await;
        set_url(format!("{}/patch.octodelta", server.uri()));
        let s4 = updater.update_now().await.expect("delta download");
        assert_eq!(s4.overlay_entries, 1);

        set_url(format!("{}/corrupt.octograph", server.uri()));
        assert!(updater.update_now().await.is_err());
        assert!(updater.status().mounted);
        assert_eq!(updater.status().sha256_prefix, s1.sha256_prefix);
        assert!(!dir.path().join(".octo-music-graph.dl.tmp").exists());

        let slow_hits = Arc::new(AtomicUsize::new(0));
        let slow_hits_clone = Arc::clone(&slow_hits);
        Mock::given(method("GET"))
            .and(path("/slow.octograph"))
            .respond_with(move |_req: &wiremock::Request| {
                slow_hits_clone.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(120))
                    .set_body_bytes(raw.clone())
            })
            .mount(&server)
            .await;
        set_url(format!("{}/slow.octograph", server.uri()));

        let mut tasks = Vec::new();
        for _ in 0..4 {
            let u = Arc::clone(&updater);
            tasks.push(tokio::spawn(async move { u.update_now().await }));
        }
        for t in tasks {
            let status = t.await.expect("joined").expect("update ok");
            assert!(status.mounted);
        }
        assert_eq!(slow_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn scheduler_respects_quiet_window_and_cancels_cleanly() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/scheduled.octograph"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(sample_graph_bytes(1_765_000_020)))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(OpenMusicGraphStore::new(dir.path()));
        let mut app_settings = AppSettings::default();
        app_settings.radio_sources.open_music_graph_url = format!("{}/scheduled.octograph", server.uri());
        app_settings.radio_sources.open_music_graph_schedule = "daily".into();
        app_settings.radio_sources.open_music_graph_quiet_start = 2;
        app_settings.radio_sources.open_music_graph_quiet_end = 6;
        let settings = Arc::new(SettingsStore::for_tests(app_settings));
        let updater = Arc::new(OpenMusicGraphUpdater::new(
            Arc::clone(&store),
            Arc::clone(&settings),
            build_graph_http_client(),
        ));

        let today = Utc::now().date_naive();
        let daytime = today.and_hms_opt(14, 0, 0).expect("daytime").and_utc();
        let quiet_3am = today.and_hms_opt(3, 0, 0).expect("quiet 3am").and_utc();
        let quiet_4am = today.and_hms_opt(4, 0, 0).expect("quiet 4am").and_utc();

        assert!(!updater.maybe_run_scheduled_in_tz(daytime, &Utc).await);
        assert!(!store.is_mounted());

        assert!(updater.maybe_run_scheduled_in_tz(quiet_3am, &Utc).await);
        assert!(store.is_mounted());

        assert!(!updater.maybe_run_scheduled_in_tz(quiet_4am, &Utc).await);

        let cancel = CancellationToken::new();
        updater.spawn_scheduler(cancel.clone());
        cancel.cancel();
    }

    #[test]
    fn validate_graph_url_rejects_ssrf_metadata_credentials_and_allows_lan_loopback() {
        for blocked in [
            "http://169.254.169.254/latest/meta-data/",
            "https://169.254.0.1/graph.octograph",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata.google.internal./computeMetadata/v1/",
            "http://sub.metadata.google.internal/computeMetadata/v1/",
            "http://metadata.goog/computeMetadata/v1/",
            "http://instance-data/latest/meta-data/",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://[fe80::1]/graph.octograph",
            "http://[::]/graph.octograph",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[ff02::1]/graph.octograph",
            "http://0.0.0.0/graph.octograph",
            "http://255.255.255.255/graph.octograph",
            "http://224.0.0.1/graph.octograph",
            "http://user:pass@graph.example.org/v1.octograph",
            "https://user@graph.example.org/v1.octograph",
            "https://:secret@graph.example.org/v1.octograph",
            "ftp://graph.example.org/v1.octograph",
            "file:///etc/passwd",
            "not-a-url",
        ] {
            assert!(
                validate_graph_url(blocked).is_err(),
                "expected blocked url: {blocked}"
            );
        }

        for allowed in [
            "https://graph.example.org/v1.octograph",
            "http://127.0.0.1:8080/v1.octograph",
            "http://localhost:8080/v1.octograph",
            "http://[::1]:8080/v1.octograph",
            "http://192.168.1.50:9000/v1.octograph",
            "http://10.0.0.12/v1.octograph",
        ] {
            assert!(
                validate_graph_url(allowed).is_ok(),
                "expected allowed url: {allowed}"
            );
        }
    }

    #[tokio::test]
    async fn update_now_rejects_redirect_to_cloud_metadata_and_excessive_hops() {
        let server = MockServer::start().await;
        let raw = sample_graph_bytes(1_765_000_040);

        Mock::given(method("GET"))
            .and(path("/redirect-imds"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", "http://169.254.169.254/latest/meta-data/"),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/redirect-gcp"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", "http://metadata.google.internal/computeMetadata/v1/"),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/redirect-creds"))
            .respond_with(ResponseTemplate::new(302).insert_header(
                "location",
                format!("http://u:p@{}/final.octograph", server.address()),
            ))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/redirect-ok"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/final.octograph", server.uri())),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/final.octograph"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(raw))
            .mount(&server)
            .await;

        for hop in 0..=6 {
            Mock::given(method("GET"))
                .and(path(format!("/hop/{hop}")))
                .respond_with(
                    ResponseTemplate::new(302)
                        .insert_header("location", format!("{}/hop/{}", server.uri(), hop + 1)),
                )
                .mount(&server)
                .await;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(OpenMusicGraphStore::new(dir.path()));
        let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
        let updater = OpenMusicGraphUpdater::new(
            Arc::clone(&store),
            Arc::clone(&settings),
            build_graph_http_client(),
        );

        let set_url = |url: String| {
            let mut next = (*settings.current()).clone();
            next.radio_sources.open_music_graph_url = url;
            settings.set(next);
        };

        set_url(format!("{}/redirect-imds", server.uri()));
        let imds_err = updater.update_now().await.expect_err("imds redirect blocked");
        assert_eq!(imds_err, ERR_BLOCKED_ADDRESS);

        set_url(format!("{}/redirect-gcp", server.uri()));
        let gcp_err = updater.update_now().await.expect_err("gcp redirect blocked");
        assert_eq!(gcp_err, ERR_BLOCKED_ADDRESS);

        set_url(format!("{}/redirect-creds", server.uri()));
        let creds_err = updater.update_now().await.expect_err("creds redirect blocked");
        assert_eq!(creds_err, ERR_URL_CREDENTIALS);

        set_url(format!("{}/hop/0", server.uri()));
        let hop_err = updater.update_now().await.expect_err("too many redirects");
        assert_eq!(hop_err, ERR_DOWNLOAD_FAILED);

        set_url(format!("{}/redirect-ok", server.uri()));
        let ok = updater.update_now().await.expect("safe redirect succeeds");
        assert!(ok.mounted);
    }

    #[tokio::test]
    async fn update_now_times_out_stalled_download_and_releases_single_flight_lock() {
        let server = MockServer::start().await;
        let raw = sample_graph_bytes(1_765_000_050);

        Mock::given(method("GET"))
            .and(path("/stalled.octograph"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(5))
                    .set_body_bytes(raw.clone()),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/fast.octograph"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(raw))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(OpenMusicGraphStore::new(dir.path()));
        let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
        let updater = OpenMusicGraphUpdater::new(
            Arc::clone(&store),
            Arc::clone(&settings),
            build_graph_http_client(),
        )
        .with_timeouts(
            Duration::from_millis(80),
            Duration::from_millis(80),
            Duration::from_millis(200),
        );

        let mut next = (*settings.current()).clone();
        next.radio_sources.open_music_graph_url = format!("{}/stalled.octograph", server.uri());
        settings.set(next);

        let err = updater
            .update_now()
            .await
            .expect_err("stalled download times out");
        assert_eq!(err, ERR_DOWNLOAD_TIMEOUT);
        assert!(!updater.status().updating);
        assert!(!dir.path().join(DL_TEMP_FILENAME).exists());

        let mut fast = (*settings.current()).clone();
        fast.radio_sources.open_music_graph_url = format!("{}/fast.octograph", server.uri());
        settings.set(fast);

        let ok = updater
            .update_now()
            .await
            .expect("subsequent update succeeds after timeout");
        assert!(ok.mounted);
        assert!(!ok.updating);
        assert!(ok.last_error.is_none());
    }

    #[tokio::test]
    async fn quiet_hours_and_scheduler_respect_server_timezone_offsets() {
        let eastern = FixedOffset::west_opt(5 * 3600).expect("utc-5");
        let tokyo = FixedOffset::east_opt(9 * 3600).expect("utc+9");

        let utc_230 = dt(2026, 12, 11, 2, 30);
        assert_eq!(
            next_scheduled_run_in_tz(utc_230, &eastern, "weekly", 2, 6, None),
            Some(dt(2026, 12, 11, 7, 0))
        );
        let eastern_230_am = dt(2026, 12, 11, 7, 30);
        assert_eq!(
            next_scheduled_run_in_tz(eastern_230_am, &eastern, "weekly", 2, 6, None),
            Some(eastern_230_am)
        );
        let eastern_600_am = dt(2026, 12, 11, 11, 0);
        assert_eq!(
            next_scheduled_run_in_tz(eastern_600_am, &eastern, "weekly", 2, 6, None),
            Some(dt(2026, 12, 12, 7, 0))
        );

        assert_eq!(
            next_scheduled_run_in_tz(utc_230, &tokyo, "weekly", 2, 6, None),
            Some(dt(2026, 12, 11, 17, 0))
        );
        let tokyo_230_am = dt(2026, 12, 11, 17, 30);
        assert_eq!(
            next_scheduled_run_in_tz(tokyo_230_am, &tokyo, "weekly", 2, 6, None),
            Some(tokyo_230_am)
        );
        let tokyo_600_am = dt(2026, 12, 11, 21, 0);
        assert_eq!(
            next_scheduled_run_in_tz(tokyo_600_am, &tokyo, "weekly", 2, 6, None),
            Some(dt(2026, 12, 12, 17, 0))
        );

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/tz.octograph"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(sample_graph_bytes(1_765_000_060)))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(OpenMusicGraphStore::new(dir.path()));
        let mut app_settings = AppSettings::default();
        app_settings.radio_sources.open_music_graph_url = format!("{}/tz.octograph", server.uri());
        app_settings.radio_sources.open_music_graph_schedule = "daily".into();
        app_settings.radio_sources.open_music_graph_quiet_start = 2;
        app_settings.radio_sources.open_music_graph_quiet_end = 6;
        let settings = Arc::new(SettingsStore::for_tests(app_settings));
        let updater = OpenMusicGraphUpdater::new(
            Arc::clone(&store),
            Arc::clone(&settings),
            build_graph_http_client(),
        );

        assert!(!updater.maybe_run_scheduled_in_tz(utc_230, &eastern).await);
        assert!(!store.is_mounted());

        assert!(updater.maybe_run_scheduled_in_tz(eastern_230_am, &eastern).await);
        assert!(store.is_mounted());
    }

    #[tokio::test]
    async fn dropping_first_caller_mid_flight_does_not_break_second_caller_or_orphan_temp_file() {
        let server = MockServer::start().await;
        let raw = sample_graph_bytes(1_765_000_070);
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);

        Mock::given(method("GET"))
            .and(path("/delayed.octograph"))
            .respond_with(move |_req: &wiremock::Request| {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(180))
                    .set_body_bytes(raw.clone())
            })
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(OpenMusicGraphStore::new(dir.path()));
        let mut app_settings = AppSettings::default();
        app_settings.radio_sources.open_music_graph_url = format!("{}/delayed.octograph", server.uri());
        let settings = Arc::new(SettingsStore::for_tests(app_settings));
        let updater = Arc::new(OpenMusicGraphUpdater::new(
            Arc::clone(&store),
            Arc::clone(&settings),
            build_graph_http_client(),
        ));

        let u1 = Arc::clone(&updater);
        let caller1 = tokio::spawn(async move { u1.update_now().await });
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(updater.status().updating);

        let u2 = Arc::clone(&updater);
        let caller2 = tokio::spawn(async move { u2.update_now().await });
        tokio::time::sleep(Duration::from_millis(25)).await;

        caller1.abort();
        let _ = caller1.await;

        let status = caller2
            .await
            .expect("caller2 joined")
            .expect("caller2 receives completed flight");
        assert!(status.mounted);
        assert!(!status.updating);
        assert!(!updater.status().updating);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(!dir.path().join(DL_TEMP_FILENAME).exists());
    }

    #[tokio::test]
    async fn updater_seeds_last_updated_on_restart_and_backs_off_after_scheduled_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw = sample_graph_bytes(1_765_000_080);
        let initial_store = OpenMusicGraphStore::new(dir.path());
        initial_store.install_snapshot_bytes(&raw).expect("install");

        let server = MockServer::start().await;
        let fail_hits = Arc::new(AtomicUsize::new(0));
        let fail_hits_clone = Arc::clone(&fail_hits);
        Mock::given(method("GET"))
            .and(path("/fail.octograph"))
            .respond_with(move |_req: &wiremock::Request| {
                fail_hits_clone.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(500)
            })
            .mount(&server)
            .await;

        let reloaded_store = Arc::new(OpenMusicGraphStore::new(dir.path()));
        let mut app_settings = AppSettings::default();
        app_settings.radio_sources.open_music_graph_url = format!("{}/fail.octograph", server.uri());
        app_settings.radio_sources.open_music_graph_schedule = "weekly".into();
        app_settings.radio_sources.open_music_graph_quiet_start = 2;
        app_settings.radio_sources.open_music_graph_quiet_end = 6;
        let settings = Arc::new(SettingsStore::for_tests(app_settings));
        let updater = OpenMusicGraphUpdater::new(
            Arc::clone(&reloaded_store),
            Arc::clone(&settings),
            build_graph_http_client(),
        );

        let status = updater.status();
        assert!(status.mounted);
        assert!(status.last_updated_utc.is_some());
        let next_run = status.next_scheduled_utc.expect("next scheduled set");
        assert!(next_run > Utc::now() + TimeDelta::days(5));

        let empty_dir = tempfile::tempdir().expect("empty tempdir");
        let empty_store = Arc::new(OpenMusicGraphStore::new(empty_dir.path()));
        let fail_updater =
            OpenMusicGraphUpdater::new(empty_store, Arc::clone(&settings), build_graph_http_client());

        let t0 = dt(2026, 12, 11, 2, 0);
        let t1 = dt(2026, 12, 11, 3, 0);
        let t2 = dt(2026, 12, 12, 2, 0);

        assert!(fail_updater.maybe_run_scheduled_in_tz(t0, &Utc).await);
        assert_eq!(fail_hits.load(Ordering::SeqCst), 1);

        assert!(!fail_updater.maybe_run_scheduled_in_tz(t1, &Utc).await);
        assert_eq!(fail_hits.load(Ordering::SeqCst), 1);

        assert!(fail_updater.maybe_run_scheduled_in_tz(t2, &Utc).await);
        assert_eq!(fail_hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn all_user_facing_errors_are_plain_language_without_jargon_or_paths() {
        let banned: Vec<Regex> = [
            r"\bsqlite\b",
            r"\bsha-?256\b",
            r"\bbinary\b",
            r"\bdelta\b",
            r"\bjson\b",
            r"\bendpoint\b",
            r"\bhttps?\b",
            r"\blru\b",
            r"\bhash\b",
            r"\bpayload\b",
            r"\bcron\b",
            r"\butc\b",
            r"\bsnapshot\b",
            r"\bmbid\b",
            r"\bmmap\b",
            r"\bopenmusicgraph\w*\b",
            r"\boctograph\b",
            r"\boctodelta\b",
            r"\b536870912\b",
        ]
        .into_iter()
        .map(|pat| Regex::new(&format!("(?i){pat}")).expect("valid regex"))
        .collect();

        let dir = tempfile::tempdir().expect("tempdir");
        let dir_text = dir.path().display().to_string();
        let assert_clean = |label: &str, msg: &str| {
            assert!(!msg.trim().is_empty(), "{label} must not be empty");
            for re in &banned {
                assert!(
                    !re.is_match(msg),
                    "{label} exposed banned term ({}) in: {msg}",
                    re.as_str()
                );
            }
            assert!(!msg.contains(&dir_text), "{label} exposed path in: {msg}");
            assert!(
                !msg.contains(".octo-music-graph"),
                "{label} exposed temp filename in: {msg}"
            );
            assert!(!msg.contains('/'), "{label} exposed slash path in: {msg}");
            assert!(!msg.contains('\\'), "{label} exposed backslash path in: {msg}");
        };

        for bad_url in [
            "not-a-url",
            "ftp://example.org/file",
            "http://user:pass@example.org/file",
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/",
            "http://[fd00:ec2::254]/",
        ] {
            let err = validate_graph_url(bad_url).expect_err("invalid url");
            assert_clean(bad_url, &err);
        }
        for (label, words) in [
            ("older catalog note", NOTE_DOWNLOAD_NOT_NEWER),
            ("damaged config note", NOTE_CONFIG_DAMAGED),
            ("older config note", NOTE_CONFIG_OLDER),
            ("older catalog note, named file", NOTE_DOWNLOAD_NOT_NEWER_NAMED),
            ("older catalog note, config folder", NOTE_DOWNLOAD_OLDER),
            ("damaged config note, named file", NOTE_CONFIG_DAMAGED_NAMED),
            ("older config note, named file", NOTE_CONFIG_OLDER_NAMED),
            ("unusable named file note", NOTE_NAMED_UNUSABLE),
        ] {
            assert_clean(label, words);
        }
        assert!(
            !NOTE_NAMED_UNUSABLE.contains("built-in"),
            "the unusable named file note promises no built-in graph, which may not be there"
        );

        let store = Arc::new(OpenMusicGraphStore::new(dir.path()));
        let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
        let updater = OpenMusicGraphUpdater::new(
            Arc::clone(&store),
            Arc::clone(&settings),
            build_graph_http_client(),
        )
        .with_timeouts(
            Duration::from_millis(60),
            Duration::from_millis(60),
            Duration::from_millis(120),
        );

        assert_clean(
            "unconfigured",
            &updater.update_now().await.expect_err("unconfigured"),
        );

        assert_clean(
            "empty snapshot",
            &store
                .install_snapshot_bytes_or_reader(Cursor::new(Vec::<u8>::new()), SnapshotEncoding::Auto)
                .expect_err("empty"),
        );
        assert_clean(
            "corrupt snapshot",
            &store
                .install_snapshot_bytes_or_reader(
                    Cursor::new(b"NOT_A_VALID_GRAPH".to_vec()),
                    SnapshotEncoding::Auto,
                )
                .expect_err("corrupt"),
        );

        let raw = sample_graph_bytes(1_765_000_090);
        let mut bad_sha = raw.clone();
        let last = bad_sha.len() - 1;
        bad_sha[last] ^= 0xff;
        assert_clean(
            "bad checksum",
            &store
                .install_snapshot_bytes_or_reader(Cursor::new(bad_sha), SnapshotEncoding::Raw)
                .expect_err("bad checksum"),
        );

        let delta_payload = GraphDeltaPayload {
            pairs: Vec::new(),
            artists: Vec::new(),
            tags: Vec::new(),
        };
        let valid_delta = encode_delta_v1(&[0x11u8; 32], &delta_payload).expect("encode");
        assert_clean(
            "delta without base",
            &store.apply_delta_bytes(&valid_delta).expect_err("no base"),
        );

        let meta = store.install_snapshot_bytes(&raw).expect("install base");
        assert_clean(
            "delta wrong base",
            &store.apply_delta_bytes(&valid_delta).expect_err("wrong base"),
        );
        let mut bad_delta = encode_delta_v1(&meta.sha256, &delta_payload).expect("encode");
        let dlast = bad_delta.len() - 1;
        bad_delta[dlast] ^= 0x01;
        assert_clean(
            "delta corrupt",
            &store.apply_delta_bytes(&bad_delta).expect_err("corrupt delta"),
        );

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/corrupt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"GARBAGE_DATA".to_vec()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bad-redirect"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", "http://169.254.169.254/latest/meta-data/"),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/timeout"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/status-500"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let oversized_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind oversized listener");
        let oversized_addr = oversized_listener.local_addr().expect("local addr");
        let oversized_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = oversized_listener.accept().await {
                let mut req_buf = [0u8; 512];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut req_buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    MAX_DOWNLOAD_BYTES + 1024
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        {
            let mut next = (*settings.current()).clone();
            next.radio_sources.open_music_graph_url = format!("http://{oversized_addr}/oversized.octograph");
            settings.set(next);
            let oversized_err = updater.update_now().await.expect_err("oversized download");
            assert_eq!(oversized_err, ERR_FILE_TOO_LARGE);
            assert_clean("oversized download", &oversized_err);
        }
        let _ = oversized_task.await;

        for (label, route) in [
            ("corrupt download", "/corrupt"),
            ("bad redirect", "/bad-redirect"),
            ("timeout download", "/timeout"),
            ("http 500", "/status-500"),
        ] {
            let mut next = (*settings.current()).clone();
            next.radio_sources.open_music_graph_url = format!("{}{route}", server.uri());
            settings.set(next);
            let err = updater.update_now().await.expect_err(label);
            assert_clean(label, &err);
        }
    }
}
