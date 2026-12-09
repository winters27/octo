//! The release worker on a settable clock: a request through its states, merged ids, busy
//! MusicBrainz, Navidrome's user list, and the standard four (start run, stop token, idle wake;
//! wiring is in `wanted_live_tests`).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::services::fingerprint::music_brainz_client::wanted::{ArtistNow, GroupFact, MbAnswer};
use crate::services::manage::release_worker::*;
use crate::services::manage::wanted::*;
use crate::services::manage::wanted_fake::FakeWorld;
use crate::services::user_data::wanted_store::{self as rows, Origin, Request, WantedState};

const OLD: &str = "11111111-1111-1111-1111-111111111111";
const NEW: &str = "22222222-2222-2222-2222-222222222222";
const RG: &str = "33333333-3333-3333-3333-333333333333";
const RG_MERGED: &str = "44444444-4444-4444-4444-444444444444";
const RG_NEW: &str = "55555555-5555-5555-5555-555555555555";
const RG_GONE: &str = "66666666-6666-6666-6666-666666666666";
const RG_BUSY: &str = "77777777-7777-7777-7777-777777777777";
const RG_LB: &str = "88888888-8888-8888-8888-888888888888";
/// 2026-12-10T00:00:00Z
const DEC_10: i64 = 1_796_860_800_000;
const HOUR: i64 = 3_600_000;

fn group(id: &str, date: &str) -> GroupFact {
    GroupFact {
        id: id.into(),
        title: format!("Record {}", &id[..4]),
        date: date.into(),
        primary_type: "Album".into(),
        secondary_types: Vec::new(),
        first_artist: NEW.into(),
        first_name: "Beyonce".into(),
        credit: "Beyonce".into(),
    }
}

async fn kit() -> (Arc<FakeWorld>, Arc<ReleaseWorker>, Arc<ReleaseWake>) {
    let world = FakeWorld::new(DEC_10).await;
    let wake = ReleaseWake::new();
    let worker = ReleaseWorker::new(world.wanted(), Arc::clone(&wake));
    (world, worker, wake)
}

async fn within<F: Future>(work: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(10), work)
        .await
        .expect("the worker answered in time")
}

async fn request(world: &FakeWorld, user: &str, rg: &str) -> Option<Request> {
    let (user, rg) = (user.to_string(), rg.to_string());
    world
        .store
        .read(move |conn| rows::request(conn, &user, &rg))
        .await
        .expect("reads")
}

async fn seed(world: &FakeWorld, user: &str, rg: &str, artist: &str) {
    let fact = fact_of(
        &group(rg, "2026-11-01"),
        artist,
        true,
        DEC_10,
        rows::SourceKind::MusicBrainz,
    );
    let request = Request::for_fact(user, &fact, Origin::Manual, WantedState::NotOnProviderYet, DEC_10);
    world
        .store
        .write(move |tx| {
            rows::put_source(tx, &fact, true)?;
            rows::insert_request(tx, &request)?;
            Ok(())
        })
        .await
        .expect("seeds");
}

#[tokio::test]
async fn the_worker_walks_requests_through_their_states_by_the_clock() {
    let (world, worker, _wake) = kit().await;
    {
        let mut s = world.s.lock();
        let family = Route::Family {
            save_only: false,
            clean_only: false,
            weekly_limit: 0,
            used: 0,
        };
        s.routes.insert("member".into(), family.clone());
        s.routes.insert("other".into(), family);
        s.group_lookups
            .insert(RG.into(), MbAnswer::Found(group(RG, "2026-12-24")));
    }
    let wanted = world.wanted();
    wanted.request_release("member", RG).await.expect("asks");
    wanted.request_release("other", RG).await.expect("asks");
    worker.pass().await;
    assert_eq!(
        request(&world, "member", RG).await.map(|r| r.state),
        Some(WantedState::Waiting)
    );

    world.set_now(DEC_10 + 15 * 24 * HOUR + 3 * HOUR); // Dec 25, 03:00
    worker.pass().await;
    assert_eq!(
        request(&world, "member", RG).await.map(|r| r.state),
        Some(WantedState::NotOnProviderYet),
        "out, but no store lists it yet"
    );
    assert!(
        world.s.lock().family.is_empty(),
        "nobody is asked to approve before a store has it"
    );

    world.s.lock().albums.insert(
        "Beyonce".into(),
        Some(vec![ProviderAlbum {
            id: "9".into(),
            title: "Record 3333".into(),
            artist: "Beyonce".into(),
            release_date: Some("2026-12-24".into()),
            track_count: 12,
            explicit: None,
        }]),
    );
    world.set_now(DEC_10 + 16 * 24 * HOUR + 3 * HOUR); // Dec 26, 03:00
    worker.pass().await;
    let member = request(&world, "member", RG).await.expect("row");
    assert_eq!(
        member.state,
        WantedState::WaitingApproval,
        "approval asked at the date"
    );
    let member_id = member.family_request_id.expect("family id");
    let other_id = request(&world, "other", RG)
        .await
        .and_then(|r| r.family_request_id)
        .expect("family id");

    {
        let mut s = world.s.lock();
        s.family.get_mut(&member_id).expect("asked").state = FamilyState::Approved;
        let declined = s.family.get_mut(&other_id).expect("asked");
        declined.state = FamilyState::Declined;
        declined.why = "Not this one.".into();
    }
    worker.pass().await;
    assert_eq!(
        request(&world, "member", RG).await.map(|r| r.state),
        Some(WantedState::Getting)
    );
    let other = request(&world, "other", RG).await.expect("row");
    assert_eq!(
        (other.state, other.detail.as_str()),
        (WantedState::Declined, "Not this one.")
    );

    world.s.lock().here.insert(RG.into());
    worker.pass().await;
    assert_eq!(
        request(&world, "member", RG).await.map(|r| r.state),
        Some(WantedState::Here)
    );
}

#[tokio::test]
async fn merged_ids_follow_musicbrainz_and_gone_or_busy_groups_are_told_apart() {
    let (world, worker, _wake) = kit().await;
    {
        let mut s = world.s.lock();
        s.artists_now.insert(
            OLD.into(),
            MbAnswer::Found(ArtistNow {
                mbid: NEW.into(),
                name: "Beyonce".into(),
            }),
        );
        s.groups
            .insert(NEW.into(), MbAnswer::Found(vec![group(RG, "2026-11-01")]));
        let mut merged = group(RG_NEW, "2026-11-01");
        merged.title = "Merged".into();
        s.group_lookups
            .insert(RG_MERGED.into(), MbAnswer::Found(merged.clone()));
        s.group_lookups.insert(RG_NEW.into(), MbAnswer::Found(merged));
        s.group_lookups.insert(RG_GONE.into(), MbAnswer::NotKnown);
        s.group_lookups.insert(RG_BUSY.into(), MbAnswer::Busy);
        s.fresh = Some(vec![FreshRelease {
            rg_mbid: RG_LB.into(),
            title: "Fresh".into(),
            artist_credit: "Beyonce".into(),
            artist_mbids: vec![OLD.into()],
            date: "2026-12-20".into(),
            primary_type: "Album".into(),
            secondary_type: None,
        }]);
    }
    let wanted = world.wanted();
    wanted
        .watch("sam", OLD, Some("Beyonce"), false)
        .await
        .expect("watches");
    wanted
        .watch("sam", NEW, Some("Beyonce"), false)
        .await
        .expect("watches the new id too");
    for rg in [RG_MERGED, RG_GONE, RG_BUSY] {
        seed(&world, "sam", rg, OLD).await;
    }
    worker.pass().await;

    let watches = world
        .store
        .read(|conn| rows::watches_of(conn, Some("sam")))
        .await
        .expect("reads");
    assert_eq!(watches.len(), 1, "the duplicate watch merged");
    assert_eq!(watches[0].mbid, NEW);
    assert!(request(&world, "sam", RG_MERGED).await.is_none());
    assert_eq!(
        request(&world, "sam", RG_NEW).await.map(|r| r.title),
        Some("Merged".into())
    );
    assert_eq!(
        request(&world, "sam", RG_GONE).await.map(|r| r.state),
        Some(WantedState::Dropped)
    );
    let busy = request(&world, "sam", RG_BUSY).await.expect("kept");
    assert_eq!(
        busy.state,
        WantedState::NotOnProviderYet,
        "a busy lookup changes nothing"
    );
    let lb = world
        .store
        .read(|conn| rows::source(conn, RG_LB))
        .await
        .expect("reads")
        .expect("matched through the old id");
    assert_eq!(lb.artist_mbid, NEW);
}

#[tokio::test]
async fn busy_musicbrainz_keeps_everything_and_backs_off_1_5_30_then_tomorrow() {
    let (world, worker, _wake) = kit().await;
    world.s.lock().artists_now.insert(NEW.into(), MbAnswer::Busy);
    world
        .wanted()
        .watch("sam", NEW, Some("Beyonce"), false)
        .await
        .expect("watches");
    seed(&world, "sam", RG, NEW).await;
    let check = |world: Arc<FakeWorld>| async move {
        world
            .store
            .read(|conn| {
                conn.query_row(
                    "SELECT next_utc, fails FROM watched_artist_check WHERE mbid = ?1",
                    [NEW],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )
            })
            .await
            .expect("reads")
    };
    let mut now = DEC_10;
    for (wait, fails) in [(60_000, 1), (5 * 60_000, 2), (30 * 60_000, 3)] {
        worker.pass().await;
        assert_eq!(check(Arc::clone(&world)).await, (now + wait, fails));
        now += wait;
        world.set_now(now);
    }
    worker.pass().await;
    let (next, fails) = check(Arc::clone(&world)).await;
    assert_eq!(fails, 0);
    assert!(next >= next_day_start_ms(now), "then the next day's slot");
    assert!(
        world
            .store
            .read(|conn| rows::source(conn, RG))
            .await
            .expect("reads")
            .is_some()
    );
    assert_eq!(
        request(&world, "sam", RG).await.map(|r| r.state),
        Some(WantedState::NotOnProviderYet)
    );
}

#[tokio::test]
async fn the_prune_keeps_an_unknown_names_rows() {
    let (world, worker, _wake) = kit().await;
    let wanted = world.wanted();
    wanted
        .watch("sam", NEW, Some("Beyonce"), false)
        .await
        .expect("watches");
    wanted
        .watch("alex", NEW, Some("Beyonce"), false)
        .await
        .expect("watches");
    let people = |world: Arc<FakeWorld>| async move {
        let mut users = world.store.read(rows::users).await.expect("reads");
        users.sort();
        users
    };
    worker.pass().await; // no list
    world.s.lock().known_users = Some(Vec::new());
    world.set_now(DEC_10 + 25 * HOUR);
    worker.pass().await; // an empty list
    world.s.lock().known_users = Some(vec!["Sam".into()]);
    world.set_now(DEC_10 + 49 * HOUR);
    worker.pass().await; // alex is no longer listed (a rename, or a removal Octo did not make)
    assert_eq!(
        people(Arc::clone(&world)).await,
        vec!["alex".to_string(), "sam".to_string()],
        "a name the list no longer has keeps its rows for an admin to give on"
    );
    assert!(world.s.lock().leaves.is_empty(), "and its holds");
}

#[tokio::test]
async fn the_worker_moves_what_was_waiting_when_it_started() {
    let (world, worker, _wake) = kit().await;
    world
        .s
        .lock()
        .group_lookups
        .insert(RG.into(), MbAnswer::Found(group(RG, "2026-11-01")));
    seed(&world, "sam", RG, NEW).await;
    world.s.lock().albums.insert(
        "Beyonce".into(),
        Some(vec![ProviderAlbum {
            id: "9".into(),
            title: "Record 3333".into(),
            artist: "Beyonce".into(),
            release_date: Some("2026-11-01".into()),
            track_count: 10,
            explicit: None,
        }]),
    );
    let stop = CancellationToken::new();
    let running = tokio::spawn(Arc::clone(&worker).run(stop.clone()));
    within(worker.wait_passes(1)).await;
    assert_eq!(
        request(&world, "sam", RG).await.map(|r| r.state),
        Some(WantedState::Getting)
    );
    stop.cancel();
    within(running).await.expect("joins").expect("runs");
}

#[tokio::test]
async fn the_worker_stops_on_its_token() {
    let (_world, worker, _wake) = kit().await;
    let stop = CancellationToken::new();
    let running = tokio::spawn(Arc::clone(&worker).run(stop.clone()));
    within(worker.wait_passes(1)).await;
    stop.cancel();
    within(running).await.expect("joins").expect("runs");
}

#[tokio::test]
async fn an_idle_worker_notes_a_finished_download_when_woken() {
    let (world, worker, wake) = kit().await;
    let stop = CancellationToken::new();
    let told = Arc::new(parking_lot::Mutex::new(Vec::<FailureNote>::new()));
    let sink = Arc::clone(&told);
    wake.set_failure_feed(Arc::new(move |notes: Vec<FailureNote>| *sink.lock() = notes));
    let running = tokio::spawn(Arc::clone(&worker).run(stop.clone()));
    let mut seen = within(worker.wait_passes(1)).await;
    wake.push_end(EndNote {
        key: "soulseek:ext-song-1".into(),
        title: "Alien Superstar".into(),
        artist: "Beyonce".into(),
        album: String::new(),
        album_keys: Vec::new(),
        wants: vec![("sam".into(), EndWant::Failed("No copy was found.".into()))],
    });
    // Each round waits for one more pass; a worker that is never woken fails the 10 s guard.
    loop {
        let failures = world
            .store
            .read(|conn| rows::failures_of(conn, Some("sam")))
            .await
            .expect("reads");
        if failures.len() == 1 && !told.lock().is_empty() {
            break;
        }
        seen = within(worker.wait_passes(seen + 1)).await;
    }
    assert_eq!(
        told.lock()[0].key,
        "acq:soulseek:ext-song-1",
        "Needs attention hears the list"
    );
    stop.cancel();
    within(running).await.expect("joins").expect("runs");
}
