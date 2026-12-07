//! Taking back a heart whose download still runs, at the coordinator: the row hidden from its
//! person, the plain case, the cleanup when the person's last heart run ends, the stops a fresh
//! chain checks, held runs and resumes that hold runs, and every shared or re-hearted case left as
//! today leaves it.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use futures::FutureExt;
use indexmap::IndexMap;
use octo_core::common::dotnet::eq_ignore_case;
use octo_core::fingerprint::heart_gate::{Acceptance, HeardRecording};
use octo_core::models::domain::Song;
use octo_core::models::subsonic::ScanStatus;
use octo_media::tags::KeptIdentity;
use octo_subsonic::subsonic_credential::SubsonicCredential;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::super::Taken as TakenBackSongs;
use super::*;
use crate::services::common::acquisition_key;
use crate::services::common::acquisition_tracker::key_of;
use crate::services::common::heart_take_back::{
    HeartBook, HeartRun, StdPause, TEST_WAIT, UnstarArrival, pair_of,
};
use crate::services::common::soulseek_hold_store::{HeldAlbumTrack, HoldRoute};
use crate::services::common::star_on_arrival::StarOnArrival;
use crate::services::common::track_acquisition_queue::{AcquisitionHeld, HeldFiles, SoundDeny};
use crate::services::fingerprint::{AcoustIdClient, AcoustIdRateLimitHandler, AcoustIdRateLimiter};
use crate::services::library::ReplacementHandoff;
use crate::services::library::upgrade_queue::KeptRechecks;
use crate::services::local::{
    ILocalLibraryService, KeptFile, KeptHeart, LocalSongMapping, ParsedExternalId, ParsedSongId,
};
use crate::services::soulseek::soulseek_link::{SoulseekLinkState, SoulseekServerReading};
use crate::services::soulseek::{ExternalIdRegistry, ISoulseekLink};

const P: &str = "soulseek";
const SONG: &str = "help";
const OTHER: &str = "yesterday";
/// The song's row key.
const KEY: &str = "soulseek:help";
/// The song's hold while it waits for AcoustID, for a Soulseek outage, and "not yet proven".
const HELD: &str = "Track:soulseek:help:AcoustId";
const OUTAGE: &str = "Track:soulseek:help";
const NOT_YET: &str = "Track:soulseek:help:NotYetProven";

/// An AcoustID answer that names another song than Help! clearly.
const ANOTHER_SONG: &str = r#"{"status":"ok","results":[{"id":"fp","score":0.98,"recordings":[{"id":"aaaaaaaa-0000-0000-0000-000000000000","title":"Yellow Submarine","duration":139,"sources":60,"artists":[{"id":"b10bbbfc-cf9e-42e0-be17-e2c3e1d2600d","name":"The Beatles"}]}]}]}"#;
/// An AcoustID answer that names nothing.
const UNKNOWN: &str = r#"{"status":"ok","results":[]}"#;

fn songs() -> Vec<(String, String)> {
    vec![(P.to_string(), SONG.to_string())]
}

/// The one time every store of a rig reads.
fn clock() -> Clock {
    Clock::fixed(
        Utc.with_ymd_and_hms(2026, 11, 19, 12, 0, 0)
            .single()
            .expect("a time"),
    )
}

fn credential(user: &str) -> SubsonicCredential {
    let pairs: Vec<(String, String)> = vec![
        ("u".into(), user.into()),
        ("t".into(), format!("token-{user}")),
        ("s".into(), format!("salt-{user}")),
        ("c".into(), "Symfonium".into()),
    ];
    SubsonicCredential::from(pairs.iter().map(|(k, v)| (k, v))).expect("a sign-in")
}

/// The 2009 Help!'s catalog recording, R for a heart of the song.
fn help_r() -> HeardRecording {
    HeardRecording {
        ids: vec!["4416d38e-0f68-4c75-93b9-c1a793fccb49".into()],
        title: "Help!".into(),
        artist: "The Beatles".into(),
        ..Default::default()
    }
}

// ---- Doubles ------------------------------------------------------------------------------

/// A library of kept files whose `get_mappings` waits, on every call, until the test lets it
/// through, counting each call that arrived.
struct GatedLibrary {
    mappings: Mutex<Vec<LocalSongMapping>>,
    through: watch::Sender<bool>,
    entered: watch::Sender<u64>,
}

impl GatedLibrary {
    fn new(mappings: Vec<LocalSongMapping>) -> Self {
        GatedLibrary {
            mappings: Mutex::new(mappings),
            through: watch::Sender::new(false),
            entered: watch::Sender::new(0),
        }
    }

    fn let_through(&self) {
        self.through.send_replace(true);
    }

    async fn wait_entered(&self, k: u64) {
        let mut entered = self.entered.subscribe();
        tokio::time::timeout(TEST_WAIT, entered.wait_for(|n| *n >= k))
            .await
            .expect("the library was asked in time")
            .expect("the library is alive");
    }
}

#[async_trait]
impl ILocalLibraryService for GatedLibrary {
    async fn get_local_path_for_external_song(&self, _: &str, _: &str) -> Option<String> {
        None
    }

    async fn register_downloaded_song(&self, _: &Song, _: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn get_local_id_for_external_song(&self, _: &str, _: &str) -> Option<String> {
        None
    }

    fn parse_song_id(&self, _: &str) -> ParsedSongId {
        (false, None, None)
    }

    fn parse_external_id(&self, _: &str) -> ParsedExternalId {
        (false, None, None, None)
    }

    async fn get_mappings(&self) -> Vec<LocalSongMapping> {
        self.entered.send_modify(|n| *n += 1);
        let mut through = self.through.subscribe();
        tokio::time::timeout(TEST_WAIT, through.wait_for(|through| *through))
            .await
            .expect("the library was let through in time")
            .expect("the library is alive");
        self.mappings.lock().clone()
    }

    fn kept_version(&self, _: Option<&str>, _: &str, _: &str, _: bool) -> Option<KeptFile> {
        None
    }

    async fn find_mapping_by_tags(
        &self,
        _: Option<&str>,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Option<LocalSongMapping> {
        None
    }

    async fn forget_mapping(&self, _: &str) -> anyhow::Result<Vec<LocalSongMapping>> {
        Ok(Vec::new())
    }

    async fn trigger_library_scan(&self, _: bool) -> bool {
        false
    }

    async fn get_scan_status(&self) -> Option<ScanStatus> {
        None
    }
}

/// slskd is not logged in until the test logs it in; each wait for the login is counted as it
/// starts.
struct GatedLink {
    back: watch::Sender<bool>,
    entered: watch::Sender<u64>,
}

impl GatedLink {
    fn new() -> Arc<Self> {
        Arc::new(GatedLink {
            back: watch::Sender::new(false),
            entered: watch::Sender::new(0),
        })
    }

    fn log_in(&self) {
        self.back.send_replace(true);
    }

    async fn wait_entered(&self, k: u64) {
        let mut entered = self.entered.subscribe();
        tokio::time::timeout(TEST_WAIT, entered.wait_for(|n| *n >= k))
            .await
            .expect("a chain waited for the login in time")
            .expect("the link is alive");
    }
}

#[async_trait]
impl ISoulseekLink for GatedLink {
    async fn read(&self, _fresh: bool) -> Option<SoulseekServerReading> {
        let link = if *self.back.borrow() {
            SoulseekLinkState::LoggedIn
        } else {
            SoulseekLinkState::NotLoggedIn
        };
        Some(SoulseekServerReading::new(link, None, None, None))
    }

    fn hold_limit(&self) -> TimeDelta {
        TimeDelta::hours(6)
    }

    fn utc_now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    async fn wait_for_login(&self, _deadline_utc: DateTime<Utc>) -> bool {
        self.entered.send_modify(|n| *n += 1);
        let mut back = self.back.subscribe();
        tokio::time::timeout(TEST_WAIT, back.wait_for(|back| *back))
            .await
            .expect("logged in in time")
            .expect("the link is alive");
        true
    }
}

/// `user`'s kept-as-heard copy of the song behind a [`GatedLibrary`], checked again against an
/// AcoustID that answers `answer`: the checks, the library, and the AcoustID stand-in (kept alive
/// by the test).
async fn kept_file(
    dir: &Path,
    user: &str,
    answer: &str,
) -> (Arc<KeptRechecks>, Arc<GatedLibrary>, MockServer) {
    let acoust_id = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(answer.to_string(), "application/json"))
        .mount(&acoust_id)
        .await;
    let file = dir.join("kept.m4a");
    std::fs::write(&file, b"the audio that played").expect("written");
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    let limiter = Arc::new(
        AcoustIdRateLimiter::with_gaps(Duration::from_millis(1), Duration::from_millis(1))
            .with_jitter(|| 1.0),
    );
    let client = Arc::new(AcoustIdClient::with_built_in_key(
        Arc::new(AcoustIdRateLimitHandler::with_base_url(
            limiter,
            Url::parse(&format!("{}/", acoust_id.uri())).expect("parses"),
        )),
        settings.clone(),
        Some("octo-key"),
    ));
    let library = Arc::new(GatedLibrary::new(vec![LocalSongMapping {
        external_provider: P.into(),
        external_id: SONG.into(),
        local_path: file.to_string_lossy().replace('\\', "/"),
        artist: "The Beatles".into(),
        title: "Help!".into(),
        heart: Some(KeptHeart {
            users: vec![user.into()],
            recording: Some(help_r()),
            as_heard: true,
            print: Some("AQADtEqk".into()),
            seconds: Some(140),
            ..Default::default()
        }),
        ..Default::default()
    }]));
    let kept = Arc::new(KeptRechecks::new(
        library.clone(),
        client,
        settings,
        Arc::new(ExternalIdRegistry::in_memory()),
    ));
    (kept, library, acoust_id)
}

// ---- The rig ------------------------------------------------------------------------------

/// The download service an album walk calls, made once the rig's tracker exists.
type AlbumAnswers = Box<dyn FnOnce(Arc<AcquisitionTracker>) -> FakeDownloads>;

/// What a take-back rig is built with. The default: YouTube alone, gates from a list, nothing
/// kept, no Soulseek link, holds in memory.
struct Parts {
    sources: Vec<HeartDownloadSource>,
    gated: bool,
    kept: Option<Arc<KeptRechecks>>,
    link: Option<Arc<GatedLink>>,
    albums: Option<AlbumAnswers>,
    holds: Option<Arc<SoulseekHoldStore>>,
}

impl Default for Parts {
    fn default() -> Self {
        Parts {
            sources: vec![HeartDownloadSource::YouTube],
            gated: true,
            kept: None,
            link: None,
            albums: None,
            holds: None,
        }
    }
}

/// The hold tests' rig with what a take-back needs besides: favorites, a queue the test drives by
/// hand, the gates it can hold, the album walk's downloads, and how often a kept recheck held a
/// heart again.
struct TakeBack {
    rig: Rig,
    stars: Arc<StarOnArrival>,
    gates: Arc<ListedGates>,
    downloads: Arc<FakeDownloads>,
    hooked: Arc<AtomicUsize>,
}

impl std::ops::Deref for TakeBack {
    type Target = Rig;

    fn deref(&self) -> &Rig {
        &self.rig
    }
}

impl TakeBack {
    fn book(&self) -> &Arc<HeartBook> {
        self.coordinator.heart_book()
    }

    fn cleaned(&self) -> u64 {
        *self.book().seams.cleaned.borrow()
    }

    fn stops_off(&self) {
        self.book().seams.stops.store(false, Ordering::SeqCst);
    }

    fn marked(&self, who: &str) -> Option<u64> {
        self.book().marked(P, SONG, who)
    }

    /// Whether `who`'s favorite of the song still waits for its download.
    fn favorite(&self, who: &str) -> bool {
        !self.stars.waiting_songs(who).is_empty()
    }

    /// Whether `who`'s downloads list shows the song's row.
    fn shows(&self, who: &str) -> bool {
        self.tracker
            .for_user(who)
            .iter()
            .any(|row| row.provider == P && row.external_id == SONG)
    }

    /// The song's row owners, read without a person.
    fn owners(&self) -> Option<Vec<String>> {
        self.tracker.detail(KEY, None).map(|row| row.requested_by)
    }

    fn owns(&self, who: &str) -> bool {
        self.owners()
            .is_some_and(|owners| owners.iter().any(|owner| eq_ignore_case(owner, who)))
    }

    /// Every hold of the song that lists `who`.
    fn named(&self, who: &str) -> Vec<HeldAcquisition> {
        self.holds
            .records_for(&track_base_key(P, SONG))
            .into_iter()
            .filter(|record| {
                record
                    .holders
                    .iter()
                    .any(|holder| eq_ignore_case(holder.user.trim(), who))
            })
            .collect()
    }

    /// A heart hold of the song waiting for AcoustID, listing `users`.
    fn hold_for(&self, users: &[&str]) {
        self.holds
            .hold(held(SONG, AcquisitionOrigin::Heart, WaitingFor::AcoustId, users));
    }
}

/// The default rig, with `user`'s star of the song: its favorite, its row and the run its chain
/// holds.
fn take_back_rig(user: &str) -> (TakeBack, HeartRun) {
    let t = take_back_rig_with(Parts::default());
    let run = star_run(&t, user);
    (t, run)
}

fn take_back_rig_with(parts: Parts) -> TakeBack {
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            heart_download_sources: parts
                .sources
                .iter()
                .map(|&source| HeartDownloadStep {
                    source,
                    song_enabled: Some(true),
                    album_enabled: Some(true),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
        ..Default::default()
    }));
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let tracker = Arc::new(AcquisitionTracker::new(None, clock()));
    let lidarr = Arc::new(FakeLidarr::default());
    let holds = parts.holds.unwrap_or_else(memory_holds);
    let stars = StarOnArrival::new(
        tracker.clone(),
        None,
        Arc::new(SettingsStore::for_tests(AppSettings {
            subsonic: SubsonicSettings {
                star_downloads_for_requester: true,
                ..Default::default()
            },
            ..Default::default()
        })),
        clock(),
    );
    stars.configure(|seams| {
        seams.visibility_poll = Duration::from_millis(10);
        seams.visibility_attempts = 1;
        seams.call = Some(Arc::new(
            |_endpoint: String, _parameters: IndexMap<String, String>| {
                async move { Ok(br#"{"subsonic-response":{"status":"ok"}}"#.to_vec()) }.boxed()
            },
        ));
    });
    let downloads = Arc::new(match parts.albums {
        Some(albums) => albums(tracker.clone()),
        None => FakeDownloads::default(),
    });
    let gates = Arc::new(ListedGates::default());
    let coordinator = HeartAcquisitionCoordinator::new(
        settings,
        queue.clone(),
        downloads.clone(),
        lidarr.clone(),
        HeartCoordinatorExtras {
            tracker: Some(tracker.clone()),
            holds: Some(holds.clone()),
            stars: Some(stars.clone()),
            soulseek: parts.link.map(|link| link as Arc<dyn ISoulseekLink>),
            gates: parts.gated.then(|| Arc::clone(&gates) as Arc<dyn HeartGates>),
            kept: parts.kept.clone(),
            ..Default::default()
        },
    );
    let hooked = Arc::new(AtomicUsize::new(0));
    if let Some(kept) = &parts.kept {
        let (count, coordinator) = (hooked.clone(), Arc::downgrade(&coordinator));
        kept.use_hold(Arc::new(
            move |provider: &str, id: &str, users: &[String], line: &str| {
                count.fetch_add(1, Ordering::SeqCst);
                if let Some(coordinator) = coordinator.upgrade() {
                    coordinator.hold_not_yet_proven(provider, id, users, line);
                }
            },
        ));
    }
    coordinator.set_landed_song_wait(LandedSongWait {
        poll: Duration::from_millis(10),
        max_wait: Duration::from_secs(1),
    });
    TakeBack {
        rig: Rig {
            coordinator,
            queue,
            holds,
            tracker,
            lidarr,
        },
        stars,
        gates,
        downloads,
        hooked,
    }
}

/// What a star's section adds for `user`: their waiting favorite of the song and their row.
fn adds(t: &TakeBack, user: &str) {
    t.stars
        .hold_starred_song(P, SONG, "star-help", &credential(user), Some(user));
    t.tracker.begin(P, SONG, None, Some(user), None, None, None);
}

/// `user`'s star of the song, numbered now, its section run: the run its chain holds.
fn star_run(t: &TakeBack, user: &str) -> HeartRun {
    let n = t.coordinator.arrive_star();
    t.coordinator
        .star_section(P, SONG, user, n, || adds(t, user))
        .expect("no newer unstar took it back")
        .expect("a person to name")
}

/// `user`'s fresh heart chain of the song, running.
fn heart_chain(t: &TakeBack, user: &str) -> tokio::task::JoinHandle<TrackOutcome> {
    let coordinator = t.coordinator.clone();
    let user = user.to_string();
    tokio::spawn(async move {
        coordinator
            .acquire_track_outcome(
                P,
                SONG,
                Some(user.as_str()),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
            )
            .await
            .expect("ran")
    })
}

async fn ended(chain: tokio::task::JoinHandle<TrackOutcome>) -> TrackOutcome {
    tokio::time::timeout(TEST_WAIT, chain)
        .await
        .expect("the chain ended in time")
        .expect("the chain ran to its end")
}

async fn next(t: &TakeBack) -> Arc<AcquisitionRequest> {
    tokio::time::timeout(TEST_WAIT, t.queue.dequeue(&CancellationToken::new()))
        .await
        .expect("a request in time")
        .expect("a request")
}

/// The next two requests, the song's first.
async fn next_two(t: &TakeBack) -> (Arc<AcquisitionRequest>, Arc<AcquisitionRequest>) {
    let first = next(t).await;
    let second = next(t).await;
    if first.external_id == SONG {
        (first, second)
    } else {
        (second, first)
    }
}

fn gate_users(request: &AcquisitionRequest) -> Vec<String> {
    request.gates().into_iter().map(|gate| gate.user).collect()
}

/// Lands `request` as the download does: each gate on it accepts the file and its row closes.
fn land(t: &TakeBack, request: &Arc<AcquisitionRequest>) {
    t.queue.release(request);
    for gate in request.gates() {
        request
            .completion
            .ledger()
            .record(&gate.user, gate.origin, GateOutcome::Accepted);
    }
    t.tracker.complete(&request.provider, &request.external_id, None);
    request
        .completion
        .try_set_result(format!("/music/{}.m4a", request.external_id));
}

/// [`land`], each gate accepting by AcoustID's clear reading of the file's sound.
fn land_by_sound(t: &TakeBack, request: &Arc<AcquisitionRequest>) {
    t.queue.release(request);
    for gate in request.gates() {
        request
            .completion
            .ledger()
            .record_accepted(&gate.user, gate.origin, Acceptance::Sound);
    }
    t.tracker.complete(&request.provider, &request.external_id, None);
    request
        .completion
        .try_set_result(format!("/music/{}.flac", request.external_id));
}

fn fail(t: &TakeBack, request: &Arc<AcquisitionRequest>) {
    t.queue.release(request);
    request
        .completion
        .try_set_error(anyhow::anyhow!("no copy it could prove"));
}

/// Fails `request` with a file it holds for AcoustID, for `users`.
fn hold_failed(t: &TakeBack, request: &Arc<AcquisitionRequest>, files: Vec<String>, users: &[&str]) {
    t.queue.release(request);
    request
        .completion
        .try_set_error(anyhow::Error::new(AcquisitionHeld {
            waiting_for: WaitingFor::AcoustId,
            line: "Waiting for AcoustID".into(),
            files,
            lidarr: Vec::new(),
            users: users.iter().map(|user| user.to_string()).collect(),
        }));
}

/// `who`'s unstar of the song as the handler runs it with the take-back: numbered as it
/// arrives, the take-back (told of the song's holds that name them), then today's release of
/// the waiting favorite, through `finish_reached` for a song the take-back reached.
fn unstar(t: &TakeBack, who: &str) -> (UnstarArrival, TakenBackSongs) {
    let arrival = t.coordinator.arrive_unstar(&songs());
    let in_holds = in_holds_today(t);
    let taken = t.coordinator.take_back_songs(&songs(), &in_holds, who, &arrival);
    if taken.reached.iter().any(|song| song == KEY) {
        t.coordinator.finish_reached(P, SONG, who, &arrival, || {
            t.stars.release_song(P, SONG, who);
        });
    } else {
        t.stars.release_song(P, SONG, who);
    }
    (arrival, taken)
}

/// `who`'s unstar of the song as today's handler runs it: their holds of it, then their waiting
/// favorite.
fn unstar_as_today(t: &TakeBack, who: &str) {
    if !in_holds_today(t).is_empty() {
        t.coordinator.leave_holds(P, SONG, who);
    }
    t.stars.release_song(P, SONG, who);
}

/// Today's `in_holds` list for the song: the song when any hold record of it exists.
fn in_holds_today(t: &TakeBack) -> Vec<(String, String)> {
    if t.holds.records_for(&track_base_key(P, SONG)).is_empty() {
        Vec::new()
    } else {
        songs()
    }
}

/// What a take-back may change, times and request ids left out: the song's holds, its row,
/// favorites, its requests, Lidarr's follows ended, and album listings.
fn projection(t: &TakeBack) -> String {
    let records: Vec<_> = t
        .holds
        .snapshot()
        .into_iter()
        .map(|record| {
            let holders: Vec<(String, Vec<HoldRoute>)> = record
                .holders
                .iter()
                .map(|holder| (holder.user.clone(), holder.routes_in(&record)))
                .collect();
            (
                record.key(),
                holders,
                record.held_files.clone(),
                record.requested_by.clone(),
                record.origin,
                record.keep_requested.clone(),
            )
        })
        .collect();
    let row = t
        .tracker
        .detail(KEY, None)
        .map(|row| (row.requested_by, row.state));
    let held = t.tracker.is_held(P, SONG);
    let favorites = (
        t.stars.waiting_songs("alice").len(),
        t.stars.waiting_songs("bob").len(),
    );
    let requests: Vec<_> = [false, true]
        .into_iter()
        .filter_map(|flac_only| t.queue.running(&acquisition_key(P, SONG, flac_only)))
        .map(|request| {
            let gates: Vec<(String, AcquisitionOrigin)> = request
                .gates()
                .into_iter()
                .map(|gate| (gate.user, gate.origin))
                .collect();
            (
                request.key(),
                request.origin,
                request.requested_by(),
                gates,
                request.upgrade_search(),
            )
        })
        .collect();
    let unhearted = t.lidarr.unhearted.lock().clone();
    let claims = (
        t.tracker.claims_list(P, SONG, "alice"),
        t.tracker.claims_list(P, SONG, "bob"),
    );
    format!("{records:?}\n{row:?}\n{held}\n{favorites:?}\n{requests:?}\n{unhearted:?}\n{claims:?}")
}

/// Bob's part of the song: his places in its holds and by which hearts, whether he owns its row
/// and its state, whether his list shows it, and how his chain ended.
fn bobs_part(t: &TakeBack, outcome: &TrackOutcome) -> String {
    let places: Vec<(String, Vec<HoldRoute>)> = t
        .holds
        .snapshot()
        .into_iter()
        .filter_map(|record| {
            record
                .holders
                .iter()
                .find(|holder| holder.user == "bob")
                .map(|holder| (record.key(), holder.routes_in(&record)))
        })
        .collect();
    let row = t
        .tracker
        .detail(KEY, None)
        .map(|row| (row.requested_by.iter().any(|owner| owner == "bob"), row.state));
    format!("{places:?} {row:?} {} {outcome:?}", t.shows("bob"))
}

/// Queues `user`'s heart request of the song, gated by their own heart.
fn heart_request(queue: &TrackAcquisitionQueue, user: &str) {
    let _ = queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        vec![gate(&holder(user), AcquisitionOrigin::Heart)],
        &AcquisitionTarget::Shared,
        false,
        P,
        SONG,
        true,
        false,
        true,
        None,
        true,
        Some(user),
        false,
        None,
    );
}

/// Queues `user`'s heart request of the song with no gate, as a chain with no gate builder does.
fn ungated_request(queue: &TrackAcquisitionQueue, user: &str) {
    let _ = queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        Vec::new(),
        &AcquisitionTarget::Shared,
        false,
        P,
        SONG,
        true,
        false,
        true,
        None,
        true,
        Some(user),
        false,
        None,
    );
}

fn running(queue: &TrackAcquisitionQueue) -> Arc<AcquisitionRequest> {
    queue
        .running(&acquisition_key(P, SONG, false))
        .expect("a request of the song")
}

// ---- The book's cleaner ---------------------------------------------------------------------

#[tokio::test]
async fn dropping_the_coordinator_ends_the_cleaner() {
    let t = take_back_rig_with(Parts::default());
    let book = Arc::clone(t.book());
    let run = book.register_run(P, SONG, &["alice"]);
    let (arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    drop(arrival);

    drop(t);
    drop(run);
    book.wait_ended().await;
}

// ---- Rows ---------------------------------------------------------------------------------

fn fresh_tracker() -> AcquisitionTracker {
    AcquisitionTracker::new(None, clock())
}

fn ask(tracker: &AcquisitionTracker, user: &str) {
    tracker.begin(P, SONG, None, Some(user), None, None, None);
}

fn lists(tracker: &AcquisitionTracker, user: &str) -> bool {
    tracker
        .for_user(user)
        .iter()
        .any(|row| row.provider == P && row.external_id == SONG)
}

#[test]
fn a_taken_back_heart_hides_its_row_from_its_person_alone_until_a_fresh_ask() {
    let both = vec!["alice".to_string(), "bob".to_string()];
    for state in ["running", "held", "searching"] {
        let tracker = fresh_tracker();
        ask(&tracker, "alice");
        ask(&tracker, "bob");
        match state {
            "held" => tracker.hold_row(P, SONG, &both, "Waiting for AcoustID", false),
            "searching" => tracker.stage(P, SONG, AcquisitionState::Searching, Some("YouTube"), None),
            _ => {}
        }

        tracker.take_back_row(P, SONG, "Alice");
        assert!(!lists(&tracker, "alice"), "{state}");
        assert!(lists(&tracker, "bob"), "{state}");
        assert!(tracker.hidden(P, SONG, "alice"), "{state}");
        assert!(!tracker.hidden(P, SONG, "bob"), "{state}");
        assert!(
            tracker
                .detail(KEY, None)
                .is_some_and(|row| row.requested_by == ["bob"]),
            "{state}"
        );

        // A hold's own adds leave her off it.
        tracker.hold_row(P, SONG, &both, "Waiting for AcoustID", false);
        tracker.begin_for_hold(P, SONG, None, Some("alice"), None, None, None);
        tracker.wait_aside(P, SONG, &both, "Waiting for Lidarr");
        assert!(!lists(&tracker, "alice"), "{state}");
        assert!(tracker.hidden(P, SONG, "alice"), "{state}");
        assert!(lists(&tracker, "bob"), "{state}");

        // Her own fresh ask shows it again.
        ask(&tracker, "alice");
        assert!(!tracker.hidden(P, SONG, "alice"), "{state}");
        assert!(lists(&tracker, "alice"), "{state}");
    }
}

#[test]
fn a_hide_outlives_a_restart_and_anothers_ask_and_ends_on_unhide() {
    let her = vec!["alice".to_string()];

    // Taken back, finished, held again: she stays off it.
    let tracker = fresh_tracker();
    ask(&tracker, "alice");
    tracker.take_back_row(P, SONG, "alice");
    tracker.complete(P, SONG, None);
    tracker.hold_row(P, SONG, &her, "Waiting for AcoustID", false);
    assert!(!lists(&tracker, "alice"));
    assert!(tracker.hidden(P, SONG, "alice"));

    // Her fresh ask between them: she is on it.
    let tracker = fresh_tracker();
    ask(&tracker, "alice");
    tracker.take_back_row(P, SONG, "alice");
    tracker.complete(P, SONG, None);
    ask(&tracker, "alice");
    tracker.hold_row(P, SONG, &her, "Waiting for AcoustID", false);
    assert!(lists(&tracker, "alice"));

    // Bob's ask leaves her hide in place.
    let tracker = fresh_tracker();
    ask(&tracker, "alice");
    tracker.take_back_row(P, SONG, "alice");
    ask(&tracker, "bob");
    assert!(tracker.hidden(P, SONG, "alice"));
    tracker.hold_row(P, SONG, &her, "Waiting for AcoustID", false);
    assert!(!lists(&tracker, "alice"));
    assert!(lists(&tracker, "bob"));

    // An album listing of the song adds her.
    let tracker = fresh_tracker();
    ask(&tracker, "alice");
    tracker.take_back_row(P, SONG, "alice");
    tracker.begin_album(P, "album", Some("alice"));
    tracker.announce(P, Some("album"), None, &[(SONG.to_string(), None, None, None)]);
    assert!(lists(&tracker, "alice"));

    // Unhidden with add_back, she owns the unfinished row again.
    let tracker = fresh_tracker();
    ask(&tracker, "alice");
    tracker.take_back_row(P, SONG, "alice");
    tracker.unhide(P, SONG, "ALICE", true);
    assert!(!tracker.hidden(P, SONG, "alice"));
    assert!(lists(&tracker, "alice"));

    // Album claims, by owner and song.
    let tracker = fresh_tracker();
    tracker.begin_album(P, "album", Some("alice"));
    tracker.announce(P, Some("album"), None, &[(SONG.to_string(), None, None, None)]);
    assert!(tracker.claims_list(P, SONG, "Alice"));
    assert!(!tracker.claims_list(P, SONG, "bob"));
    assert!(!tracker.claims_list(P, OTHER, "alice"));

    // A finished row is left as it is.
    let tracker = fresh_tracker();
    ask(&tracker, "alice");
    tracker.complete(P, SONG, None);
    tracker.take_back_row(P, SONG, "alice");
    assert_eq!(
        tracker.detail(KEY, None).map(|row| row.requested_by),
        Some(vec!["alice".to_string()])
    );
}

// ---- The queue ----------------------------------------------------------------------------

#[test]
fn only_hearts_of_is_true_only_for_requests_that_are_her_hearts_alone() {
    let alone = |queue: &TrackAcquisitionQueue| queue.only_hearts_of(P, SONG, " Alice ");

    let queue = TrackAcquisitionQueue::new();
    assert!(alone(&queue), "nothing names her");
    heart_request(&queue, "alice");
    assert!(alone(&queue), "her heart alone");
    assert!(queue.lists_person(P, SONG, "ALICE"));
    assert!(!queue.lists_person(P, SONG, "bob"));

    let queue = TrackAcquisitionQueue::new();
    heart_request(&queue, "bob");
    assert!(alone(&queue), "a request that does not name her");
    assert!(!queue.lists_person(P, SONG, "alice"));

    // Each list of a request that names bob as well as her.
    let queue = TrackAcquisitionQueue::new();
    heart_request(&queue, "alice");
    running(&queue).add_requester(Some("bob"));
    assert!(!alone(&queue), "an asker");
    assert!(queue.lists_person(P, SONG, "bob"));

    let queue = TrackAcquisitionQueue::new();
    heart_request(&queue, "alice");
    running(&queue).add_gate(gate(&holder("bob"), AcquisitionOrigin::Heart));
    assert!(!alone(&queue), "a gate");

    let queue = TrackAcquisitionQueue::new();
    heart_request(&queue, "alice");
    let _ = queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        vec![gate(&holder("alice"), AcquisitionOrigin::Heart)],
        &AcquisitionTarget::Shared,
        false,
        P,
        SONG,
        true,
        false,
        true,
        None,
        true,
        Some("bob"),
        false,
        None,
    );
    assert!(!alone(&queue), "a joiner asked for by bob");

    // The FLAC-only key is read too.
    let queue = TrackAcquisitionQueue::new();
    let _ = queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        vec![gate(&holder("alice"), AcquisitionOrigin::Heart)],
        &AcquisitionTarget::Shared,
        true,
        P,
        SONG,
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        None,
    );
    assert!(alone(&queue));
    queue
        .running(&acquisition_key(P, SONG, true))
        .expect("the FLAC-only request")
        .add_requester(Some("bob"));
    assert!(!alone(&queue), "the FLAC-only key");

    // A play's gate, another origin, or none.
    for (origin, gated_by) in [
        (Some(AcquisitionOrigin::Heart), AcquisitionOrigin::Play),
        (Some(AcquisitionOrigin::Import), AcquisitionOrigin::Heart),
        (None, AcquisitionOrigin::Heart),
    ] {
        let queue = TrackAcquisitionQueue::new();
        let _ = queue.enqueue_as(
            origin,
            vec![gate(&holder("alice"), gated_by)],
            &AcquisitionTarget::Shared,
            false,
            P,
            SONG,
            true,
            false,
            true,
            None,
            true,
            Some("alice"),
            false,
            None,
        );
        assert!(!alone(&queue), "{origin:?} gated by {gated_by:?}");
    }

    // A replacement, a deny, an upgrade search and a keep.
    let queue = TrackAcquisitionQueue::new();
    let _ = queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        vec![gate(&holder("alice"), AcquisitionOrigin::Heart)],
        &AcquisitionTarget::Shared,
        false,
        P,
        SONG,
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        Some(Arc::new(ReplacementHandoff::new(
            "/music/help.flac",
            KeptIdentity::default(),
            Arc::new(|_: String| async { None::<String> }.boxed()),
            None,
        ))),
    );
    assert!(!alone(&queue), "a replacement");

    let queue = TrackAcquisitionQueue::new();
    let _ = queue.enqueue_denying(
        Some(SoundDeny::Recordings(HeardRecording::default())),
        false,
        Some(AcquisitionOrigin::Heart),
        vec![gate(&holder("alice"), AcquisitionOrigin::Heart)],
        HeldFiles::default(),
        &AcquisitionTarget::Shared,
        false,
        P,
        SONG,
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        None,
        None,
    );
    assert!(!alone(&queue), "a deny");

    let queue = TrackAcquisitionQueue::new();
    let _ = queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        vec![gate(&holder("alice"), AcquisitionOrigin::Heart)],
        &AcquisitionTarget::Shared,
        false,
        P,
        SONG,
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        true,
        None,
    );
    assert!(!alone(&queue), "an upgrade search");

    let queue = TrackAcquisitionQueue::new();
    let _ = queue.enqueue_keeping(
        AcquisitionOrigin::Heart,
        vec![gate(&holder("alice"), AcquisitionOrigin::Heart)],
        Vec::new(),
        &AcquisitionTarget::Shared,
        P,
        SONG,
        None,
        Some("alice"),
    );
    assert!(!alone(&queue), "a keep");
}

// ---- The plain case -----------------------------------------------------------------------

/// What one predicate case files before the take-back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    HerHeartAlone,
    ImportChain,
    SharedChain,
    AlbumTrack,
    ImportRecord,
    NoOriginRecord,
    AskedFirstByBob,
    SharedRecord,
    BobsRecordSheAsked,
    AlbumRoute,
    BothRoutes,
    KeepAsked,
    NameInOtherLetters,
    OlderBuild,
    BobOnRequest,
    AlbumClaim,
}

/// A hold store loaded from what an older build wrote: her record, its holders listed, no
/// requester.
fn older_build_holds(dir: &Path) -> Arc<SoulseekHoldStore> {
    let path = dir.join("held.json");
    let mut record = held(SONG, AcquisitionOrigin::Heart, WaitingFor::AcoustId, &["alice"]);
    record.requested_by = None;
    SoulseekHoldStore::new(Some(&path)).hold(record);
    let loaded = SoulseekHoldStore::new(Some(&path));
    let read = loaded.get(HELD).expect("loaded from its file");
    assert_eq!(read.requested_by, None);
    assert_eq!(users(&read), ["alice"]);
    Arc::new(loaded)
}

#[tokio::test]
async fn the_take_back_acts_only_when_all_that_names_her_is_her_hearts_alone() {
    for case in [
        Case::HerHeartAlone,
        Case::ImportChain,
        Case::SharedChain,
        Case::AlbumTrack,
        Case::ImportRecord,
        Case::NoOriginRecord,
        Case::AskedFirstByBob,
        Case::SharedRecord,
        Case::BobsRecordSheAsked,
        Case::AlbumRoute,
        Case::BothRoutes,
        Case::KeepAsked,
        Case::NameInOtherLetters,
        Case::OlderBuild,
        Case::BobOnRequest,
        Case::AlbumClaim,
    ] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let holds = if case == Case::OlderBuild {
            older_build_holds(dir.path())
        } else {
            memory_holds()
        };
        let t = take_back_rig_with(Parts {
            holds: Some(holds),
            ..Parts::default()
        });
        let run = t.book().register_run(P, SONG, &["alice"]);
        t.tracker.begin(P, SONG, None, Some("alice"), None, None, None);
        let record = |users: &[&str]| held(SONG, AcquisitionOrigin::Heart, WaitingFor::AcoustId, users);
        let chain = match case {
            Case::ImportChain => {
                Some(
                    t.coordinator
                        .note_chain(SONG, Some("alice"), &[], AcquisitionOrigin::Import),
                )
            }
            Case::SharedChain => Some(t.coordinator.note_chain(
                SONG,
                Some("alice"),
                &[holder("bob")],
                AcquisitionOrigin::Heart,
            )),
            _ => None,
        };
        match case {
            Case::HerHeartAlone | Case::ImportChain | Case::SharedChain | Case::OlderBuild => {}
            Case::AlbumTrack => {
                let mut track = record(&["alice"]);
                track.album_track = Some(HeldAlbumTrack::default());
                track.holders[0].routes = vec![HoldRoute::Song];
                t.holds.hold(track);
            }
            Case::ImportRecord => {
                let mut import = record(&["alice"]);
                import.origin = Some(AcquisitionOrigin::Import);
                t.holds.hold(import);
            }
            Case::NoOriginRecord => {
                let mut plain = record(&["alice"]);
                plain.origin = None;
                t.holds.hold(plain);
            }
            Case::AskedFirstByBob => {
                let mut asked = record(&["alice"]);
                asked.requested_by = Some("bob".into());
                t.holds.hold(asked);
            }
            Case::SharedRecord => {
                t.holds.hold(record(&["alice", "bob"]));
            }
            Case::BobsRecordSheAsked => {
                let mut bobs = record(&["bob"]);
                bobs.requested_by = Some("alice".into());
                t.holds.hold(bobs);
            }
            Case::AlbumRoute | Case::BothRoutes => {
                let mut routed = record(&["alice"]);
                routed.holders[0].routes = if case == Case::AlbumRoute {
                    vec![HoldRoute::Album]
                } else {
                    vec![HoldRoute::Song, HoldRoute::Album]
                };
                t.holds.hold(routed);
            }
            Case::KeepAsked => {
                let mut keep = record(&["alice"]);
                keep.keep_requested = vec!["alice".into()];
                t.holds.hold(keep);
            }
            Case::NameInOtherLetters => {
                let mut spelled = record(&["ALICE"]);
                spelled.requested_by = Some("Alice".into());
                t.holds.hold(spelled);
            }
            Case::BobOnRequest => {
                heart_request(&t.queue, "alice");
                running(&t.queue).add_requester(Some("bob"));
            }
            Case::AlbumClaim => {
                t.tracker.begin_album(P, "album", Some("alice"));
                t.tracker
                    .announce(P, Some("album"), None, &[(SONG.to_string(), None, None, None)]);
            }
        }

        let arrival = t.coordinator.arrive_unstar(&songs());
        let taken = t.coordinator.take_back_songs(&songs(), &[], "alice", &arrival);

        let acts = matches!(
            case,
            Case::HerHeartAlone | Case::NoOriginRecord | Case::NameInOtherLetters
        );
        assert_eq!(taken.acted.len(), usize::from(acts), "{case:?}");
        assert_eq!(t.tracker.hidden(P, SONG, "alice"), acts, "{case:?}");
        assert_eq!(t.marked("alice").is_some(), acts, "{case:?}");
        drop(chain);
        drop(run);
    }
}

// ---- The guarantee: what a chain files after the take-back goes ---------------------------

#[tokio::test]
async fn a_held_file_filed_after_the_take_back_goes_with_the_cleanup() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let file = dir.path().join("held.flac");
    std::fs::write(&file, b"held audio").expect("written");
    let file = file.to_string_lossy().into_owned();
    let (t, run) = take_back_rig("alice");
    t.stops_off();
    t.lidarr.follows.lock().insert(KEY.to_string());
    let chain = heart_chain(&t, "alice");
    let request = next(&t).await;

    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    assert!(!t.favorite("alice"));
    hold_failed(&t, &request, vec![file.clone()], &["alice"]);
    assert_eq!(ended(chain).await, TrackOutcome::Held(WaitingFor::AcoustId));
    assert_eq!(
        t.named("alice").len(),
        1,
        "her chain filed a hold after the take-back"
    );
    assert!(!t.shows("alice"), "filed while hidden");

    drop(run);
    t.book().wait_cleaned(1).await;
    assert!(t.named("alice").is_empty());
    assert!(!Path::new(&file).exists(), "the held file went with its hold");
    assert_eq!(
        *t.lidarr.unhearted.lock(),
        [
            (P.to_string(), SONG.to_string(), "alice".to_string()),
            (P.to_string(), SONG.to_string(), "alice".to_string()),
        ],
        "at the take-back and again at the cleanup"
    );
    assert!(t.tracker.detail(KEY, None).is_none());
    assert!(!t.shows("alice"));
}

#[tokio::test]
async fn a_not_yet_proven_hold_filed_after_the_take_back_goes_with_the_cleanup() {
    let (t, run) = take_back_rig("alice");
    t.stops_off();
    let chain = heart_chain(&t, "alice");
    let request = next(&t).await;

    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    fail(&t, &request);
    let _outcome = ended(chain).await;
    let record = t.holds.get(NOT_YET).expect("nothing proven holds her heart");
    assert_eq!(users(&record), ["alice"]);

    drop(run);
    t.book().wait_cleaned(1).await;
    assert!(t.named("alice").is_empty());
    assert!(t.tracker.detail(KEY, None).is_none());
}

#[tokio::test]
async fn a_kept_recheck_the_heart_started_keeps_its_cleanup_waiting_and_its_hold_hidden() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (kept, library, _acoust_id) = kept_file(dir.path(), "alice", ANOTHER_SONG).await;
    let t = take_back_rig_with(Parts {
        kept: Some(kept),
        ..Parts::default()
    });
    t.stops_off();
    let run = star_run(&t, "alice");
    let chain = heart_chain(&t, "alice");
    library.wait_entered(1).await;
    let request = next(&t).await;
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    // The chain lands with no proof by sound, so only the heart's own recheck reads the file.
    let live = *t.book().seams.live.borrow();
    land(&t, &request);
    assert_eq!(ended(chain).await, TrackOutcome::Landed("/music/help.m4a".into()));
    drop(run);
    t.book().wait_live(live + 1).await;
    t.book().settle().await;
    assert_eq!(t.cleaned(), 0, "the recheck's run still lists her");
    assert!(t.marked("alice").is_some());

    let extra = t.book().register_run(P, SONG, &["alice"]);
    library.let_through();
    until(|| t.hooked.load(Ordering::SeqCst) == 1 && t.holds.get(NOT_YET).is_some()).await;
    assert_eq!(users(&t.holds.get(NOT_YET).expect("held again")), ["alice"]);
    assert!(!t.shows("alice"), "the hold's row leaves her out");
    assert!(!t.owns("alice"));

    drop(extra);
    t.book().quiet(P, SONG, "alice").await;
    t.book().wait_cleaned(1).await;
    assert!(t.named("alice").is_empty());
    assert!(!t.owns("alice"));
    assert_eq!(t.hooked.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_proof_recheck_of_a_taken_back_heart_holds_a_run_and_is_cleaned_up_after() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (kept, library, _acoust_id) = kept_file(dir.path(), "alice", ANOTHER_SONG).await;
    let t = take_back_rig_with(Parts {
        kept: Some(kept),
        ..Parts::default()
    });
    t.hold_for(&["alice"]);
    t.coordinator.resume_held(HELD);
    let request = next(&t).await;
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    land_by_sound(&t, &request);
    library.wait_entered(1).await;
    until(|| t.coordinator.resuming.lock().is_empty()).await;
    t.book().settle().await;
    assert_eq!(t.cleaned(), 0, "the proof recheck's run still lists her");

    library.let_through();
    t.book().quiet(P, SONG, "alice").await;
    t.book().wait_cleaned(1).await;
    assert_eq!(
        t.hooked.load(Ordering::SeqCst),
        1,
        "the recheck held her heart again"
    );
    assert!(t.named("alice").is_empty());
}

#[tokio::test]
async fn a_held_pass_runs_on_and_what_it_files_again_stays_hidden_until_the_cleanup() {
    let t = take_back_rig_with(Parts::default());
    t.hold_for(&["alice"]);
    t.tracker
        .hold_row(P, SONG, &["alice".to_string()], "Waiting for AcoustID", false);
    t.coordinator.resume_held(HELD);
    let request = next(&t).await;

    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    assert!(t.holds.get(HELD).is_none(), "the take-back removed it");
    let extra = t.book().register_run(P, SONG, &["alice"]);
    hold_failed(&t, &request, Vec::new(), &["alice"]);
    until(|| t.coordinator.resuming.lock().is_empty()).await;
    assert_eq!(
        users(&t.holds.get(HELD).expect("the pass filed it again")),
        ["alice"]
    );
    assert!(!t.shows("alice"), "its row leaves her out");
    assert!(!t.owns("alice"));

    drop(extra);
    t.book().wait_cleaned(1).await;
    assert!(t.holds.get(HELD).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_pass_reads_its_record_under_the_book_lock() {
    let t = take_back_rig_with(Parts::default());
    t.hold_for(&["alice"]);
    let (reached, arrived) = std::sync::mpsc::sync_channel(1);
    let (go, waiting) = std::sync::mpsc::sync_channel(1);
    *t.book().seams.in_take_back.lock() = Some(StdPause { reached, go: waiting });
    let taking = {
        let coordinator = t.coordinator.clone();
        std::thread::spawn(move || {
            let arrival = coordinator.arrive_unstar(&songs());
            coordinator.take_back_songs(&songs(), &songs(), "alice", &arrival)
        })
    };
    tokio::task::spawn_blocking(move || arrived.recv_timeout(TEST_WAIT))
        .await
        .expect("joined")
        .expect("the take-back paused inside the lock");

    let contended = *t.book().seams.contended.borrow();
    t.coordinator.resume_held(HELD);
    t.book().wait_contended(contended + 1).await;
    go.send(()).expect("the take-back waits");
    let taken = tokio::task::spawn_blocking(move || taking.join().expect("the take-back ended"))
        .await
        .expect("joined");
    assert_eq!(taken.reached, [KEY]);
    assert!(taken.acted.is_empty(), "no run of hers was live");

    until(|| t.coordinator.resuming.lock().is_empty()).await;
    assert!(t.holds.get(HELD).is_none());
    assert!(
        t.gates.built.lock().is_empty(),
        "the pass read no record, so built no gate"
    );
    assert!(t.queue.is_idle());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_resumer_takes_its_snapshot_under_the_book_lock() {
    let t = take_back_rig_with(Parts::default());
    t.holds.hold(HeldAcquisition {
        provider: P.into(),
        external_id: SONG.into(),
        requested_by: Some("alice".into()),
        held_since_utc: Utc::now(),
        ..Default::default()
    });
    let (reached, arrived) = std::sync::mpsc::sync_channel(1);
    let (go, waiting) = std::sync::mpsc::sync_channel(1);
    *t.book().seams.in_take_back.lock() = Some(StdPause { reached, go: waiting });
    let taking = {
        let coordinator = t.coordinator.clone();
        std::thread::spawn(move || {
            let arrival = coordinator.arrive_unstar(&songs());
            coordinator.take_back_songs(&songs(), &songs(), "alice", &arrival)
        })
    };
    tokio::task::spawn_blocking(move || arrived.recv_timeout(TEST_WAIT))
        .await
        .expect("joined")
        .expect("the take-back paused inside the lock");

    let contended = *t.book().seams.contended.borrow();
    let resumer = Arc::new(SoulseekHoldResumer::new(t.holds.clone(), t.coordinator.clone()));
    let resuming = tokio::spawn(resumer.run(CancellationToken::new()));
    t.book().wait_contended(contended + 1).await;
    go.send(()).expect("the take-back waits");
    let taken = tokio::task::spawn_blocking(move || taking.join().expect("the take-back ended"))
        .await
        .expect("joined");
    assert_eq!(taken.reached, [KEY]);
    tokio::time::timeout(TEST_WAIT, resuming)
        .await
        .expect("the resumer ran in time")
        .expect("joined")
        .expect("resumed");
    let alice = pair_of(P, SONG, "alice").expect("a pair");
    assert!(
        !t.book().lock().lists(&alice),
        "no resumed run of hers was registered"
    );

    assert!(t.holds.get(OUTAGE).is_none());
    assert!(t.gates.built.lock().is_empty(), "no chain ran for her");
    assert!(t.coordinator.chains.lock().is_empty());
    assert!(t.queue.is_idle());
}

#[tokio::test]
async fn a_resumed_outage_heart_holds_a_run_so_what_it_files_goes_with_the_cleanup() {
    let link = GatedLink::new();
    let t = take_back_rig_with(Parts {
        sources: vec![HeartDownloadSource::Soulseek],
        link: Some(link.clone()),
        ..Parts::default()
    });
    t.stops_off();
    t.holds.hold(HeldAcquisition {
        provider: P.into(),
        external_id: SONG.into(),
        requested_by: Some("alice".into()),
        held_since_utc: Utc::now(),
        ..Default::default()
    });
    let resumer = Arc::new(SoulseekHoldResumer::new(t.holds.clone(), t.coordinator.clone()));
    resumer.run(CancellationToken::new()).await.expect("resumed");
    link.wait_entered(1).await;

    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    assert!(
        t.holds.get(OUTAGE).is_none(),
        "the take-back removed the outage hold"
    );
    link.log_in();
    let request = next(&t).await;
    hold_failed(&t, &request, Vec::new(), &["alice"]);

    t.book().wait_cleaned(1).await;
    assert!(
        t.named("alice").is_empty(),
        "the hold her chain filed went with the cleanup"
    );
    assert!(t.holds.get(OUTAGE).is_none());
}

#[tokio::test]
async fn a_cleanup_waits_for_a_run_that_started_before_it_ran() {
    let t = take_back_rig_with(Parts::default());
    let first = t.book().register_run(P, SONG, &["alice"]);
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    t.hold_for(&["alice"]);

    // The pair is sent, and the cleaner has not run before the next await.
    drop(first);
    let second = t.book().register_run(P, SONG, &["alice"]);
    t.book().settle().await;
    assert_eq!(t.cleaned(), 0);
    assert_eq!(t.named("alice").len(), 1);
    assert!(t.marked("alice").is_some());

    drop(second);
    t.book().wait_cleaned(1).await;
    assert!(t.named("alice").is_empty());
}

#[tokio::test]
async fn the_cleaner_survives_a_cleanup_that_panics_and_its_row_shows_again() {
    let t = take_back_rig_with(Parts::default());
    let both = vec![
        (P.to_string(), SONG.to_string()),
        (P.to_string(), OTHER.to_string()),
    ];
    let first = t.book().register_run(P, SONG, &["alice"]);
    let second = t.book().register_run(P, OTHER, &["alice"]);
    t.tracker.begin(P, SONG, None, Some("alice"), None, None, None);
    t.tracker.begin(P, OTHER, None, Some("alice"), None, None, None);
    let arrival = t.coordinator.arrive_unstar(&both);
    let taken = t.coordinator.take_back_songs(&both, &[], "alice", &arrival);
    assert_eq!(taken.acted.len(), 2);
    t.hold_for(&["alice"]);
    t.holds.hold(held(
        OTHER,
        AcquisitionOrigin::Heart,
        WaitingFor::AcoustId,
        &["alice"],
    ));
    t.book().seams.panic_next_clean_up.store(true, Ordering::SeqCst);

    drop(first);
    drop(second);
    t.book().wait_cleaned(1).await;
    assert!(
        !t.tracker.hidden(P, SONG, "alice"),
        "the guard showed the panicked pair's row again"
    );
    assert_eq!(t.book().marked(P, SONG, "alice"), None);
    assert!(
        t.holds.records_for(&track_base_key(P, OTHER)).is_empty(),
        "the next pair was cleaned"
    );
    assert!(!t.tracker.hidden(P, OTHER, "alice"));
    assert_eq!(
        t.book().seams.unwind_unhides.load(Ordering::SeqCst),
        1,
        "only the panicked cleanup's guard showed a row; the normal one was disarmed"
    );
}

#[tokio::test]
async fn a_heart_chain_that_panics_still_ends_its_run() {
    let gate = Arc::new(Notify::new());
    let t = take_back_rig_with(Parts {
        sources: vec![HeartDownloadSource::Lidarr],
        ..Parts::default()
    });
    *t.lidarr.track_gate.lock() = Some(gate.clone());
    t.stops_off();
    let run = star_run(&t, "alice");
    t.coordinator
        .queue_heart(P, SONG, Some("alice"), AcquisitionTarget::Shared, Some(run));
    until(|| t.lidarr.track_calls.lock().len() == 1).await;

    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    t.lidarr.panic_next_track.store(true, Ordering::SeqCst);
    gate.notify_one();
    until(|| t.lidarr.panics.load(Ordering::SeqCst) == 1).await;
    t.book().wait_cleaned(1).await;
    assert_eq!(t.marked("alice"), None);
}

// ---- Stops ----------------------------------------------------------------------------------

#[tokio::test]
async fn a_taken_back_heart_stops_before_joining_anothers_hold() {
    let t = take_back_rig_with(Parts::default());
    t.holds.hold(held(
        SONG,
        AcquisitionOrigin::Heart,
        WaitingFor::NotYetProven,
        &["bob"],
    ));
    let run = t.book().register_run(P, SONG, &["alice"]);
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    assert_eq!(ended(heart_chain(&t, "alice")).await, TrackOutcome::TakenBack);
    assert_eq!(users(&t.holds.get(NOT_YET).expect("bob's hold")), ["bob"]);
    assert!(
        t.coordinator.resuming.lock().is_empty(),
        "no pass was claimed for it"
    );
    assert!(t.gates.built.lock().is_empty());

    drop(run);
    t.book().wait_cleaned(1).await;
    assert_eq!(users(&t.holds.get(NOT_YET).expect("bob's hold stays")), ["bob"]);
}

#[tokio::test]
async fn a_taken_back_heart_stops_at_the_top_of_its_next_step() {
    let t = take_back_rig_with(Parts {
        sources: vec![HeartDownloadSource::YouTube, HeartDownloadSource::Lidarr],
        ..Parts::default()
    });
    let run = star_run(&t, "alice");
    let chain = heart_chain(&t, "alice");
    // Its first step's request: the chain is past its first stop.
    let request = next(&t).await;
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    fail(&t, &request);
    assert_eq!(ended(chain).await, TrackOutcome::TakenBack);
    assert!(t.lidarr.track_calls.lock().is_empty(), "Lidarr is never asked");
    drop(run);
    t.book().wait_cleaned(1).await;
}

#[tokio::test]
async fn a_taken_back_heart_stops_after_waiting_out_a_soulseek_outage() {
    let link = GatedLink::new();
    let t = take_back_rig_with(Parts {
        sources: vec![HeartDownloadSource::Soulseek],
        link: Some(link.clone()),
        ..Parts::default()
    });
    let run = star_run(&t, "alice");
    let chain = heart_chain(&t, "alice");
    link.wait_entered(1).await;
    assert!(
        t.holds.get(OUTAGE).is_some(),
        "the outage hold is filed before the wait"
    );

    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    assert!(t.holds.get(OUTAGE).is_none());
    link.log_in();
    assert_eq!(ended(chain).await, TrackOutcome::TakenBack);
    assert!(t.queue.is_idle(), "nothing was queued");
    assert!(!t.queue.is_in_flight(P, SONG));
    drop(run);
    t.book().wait_cleaned(1).await;
}

#[tokio::test]
async fn a_taken_back_heart_stops_before_holding_not_yet_proven() {
    let (t, run) = take_back_rig("alice");
    let chain = heart_chain(&t, "alice");
    let request = next(&t).await;
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    fail(&t, &request);
    assert_eq!(ended(chain).await, TrackOutcome::TakenBack);
    assert!(t.holds.get(NOT_YET).is_none());
    assert!(
        t.tracker
            .detail(KEY, None)
            .is_some_and(|row| row.state != AcquisitionState::Failed),
        "no failure is reported"
    );
    drop(run);
    t.book().wait_cleaned(1).await;
    assert!(
        t.tracker.detail(KEY, None).is_none(),
        "the row goes with its person"
    );
}

#[tokio::test]
async fn a_held_pass_is_never_stopped_and_one_cleanup_follows_the_last_pass() {
    let t = take_back_rig_with(Parts::default());
    let run = t.book().register_run(P, SONG, &["alice"]);
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    t.hold_for(&["alice"]);
    assert!(
        t.coordinator.taken_back(P, SONG, Some("alice")),
        "a fresh chain of hers would stop now"
    );

    t.coordinator.resume_held(HELD);
    let first = next(&t).await;
    assert_eq!(gate_users(&first), ["alice"], "the pass asked for her");
    // A wake while the pass runs runs it once more when it ends.
    t.coordinator.resume_held(HELD);
    hold_failed(&t, &first, Vec::new(), &["alice"]);
    let second = next(&t).await;
    assert_eq!(gate_users(&second), ["alice"], "the second pass ran on too");
    land(&t, &second);
    until(|| t.coordinator.resuming.lock().is_empty()).await;
    t.book().settle().await;
    assert_eq!(t.cleaned(), 0, "her run still lists her");

    drop(run);
    t.book().wait_cleaned(1).await;
    t.book().settle().await;
    assert_eq!(t.cleaned(), 1);
}

// ---- Re-hearts --------------------------------------------------------------------------------

#[tokio::test]
async fn a_re_heart_after_the_take_back_keeps_what_its_chains_file_and_its_queue_place() {
    let t = take_back_rig_with(Parts::default());
    let old = star_run(&t, "alice");
    t.hold_for(&["alice"]);
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    assert!(t.named("alice").is_empty());

    let again = star_run(&t, "alice");
    assert_eq!(t.marked("alice"), None);
    assert!(!t.tracker.hidden(P, SONG, "alice"));
    heart_request(&t.queue, "alice");
    // What the old chain files after the re-heart.
    t.hold_for(&["alice"]);
    drop(old);
    drop(again);
    t.book().quiet(P, SONG, "alice").await;
    assert_eq!(t.cleaned(), 0);
    assert_eq!(t.named("alice").len(), 1, "the old chain's later hold stays");
    assert!(
        t.queue.is_in_flight(P, SONG),
        "the re-heart's request keeps its place"
    );
    assert!(t.favorite("alice"));
    assert!(t.shows("alice"));
}

#[tokio::test]
async fn a_star_that_arrived_after_the_unstar_keeps_her_heart_as_it_is() {
    let t = take_back_rig_with(Parts::default());
    t.gates.hold("alice", WaitingFor::AcoustId);
    t.hold_for(&["alice"]);
    adds(&t, "alice");

    let arrival = t.coordinator.arrive_unstar(&songs());
    let star = star_run(&t, "alice");
    assert_eq!(
        ended(heart_chain(&t, "alice")).await,
        TrackOutcome::Held(WaitingFor::AcoustId),
        "the star joins her hold"
    );
    until(|| t.coordinator.resuming.lock().is_empty()).await;
    drop(star);
    let before = projection(&t);

    let taken = t
        .coordinator
        .take_back_songs(&songs(), &songs(), "alice", &arrival);
    assert_eq!(taken.skipped, [KEY]);
    assert!(taken.acted.is_empty());
    assert_eq!(
        projection(&t),
        before,
        "her hold, favorite, row and Lidarr follow are as they were"
    );
    assert_eq!(t.marked("alice"), None);
    assert!(t.lidarr.unhearted.lock().is_empty());
}

#[tokio::test]
async fn a_star_after_the_unstar_on_a_shared_record_leaves_what_todays_unstar_leaves() {
    let mut seen = Vec::new();
    for with_take_back in [true, false] {
        let t = take_back_rig_with(Parts::default());
        t.gates.hold("alice", WaitingFor::AcoustId);
        t.gates.hold("bob", WaitingFor::AcoustId);
        t.hold_for(&["alice", "bob"]);
        adds(&t, "alice");
        let arrival = t.coordinator.arrive_unstar(&songs());
        let star = star_run(&t, "alice");
        assert_eq!(
            ended(heart_chain(&t, "alice")).await,
            TrackOutcome::Held(WaitingFor::AcoustId)
        );
        until(|| t.coordinator.resuming.lock().is_empty()).await;
        drop(star);

        if with_take_back {
            let taken = t
                .coordinator
                .take_back_songs(&songs(), &songs(), "alice", &arrival);
            assert!(taken.acted.is_empty() && taken.skipped.is_empty() && taken.reached.is_empty());
            t.stars.release_song(P, SONG, "alice");
        } else {
            unstar_as_today(&t, "alice");
        }
        assert_eq!(t.marked("alice"), None);
        seen.push(projection(&t));
    }
    assert_eq!(seen[0], seen[1]);
}

#[tokio::test]
async fn a_star_older_than_the_take_back_adds_nothing() {
    let t = take_back_rig_with(Parts::default());
    let older = t.coordinator.arrive_star();
    let run = t.book().register_run(P, SONG, &["alice"]);
    adds(&t, "alice");
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    let added = AtomicBool::new(false);
    let section = t
        .coordinator
        .star_section(P, SONG, "alice", older, || added.store(true, Ordering::SeqCst));
    assert!(section.is_none(), "the newer unstar took it back");
    assert!(!added.load(Ordering::SeqCst));
    assert!(!t.favorite("alice"));
    assert!(!t.shows("alice"));
    assert!(t.marked("alice").is_some());
    assert!(t.tracker.hidden(P, SONG, "alice"));

    drop(run);
    t.book().wait_cleaned(1).await;
    assert!(!t.favorite("alice"));
}

#[tokio::test]
async fn repeated_unstars_keep_the_newest_number_whatever_order_they_act_in() {
    {
        let t = take_back_rig_with(Parts::default());
        let _run = t.book().register_run(P, SONG, &["alice"]);
        let (_first, taken) = unstar(&t, "alice");
        assert_eq!(taken.acted, [KEY]);
        let between = t.coordinator.arrive_star();
        let (second, taken) = unstar(&t, "alice");
        assert_eq!(taken.acted, [KEY]);
        assert_eq!(t.marked("alice"), Some(second.n));
        assert!(
            t.coordinator
                .star_section(P, SONG, "alice", between, || {})
                .is_none()
        );
    }
    {
        // The first unstar's take-back runs only once the second's has acted.
        let t = take_back_rig_with(Parts::default());
        let _run = t.book().register_run(P, SONG, &["alice"]);
        let first = t.coordinator.arrive_unstar(&songs());
        let between = t.coordinator.arrive_star();
        let second = t.coordinator.arrive_unstar(&songs());
        let taken = t.coordinator.take_back_songs(&songs(), &[], "alice", &second);
        assert_eq!(taken.acted, [KEY]);
        let taken = t.coordinator.take_back_songs(&songs(), &[], "alice", &first);
        assert_eq!(taken.acted, [KEY]);
        assert_eq!(t.marked("alice"), Some(second.n));
        assert!(
            t.coordinator
                .star_section(P, SONG, "alice", between, || {})
                .is_none()
        );
    }
}

#[tokio::test]
async fn a_heart_given_again_and_taken_back_again_is_cleaned_once_after_its_last_run() {
    let t = take_back_rig_with(Parts::default());
    let first = star_run(&t, "alice");
    let (_unstarred, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    let second = star_run(&t, "alice");
    let (_again, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    t.hold_for(&["alice"]);

    drop(first);
    t.book().settle().await;
    assert_eq!(t.cleaned(), 0);
    assert_eq!(
        t.named("alice").len(),
        1,
        "the second heart's run still lists her"
    );
    drop(second);
    t.book().wait_cleaned(1).await;
    assert!(t.named("alice").is_empty());
}

#[tokio::test]
async fn two_hearts_of_one_song_hold_the_cleanup_until_both_runs_end() {
    let t = take_back_rig_with(Parts::default());
    let first = star_run(&t, "alice");
    let second = star_run(&t, "alice");
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    t.hold_for(&["alice"]);

    drop(first);
    t.book().settle().await;
    assert_eq!(t.cleaned(), 0);
    assert_eq!(t.named("alice").len(), 1);
    drop(second);
    t.book().wait_cleaned(1).await;
    assert!(t.named("alice").is_empty());
}

#[tokio::test]
async fn a_re_heart_of_the_owned_copy_ends_the_wait_and_an_older_take_back_skips() {
    let t = take_back_rig_with(Parts::default());
    let run = star_run(&t, "alice");
    let (arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    let n = t.coordinator.arrive_star();
    t.coordinator.re_hearted(P, SONG, "alice", n);
    assert_eq!(t.marked("alice"), None);
    assert!(!t.tracker.hidden(P, SONG, "alice"));
    t.hold_for(&["alice"]);
    drop(run);
    t.book().quiet(P, SONG, "alice").await;
    assert_eq!(t.cleaned(), 0);
    assert_eq!(t.named("alice").len(), 1);

    let taken = t
        .coordinator
        .take_back_songs(&songs(), &songs(), "alice", &arrival);
    assert_eq!(taken.skipped, [KEY], "the re-heart came after this unstar");
    assert_eq!(t.named("alice").len(), 1);
}

#[tokio::test]
async fn a_re_heart_older_than_the_take_back_keeps_the_wait_and_the_hide() {
    let t = take_back_rig_with(Parts::default());
    // A star that sat at the relay while a later unstar took the heart back.
    let n = t.coordinator.arrive_star();
    let run = star_run(&t, "alice");
    let (arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    t.coordinator.re_hearted(P, SONG, "alice", n);
    assert_eq!(
        t.marked("alice"),
        Some(arrival.n),
        "the older re-heart leaves the mark"
    );
    assert!(
        t.tracker.hidden(P, SONG, "alice"),
        "and the row stays hidden from her"
    );
    drop(run);
    t.book().wait_cleaned(1).await;
}

#[tokio::test]
async fn a_take_back_during_the_lidarr_step_ends_its_follow_again_after_the_chain() {
    let gate = Arc::new(Notify::new());
    let t = take_back_rig_with(Parts {
        sources: vec![HeartDownloadSource::Lidarr],
        ..Parts::default()
    });
    t.lidarr.follows.lock().insert(KEY.to_string());
    *t.lidarr.track_gate.lock() = Some(gate.clone());
    let run = star_run(&t, "alice");
    let chain = heart_chain(&t, "alice");
    until(|| t.lidarr.track_calls.lock().len() == 1).await;

    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    assert_eq!(t.lidarr.unhearted.lock().len(), 1);
    gate.notify_one();
    assert_eq!(ended(chain).await, TrackOutcome::TakenBack);
    drop(run);
    t.book().wait_cleaned(1).await;
    assert_eq!(
        *t.lidarr.unhearted.lock(),
        [
            (P.to_string(), SONG.to_string(), "alice".to_string()),
            (P.to_string(), SONG.to_string(), "alice".to_string()),
        ]
    );
}

#[tokio::test]
async fn a_re_heart_during_the_lidarr_step_keeps_its_follow() {
    let gate = Arc::new(Notify::new());
    let t = take_back_rig_with(Parts {
        sources: vec![HeartDownloadSource::Lidarr],
        ..Parts::default()
    });
    t.lidarr.follows.lock().insert(KEY.to_string());
    *t.lidarr.track_gate.lock() = Some(gate.clone());
    let run = star_run(&t, "alice");
    let chain = heart_chain(&t, "alice");
    until(|| t.lidarr.track_calls.lock().len() == 1).await;

    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    let again = star_run(&t, "alice");
    gate.notify_one();
    assert_ne!(ended(chain).await, TrackOutcome::TakenBack);
    drop(run);
    drop(again);
    t.book().quiet(P, SONG, "alice").await;
    assert_eq!(t.cleaned(), 0);
    assert_eq!(t.lidarr.unhearted.lock().len(), 1, "only the take-back's own");
}

// ---- Walks, fresh asks and still --------------------------------------------------------

#[tokio::test]
async fn a_walks_song_taken_back_stops_and_is_cleaned_before_the_others_end() {
    let t = take_back_rig_with(Parts::default());
    let walk = vec![
        (P.to_string(), SONG.to_string()),
        (P.to_string(), OTHER.to_string()),
    ];
    let runs = vec![
        (key_of(P, SONG), t.book().register_run(P, SONG, &["alice"])),
        (key_of(P, OTHER), t.book().register_run(P, OTHER, &["alice"])),
    ];
    t.coordinator.queue_hearts_then_album_for(
        &walk,
        P,
        "album",
        Some("alice"),
        Some("alice"),
        AcquisitionTarget::Shared,
        runs,
    );
    let (hers, other) = next_two(&t).await;
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    fail(&t, &hers);
    t.book().wait_cleaned(1).await;
    assert!(!other.completion.is_completed(), "the other song still runs");
    assert!(t.downloads.album_calls.lock().is_empty());
    assert_eq!(t.marked("alice"), None);

    land(&t, &other);
    until(|| t.downloads.album_calls.lock().len() == 1).await;
}

#[tokio::test]
async fn each_chain_of_a_walk_that_names_a_song_twice_holds_its_own_run() {
    // What the album step saw: whether a run still listed her when it started.
    let book: Arc<OnceLock<Arc<HeartBook>>> = Arc::default();
    let listed_at_album: Arc<std::sync::Mutex<Option<bool>>> = Arc::default();
    let (seen_book, seen_listed) = (book.clone(), listed_at_album.clone());
    let t = take_back_rig_with(Parts {
        albums: Some(Box::new(move |_tracker: Arc<AcquisitionTracker>| {
            FakeDownloads::albums(move |_, _| {
                if let Some(book) = seen_book.get() {
                    let alice = pair_of(P, SONG, "alice").expect("a pair");
                    *seen_listed.lock().expect("unpoisoned") = Some(book.lock().lists(&alice));
                }
                Ok(true)
            })
        })),
        ..Parts::default()
    });
    book.set(t.book().clone()).ok();
    let walk = vec![
        (P.to_string(), SONG.to_string()),
        (P.to_string(), SONG.to_string()),
    ];
    let runs = vec![
        (key_of(P, SONG), t.book().register_run(P, SONG, &["alice"])),
        (key_of(P, SONG), t.book().register_run(P, SONG, &["alice"])),
    ];
    t.coordinator.queue_hearts_then_album_for(
        &walk,
        P,
        "album",
        Some("alice"),
        Some("alice"),
        AcquisitionTarget::Shared,
        runs,
    );
    let request = next(&t).await;
    assert_eq!(
        *t.book().seams.live.borrow(),
        0,
        "no run was dropped at the start"
    );
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    fail(&t, &request);
    t.book().wait_live(2).await;
    t.book().wait_cleaned(1).await;
    until(|| t.downloads.album_calls.lock().len() == 1).await;
    t.book().settle().await;
    assert_eq!(t.cleaned(), 1, "one cleanup after both chains");
    assert_eq!(
        *listed_at_album.lock().expect("unpoisoned"),
        Some(false),
        "both song runs dropped before the album step"
    );
}

#[tokio::test]
async fn a_walks_album_listing_keeps_her_row_when_the_cleanup_runs_after_it() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (kept, library, _acoust_id) = kept_file(dir.path(), "alice", UNKNOWN).await;
    let t = take_back_rig_with(Parts {
        kept: Some(kept),
        albums: Some(Box::new(|tracker: Arc<AcquisitionTracker>| {
            FakeDownloads::albums(move |_, _| {
                tracker.announce(
                    P,
                    Some("album"),
                    None,
                    &[
                        (SONG.to_string(), None, None, None),
                        (OTHER.to_string(), None, None, None),
                    ],
                );
                Ok(true)
            })
        })),
        ..Parts::default()
    });
    t.stops_off();
    let walk = vec![
        (P.to_string(), SONG.to_string()),
        (P.to_string(), OTHER.to_string()),
    ];
    let runs = vec![
        (key_of(P, SONG), t.book().register_run(P, SONG, &["alice"])),
        (key_of(P, OTHER), t.book().register_run(P, OTHER, &["alice"])),
    ];
    t.coordinator.queue_hearts_then_album_for(
        &walk,
        P,
        "album",
        Some("alice"),
        Some("alice"),
        AcquisitionTarget::Shared,
        runs,
    );
    library.wait_entered(2).await;
    let (hers, other) = next_two(&t).await;
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    hold_failed(&t, &hers, Vec::new(), &["alice"]);
    land(&t, &other);
    until(|| t.downloads.album_calls.lock().len() == 1).await;
    assert!(t.tracker.claims_list(P, SONG, "alice"));
    t.book().settle().await;
    assert_eq!(t.cleaned(), 0, "her kept recheck of the song still runs");

    library.let_through();
    t.book().wait_cleaned(1).await;
    assert!(t.named("alice").is_empty(), "she left the hold her chain filed");
    assert!(t.shows("alice"), "the album still lists the song for her");
    assert!(!t.tracker.hidden(P, SONG, "alice"));
}

#[tokio::test]
async fn her_running_import_keeps_her_row_through_the_cleanup() {
    let gate = Arc::new(Notify::new());
    let t = take_back_rig_with(Parts {
        sources: vec![HeartDownloadSource::Lidarr],
        ..Parts::default()
    });
    *t.lidarr.track_gate.lock() = Some(gate.clone());
    let run = star_run(&t, "alice");
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    // What her heart's chain files after the take-back.
    t.hold_for(&["alice"]);
    assert!(t.tracker.hidden(P, SONG, "alice"));

    // Her import of the song, begun as the import trickle begins it.
    t.tracker.begin(P, SONG, None, Some("alice"), None, None, None);
    assert!(!t.tracker.hidden(P, SONG, "alice"), "a fresh ask ends the hide");
    let import = {
        let coordinator = t.coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .acquire_track_outcome(
                    P,
                    SONG,
                    Some("alice"),
                    None,
                    &AcquisitionTarget::Shared,
                    AcquisitionOrigin::Import,
                )
                .await
                .expect("ran")
        })
    };
    until(|| t.lidarr.track_calls.lock().len() == 1).await;
    assert!(!t.queue.is_in_flight(P, SONG), "nothing of the song is in flight");
    assert!(t.shows("alice"));

    drop(run);
    t.book().wait_cleaned(1).await;
    assert!(t.named("alice").is_empty(), "her heart's hold went");
    assert!(t.shows("alice"), "her running import keeps her row");
    assert!(t.owns("alice"));

    gate.notify_one();
    let _outcome = ended(import).await;
}

#[tokio::test]
async fn her_album_hearts_held_track_shows_her_row_again_after_the_cleanup() {
    let t = take_back_rig_with(Parts::default());
    let run = star_run(&t, "alice");
    let (_arrival, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);

    t.holds.hold(HeldAcquisition {
        album_track: Some(HeldAlbumTrack {
            album_key: "Album:soulseek:album".into(),
            ..Default::default()
        }),
        holders: vec![Holder {
            user: "alice".into(),
            routes: vec![HoldRoute::Album],
            ..Default::default()
        }],
        ..held(
            SONG,
            AcquisitionOrigin::AlbumHeart,
            WaitingFor::NotYetProven,
            &["alice"],
        )
    });
    t.tracker
        .hold_row(P, SONG, &["alice".to_string()], "Not yet proven", false);
    assert!(!t.shows("alice"), "filed while hidden, its row leaves her out");

    drop(run);
    t.book().wait_cleaned(1).await;
    assert_eq!(t.named("alice").len(), 1, "she is in it by her album heart");
    assert!(t.shows("alice"), "shown again for the hold she is still in");
    assert!(!t.tracker.hidden(P, SONG, "alice"));
}

// ---- Shared cases, as today ---------------------------------------------------------------

/// What one shared case files, besides her favorite and her row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fixture {
    BobJoinedHerRequest,
    SharedRecord,
    HerImport,
    HerPlayJoinedHerHeart,
    HerBetterQuality,
    HerAlbumClaim,
    HerKeep,
    HerHeartAlone,
}

fn set_up(t: &TakeBack, fixture: Fixture) -> Option<ChainRun<'_>> {
    adds(t, "alice");
    match fixture {
        Fixture::BobJoinedHerRequest => {
            ungated_request(&t.queue, "alice");
            ungated_request(&t.queue, "bob");
            None
        }
        Fixture::SharedRecord => {
            t.hold_for(&["alice", "bob"]);
            None
        }
        Fixture::HerImport => {
            Some(
                t.coordinator
                    .note_chain(SONG, Some("alice"), &[], AcquisitionOrigin::Import),
            )
        }
        Fixture::HerPlayJoinedHerHeart => {
            heart_request(&t.queue, "alice");
            running(&t.queue).add_gate(gate(&holder("alice"), AcquisitionOrigin::Play));
            None
        }
        Fixture::HerBetterQuality => {
            heart_request(&t.queue, "alice");
            running(&t.queue).ask_for_upgrade_search();
            None
        }
        Fixture::HerAlbumClaim => {
            t.tracker.begin_album(P, "album", Some("alice"));
            t.tracker
                .announce(P, Some("album"), None, &[(SONG.to_string(), None, None, None)]);
            None
        }
        Fixture::HerKeep => {
            let mut keep = held(SONG, AcquisitionOrigin::Heart, WaitingFor::AcoustId, &["alice"]);
            keep.keep_requested = vec!["alice".into()];
            t.holds.hold(keep);
            None
        }
        Fixture::HerHeartAlone => {
            t.hold_for(&["alice"]);
            None
        }
    }
}

#[tokio::test]
async fn shared_cases_with_a_live_heart_run_change_nothing_todays_unstar_would_not() {
    for fixture in [
        Fixture::BobJoinedHerRequest,
        Fixture::SharedRecord,
        Fixture::HerImport,
        Fixture::HerPlayJoinedHerHeart,
        Fixture::HerBetterQuality,
        Fixture::HerAlbumClaim,
        Fixture::HerKeep,
        Fixture::HerHeartAlone,
    ] {
        let mut seen = Vec::new();
        let mut marks = Vec::new();
        for with_take_back in [true, false] {
            let t = take_back_rig_with(Parts {
                gated: fixture != Fixture::BobJoinedHerRequest,
                ..Parts::default()
            });
            let run = t.book().register_run(P, SONG, &["alice"]);
            let chain = set_up(&t, fixture);
            if with_take_back {
                let _ = unstar(&t, "alice");
            } else {
                unstar_as_today(&t, "alice");
            }
            marks.push((t.marked("alice").is_some(), t.tracker.hidden(P, SONG, "alice")));
            seen.push(projection(&t));
            drop(chain);
            drop(run);
        }
        if fixture == Fixture::HerHeartAlone {
            assert_eq!(marks, [(true, true), (false, false)], "the positive control acts");
            // At the unstar both remove the same holds, row and favorite; the take-back adds only
            // its mark and hidden row, so today's removal runs again when the chain ends.
            assert_eq!(seen[0], seen[1], "the positive control removes what today does");
        } else {
            assert_eq!(marks, [(false, false), (false, false)], "{fixture:?}");
            assert_eq!(seen[0], seen[1], "{fixture:?}");
        }
    }
}

// ---- Step 3: a plain song with nothing running --------------------------------------------

#[tokio::test]
async fn a_plain_song_with_nothing_running_is_removed_under_the_lock_without_a_mark() {
    for follows in [true, false] {
        let t = take_back_rig_with(Parts::default());
        adds(&t, "alice");
        t.hold_for(&["alice"]);
        if follows {
            t.lidarr.follows.lock().insert(KEY.to_string());
        }
        let arrival = t.coordinator.arrive_unstar(&songs());
        // The hold was filed after the handler read its lists.
        let taken = t.coordinator.take_back_songs(&songs(), &[], "alice", &arrival);

        assert_eq!(taken.reached, [KEY], "follows {follows}");
        assert!(taken.acted.is_empty());
        assert!(t.named("alice").is_empty());
        assert!(!t.favorite("alice"));
        assert!(
            t.tracker.detail(KEY, None).is_none(),
            "follows {follows}: she left a record, so her row goes as today"
        );
        assert_eq!(t.lidarr.unhearted.lock().len(), usize::from(follows));
        assert_eq!(t.marked("alice"), None);
        t.book().settle().await;
        assert_eq!(t.cleaned(), 0);
    }
}

#[tokio::test]
async fn step_three_lets_no_row_go_without_a_record_and_leaves_a_shared_record() {
    let t = take_back_rig_with(Parts::default());
    t.tracker.begin(P, SONG, None, None, None, None, None);
    let arrival = t.coordinator.arrive_unstar(&songs());
    let taken = t.coordinator.take_back_songs(&songs(), &[], "alice", &arrival);
    assert_eq!(taken.reached, [KEY]);
    assert!(
        t.tracker.detail(KEY, None).is_some(),
        "she left no hold, so the song's ownerless row stays"
    );

    let t = take_back_rig_with(Parts::default());
    adds(&t, "alice");
    t.hold_for(&["alice", "bob"]);
    let before = projection(&t);
    let arrival = t.coordinator.arrive_unstar(&songs());
    let taken = t.coordinator.take_back_songs(&songs(), &[], "alice", &arrival);
    assert!(taken.reached.is_empty() && taken.acted.is_empty());
    assert_eq!(
        projection(&t),
        before,
        "a shared record it was not told of is untouched"
    );
}

// ---- Bob joins after the mark ---------------------------------------------------------------

#[tokio::test]
async fn bob_joining_her_request_after_the_take_back_is_left_as_today_leaves_him() {
    let mut seen = Vec::new();
    for with_take_back in [true, false] {
        let t = take_back_rig_with(Parts {
            gated: false,
            ..Parts::default()
        });
        t.stops_off();
        let alice = star_run(&t, "alice");
        let her_chain = heart_chain(&t, "alice");
        let request = next(&t).await;
        if with_take_back {
            assert_eq!(unstar(&t, "alice").1.acted, [KEY]);
        } else {
            unstar_as_today(&t, "alice");
        }

        let bob = star_run(&t, "bob");
        let his_chain = heart_chain(&t, "bob");
        until(|| request.requested_by().iter().any(|user| user == "bob")).await;
        land(&t, &request);
        let _hers = ended(her_chain).await;
        let his = ended(his_chain).await;
        drop(alice);
        drop(bob);
        if with_take_back {
            t.book().wait_cleaned(1).await;
        } else {
            t.book().settle().await;
        }
        seen.push(bobs_part(&t, &his));
    }
    assert_eq!(seen[0], seen[1]);
}

#[tokio::test]
async fn bob_joining_her_refiled_record_after_the_take_back_is_left_as_today_leaves_him() {
    let mut seen = Vec::new();
    for with_take_back in [true, false] {
        let t = take_back_rig_with(Parts::default());
        t.stops_off();
        let alice = star_run(&t, "alice");
        let her_chain = heart_chain(&t, "alice");
        let request = next(&t).await;
        if with_take_back {
            assert_eq!(unstar(&t, "alice").1.acted, [KEY]);
        } else {
            unstar_as_today(&t, "alice");
        }

        t.gates.hold("alice", WaitingFor::AcoustId);
        t.gates.hold("bob", WaitingFor::AcoustId);
        hold_failed(&t, &request, Vec::new(), &["alice"]);
        assert_eq!(ended(her_chain).await, TrackOutcome::Held(WaitingFor::AcoustId));
        let bob = star_run(&t, "bob");
        let his = ended(heart_chain(&t, "bob")).await;
        until(|| t.coordinator.resuming.lock().is_empty()).await;
        drop(alice);
        drop(bob);
        if with_take_back {
            t.book().wait_cleaned(1).await;
        } else {
            t.book().settle().await;
        }
        seen.push(bobs_part(&t, &his));
    }
    assert_eq!(seen[0], seen[1]);
}

// ---- Step 3 renumbers a pending mark --------------------------------------------------------

#[tokio::test]
async fn a_take_back_of_a_pending_cleanup_renumbers_its_mark() {
    let t = take_back_rig_with(Parts::default());
    let run = t.book().register_run(P, SONG, &["alice"]);
    let (_first, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    let between = t.coordinator.arrive_star();
    // The pair is sent; the cleaner is not polled before the next await.
    drop(run);

    let (second, taken) = unstar(&t, "alice");
    assert_eq!(taken.reached, [KEY]);
    assert!(taken.acted.is_empty(), "no run of hers is live");
    assert_eq!(t.marked("alice"), Some(second.n));
    assert!(
        t.coordinator
            .star_section(P, SONG, "alice", between, || {})
            .is_none(),
        "a star between the two unstars stays taken back"
    );
    t.book().wait_cleaned(1).await;
    assert_eq!(t.marked("alice"), None);
}

#[tokio::test]
async fn step_three_out_of_order_keeps_the_newest_unstars_number() {
    let t = take_back_rig_with(Parts::default());
    let run = t.book().register_run(P, SONG, &["alice"]);
    let (_first, taken) = unstar(&t, "alice");
    assert_eq!(taken.acted, [KEY]);
    // The pair is sent; the cleaner is not polled before the next await.
    drop(run);
    let older = t.coordinator.arrive_unstar(&songs());
    let between = t.coordinator.arrive_star();
    let newer = t.coordinator.arrive_unstar(&songs());

    let taken = t.coordinator.take_back_songs(&songs(), &[], "alice", &newer);
    assert_eq!(taken.reached, [KEY]);
    let taken = t.coordinator.take_back_songs(&songs(), &[], "alice", &older);
    assert_eq!(taken.reached, [KEY]);
    assert_eq!(
        t.marked("alice"),
        Some(newer.n),
        "the older unstar never lowers the mark"
    );
    assert!(
        t.coordinator
            .star_section(P, SONG, "alice", between, || {})
            .is_none(),
        "a star between the two unstars stays taken back"
    );
    t.book().wait_cleaned(1).await;
}

#[test]
fn a_panic_inside_a_star_section_registers_no_run() {
    let t = take_back_rig_with(Parts::default());
    let n = t.coordinator.arrive_star();
    let section = catch_unwind(AssertUnwindSafe(|| {
        t.coordinator
            .star_section(P, SONG, "alice", n, || panic!("an add of the section failed"))
    }));
    assert!(section.is_err());
    let alice = pair_of(P, SONG, "alice").expect("a pair");
    assert!(!t.book().lock().lists(&alice));
    let _run = star_run(&t, "alice");
    assert!(
        t.book().lock().lists(&alice),
        "a section that ends registers its run"
    );
}

/// The Remove control reads what the take-back acts on: a heart's hold, a waiting favorite, a plain
/// running heart. A replacement, a copy picked in Find songs, a play, a request, an upgrade row, a
/// hold the person is in by more than the song, and a finished row are never removable.
#[tokio::test]
async fn a_row_is_removable_only_where_the_take_back_has_a_heart_to_act_on() {
    let both = ["alice".to_string(), "bob".to_string()];
    let alice = ["alice".to_string()];

    // A heart's hold: its holder only, ignoring case and spaces.
    let t = take_back_rig_with(Parts::default());
    t.hold_for(&["alice"]);
    t.tracker.hold_row(P, SONG, &both, "Waiting for AcoustID", false);
    assert_eq!(t.coordinator.removable_by(KEY, "alice"), Some(RemoveKind::Song));
    assert_eq!(
        t.coordinator.removable_by("Soulseek:help", " ALICE "),
        Some(RemoveKind::Song)
    );
    assert_eq!(
        t.coordinator.removable_by(KEY, "bob"),
        None,
        "no heart of bob's is held"
    );
    assert_eq!(t.coordinator.removers(KEY), ["alice"]);

    // The same hold after a restart: the record alone, no run, no waiting favorite.
    let again = take_back_rig_with(Parts {
        holds: Some(t.holds.clone()),
        ..Parts::default()
    });
    let record = again.holds.get(HELD).expect("the saved hold");
    again.coordinator.hold_row_for(&record);
    assert_eq!(
        again.coordinator.removable_by(KEY, "alice"),
        Some(RemoveKind::Song)
    );

    // A waiting favorite alone.
    let t = take_back_rig_with(Parts::default());
    adds(&t, "alice");
    assert_eq!(t.coordinator.removable_by(KEY, "alice"), Some(RemoveKind::Song));
    assert_eq!(t.coordinator.removable_by(KEY, "bob"), None);

    // A waiting favorite on a song Lidarr follows with their heart on it: Remove takes their heart
    // off the follow, whichever app they hearted in.
    let t = take_back_rig_with(Parts::default());
    adds(&t, "alice");
    t.lidarr.follows.lock().insert(KEY.to_string());
    assert_eq!(t.coordinator.removable_by(KEY, "alice"), Some(RemoveKind::Song));

    // A plain running heart of an Octo app (no favorite waits): a live run lists them.
    let t = take_back_rig_with(Parts::default());
    t.tracker.begin(P, SONG, None, Some("alice"), None, None, None);
    let run = t.book().register_run(P, SONG, &["alice"]);
    assert_eq!(t.coordinator.removable_by(KEY, "alice"), Some(RemoveKind::Song));
    assert_eq!(
        t.coordinator.removers(KEY),
        ["alice"],
        "a run's person is a remover too"
    );
    drop(run);
    assert_eq!(
        t.coordinator.removable_by(KEY, "alice"),
        None,
        "nothing of theirs is left on it"
    );

    // Holds that are no heart's.
    for origin in [
        AcquisitionOrigin::Replacement,
        AcquisitionOrigin::SongFinderPick,
        AcquisitionOrigin::Play,
        AcquisitionOrigin::Request,
    ] {
        let t = take_back_rig_with(Parts::default());
        t.holds.hold(held(SONG, origin, WaitingFor::AcoustId, &["alice"]));
        t.tracker.hold_row(P, SONG, &alice, "Waiting for AcoustID", false);
        assert_eq!(t.coordinator.removable_by(KEY, "alice"), None, "{origin:?}");
    }

    // A row that is not a download, even with a heart's hold on it.
    let t = take_back_rig_with(Parts::default());
    t.hold_for(&["alice"]);
    t.tracker
        .begin_kind(P, SONG, None, Some("alice"), None, None, None, "upgrade");
    assert_eq!(t.coordinator.removable_by(KEY, "alice"), None);

    // Song is not their only route in the hold: the album's row is the one that leaves.
    let t = take_back_rig_with(Parts::default());
    let mut record = held(
        SONG,
        AcquisitionOrigin::AlbumHeart,
        WaitingFor::NotYetProven,
        &["alice"],
    );
    record.holders[0].routes = vec![HoldRoute::Song, HoldRoute::Album];
    t.holds.hold(record);
    t.tracker.hold_row(P, SONG, &alice, "Waiting", false);
    assert_eq!(t.coordinator.removable_by(KEY, "alice"), None);

    // A finished row.
    let t = take_back_rig_with(Parts::default());
    t.hold_for(&["alice"]);
    t.tracker.hold_row(P, SONG, &alice, "Waiting for AcoustID", false);
    t.tracker.complete(P, SONG, None);
    assert_eq!(t.coordinator.removable_by(KEY, "alice"), None);
}

/// A star of an album is something to take back only with what waits for it: on a row a hold keeps,
/// or for a person a hold of the album lists. A row whose album downloads with nothing held has no
/// Remove, whoever starred the album.
#[tokio::test]
async fn an_albums_star_alone_is_removable_only_while_something_of_it_waits() {
    let album = format!("{P}:album");
    let alice = ["alice".to_string()];
    let t = take_back_rig_with(Parts::default());
    t.stars
        .hold_album(P, "album", &credential("alice"), Some("alice"));
    t.tracker
        .hold_album_row(P, "album", &alice, "Waiting for MusicBrainz", false);
    assert_eq!(
        t.coordinator.removable_by(&album, "alice"),
        Some(RemoveKind::Album),
        "its row is held"
    );

    // Its answer came and the album downloads: the row runs on, held by nothing.
    t.tracker.release_row(P, "album", &t.holds);
    assert!(t.tracker.open_row(&album).is_some_and(|row| !row.held));
    assert_eq!(t.coordinator.removable_by(&album, "alice"), None);
    assert!(t.coordinator.removers(&album).is_empty());

    // A hold of the album that lists her, whatever it waits for.
    t.holds.hold(HeldAcquisition {
        kind: HeldKind::Album,
        origin: Some(AcquisitionOrigin::Request),
        ..held(
            "album",
            AcquisitionOrigin::Request,
            WaitingFor::Deezer,
            &["alice"],
        )
    });
    assert_eq!(
        t.coordinator.removable_by(&album, "alice"),
        Some(RemoveKind::Album)
    );
    assert_eq!(t.coordinator.removable_by(&album, "bob"), None);
}

/// Leaving a shared hold leaves the row's owners too, once no run of theirs lists them; a run that
/// still lists them does it when it ends.
#[tokio::test]
async fn a_person_who_leaves_a_shared_hold_leaves_the_rows_owners_and_a_listing_run_does_when_it_ends() {
    let both = ["alice".to_string(), "bob".to_string()];

    let t = take_back_rig_with(Parts::default());
    t.hold_for(&["alice", "bob"]);
    t.tracker.hold_row(P, SONG, &both, "Waiting for AcoustID", false);
    assert_eq!(t.coordinator.leave_holds(P, SONG, "alice"), 1);
    assert!(t.owns("alice"), "leaving the hold alone does not leave the row");
    let arrival = t.coordinator.arrive_unstar(&songs());
    t.coordinator
        .owner_leaves_if_gone(P, SONG, "alice", Some(&arrival));
    assert!(!t.owns("alice") && t.owns("bob"));
    assert_eq!(users(&t.holds.get(HELD).expect("bob's hold")), ["bob"]);
    assert!(!t.shows("alice") && t.shows("bob"));

    // A run of alice's still lists her: she leaves when it ends.
    let t = take_back_rig_with(Parts::default());
    t.hold_for(&["alice", "bob"]);
    t.tracker.hold_row(P, SONG, &both, "Waiting for AcoustID", false);
    let run = t.book().register_run(P, SONG, &["alice"]);
    t.coordinator.leave_holds(P, SONG, "alice");
    let arrival = t.coordinator.arrive_unstar(&songs());
    t.coordinator
        .owner_leaves_if_gone(P, SONG, "alice", Some(&arrival));
    assert!(t.owns("alice"), "her run still lists her");
    drop(run);
    t.book().quiet(P, SONG, "alice").await;
    assert!(!t.owns("alice"), "the run ended");
    assert!(t.owns("bob"));
}

#[tokio::test]
async fn a_heart_that_came_back_after_the_unstar_keeps_its_owner() {
    let both = ["alice".to_string(), "bob".to_string()];
    let t = take_back_rig_with(Parts::default());
    t.hold_for(&["alice", "bob"]);
    t.tracker.hold_row(P, SONG, &both, "Waiting for AcoustID", false);
    let arrival = t.coordinator.arrive_unstar(&songs());
    t.coordinator.leave_holds(P, SONG, "alice");
    // Her heart comes back after the unstar arrived: its section re-adds her and its run ends.
    drop(star_run(&t, "alice"));

    t.coordinator
        .owner_leaves_if_gone(P, SONG, "alice", Some(&arrival));

    assert!(t.owns("alice"), "the newer heart keeps her on the row");
}
