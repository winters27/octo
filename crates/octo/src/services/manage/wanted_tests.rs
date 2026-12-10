//! Wanted's rules: routing, two requesters, failures, dates, the store match and the view.

use std::sync::atomic::Ordering;

use crate::services::common::acquisition_tracker::key_of;
use crate::services::family::request_service::NO_REQUESTS_MESSAGE;
use crate::services::fingerprint::music_brainz_client::wanted::{GroupFact, MbAnswer};
use crate::services::manage::wanted::*;
use crate::services::manage::wanted_fake::{FakeWorld, HereRace};
use crate::services::user_data::wanted_store::{self as rows, DatePrecision, WantedState};

const ARTIST: &str = "22222222-2222-2222-2222-222222222222";
const RG: &str = "33333333-3333-3333-3333-333333333333";
/// 2026-12-10T00:00:00Z
const DEC_10: i64 = 1_796_860_800_000;

fn group(date: &str) -> GroupFact {
    GroupFact {
        id: RG.into(),
        title: "Renaissance".into(),
        date: date.into(),
        primary_type: "Album".into(),
        secondary_types: Vec::new(),
        first_artist: ARTIST.into(),
        first_name: "Beyonce".into(),
        credit: "Beyonce".into(),
    }
}

fn album(date: &str, explicit: Option<bool>) -> ProviderAlbum {
    ProviderAlbum {
        id: "302127".into(),
        title: "RENAISSANCE".into(),
        artist: "Beyonce".into(),
        release_date: Some(date.into()),
        track_count: 16,
        explicit,
    }
}

async fn world_with_release(date: &str) -> std::sync::Arc<FakeWorld> {
    let world = FakeWorld::new(DEC_10).await;
    {
        let mut s = world.s.lock();
        s.group_lookups.insert(RG.into(), MbAnswer::Found(group(date)));
        s.albums
            .insert("Beyonce".into(), Some(vec![album(date, Some(true))]));
    }
    world
}

async fn state_of(world: &FakeWorld, user: &str) -> Option<WantedState> {
    let user = user.to_string();
    world
        .store
        .read(move |conn| rows::request(conn, &user, RG))
        .await
        .expect("reads")
        .map(|r| r.state)
}

#[tokio::test]
async fn each_kind_of_person_reaches_the_right_state() {
    let world = world_with_release("2026-12-01").await;
    {
        let mut s = world.s.lock();
        s.routes.insert(
            "member".into(),
            Route::Family {
                save_only: false,
                clean_only: false,
                weekly_limit: 3,
                used: 0,
            },
        );
        s.routes.insert(
            "spent".into(),
            Route::Family {
                save_only: false,
                clean_only: false,
                weekly_limit: 3,
                used: 3,
            },
        );
        s.routes.insert(
            "saver".into(),
            Route::Family {
                save_only: true,
                clean_only: false,
                weekly_limit: 0,
                used: 0,
            },
        );
        s.routes.insert(
            "kid".into(),
            Route::Family {
                save_only: false,
                clean_only: true,
                weekly_limit: 0,
                used: 0,
            },
        );
    }
    let wanted = world.wanted();
    for user in ["owner", "member", "spent", "saver", "kid"] {
        wanted.request_release(user, RG).await.expect("asks");
    }
    assert_eq!(state_of(&world, "owner").await, Some(WantedState::Getting));
    assert_eq!(
        state_of(&world, "member").await,
        Some(WantedState::WaitingApproval)
    );
    assert_eq!(state_of(&world, "spent").await, Some(WantedState::OverLimit));
    assert_eq!(state_of(&world, "saver").await, Some(WantedState::Refused));
    assert_eq!(state_of(&world, "kid").await, Some(WantedState::Refused));
    let saver = world
        .store
        .read(|conn| rows::request(conn, "saver", RG))
        .await
        .expect("reads")
        .expect("row");
    assert_eq!(saver.detail, NO_REQUESTS_MESSAGE);
    {
        let s = world.s.lock();
        assert_eq!(
            s.holds,
            vec![(
                "owner".to_string(),
                "soulseek".to_string(),
                "ext-album-302127".to_string()
            )],
            "only the person outside Family gets a hold"
        );
    }
    let owner = world
        .store
        .read(|conn| rows::request(conn, "owner", RG))
        .await
        .expect("reads")
        .expect("row");
    assert_eq!(
        owner.acquisition_key.as_deref(),
        Some(key_of("soulseek", "ext-album-302127").as_str())
    );
}

#[tokio::test]
async fn a_future_release_waits_and_asks_nobody_early() {
    let world = world_with_release("2026-12-24").await;
    world.s.lock().routes.insert(
        "member".into(),
        Route::Family {
            save_only: false,
            clean_only: false,
            weekly_limit: 0,
            used: 0,
        },
    );
    world.wanted().request_release("member", RG).await.expect("asks");
    assert_eq!(state_of(&world, "member").await, Some(WantedState::Waiting));
    assert!(
        world.s.lock().family.is_empty(),
        "approval is asked only once the album can be matched"
    );
}

#[tokio::test]
async fn one_requester_cancelling_leaves_the_others_hold() {
    let world = world_with_release("2026-12-01").await;
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    wanted.request_release("alex", RG).await.expect("asks");
    wanted.cancel("sam", RG).await.expect("cancels");
    assert_eq!(state_of(&world, "sam").await, None);
    assert_eq!(state_of(&world, "alex").await, Some(WantedState::Getting));
    let s = world.s.lock();
    assert_eq!(s.holds.len(), 2, "each requester holds the album");
    assert_eq!(
        s.leaves,
        vec![(
            "sam".to_string(),
            "soulseek".to_string(),
            "ext-album-302127".to_string()
        )],
        "only the caller's hold is left"
    );
}

#[tokio::test]
async fn a_failed_download_is_kept_and_retry_rehearts_it_as_its_owner() {
    let world = world_with_release("2026-12-01").await;
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    let album_key = key_of("soulseek", "ext-album-302127");
    wanted
        .apply_end(EndNote {
            key: "soulseek:ext-song-1".into(),
            title: "Alien Superstar".into(),
            artist: "Beyonce".into(),
            album: "Renaissance".into(),
            album_keys: vec![album_key],
            wants: vec![("sam".into(), EndWant::Failed("No copy was found.".into()))],
        })
        .await
        .expect("applies");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Retrying));
    assert_eq!(
        world.failure_tells.load(Ordering::SeqCst),
        1,
        "Needs attention hears of it"
    );

    // A new service over the same database: what failed is read from userdata.db, not memory.
    let after_restart = Wanted::new(world.clone());
    let view = after_restart.view("sam", false, false).await.expect("views");
    assert_eq!(view["failed"][0]["key"], "acq:soulseek:ext-song-1");
    assert_eq!(view["failed"][0]["why"], "No copy was found.");

    let started = after_restart
        .retry("sam", &["acq:soulseek:ext-song-1".to_string()])
        .await
        .expect("retries");
    assert_eq!(started, 1);
    assert_eq!(
        world.s.lock().rehearts,
        vec![("sam".to_string(), "soulseek:ext-song-1".to_string())]
    );
    let left = world
        .store
        .read(|conn| rows::failures_of(conn, Some("sam")))
        .await
        .expect("reads");
    assert!(left.is_empty(), "a retried failure leaves the list");
}

fn landed(song: &str) -> EndNote {
    EndNote {
        key: format!("soulseek:{song}"),
        title: "Alien Superstar".into(),
        artist: "Beyonce".into(),
        album: "Renaissance".into(),
        album_keys: vec![key_of("soulseek", "ext-album-302127")],
        wants: vec![("sam".into(), EndWant::Landed)],
    }
}

#[tokio::test]
async fn an_album_that_shows_up_while_its_own_download_runs_keeps_downloading() {
    let world = world_with_release("2026-12-01").await;
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Getting));
    {
        let mut s = world.s.lock();
        s.here.insert(RG.into());
        s.running
            .insert(("sam".into(), "soulseek".into(), "ext-album-302127".into()));
    }
    wanted.apply_end(landed("ext-song-1")).await.expect("applies");
    assert_eq!(
        state_of(&world, "sam").await,
        Some(WantedState::Getting),
        "the first song is not the album"
    );
    assert!(
        world.s.lock().leaves.is_empty(),
        "the download it started goes on"
    );

    world.s.lock().running.clear();
    wanted.apply_end(landed("ext-song-16")).await.expect("applies");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Here));
}

#[tokio::test]
async fn a_song_that_failed_is_fetched_again_before_the_album_counts_as_here() {
    let world = world_with_release("2026-12-01").await;
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    let mut failed = landed("ext-song-1");
    failed.wants = vec![("sam".into(), EndWant::Failed("No copy was found.".into()))];
    wanted.apply_end(failed).await.expect("applies");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Retrying));

    world.s.lock().here.insert(RG.into());
    wanted.apply_end(landed("ext-song-2")).await.expect("applies");
    assert_eq!(
        state_of(&world, "sam").await,
        Some(WantedState::Getting),
        "the songs that landed are not the album"
    );
    assert_eq!(world.s.lock().holds.len(), 2, "the missing song is fetched again");

    wanted.apply_end(landed("ext-song-1")).await.expect("applies");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Here));
}

#[tokio::test]
async fn a_song_that_fails_while_the_album_walk_runs_is_fetched_again_only_after_the_walk() {
    let world = world_with_release("2026-12-01").await;
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    world
        .s
        .lock()
        .running
        .insert(("sam".into(), "soulseek".into(), "ext-album-302127".into()));
    let mut failed = landed("ext-song-1");
    failed.wants = vec![("sam".into(), EndWant::Failed("No copy was found.".into()))];
    wanted.apply_end(failed).await.expect("applies");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Retrying));
    wanted.apply_end(landed("ext-song-2")).await.expect("applies");
    assert_eq!(
        world.s.lock().holds.len(),
        1,
        "no second chain starts while the walk runs"
    );
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Retrying));

    world.s.lock().running.clear();
    wanted
        .advance(&request_of(&world, "sam").await)
        .await
        .expect("steps");
    assert_eq!(
        world.s.lock().holds.len(),
        2,
        "once the walk is over, the missing song is fetched again"
    );
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Getting));
    wanted
        .advance(&request_of(&world, "sam").await)
        .await
        .expect("steps");
    assert_eq!(world.s.lock().holds.len(), 2, "and only once");
}

#[tokio::test]
async fn a_retrying_request_stops_after_30_days_and_retry_starts_a_new_window() {
    let world = world_with_release("2026-12-01").await;
    world.s.lock().albums.insert("Beyonce".into(), Some(Vec::new()));
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    let user = "sam".to_string();
    world
        .store
        .write(move |tx| Ok(rows::set_state(tx, &user, RG, WantedState::Retrying, "", DEC_10)?))
        .await
        .expect("writes");
    // 2026-12-02 is the period end; 30 days on is 2027-01-01.
    world.set_now(1_798_761_600_000);
    wanted.advance_all().await.expect("moves");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::NotFoundYet));
    wanted
        .retry("sam", &[format!("rel:{RG}")])
        .await
        .expect("retries");
    assert_eq!(
        state_of(&world, "sam").await,
        Some(WantedState::Retrying),
        "a new 30 days start"
    );
}

#[test]
fn periods_end_in_utc_by_their_precision() {
    // 2026-12-09, then 2027-01-01 twice (December rolls into the next year).
    assert_eq!(
        period_end_ms("2026-12-08", DatePrecision::Day),
        Some(1_796_774_400_000)
    );
    assert_eq!(
        period_end_ms("2026-12", DatePrecision::Month),
        Some(1_798_761_600_000)
    );
    assert_eq!(
        period_end_ms("2026", DatePrecision::Year),
        Some(1_798_761_600_000)
    );
    assert_eq!(period_end_ms("", DatePrecision::Unknown), None);
    let slot = day_slot_ms(ARTIST, DEC_10);
    assert!(slot >= next_day_start_ms(DEC_10) && slot < next_day_start_ms(DEC_10) + DAY_MS);
}

#[test]
fn the_store_match_needs_the_title_and_a_date_within_a_week() {
    let near = album("2026-12-05", None);
    let mut far = album("2026-10-01", None);
    far.id = "far".into();
    let mut other = album("2026-12-01", None);
    other.title = "Lemonade".into();
    let albums = vec![far, other, near];
    let picked = pick_album(&albums, "Renaissance", "2026-12-01", DatePrecision::Day, &[]).expect("found");
    assert_eq!(picked.id, "302127");
    assert!(pick_album(&albums[..2], "Renaissance", "2026-12-01", DatePrecision::Day, &[]).is_none());
    assert!(
        pick_album(&albums, "Renaissance", "2026-12", DatePrecision::Month, &[30]).is_none(),
        "16 tracks is not 30"
    );
    assert!(
        pick_album(&albums, "Renaissance", "2026-12", DatePrecision::Month, &[14, 30]).is_some(),
        "16 is within 2 of one release's 14"
    );
}

async fn request_of(world: &FakeWorld, user: &str) -> rows::Request {
    let user = user.to_string();
    world
        .store
        .read(move |conn| rows::request(conn, &user, RG))
        .await
        .expect("reads")
        .expect("row")
}

#[tokio::test]
async fn a_track_count_is_asked_only_for_a_title_match_and_an_unknown_count_says_so() {
    let world = world_with_release("2026-12-01").await;
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    let sam = request_of(&world, "sam").await;
    assert_eq!(
        (sam.state, sam.tracks_known),
        (WantedState::Getting, Some(false)),
        "matched on title and date"
    );
    let view = wanted.view("sam", false, false).await.expect("views");
    assert_eq!(
        view["releases"][0]["tracksKnown"], false,
        "the row says no count was known"
    );
    assert!(
        world
            .s
            .lock()
            .here_asks
            .iter()
            .any(|(user, rg)| user == "sam" && rg == RG),
        "here is asked as the requester"
    );

    world
        .s
        .lock()
        .track_counts
        .insert(RG.into(), MbAnswer::Found(vec![30]));
    wanted.request_release("alex", RG).await.expect("asks");
    assert_eq!(
        state_of(&world, "alex").await,
        Some(WantedState::NotOnProviderYet),
        "16 tracks is another edition"
    );

    world
        .s
        .lock()
        .track_counts
        .insert(RG.into(), MbAnswer::Found(vec![15]));
    wanted.request_release("kim", RG).await.expect("asks");
    let kim = request_of(&world, "kim").await;
    assert_eq!((kim.state, kim.tracks_known), (WantedState::Getting, Some(true)));

    world.s.lock().track_counts.insert(RG.into(), MbAnswer::Busy);
    wanted.request_release("lee", RG).await.expect("asks");
    assert_eq!(
        state_of(&world, "lee").await,
        Some(WantedState::NotOnProviderYet),
        "busy moves nothing"
    );

    world.s.lock().albums.insert("Beyonce".into(), Some(Vec::new()));
    let asked = world.s.lock().asked_counts.len();
    wanted.request_release("pat", RG).await.expect("asks");
    assert_eq!(
        world.s.lock().asked_counts.len(),
        asked,
        "no title match, no MusicBrainz question"
    );
}

#[tokio::test]
async fn a_clean_only_account_never_sees_a_blocked_title_and_is_told_some_are_hidden() {
    let world = world_with_release("2026-12-01").await;
    {
        let mut s = world.s.lock();
        s.routes.insert(
            "kid".into(),
            Route::Family {
                save_only: false,
                clean_only: true,
                weekly_limit: 0,
                used: 0,
            },
        );
        s.groups
            .insert(ARTIST.into(), MbAnswer::Found(vec![group("2026-12-01")]));
    }
    let wanted = world.wanted();
    wanted
        .watch("kid", ARTIST, Some("Beyonce"), false)
        .await
        .expect("watches");
    wanted.check_artist(ARTIST, 0).await.expect("checks");
    wanted.request_release("kid", RG).await.expect("asks");
    assert_eq!(state_of(&world, "kid").await, Some(WantedState::Refused));

    let mine = wanted.view("kid", false, false).await.expect("views");
    assert_eq!(mine["someHidden"], true);
    assert_eq!(mine["releases"].as_array().map(Vec::len), Some(0));
    assert!(
        !mine.to_string().contains("Renaissance"),
        "the blocked title shows nowhere: {mine}"
    );

    let all = wanted.view("admin", true, true).await.expect("views");
    assert_eq!(all["someHidden"], false);
    assert_eq!(
        all["releases"][0]["detail"], CLEAN_ONLY_WORDS,
        "an admin sees why"
    );
}

#[tokio::test]
async fn a_later_route_keeps_the_explicit_mark_so_clean_only_holds() {
    let world = world_with_release("2026-12-01").await;
    world.s.lock().routes.insert(
        "kid".into(),
        Route::Family {
            save_only: false,
            clean_only: false,
            weekly_limit: 3,
            used: 3,
        },
    );
    let wanted = world.wanted();
    wanted.request_release("kid", RG).await.expect("asks");
    assert_eq!(state_of(&world, "kid").await, Some(WantedState::OverLimit));
    world.s.lock().routes.insert(
        "kid".into(),
        Route::Family {
            save_only: false,
            clean_only: true,
            weekly_limit: 3,
            used: 0,
        },
    );
    wanted.advance_all().await.expect("moves");
    let kid = request_of(&world, "kid").await;
    assert_eq!(
        (kid.state, kid.detail.as_str()),
        (WantedState::Refused, CLEAN_ONLY_WORDS)
    );
    assert!(
        world.s.lock().family.is_empty(),
        "Family is never asked for a blocked album"
    );
}

#[tokio::test]
async fn a_release_date_moved_into_the_future_waits_again() {
    let world = world_with_release("2026-12-01").await;
    world.s.lock().albums.insert("Beyonce".into(), Some(Vec::new()));
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::NotOnProviderYet));
    let mut later = world
        .store
        .read(|conn| rows::source(conn, RG))
        .await
        .expect("reads")
        .expect("row");
    later.date = "2027-03-01".into();
    later.precision = DatePrecision::Day;
    world
        .store
        .write(move |tx| Ok(rows::put_source(tx, &later, true)?))
        .await
        .expect("writes");
    wanted.advance_all().await.expect("moves");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Waiting));
}

#[tokio::test]
async fn retry_on_something_already_gone_says_it_changed() {
    let world = world_with_release("2026-12-01").await;
    let gone = world
        .wanted()
        .retry("sam", &["acq:soulseek:never".to_string(), format!("rel:{RG}")])
        .await;
    assert!(matches!(gone, Err(WantedError::Changed)), "{gone:?}");
    assert_eq!(WantedError::Changed.code(), 70);
}

#[tokio::test]
async fn the_view_hides_names_unless_everyone_and_splits_upcoming_from_recent() {
    let world = FakeWorld::new(DEC_10).await;
    let mut live = group("2026-12-24");
    live.secondary_types = vec!["Live".into()];
    world
        .s
        .lock()
        .groups
        .insert(ARTIST.into(), MbAnswer::Found(vec![live]));
    let wanted = world.wanted();
    wanted
        .watch("sam", ARTIST, Some("Beyonce"), false)
        .await
        .expect("watches");
    wanted.check_artist(ARTIST, 0).await.expect("checks");
    let mine = wanted.view("sam", false, false).await.expect("views");
    assert!(mine["artists"][0].get("user").is_none());
    assert_eq!(mine["artists"][0]["upcoming"][0]["secondaryTypes"][0], "Live");
    assert_eq!(mine["isAdmin"], false);
    let all = wanted.view("admin", true, true).await.expect("views");
    assert_eq!(all["artists"][0]["user"], "sam");
    assert_eq!(all["everyone"], true);
}

#[tokio::test]
async fn auto_get_waits_for_a_confirmed_account_and_off_removes_unstarted_requests() {
    let world = FakeWorld::new(DEC_10).await;
    world
        .s
        .lock()
        .groups
        .insert(ARTIST.into(), MbAnswer::Found(vec![group("2026-12-24")]));
    world.s.lock().auto_get_refusal = Some("Adding songs to your library is off for this account.".into());
    let wanted = world.wanted();
    let refused = wanted.watch("kid", ARTIST, Some("Beyonce"), true).await;
    assert!(matches!(refused, Err(WantedError::NotAllowed(_))));
    world.s.lock().auto_get_refusal = None;
    wanted
        .watch("sam", ARTIST, Some("Beyonce"), true)
        .await
        .expect("watches");
    wanted.check_artist(ARTIST, 0).await.expect("checks");
    assert_eq!(
        state_of(&world, "sam").await,
        Some(WantedState::Waiting),
        "a new album is asked for"
    );
    wanted
        .watch("sam", ARTIST, Some("Beyonce"), false)
        .await
        .expect("turns off");
    assert_eq!(state_of(&world, "sam").await, None);
}

/// What Navidrome answers one person's own sign-in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Has {
    It,
    Not,
    /// A failed or unreadable answer.
    NoAnswer,
    /// Navidrome refused the sign-in.
    Refused,
    /// Never answers (a hung Navidrome).
    Hangs,
}

/// Navidrome asked as one person; counts the asks.
struct FakePerson {
    user: String,
    has: Has,
    asks: std::sync::atomic::AtomicUsize,
}

impl FakePerson {
    fn new(user: &str, has: Has) -> std::sync::Arc<FakePerson> {
        std::sync::Arc::new(FakePerson {
            user: user.into(),
            has,
            asks: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

#[async_trait::async_trait]
impl PersonSearch for FakePerson {
    fn user(&self) -> &str {
        &self.user
    }

    async fn album_here(&self, _artist: &str, _title: &str, _year: i32) -> HereAnswer {
        self.asks.fetch_add(1, Ordering::SeqCst);
        match self.has {
            Has::It => HereAnswer::Here,
            Has::Not => HereAnswer::NotHere,
            Has::NoAnswer => HereAnswer::Unknown,
            Has::Refused => HereAnswer::Refused,
            Has::Hangs => std::future::pending().await,
        }
    }
}

/// Two music folders: the worker's scan account can never say "here" for one person.
async fn two_folder_world() -> std::sync::Arc<FakeWorld> {
    let world = world_with_release("2026-12-01").await;
    world.s.lock().ask_as_person = true;
    world
}

#[tokio::test]
async fn a_persons_own_request_for_an_album_they_have_settles_here_with_no_download() {
    let world = two_folder_world().await;
    let sam = FakePerson::new("sam", Has::It);
    world
        .wanted()
        .as_person(sam.clone())
        .request_release("sam", RG)
        .await
        .expect("asks");
    let row = request_of(&world, "sam").await;
    assert_eq!(row.state, WantedState::Here);
    assert!(row.ask_person_utc.is_none());
    assert_eq!(sam.asks.load(Ordering::SeqCst), 1, "one search, as sam");
    assert!(world.s.lock().holds.is_empty(), "nothing downloads a second copy");
}

#[tokio::test]
async fn a_persons_own_request_for_a_missing_album_downloads_at_once() {
    let world = two_folder_world().await;
    world
        .wanted()
        .as_person(FakePerson::new("sam", Has::Not))
        .request_release("sam", RG)
        .await
        .expect("asks");
    let row = request_of(&world, "sam").await;
    assert_eq!(row.state, WantedState::Getting);
    assert!(row.ask_person_utc.is_none());
    assert_eq!(world.s.lock().holds.len(), 1, "the download starts");
}

#[tokio::test(start_paused = true)]
async fn a_person_search_that_hangs_holds_the_request_for_their_next_call() {
    let world = two_folder_world().await;
    world
        .wanted()
        .as_person(FakePerson::new("sam", Has::Hangs))
        .request_release("sam", RG)
        .await
        .expect("asks");
    let row = request_of(&world, "sam").await;
    assert_eq!(row.state, WantedState::Waiting, "given up after PERSON_WAIT");
    assert!(row.ask_person_utc.is_some());
    assert!(world.s.lock().holds.is_empty());
}

#[tokio::test]
async fn a_worker_flagged_request_waits_without_a_download_until_the_persons_next_call() {
    let world = two_folder_world().await;
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    wanted.advance_all().await.expect("moves");
    let held = request_of(&world, "sam").await;
    assert_eq!(held.state, WantedState::Waiting, "never here from the worker");
    assert!(held.ask_person_utc.is_some(), "left to sam's next call");
    assert!(world.s.lock().holds.is_empty(), "nothing downloads meanwhile");
    assert!(
        world.person_asks.take_due("sam", 0).is_some(),
        "the in-memory check sees sam"
    );

    let alex = FakePerson::new("alex", Has::It);
    assert_eq!(
        wanted.settle_as_person(alex.clone()).await.expect("settles").here,
        0
    );
    assert_eq!(
        alex.asks.load(Ordering::SeqCst),
        0,
        "another person's call asks nothing about sam's request"
    );
    let unreadable = wanted
        .settle_as_person(FakePerson::new("sam", Has::NoAnswer))
        .await
        .expect("settles");
    assert_eq!(
        unreadable,
        PersonSettle {
            here: 0,
            refused: false
        }
    );
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Waiting));
    assert!(world.s.lock().holds.is_empty());
    let refused = wanted
        .settle_as_person(FakePerson::new("sam", Has::Refused))
        .await
        .expect("settles");
    assert!(refused.refused, "a refused sign-in gives the turn back");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Waiting));

    let settled = wanted
        .settle_as_person(FakePerson::new("sam", Has::It))
        .await
        .expect("settles");
    assert_eq!(
        settled,
        PersonSettle {
            here: 1,
            refused: false
        }
    );
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Here));
    assert!(world.s.lock().holds.is_empty());
    assert!(
        world.person_asks.take_due("sam", 120_000).is_none(),
        "nothing left to ask"
    );
}

#[tokio::test]
async fn a_flagged_request_the_person_lacks_downloads_after_their_call() {
    let world = two_folder_world().await;
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    let sam = FakePerson::new("sam", Has::Not);
    wanted.settle_as_person(sam.clone()).await.expect("settles");
    let row = request_of(&world, "sam").await;
    assert_eq!(row.state, WantedState::Getting);
    assert!(row.ask_person_utc.is_none());
    assert_eq!(world.s.lock().holds.len(), 1);
    assert_eq!(
        sam.asks.load(Ordering::SeqCst),
        1,
        "the person's server is asked once per album"
    );
}

#[test]
fn a_persons_asks_settle_at_most_once_a_minute() {
    let asks = PersonAsks::default();
    assert!(asks.take_due("sam", 0).is_none(), "nothing held, nothing asked");
    asks.mark("Sam");
    assert_eq!(asks.take_due("sam", 0), Some(None), "names match without case");
    assert!(asks.take_due("sam", 59_999).is_none());
    assert_eq!(asks.take_due("sam", 61_000), Some(Some(0)), "61 seconds on");
    asks.give_back("sam", Some(0));
    assert_eq!(
        asks.take_due("sam", 61_001),
        Some(Some(0)),
        "a turn given back is due again"
    );
    asks.set_pending("sam", false);
    assert!(asks.take_due("sam", 200_000).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_settle_that_times_out_keeps_the_minute_gap_and_moves_the_request_back() {
    let world = two_folder_world().await;
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    let previous = world.person_asks.take_due("sam", 0).expect("held for sam");
    let settled = wanted
        .settle_as_person(FakePerson::new("sam", Has::Hangs))
        .await
        .expect("settles");
    assert_eq!(
        settled,
        PersonSettle {
            here: 0,
            refused: false
        },
        "given up after PERSON_WAIT"
    );
    world.person_asks.end_settle("sam", previous, settled.refused);
    assert!(
        world.person_asks.take_due("sam", 59_999).is_none(),
        "a slow Navidrome keeps the gap"
    );
    assert!(
        world.person_asks.take_due("sam", 60_000).is_some(),
        "due again a minute on"
    );
    let row = request_of(&world, "sam").await;
    assert_eq!(
        row.ask_person_utc,
        Some(world.now_ms()),
        "moved to the back of the line"
    );
    assert_eq!(row.state, WantedState::Waiting);
    assert!(world.s.lock().holds.is_empty());
}

#[tokio::test]
async fn a_refused_sign_in_gives_the_turn_back_and_notes_nothing() {
    let world = two_folder_world().await;
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    let previous = world.person_asks.take_due("sam", 0).expect("held for sam");
    let settled = wanted
        .settle_as_person(FakePerson::new("sam", Has::Refused))
        .await
        .expect("settles");
    assert!(settled.refused);
    world.person_asks.end_settle("sam", previous, settled.refused);
    assert!(
        world.person_asks.take_due("sam", 1).is_some(),
        "the turn was given back"
    );
    assert_eq!(
        request_of(&world, "sam").await.ask_person_utc,
        Some(0),
        "nothing noted"
    );
}

#[tokio::test]
async fn settling_a_getting_request_here_leaves_its_hold() {
    let world = world_with_release("2026-12-01").await;
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Getting));
    world.s.lock().ask_as_person = true;
    wanted.advance_all().await.expect("moves");
    assert_eq!(
        state_of(&world, "sam").await,
        Some(WantedState::Getting),
        "a download on its way keeps going"
    );
    wanted
        .settle_as_person(FakePerson::new("sam", Has::It))
        .await
        .expect("settles");
    assert_eq!(state_of(&world, "sam").await, Some(WantedState::Here));
    let target = (
        "sam".to_string(),
        "soulseek".to_string(),
        "ext-album-302127".to_string(),
    );
    assert_eq!(world.s.lock().leaves, vec![target], "the hold is let go");
}

#[tokio::test]
async fn a_former_name_is_grouped_for_admins_and_given_to_a_current_account_with_its_holds() {
    let world = world_with_release("2026-12-01").await;
    let wanted = world.wanted();
    wanted.request_release("oldsam", RG).await.expect("asks");
    world.s.lock().known_users = Some(vec!["Sam".into(), "admin".into()]);
    let all = wanted.view("admin", true, true).await.expect("views");
    assert_eq!(all["formerUsers"], serde_json::json!(["oldsam"]));
    assert_eq!(all["accounts"], serde_json::json!(["admin", "Sam"]));
    let mine = wanted.view("sam", false, false).await.expect("views");
    assert!(
        mine.get("formerUsers").is_none(),
        "only an admin's Everyone list names them"
    );
    assert!(matches!(
        wanted.move_user("oldsam", "nobody").await,
        Err(WantedError::Changed)
    ));
    assert!(
        matches!(wanted.move_user("admin", "sam").await, Err(WantedError::Changed)),
        "a current account is not a former name"
    );
    assert_eq!(wanted.move_user("oldsam", "sam").await.expect("moves"), 1);
    assert_eq!(state_of(&world, "oldsam").await, None);
    assert_eq!(
        request_of(&world, "sam").await.username,
        "Sam",
        "written as the account list spells it"
    );
    assert_eq!(state_of(&world, "Sam").await, Some(WantedState::Getting));
    {
        let s = world.s.lock();
        let target = ("soulseek".to_string(), "ext-album-302127".to_string());
        assert!(
            s.holds
                .iter()
                .any(|(u, p, e)| u == "Sam" && (p, e) == (&target.0, &target.1)),
            "the account takes the hold"
        );
        assert!(
            s.leaves
                .iter()
                .any(|(u, p, e)| u == "oldsam" && (p, e) == (&target.0, &target.1)),
            "the old name lets go"
        );
    }
    world.s.lock().known_users = None;
    assert!(
        matches!(
            wanted.move_user("oldsam", "Sam").await,
            Err(WantedError::Refused(_))
        ),
        "an unread list moves nothing"
    );
}

#[tokio::test]
async fn moving_to_a_family_member_cancels_the_old_family_request_and_routes_again() {
    let world = world_with_release("2026-12-01").await;
    let family = Route::Family {
        save_only: false,
        clean_only: false,
        weekly_limit: 3,
        used: 0,
    };
    world.s.lock().routes.insert("oldsam".into(), family.clone());
    let wanted = world.wanted();
    wanted.request_release("oldsam", RG).await.expect("asks");
    let asked = request_of(&world, "oldsam").await;
    assert_eq!(asked.state, WantedState::WaitingApproval);
    let old_id = asked.family_request_id.clone().expect("a Family request");
    {
        let mut s = world.s.lock();
        s.known_users = Some(vec!["Sam".into()]);
        s.routes.insert("Sam".into(), family);
    }
    assert_eq!(wanted.move_user("oldsam", "sam").await.expect("moves"), 1);
    let moved = request_of(&world, "Sam").await;
    assert_eq!(moved.state, WantedState::Waiting, "routed again for Sam");
    assert!(moved.family_request_id.is_none());
    assert_eq!(
        world.s.lock().cancels,
        vec![(old_id.clone(), "oldsam".to_string())]
    );
    assert!(world.wakes.load(Ordering::SeqCst) > 0);
    wanted.advance_all().await.expect("moves");
    let routed = request_of(&world, "Sam").await;
    assert_eq!(routed.state, WantedState::WaitingApproval);
    assert_ne!(
        routed.family_request_id,
        Some(old_id),
        "a new request, asked as Sam"
    );
}

#[tokio::test]
async fn moving_to_a_kid_turns_get_it_automatically_off() {
    let world = FakeWorld::new(DEC_10).await;
    let wanted = world.wanted();
    wanted
        .watch("oldsam", ARTIST, Some("Beyonce"), true)
        .await
        .expect("watches");
    {
        let mut s = world.s.lock();
        s.known_users = Some(vec!["kid".into()]);
        s.auto_get_refusal = Some("Adding songs to your library is off for this account.".into());
    }
    wanted.move_user("oldsam", "kid").await.expect("moves");
    let watches = world
        .store
        .read(|conn| rows::watches_of(conn, Some("kid")))
        .await
        .expect("reads");
    assert_eq!(watches.len(), 1);
    assert!(!watches[0].auto_get, "the kid may not use Get it automatically");
}

#[tokio::test]
async fn a_request_cancelled_during_a_pass_never_starts_a_download() {
    let world = world_with_release("2026-12-01").await;
    world.s.lock().albums.insert("Beyonce".into(), Some(Vec::new()));
    let wanted = world.wanted();
    wanted.request_release("sam", RG).await.expect("asks");
    let copy = request_of(&world, "sam").await;
    wanted.cancel("sam", RG).await.expect("cancels");
    world
        .s
        .lock()
        .albums
        .insert("Beyonce".into(), Some(vec![album("2026-12-01", Some(true))]));
    wanted.advance(&copy).await.expect("advances");
    assert!(
        world.s.lock().holds.is_empty(),
        "nothing downloads for a cancelled request"
    );
    assert_eq!(state_of(&world, "sam").await, None);
}

#[tokio::test]
async fn a_request_cancelled_or_settled_while_here_is_asked_starts_no_download() {
    for race in [HereRace::Cancel, HereRace::Settle] {
        let world = world_with_release("2026-12-01").await;
        world.s.lock().here_race = Some(race);
        world.wanted().request_release("sam", RG).await.expect("asks");
        let left = match race {
            HereRace::Cancel => None,
            HereRace::Settle => Some(WantedState::Here),
        };
        assert_eq!(
            state_of(&world, "sam").await,
            left,
            "{race:?}: the request stays as the other step left it"
        );
        assert!(world.s.lock().holds.is_empty(), "{race:?}: nothing holds");
    }
}

#[tokio::test]
async fn a_request_cancelled_or_settled_as_its_hold_is_placed_lets_the_hold_go() {
    for race in [HereRace::Cancel, HereRace::Settle] {
        let world = world_with_release("2026-12-01").await;
        world.s.lock().hold_race = Some(race);
        world.wanted().request_release("sam", RG).await.expect("asks");
        let left = match race {
            HereRace::Cancel => None,
            HereRace::Settle => Some(WantedState::Here),
        };
        assert_eq!(state_of(&world, "sam").await, left, "{race:?}");
        let s = world.s.lock();
        assert_eq!(
            s.holds.len(),
            1,
            "{race:?}: the hold went out once the match was written"
        );
        assert_eq!(
            s.leaves, s.holds,
            "{race:?}: and was let go once the request moved on"
        );
    }
}

const OTHER_ARTIST: &str = "55555555-5555-5555-5555-555555555555";

#[tokio::test]
async fn a_release_two_watched_artists_share_shows_under_both_in_either_order() {
    for order in [[ARTIST, OTHER_ARTIST], [OTHER_ARTIST, ARTIST]] {
        let world = FakeWorld::new(DEC_10).await;
        {
            let mut s = world.s.lock();
            for artist in [ARTIST, OTHER_ARTIST] {
                s.groups
                    .insert(artist.into(), MbAnswer::Found(vec![group("2026-12-24")]));
            }
        }
        let wanted = world.wanted();
        wanted
            .watch("sam", ARTIST, Some("Beyonce"), false)
            .await
            .expect("watches");
        wanted
            .watch("sam", OTHER_ARTIST, Some("JAY-Z"), false)
            .await
            .expect("watches");
        for artist in order {
            wanted.check_artist(artist, 0).await.expect("checks");
        }
        let mine = wanted.view("sam", false, false).await.expect("views");
        let artists = mine["artists"].as_array().cloned().unwrap_or_default();
        assert_eq!(artists.len(), 2, "both watches show");
        for entry in &artists {
            assert_eq!(
                entry["upcoming"].as_array().map(Vec::len),
                Some(1),
                "{} lists the shared release after checks in the order {order:?}",
                entry["mbid"]
            );
            assert_eq!(entry["upcoming"][0]["rgMbid"], RG);
        }
    }
}
