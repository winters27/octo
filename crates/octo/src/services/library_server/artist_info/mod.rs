//! Artist info for library artists in Octo mode, the way Navidrome's agents fill it: biography,
//! MusicBrainz id, Last.fm link, similar artists the library has (and, with `includeNotPresent`,
//! the ones it does not), and a picture found automatically when the owner uploaded none.
//!
//! A first ask looks the artist up while the client waits; later asks answer from
//! `<config>/artist-info/` and look the artist up again in the background once a day, as
//! Navidrome's `ArtistInfoTimeToLive` does. Pictures follow Navidrome's order: the upload, then
//! `artist.*` in the artist folder, then `artist.*` beside an album, then a fetched one. A
//! picture the owner uploaded is never touched; music folders are only read.
//!
//! What is kept stays bounded: fetched pictures are stored at most 1200 px and within
//! `ArtistInfo:PictureBudgetMB` (the ones served longest ago go first), and each warmer pass
//! removes what was kept for artists the library no longer has.

pub mod pictures;
mod reply;
pub mod sources;
pub mod store;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::HeaderMap;
use futures::future::{BoxFuture, Shared};
use octo_core::common::SongIdentity;
use octo_core::fingerprint::music_brainz_client::is_mbid;
use octo_core::settings::SettingsStore;
use parking_lot::Mutex;
use rusqlite::OptionalExtension;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

pub use self::sources::{ArtistInfoHosts, SimilarName};
pub use self::store::ArtistRecord;

use self::reply::{InfoView, SimilarView};
use self::sources::{Asked, Sources, escape_html, last_fm_page, merge_in_order};
use super::cover::{self, CoverArtBytes};
use super::query::LibraryScope;
use super::response::{RenderedReply, WireFormat};
use super::{LibraryServer, param_non_empty, parse_bool, parse_usize};
use crate::services::accounts::Principal;
use crate::services::charts::apple_music_pages::{AppleMusicPages, LaneCell};
use crate::services::fingerprint::music_brainz_client::{Lane, MusicBrainzClient};
use crate::services::framework::InFlight;
use crate::services::last_fm::last_fm_service::LastFmService;
use crate::services::manage::art::COVER_QUALITY;
use crate::services::manage::artist_images::{self, valid_id};
use crate::services::manage::image_in;
use crate::services::metadata::DeezerMetadataService;
use crate::services::own_library::service::OwnLibraryService;
use crate::services::radio::open_music_graph_store::OpenMusicGraphStore;
use crate::services::user_data::ItemType;
use crate::services::wiki_summary;

/// How long looked-up info is used before it is looked up again (Navidrome's
/// `ArtistInfoTimeToLive`).
pub const INFO_LIFE_MS: i64 = 24 * 60 * 60 * 1000;
/// How soon a lookup a source was too busy for is tried again.
pub const BUSY_RETRY_MS: i64 = 60 * 60 * 1000;
/// How long a fetched picture is kept before a better one is looked for.
pub const PICTURE_LIFE_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// How long a first ask waits for its lookup; the lookup finishes in the background after.
const FIRST_LOOKUP_WAIT: Duration = Duration::from_secs(20);
/// The most artists waiting for a background lookup; more asks are dropped, as Navidrome's
/// refresh queue drops them.
const MOST_WAITING: usize = 2000;
/// The pause between two background lookups.
pub const GAP: Duration = Duration::from_secs(3);
/// How long the warmer rests after a pass that kept nothing new: every artist it warms has a
/// record, or the config folder takes no writes (a full disk).
const WARM_REST: Duration = Duration::from_secs(60 * 60);
/// The longer side a fetched picture is kept at, Navidrome's largest link size.
pub const PICTURE_MAX_PX: u32 = 1200;
/// How long an artist may be missing from the library before what Octo kept for it is removed,
/// so a music folder that is briefly away does not throw every record out.
pub const MISSING_GRACE_MS: i64 = INFO_LIFE_MS;
/// Similar artists a client gets when it names no count, and the most it gets.
const SIMILAR_COUNT: usize = 20;
const MOST_SIMILAR_COUNT: usize = 100;
/// The picture links `getArtistInfo` answers, with their size (Navidrome's 300, 600, 1200).
pub const LINK_SIZES: [(&str, u32); 3] = [
    ("smallImageUrl", 300),
    ("mediumImageUrl", 600),
    ("largeImageUrl", 1200),
];

/// What the service is built from.
pub struct ArtistInfoParts {
    pub config_dir: PathBuf,
    pub settings: Arc<SettingsStore>,
    pub own_library: Arc<OwnLibraryService>,
    pub last_fm: Arc<LastFmService>,
    pub deezer: Arc<DeezerMetadataService>,
    pub music_brainz: Arc<MusicBrainzClient>,
    pub apple: Arc<AppleMusicPages>,
    pub music_graph: Arc<OpenMusicGraphStore>,
    pub hosts: ArtistInfoHosts,
}

/// A library artist as the lookup needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub id: String,
    pub name: String,
    /// The MusicBrainz id the tags give, empty without one.
    pub mbid: String,
    /// The artist's album names, which tell same-name artists apart.
    pub albums: Vec<String>,
}

type Lookup = Shared<BoxFuture<'static, Option<ArtistRecord>>>;

/// Why an artist is looked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// Someone asked for it, now or a day ago: a picture it needs is fetched even when that means
    /// removing one served longer ago.
    Asked,
    /// The warmer reached it: a picture is fetched only while the pictures have room, so warming
    /// never pushes out a picture someone looked at.
    Warming,
}

/// Looks library artists up and keeps what it finds.
pub struct ArtistInfoService {
    me: Weak<ArtistInfoService>,
    sources: Sources,
    config_dir: PathBuf,
    dir: PathBuf,
    settings: Arc<SettingsStore>,
    own_library: Arc<OwnLibraryService>,
    lookups: InFlight<Option<ArtistRecord>>,
    one_at_a_time: Semaphore,
    waiting: Mutex<HashSet<String>>,
    gap: Duration,
}

impl ArtistInfoService {
    pub fn new(parts: ArtistInfoParts) -> Arc<Self> {
        Self::with_gap(parts, GAP)
    }

    /// A service with another pause between background lookups: none in tests.
    pub fn with_gap(parts: ArtistInfoParts, gap: Duration) -> Arc<Self> {
        let sources = Sources::new(
            parts.hosts,
            parts.last_fm,
            parts.deezer,
            parts.music_brainz,
            parts.apple,
            parts.music_graph,
        );
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            sources,
            dir: store::info_dir(&parts.config_dir),
            config_dir: parts.config_dir,
            settings: parts.settings,
            own_library: parts.own_library,
            lookups: InFlight::new(),
            one_at_a_time: Semaphore::new(1),
            waiting: Mutex::new(HashSet::new()),
            gap,
        })
    }

    /// The kept record of artist `id`.
    pub async fn record(&self, id: &str) -> Option<ArtistRecord> {
        store::read(&self.dir, id).await
    }

    /// The library artist `id` (a live id) as the lookup needs it.
    pub async fn wanted(&self, id: &str) -> Option<Wanted> {
        wanted(&self.own_library, id).await
    }

    /// Artist info for `wanted`: the kept record, looked up again in the background when it is
    /// a day old; looked up now (waiting at most [`FIRST_LOOKUP_WAIT`]) when there is none or
    /// the artist has a new name.
    pub async fn info(&self, wanted: &Wanted) -> Option<ArtistRecord> {
        if !worth_looking_up(&wanted.name) {
            return None;
        }
        match store::read(&self.dir, &wanted.id).await {
            Some(record) if record.name == wanted.name => {
                if is_stale(&record, now_ms()) {
                    self.look_up_later(&wanted.id);
                }
                Some(record)
            }
            _ => {
                let lookup = self.lookup(wanted.clone(), Lane::Foreground, Why::Asked)?;
                tokio::time::timeout(FIRST_LOOKUP_WAIT, lookup)
                    .await
                    .ok()
                    .flatten()
            }
        }
    }

    /// Looks artist `id` up in the background, one artist at a time, when it has no record, a
    /// stale one, or a picture to fetch again. Asks past [`MOST_WAITING`] are dropped.
    pub fn look_up_later(&self, id: &str) {
        let Some(me) = self.me.upgrade() else {
            return;
        };
        {
            let mut waiting = self.waiting.lock();
            if waiting.len() >= MOST_WAITING || !waiting.insert(id.to_string()) {
                return;
            }
        }
        let id = id.to_string();
        tokio::spawn(async move {
            me.look_up_in_turn(&id, Why::Asked).await;
            me.waiting.lock().remove(&id);
        });
    }

    async fn look_up_in_turn(&self, id: &str, why: Why) {
        let Ok(_turn) = self.one_at_a_time.acquire().await else {
            return;
        };
        let Some(wanted) = self.wanted(id).await else {
            return;
        };
        if !self.wants_lookup(&wanted).await {
            return;
        }
        if let Some(lookup) = self.lookup(wanted, Lane::Background, why) {
            lookup.await;
            tokio::time::sleep(self.gap).await;
        }
    }

    async fn wants_lookup(&self, wanted: &Wanted) -> bool {
        if !worth_looking_up(&wanted.name) {
            return false;
        }
        match store::read(&self.dir, &wanted.id).await {
            Some(record) => {
                record.name != wanted.name
                    || is_stale(&record, now_ms())
                    || self.picture_to_fetch_again(&wanted.id, &record).await
            }
            None => true,
        }
    }

    /// Whether artist `id` should get a fetched picture back: it had one that was removed to keep
    /// the budget, or the warmer left the picture for later, and it has none of its own.
    async fn picture_to_fetch_again(&self, id: &str, record: &ArtistRecord) -> bool {
        let left = !record.picture_source.is_empty() || record.picture_ms == 0;
        left && !self.has_fetched(id).await
            && !pictures::has_own(&self.config_dir, self.own_library.live_store(), id).await
    }

    async fn has_fetched(&self, id: &str) -> bool {
        tokio::fs::metadata(store::picture_path(&self.dir, id))
            .await
            .is_ok_and(|m| m.is_file())
    }

    /// The bytes fetched pictures may take, from `ArtistInfo:PictureBudgetMB`.
    fn picture_budget(&self) -> u64 {
        self.settings
            .current()
            .artist_info
            .effective_picture_budget_bytes()
    }

    /// The running lookup of `wanted`, or one started for it.
    fn lookup(&self, wanted: Wanted, lane: Lane, why: Why) -> Option<Lookup> {
        let me = self.me.upgrade()?;
        let key = wanted.id.clone();
        Some(
            self.lookups
                .run(&key, async move { me.look_up(wanted, lane, why).await }),
        )
    }

    /// Asks every source about `wanted` and keeps the answer. What a busy source said last time
    /// is kept, and the record is dated so it is asked again within [`BUSY_RETRY_MS`].
    async fn look_up(&self, wanted: Wanted, lane: Lane, why: Why) -> Option<ArtistRecord> {
        let now = now_ms();
        let old = store::read(&self.dir, &wanted.id)
            .await
            .filter(|record| record.name == wanted.name)
            .unwrap_or_default();
        let languages = wiki_summary::languages(&self.settings.current().metadata);
        let lang = languages.first().cloned().unwrap_or_else(|| "en".to_string());
        let background = lane == Lane::Background;
        let apple_lane = if background {
            LaneCell::behind()
        } else {
            LaneCell::now()
        };
        let sources = &self.sources;
        let mut busy = false;

        let mbid = if is_mbid(wanted.mbid.trim()) {
            Some(wanted.mbid.trim().to_lowercase())
        } else {
            match sources.music_brainz_id(&wanted.name, &wanted.albums, lane).await {
                Asked::Found(id) => Some(id),
                Asked::Nothing => None,
                Asked::Busy => {
                    busy = true;
                    (!old.mbid.is_empty()).then(|| old.mbid.clone())
                }
            }
        };
        let links = match &mbid {
            Some(id) => {
                let asked = sources.links(id, lane).await;
                busy |= asked.is_busy();
                asked.found().unwrap_or_default()
            }
            None => Default::default(),
        };
        let deezer = sources
            .deezer_artist(&wanted.name, links.deezer_id.as_deref(), background)
            .await;
        busy |= deezer.is_busy();
        let deezer = deezer.found();

        let mut biography = String::new();
        if let Some(id) = &mbid {
            let wiki = sources.wikipedia(id, &languages).await;
            busy |= wiki.is_busy();
            if let Some(wiki) = wiki.found() {
                biography = wikipedia_biography(&wiki.text, &wiki.page_url);
            }
        }
        if biography.is_empty()
            && let Some(hit) = &deezer
        {
            let asked = sources.deezer_biography(&hit.deezer_id, &lang).await;
            busy |= asked.is_busy();
            if let Some(text) = asked.found() {
                biography = escape_html(&text);
            }
        }
        if biography.is_empty()
            && let Some(text) = sources.last_fm_biography(&wanted.name).await
        {
            biography = text;
        }
        if biography.is_empty() && busy {
            biography = old.biography.clone();
        }

        let graph_on = self.settings.current().radio_sources.open_music_graph_counts();
        let graph = if graph_on {
            sources.graph_similar(&wanted.name, mbid.as_deref())
        } else {
            Vec::new()
        };
        let mut lists = vec![graph, sources.last_fm_similar(&wanted.name).await];
        if let Some(hit) = &deezer {
            lists.push(sources.deezer_similar(&hit.deezer_id).await);
        }
        if let Some(id) = &mbid {
            let asked = sources.listen_brainz_similar(id).await;
            busy |= asked.is_busy();
            lists.push(asked.found().unwrap_or_default());
        }
        let mut similar = merge_in_order(&wanted.name, lists);
        if similar.is_empty() && busy {
            similar = old.similar.clone();
        }

        let known = mbid.is_some() || deezer.is_some() || !biography.is_empty();
        let link = links.last_fm.clone().unwrap_or_else(|| {
            if known {
                last_fm_page(&wanted.name)
            } else {
                String::new()
            }
        });

        let mut record = ArtistRecord {
            name: wanted.name.clone(),
            looked_up_ms: now,
            mbid: mbid.unwrap_or_default(),
            biography: navidrome_biography(&biography),
            link,
            similar,
            picture_source: old.picture_source.clone(),
            picture_ms: old.picture_ms,
        };

        let budget = self.picture_budget();
        let room = why == Why::Asked || store::picture_bytes(&self.dir).await < budget;
        if room && self.wants_picture(&wanted.id, &old, now).await {
            let mut picture_busy = false;
            let mut found = None;
            let apple = sources
                .apple_picture(&wanted.name, links.apple_id.as_deref(), &apple_lane)
                .await;
            picture_busy |= apple.is_busy();
            if let Some(bytes) = apple.found() {
                found = Some(("apple", bytes));
            } else if let Some(hit) = &deezer {
                let asked = sources.deezer_picture(hit).await;
                picture_busy |= asked.is_busy();
                found = asked.found().map(|bytes| ("deezer", bytes));
            }
            let mut kept = false;
            if let Some((source, bytes)) = found
                && let Some(jpeg) = fit_picture(bytes).await
                && store::write_picture(&self.dir, &wanted.id, jpeg).await.is_ok()
            {
                record.picture_source = source.to_string();
                kept = true;
                store::trim_pictures(&self.dir, budget, &wanted.id).await;
            }
            let has_file = kept || self.has_fetched(&wanted.id).await;
            if kept || !picture_busy || !has_file {
                record.picture_ms = now;
            }
            if !has_file {
                record.picture_source.clear();
            }
            busy |= picture_busy;
        }

        if busy {
            record.looked_up_ms = now - INFO_LIFE_MS + BUSY_RETRY_MS;
        }
        if let Err(error) = store::write(&self.dir, &wanted.id, &record).await {
            tracing::warn!("could not keep the info of artist {}: {error}", wanted.id);
        }
        Some(record)
    }

    /// Whether to look for a picture: the artist has none of its own, and the fetched one is
    /// missing or a month old.
    async fn wants_picture(&self, id: &str, old: &ArtistRecord, now: i64) -> bool {
        if pictures::has_own(&self.config_dir, self.own_library.live_store(), id).await {
            return false;
        }
        !self.has_fetched(id).await || old.picture_ms == 0 || now - old.picture_ms > PICTURE_LIFE_MS
    }

    /// Warms in passes until `stopping`, resting [`WARM_REST`] after a pass that kept nothing
    /// new, so a folder that takes no writes is never asked about again and again. Runs only in
    /// Octo mode.
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        if !self.settings.startup_mode().is_octo() {
            return Ok(());
        }
        while !stopping.is_cancelled() {
            if self.warm_pass(&stopping).await == 0 {
                tokio::select! {
                    () = stopping.cancelled() => return Ok(()),
                    () = tokio::time::sleep(WARM_REST) => {}
                }
            }
        }
        Ok(())
    }

    /// One pass of the warmer: removes what is kept for artists the library no longer has, then
    /// looks up, one every [`GAP`], each artist to warm that has no record yet, so pictures and
    /// info are there before anyone opens the artist. Returns how many records it kept.
    async fn warm_pass(&self, stopping: &CancellationToken) -> usize {
        self.sweep().await;
        let mut kept = 0;
        for id in self.to_warm().await {
            tokio::select! {
                () = stopping.cancelled() => return kept,
                () = self.look_up_in_turn(&id, Why::Warming) => {}
            }
            kept += usize::from(store::has_record(&self.dir, &id).await);
        }
        kept
    }

    /// The artists the warmer looks up: present album artists and `artist` credits with no
    /// record yet. Composers, producers and other credits are looked up when someone opens them.
    async fn to_warm(&self) -> Vec<String> {
        let Some(store) = self.own_library.live_store() else {
            return Vec::new();
        };
        let ids: Vec<(String, String)> = store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT ar.id, ar.name FROM artist ar
                     WHERE ar.missing_since IS NULL AND (
                         EXISTS (SELECT 1 FROM album a
                                 WHERE a.album_artist_id = ar.id AND a.missing_since IS NULL)
                         OR EXISTS (SELECT 1 FROM song_artist sa JOIN song s ON s.sk = sa.sk
                                    WHERE sa.rk = ar.rk AND sa.role IN ('albumartist', 'artist')
                                      AND s.missing_since IS NULL))
                     ORDER BY ar.rk",
                )?;
                statement
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .unwrap_or_default();
        let mut never = Vec::new();
        for (id, name) in ids {
            if worth_looking_up(&name) && !store::has_record(&self.dir, &id).await {
                never.push(id);
            }
        }
        never
    }

    /// Removes the record and picture of every artist the library has not had for
    /// [`MISSING_GRACE_MS`], and temporary files a failed write left. The folder is listed before
    /// the library is read, so an artist added meanwhile keeps what was just written for it; a
    /// library that lists no artist at all removes nothing. Returns how many files it removed.
    async fn sweep(&self) -> usize {
        let kept = store::kept_ids(&self.dir).await;
        let Some(library) = self.own_library.live_store().filter(|_| !kept.is_empty()) else {
            return store::remove_kept(&self.dir, Vec::new()).await;
        };
        let since = now_ms() - MISSING_GRACE_MS;
        let present: HashSet<String> = library
            .read(move |conn| {
                let mut statement =
                    conn.prepare("SELECT id FROM artist WHERE missing_since IS NULL OR missing_since > ?1")?;
                statement
                    .query_map([since], |r| r.get::<_, String>(0))?
                    .collect::<Result<HashSet<_>, _>>()
            })
            .await
            .unwrap_or_default();
        if present.is_empty() {
            return 0;
        }
        let gone = kept.into_iter().filter(|id| !present.contains(id)).collect();
        store::remove_kept(&self.dir, gone).await
    }
}

/// A fetched picture as Octo keeps it: a JPEG at most [`PICTURE_MAX_PX`] on its longer side, so
/// one picture takes a few hundred KB. None for bytes that are not a picture.
pub async fn fit_picture(bytes: Vec<u8>) -> Option<Vec<u8>> {
    image_in::prepare(Bytes::from(bytes), PICTURE_MAX_PX, COVER_QUALITY)
        .await
        .ok()
        .map(|picture| picture.jpeg)
}

/// The library artist `id` as the lookup needs it.
async fn wanted(own_library: &OwnLibraryService, id: &str) -> Option<Wanted> {
    let store = own_library.live_store()?;
    let id = id.to_string();
    store
        .read(move |conn| {
            let row: Option<(String, String)> = conn
                .query_row(
                    "SELECT name, mbz_artist_id FROM artist WHERE id = ?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((name, mbid)) = row else {
                return Ok(None);
            };
            let mut statement = conn.prepare(
                "SELECT DISTINCT name FROM album
                 WHERE album_artist_id = ?1 AND missing_since IS NULL
                 LIMIT 50",
            )?;
            let albums = statement
                .query_map([&id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some(Wanted {
                id,
                name,
                mbid,
                albums,
            }))
        })
        .await
        .ok()
        .flatten()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn is_stale(record: &ArtistRecord, now: i64) -> bool {
    now - record.looked_up_ms > INFO_LIFE_MS
}

/// Whether a name is a real artist worth asking about: never Navidrome's stand-ins for no
/// artist and for many.
pub fn worth_looking_up(name: &str) -> bool {
    let key = SongIdentity::key(name);
    !key.is_empty() && !name.trim().starts_with('[') && key != SongIdentity::key("Various Artists")
}

/// A Wikipedia summary as a biography, crediting and linking its article.
fn wikipedia_biography(text: &str, page: &str) -> String {
    if page.is_empty() {
        return escape_html(text);
    }
    format!(
        "{} <a href=\"{}\">Read more on Wikipedia</a>",
        escape_html(text),
        escape_html(page)
    )
}

/// A biography as Navidrome hands it out: one line, its links opening in a new tab.
fn navidrome_biography(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
        .replace("<a ", "<a target='_blank' ")
        .trim()
        .to_string()
}

/// The address clients reach Octo at, for absolute picture links: `Server:PublicUrl` when set,
/// else the forwarded or direct Host of the request; empty (a relative link) when none is known.
fn public_base(settings: &SettingsStore, headers: &HeaderMap) -> String {
    let configured = settings.current().server.public_url.clone();
    let configured = configured.trim().trim_end_matches('/');
    if !configured.is_empty() {
        return configured.to_string();
    }
    let last = |name: &str| {
        headers
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .rfind(|v| !v.is_empty())
            .map(str::to_string)
    };
    let Some(host) = last("x-forwarded-host").or_else(|| last("host")) else {
        return String::new();
    };
    let host_ok = host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    if !host_ok {
        return String::new();
    }
    let scheme = match last("x-forwarded-proto") {
        Some(proto) if proto.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    };
    let prefix = last("x-forwarded-prefix").unwrap_or_default();
    let prefix = prefix.trim_matches('/');
    let prefix_ok = prefix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'));
    if prefix.is_empty() || !prefix_ok {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}/{prefix}")
    }
}

impl LibraryServer {
    /// Attaches the lookup service. Without one, artist info holds what the library and its
    /// folders know (the tagged MusicBrainz id and the artist's own picture), nothing fetched.
    pub fn set_artist_info(&self, service: Arc<ArtistInfoService>) {
        let _ = self.artist_info.set(service);
    }

    /// Octo's config folder, the parent of the uploaded pictures' folder.
    fn config_dir(&self) -> Option<PathBuf> {
        self.artist_images.get()?.parent().map(Path::to_path_buf)
    }

    /// The live id of the artist a `getArtistInfo` id names, when a library `scope` sees it.
    async fn info_artist(&self, raw: &str, scope: &LibraryScope) -> Option<String> {
        let id = raw.strip_prefix("ar-").unwrap_or(raw);
        if !valid_id(id) {
            return None;
        }
        let query = self.query_engine()?;
        let live = match query
            .resolve_entity_id(id.to_string(), Some(ItemType::Artist))
            .await
        {
            Ok(Some((ItemType::Artist, live))) => live,
            _ => return None,
        };
        self.artist_in_scope(&live, scope).await
    }

    /// `getArtistInfo` (`key` `artistInfo`) and `getArtistInfo2` (`artistInfo2`) for a library
    /// artist: an empty answer when no library `scope` sees it.
    pub(super) async fn artist_info_reply(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        headers: &HeaderMap,
        fmt: &WireFormat,
        key: &str,
    ) -> RenderedReply {
        let Some(raw) = param_non_empty(params, "id") else {
            return super::response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let count = parse_usize(params, "count", SIMILAR_COUNT, MOST_SIMILAR_COUNT);
        let not_present = parse_bool(params, "includeNotPresent").unwrap_or(false);
        let Some(live) = self.info_artist(raw, scope).await else {
            return reply::render(fmt, key, &InfoView::default());
        };
        let wanted = wanted(&self.own_library, &live).await;
        let record = match (self.artist_info.get(), &wanted) {
            (Some(service), Some(wanted)) => service.info(wanted).await,
            _ => None,
        }
        .unwrap_or_default();
        let tagged = wanted.map(|w| w.mbid).unwrap_or_default();
        let view = InfoView {
            biography: record.biography,
            mbid: if tagged.trim().is_empty() {
                record.mbid
            } else {
                tagged.trim().to_string()
            },
            link: record.link,
            images: self.picture_links(&live, headers).await,
            similar: self
                .similar_view(principal, scope, &live, &record.similar, count, not_present)
                .await,
        };
        reply::render(fmt, key, &view)
    }

    /// The signed links of the picture artist `live` shows, at Navidrome's three sizes.
    async fn picture_links(&self, live: &str, headers: &HeaderMap) -> Vec<(&'static str, String)> {
        let Some(config) = self.config_dir() else {
            return Vec::new();
        };
        let Some(link_key) = self.accounts.image_url_key() else {
            return Vec::new();
        };
        let Some(picture) = pictures::find(&config, self.own_library.live_store(), live).await else {
            return Vec::new();
        };
        let Some(version) = picture.version().await else {
            return Vec::new();
        };
        let base = public_base(&self.settings, headers);
        LINK_SIZES
            .iter()
            .map(|(name, size)| {
                let link = artist_images::signed_url(&link_key, live, &version, *size);
                (*name, format!("{base}{link}"))
            })
            .collect()
    }

    /// The similar artists the library has, in the sources' order, each as the caller sees it,
    /// at most `count`; then, with `not_present`, the ones it does not have, by name.
    async fn similar_view(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        own: &str,
        names: &[SimilarName],
        count: usize,
        not_present: bool,
    ) -> Vec<SimilarView> {
        if count == 0 || names.is_empty() {
            return Vec::new();
        }
        let Some(store) = self.own_library.live_store() else {
            return Vec::new();
        };
        let rows: Vec<(String, String, String)> = store
            .read(|conn| {
                let mut statement =
                    conn.prepare("SELECT id, name, mbz_artist_id FROM artist WHERE missing_since IS NULL")?;
                statement
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .unwrap_or_default();
        let mut by_mbid: HashMap<String, String> = HashMap::new();
        let mut by_name: HashMap<String, String> = HashMap::new();
        for (id, name, mbid) in rows {
            if !mbid.trim().is_empty() {
                by_mbid
                    .entry(mbid.trim().to_lowercase())
                    .or_insert_with(|| id.clone());
            }
            by_name.entry(SongIdentity::key(&name)).or_insert(id);
        }
        let found_for: Vec<Option<String>> = names
            .iter()
            .map(|similar| {
                Some(similar.mbid.trim().to_lowercase())
                    .filter(|mbid| !mbid.is_empty())
                    .and_then(|mbid| by_mbid.get(&mbid))
                    .or_else(|| by_name.get(&SongIdentity::key(&similar.name)))
                    .cloned()
            })
            .collect();
        let mut matched: Vec<String> = Vec::new();
        for id in found_for.iter().flatten() {
            if id != own && !matched.contains(id) {
                matched.push(id.clone());
            }
        }
        let mut artists = match self.query_engine() {
            Some(query) => query
                .get_artists_by_ids(matched, scope.clone())
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let visible: HashSet<String> = artists.iter().map(|a| a.id.clone()).collect();
        artists.truncate(count);
        self.enrich_artists(principal, artists.iter_mut().collect()).await;
        let mut view: Vec<SimilarView> = artists.into_iter().map(SimilarView::InLibrary).collect();
        if not_present && view.len() < count {
            let room = count - view.len();
            let absent = names
                .iter()
                .zip(&found_for)
                .filter(|(_, found)| match found {
                    Some(id) => id != own && !visible.contains(id),
                    None => true,
                })
                .map(|(similar, _)| SimilarView::NotPresent(similar.name.clone()))
                .take(room);
            view.extend(absent);
        }
        view
    }

    /// The picture behind cover id `ar-<id>` (or `ar-<id>_<version>`) of an artist a library
    /// `scope` sees: the upload, then `artist.*` beside its music, then the fetched one. With
    /// none, a lookup is started in the background and the album cover answers meanwhile.
    pub(super) async fn artist_picture(
        &self,
        id: &str,
        size: Option<i32>,
        scope: &LibraryScope,
    ) -> Option<CoverArtBytes> {
        if let Some(found) = self.uploaded_artist_image(id, size, scope).await {
            return Some(found);
        }
        let artist = id.strip_prefix("ar-")?;
        let base = artist.rsplit_once('_').map_or(artist, |(base, _)| base);
        let mut live = None;
        for candidate in [artist, base] {
            if valid_id(candidate)
                && let Some(found) = self.info_artist(candidate, scope).await
            {
                live = Some(found);
                break;
            }
        }
        let live = live?;
        let config = self.config_dir()?;
        match pictures::find(&config, self.own_library.live_store(), &live).await {
            Some(picture) => {
                let found = cover::extract_cover(picture.target(), size).await;
                if found.is_some() {
                    picture.mark_served().await;
                }
                found
            }
            None => {
                if let Some(service) = self.artist_info.get() {
                    service.look_up_later(&live);
                }
                None
            }
        }
    }
}
