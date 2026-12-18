//! Star on arrival (#71): with StarDownloadsForRequester on (off by default), a star
//! from another app on a song Octo found becomes a Navidrome favorite once the song lands, for
//! the person who starred it, signed as them, and only once. A song already owned is favorited
//! whatever it says.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{TimeDelta, TimeZone};
use futures::FutureExt;
use md5::{Digest, Md5};
use octo_core::settings::{AppSettings, SubsonicSettings};

use super::*;
use crate::services::common::test_fakes::until;

type Calls = Arc<Mutex<Vec<(String, IndexMap<String, String>)>>>;

struct Fixture {
    calls: Calls,
    settings: Arc<SettingsStore>,
    already_starred: Arc<AtomicBool>,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture {
            calls: Arc::default(),
            settings: Arc::new(SettingsStore::for_tests(AppSettings {
                subsonic: SubsonicSettings {
                    star_downloads_for_requester: true,
                    ..Default::default()
                },
                ..Default::default()
            })),
            already_starred: Arc::default(),
        }
    }

    fn set_starring(&self, on: bool) {
        self.settings.set(AppSettings {
            subsonic: SubsonicSettings {
                star_downloads_for_requester: on,
                ..Default::default()
            },
            ..Default::default()
        });
    }

    /// The tracker. Each song turns up in Navidrome under its title, lower case: "T1" is nd-t1.
    fn tracker(&self, can_look: bool) -> Arc<AcquisitionTracker> {
        let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
        tracker.configure_watch(|watch| {
            watch.visibility_poll = Duration::from_millis(10);
            if can_look {
                watch.library_lookup = Some(Arc::new(|_, title: String, _| {
                    async move { Ok(Some(format!("nd-{}", title.to_lowercase()))) }.boxed()
                }));
            }
        });
        tracker
    }

    fn stars(&self, tracker: &Arc<AcquisitionTracker>, clock: Clock) -> Arc<StarOnArrival> {
        let stars = StarOnArrival::new(tracker.clone(), None, self.settings.clone(), clock);
        let (calls, starred) = (self.calls.clone(), self.already_starred.clone());
        stars.configure(|seams| {
            seams.visibility_poll = Duration::from_millis(10);
            seams.call = Some(Arc::new(move |endpoint: String, parameters: IndexMap<String, String>| {
                calls.lock().push((endpoint.clone(), parameters.clone()));
                let body = if endpoint == "rest/getSong" {
                    format!(
                        r#"{{"subsonic-response":{{"status":"ok","song":{{"id":"{}","albumId":"al-1"{}}}}}}}"#,
                        parameters["id"],
                        if starred.load(Ordering::SeqCst) {
                            r#","starred":"2026-10-01T10:00:00Z""#
                        } else {
                            ""
                        }
                    )
                } else {
                    r#"{"subsonic-response":{"status":"ok"}}"#.to_string()
                };
                async move { Ok(body.into_bytes()) }.boxed()
            }));
        });
        stars
    }

    fn calls_to(&self, endpoint: &str) -> Vec<IndexMap<String, String>> {
        self.calls
            .lock()
            .iter()
            .filter(|(e, _)| e == endpoint)
            .map(|(_, p)| p.clone())
            .collect()
    }

    fn star_count(&self) -> usize {
        self.calls_to("rest/star").len()
    }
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

fn begin(tracker: &AcquisitionTracker, id: &str, user: &str, artist: Option<&str>, title: Option<&str>) {
    tracker.begin("soulseek", id, Some(id), Some(user), artist, title, None);
}

#[tokio::test]
async fn a_starred_song_is_favorited_for_the_starrer_when_it_arrives() {
    let f = Fixture::new();
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    begin(&tracker, "abc", "alice", Some("Massive Attack"), Some("Teardrop"));
    stars.hold_song("soulseek", "abc", &credential("alice"), Some("alice"));

    tracker.imported(
        "soulseek",
        "abc",
        Some("Massive Attack"),
        Some("Teardrop"),
        Some("/music/teardrop.flac"),
    );

    until(|| f.star_count() == 1).await;
    let calls = f.calls.lock().clone();
    assert_eq!(calls[0].0, "rest/getSong");
    assert_eq!(calls[0].1["id"], "nd-teardrop");
    assert_eq!(calls[0].1["u"], "alice");
    let star = &f.calls_to("rest/star")[0];
    assert_eq!(star["id"], "nd-teardrop");
    assert_eq!(star["u"], "alice");
    assert_eq!(star["t"], "token-alice");
    assert_eq!(star["s"], "salt-alice");
    assert_eq!(stars.held(), 0);
}

#[tokio::test]
async fn each_starrer_gets_their_own_favorite() {
    let f = Fixture::new();
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    begin(&tracker, "abc", "alice", Some("A"), Some("Song"));
    begin(&tracker, "abc", "bob", Some("A"), Some("Song"));
    stars.hold_song("soulseek", "abc", &credential("alice"), Some("alice"));
    stars.hold_song("soulseek", "abc", &credential("bob"), Some("bob"));

    tracker.imported(
        "soulseek",
        "abc",
        Some("A"),
        Some("Song"),
        Some("/music/song.flac"),
    );

    until(|| f.star_count() == 2).await;
    let mut users: Vec<String> = f.calls_to("rest/star").iter().map(|c| c["u"].clone()).collect();
    users.sort();
    assert_eq!(users, ["alice", "bob"]);
    assert!(f.calls_to("rest/star").iter().all(|c| c["id"] == "nd-song"));
}

#[tokio::test]
async fn a_failed_download_drops_the_hold_without_a_call() {
    let f = Fixture::new();
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    begin(&tracker, "abc", "alice", None, None);
    stars.hold_song("soulseek", "abc", &credential("alice"), Some("alice"));

    tracker.fail("soulseek", "abc", Some("No source had it"));

    assert_eq!(stars.held(), 0);
    assert!(f.calls.lock().is_empty());
}

#[tokio::test]
async fn a_song_navidrome_never_shows_is_not_favorited() {
    let f = Fixture::new();
    let tracker = f.tracker(false);
    let stars = f.stars(&tracker, Clock::system());
    begin(&tracker, "abc", "alice", None, None);
    stars.hold_song("soulseek", "abc", &credential("alice"), Some("alice"));

    tracker.imported(
        "soulseek",
        "abc",
        Some("A"),
        Some("Song"),
        Some("/music/song.flac"),
    );

    assert_eq!(stars.held(), 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(f.calls.lock().is_empty());
}

fn start_album(tracker: &AcquisitionTracker, stars: &StarOnArrival) {
    tracker.begin_album("soulseek", "alb", Some("alice"));
    stars.hold_album("soulseek", "alb", &credential("alice"), Some("alice"));
    tracker.announce(
        "soulseek",
        Some("alb"),
        None,
        &[
            (
                "t1".into(),
                Some("Air".into()),
                Some("T1".into()),
                Some("Moon Safari".into()),
            ),
            (
                "t2".into(),
                Some("Air".into()),
                Some("T2".into()),
                Some("Moon Safari".into()),
            ),
        ],
    );
}

#[tokio::test]
async fn an_album_star_favorites_the_album_once() {
    let f = Fixture::new();
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    start_album(&tracker, &stars);

    tracker.imported("soulseek", "t1", Some("Air"), Some("T1"), Some("/music/t1.flac"));
    tracker.imported("soulseek", "t2", Some("Air"), Some("T2"), Some("/music/t2.flac"));

    until(|| f.star_count() == 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let all = f.calls_to("rest/star");
    assert_eq!(all.len(), 1);
    assert_eq!(all[0]["albumId"], "al-1");
    assert!(!all[0].contains_key("id"));
    assert_eq!(all[0]["u"], "alice");
    assert_eq!(stars.held(), 0);
}

#[tokio::test]
async fn an_album_hold_survives_a_failed_track() {
    let f = Fixture::new();
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    start_album(&tracker, &stars);

    tracker.fail("soulseek", "t1", Some("No source had it"));
    assert_eq!(stars.held(), 1);
    tracker.imported("soulseek", "t2", Some("Air"), Some("T2"), Some("/music/t2.flac"));

    until(|| f.star_count() == 1).await;
    assert_eq!(f.calls_to("rest/star")[0]["albumId"], "al-1");
}

#[tokio::test]
async fn setting_off_at_arrival_stars_nothing() {
    let f = Fixture::new();
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    begin(&tracker, "abc", "alice", None, None);
    stars.hold_song("soulseek", "abc", &credential("alice"), Some("alice"));
    f.set_starring(false);

    tracker.imported(
        "soulseek",
        "abc",
        Some("A"),
        Some("Song"),
        Some("/music/song.flac"),
    );

    until(|| stars.held() == 0).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(f.calls.lock().is_empty());
}

#[tokio::test]
async fn the_default_is_that_a_download_is_not_favorited() {
    assert!(!SubsonicSettings::default().star_downloads_for_requester);
    let f = Fixture::new();
    let tracker = f.tracker(true);
    f.settings.set(AppSettings::default());
    let stars = f.stars(&tracker, Clock::system());
    begin(&tracker, "abc", "alice", None, None);
    stars.hold_song("soulseek", "abc", &credential("alice"), Some("alice"));

    tracker.imported(
        "soulseek",
        "abc",
        Some("A"),
        Some("Song"),
        Some("/music/song.flac"),
    );

    until(|| stars.held() == 0).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(f.calls.lock().is_empty());
}

#[tokio::test]
async fn a_song_already_owned_is_favorited_with_the_setting_off() {
    let f = Fixture::new();
    let tracker = f.tracker(true);
    f.set_starring(false);
    let stars = f.stars(&tracker, Clock::system());
    begin(&tracker, "abc", "alice", None, None);
    stars.hold_song("soulseek", "abc", &credential("alice"), Some("alice"));

    assert!(stars.favorite_owned(
        "soulseek",
        "abc",
        Some("nd-owned"),
        "A",
        "Song",
        "/music/song.flac"
    ));

    until(|| f.star_count() == 1).await;
    assert_eq!(f.calls_to("rest/star")[0]["id"], "nd-owned");
    assert_eq!(stars.held(), 0);
}

#[tokio::test]
async fn an_owned_song_from_octos_own_apps_is_not_favorited() {
    let f = Fixture::new();
    let stars = f.stars(&f.tracker(true), Clock::system());
    assert!(!stars.favorite_owned(
        "soulseek",
        "abc",
        Some("nd-owned"),
        "A",
        "Song",
        "/music/song.flac"
    ));
    assert!(f.calls.lock().is_empty());
}

#[tokio::test]
async fn already_a_favorite_is_left_alone() {
    let f = Fixture::new();
    f.already_starred.store(true, Ordering::SeqCst);
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    begin(&tracker, "abc", "alice", None, None);
    stars.hold_song("soulseek", "abc", &credential("alice"), Some("alice"));

    tracker.imported(
        "soulseek",
        "abc",
        Some("A"),
        Some("Song"),
        Some("/music/song.flac"),
    );

    until(|| f.calls_to("rest/getSong").len() == 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(f.calls_to("rest/star").is_empty());
}

#[tokio::test]
async fn holds_expire_after_a_day() {
    let f = Fixture::new();
    let now = Arc::new(Mutex::new(Utc.with_ymd_and_hms(2026, 10, 2, 18, 0, 0).unwrap()));
    let read = now.clone();
    let stars = f.stars(&f.tracker(true), Clock::new(move || *read.lock()));
    stars.hold_song("soulseek", "old", &credential("alice"), Some("alice"));

    *now.lock() += TimeDelta::hours(25);
    stars.hold_song("soulseek", "new", &credential("alice"), Some("alice"));

    assert_eq!(stars.held(), 1);
}

#[test]
fn is_octo_app() {
    let cases = [
        (Some("Octo"), true),
        (Some("octo"), true),
        (Some(" Octo "), true),
        (Some("OctoWeb"), true),
        (Some("octoweb"), true),
        (Some("octo-android"), false),
        (Some("Symfonium"), false),
        (None, false),
    ];
    for (client, expected) in cases {
        assert_eq!(StarOnArrival::is_octo_app(client), expected, "{client:?}");
    }
}

#[tokio::test]
async fn star_when_visible_favorites_the_replacement() {
    let f = Fixture::new();
    let stars = f.stars(&f.tracker(true), Clock::system());
    stars.configure(|seams| {
        seams.library_lookup = Some(Arc::new(|_, _, _| {
            async { Ok(Some("nd-new".to_string())) }.boxed()
        }));
    });

    stars.star_when_visible(
        &credential("alice"),
        "alice",
        "Air",
        "La Femme d'Argent",
        "/music/femme.flac",
    );

    until(|| f.star_count() == 1).await;
    let star = &f.calls_to("rest/star")[0];
    assert_eq!(star["id"], "nd-new");
    assert_eq!(star["u"], "alice");
}

#[tokio::test]
async fn a_password_is_never_held_only_a_token_made_from_it() {
    for sent in ["s3cret", "enc:733363726574"] {
        let f = Fixture::new();
        let tracker = f.tracker(true);
        let stars = f.stars(&tracker, Clock::system());
        begin(&tracker, "abc", "alice", None, None);
        let pairs: Vec<(String, String)> = vec![
            ("u".into(), "alice".into()),
            ("p".into(), sent.into()),
            ("c".into(), "Symfonium".into()),
        ];
        let credential = SubsonicCredential::from(pairs.iter().map(|(k, v)| (k, v))).expect("a sign-in");
        stars.hold_song("soulseek", "abc", &credential, Some("alice"));

        tracker.imported(
            "soulseek",
            "abc",
            Some("A"),
            Some("Song"),
            Some("/music/song.flac"),
        );

        until(|| f.star_count() == 1).await;
        for (_, parameters) in f.calls.lock().iter() {
            assert!(!parameters.contains_key("p"), "{sent}");
            assert_eq!(parameters["u"], "alice");
            let salt = &parameters["s"];
            assert!(
                salt.len() == 12
                    && salt
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "{salt}"
            );
            let expected = hex::encode(Md5::digest(format!("s3cret{salt}").as_bytes()));
            assert_eq!(parameters["t"], expected, "{sent}");
        }
    }
}

#[test]
fn without_password_leaves_a_token_sign_in_as_it_is() {
    let credential = credential("alice");
    assert_eq!(credential.without_password(), credential);
}

// ---- sign-in keys, song facts and unsubscribing ------------------------------------------

/// An API key names nobody, so its fingerprint stands in; a second star from the same person
/// replaces the first.
#[test]
fn an_api_key_is_named_by_its_fingerprint_and_one_star_each() {
    let f = Fixture::new();
    let stars = f.stars(&f.tracker(true), Clock::system());
    let pairs: Vec<(String, String)> = vec![("apiKey".into(), "bob-key".into())];
    let key = SubsonicCredential::from(pairs.iter().map(|(k, v)| (k, v))).expect("a sign-in");
    stars.hold_song("soulseek", "abc", &key, None);
    stars.hold_song("soulseek", "abc", &credential("alice"), Some("alice"));
    stars.hold_song("soulseek", "abc", &credential("ALICE"), Some("ALICE"));
    assert_eq!(stars.held(), 2);
    let holds = stars.holds.lock();
    assert_eq!(holds.songs[0].who, format!("API key {}", &key.fingerprint()[..8]));
    assert_eq!(holds.songs[1].who, "ALICE");
}

/// What `getSong` says: a body that is not JSON is nothing, a node that is not an object fails.
#[test]
fn song_facts_reads_starred_and_the_album() {
    assert_eq!(song_facts(b"not json").expect("no answer"), None);
    assert_eq!(song_facts(br#"{"subsonic-response":{}}"#).expect("no song"), None);
    assert_eq!(
        song_facts(br#"{"subsonic-response":{"song":{"starred":"2026","albumId":"al"}}}"#).expect("read"),
        Some(SongFacts {
            starred: true,
            album_id: Some("al".into())
        })
    );
    assert!(song_facts(b"[]").is_err());
}

/// Dropping the last handle stops listening.
#[tokio::test]
async fn dropping_it_stops_listening() {
    let f = Fixture::new();
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    begin(&tracker, "abc", "alice", None, None);
    stars.hold_song("soulseek", "abc", &credential("alice"), Some("alice"));
    drop(stars);
    tracker.imported(
        "soulseek",
        "abc",
        Some("A"),
        Some("Song"),
        Some("/music/song.flac"),
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(f.calls.lock().is_empty());
}

/// A member's heart that joined a download landing in a shared library they cannot see: the
/// favorite goes on their own pool copy, signed as them, never on the shared song.
#[tokio::test]
async fn the_member_heart_stars_their_own_linked_song() {
    use crate::services::family::test_support::{World, member, navidrome_with_songs, song_row, write_file};
    use crate::services::family::{FamilyPlacement, SharedLibraries};
    use octo_core::family::abilities::Preset;

    let f = Fixture::new();
    let world = World::new(None);
    let mut alex = member("alex", Preset::Member, 3);
    alex.shared_libraries = SharedLibraries::Ids(vec![2]);
    world.family.upsert_member(alex);
    let relative = "Artist/Album/1.flac";
    let navidrome = navidrome_with_songs(serde_json::json!([
        song_row("shared-1", 1, &world.music(), relative, 10),
        song_row("alex-1", 3, &format!("{}/alex", world.members()), relative, 10),
    ]))
    .await;
    world.point_at(&navidrome.uri());
    world.index.refresh().await.expect("read");
    let shared = format!("{}/{relative}", world.music());
    write_file(&shared, 10);
    // As the worker settles the owner's download that Alex's heart joined.
    world
        .pool
        .settle(&shared, &["alex".to_string()], true, Some("test:1"))
        .await;

    // Navidrome shows the download as the shared library's song.
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    tracker.configure_watch(|watch| {
        watch.visibility_poll = Duration::from_millis(10);
        watch.library_lookup = Some(Arc::new(|_, _, _| {
            async { Ok(Some("shared-1".to_string())) }.boxed()
        }));
    });
    // As the app installs it: a member who cannot see the shared library still has their own copy.
    tracker.use_visibility(member_visibility(world.pool.clone()));
    let stars = f.stars(&tracker, Clock::system());
    stars.use_member_copies(world.pool.clone());
    tracker.begin(
        "test",
        "1",
        Some("1"),
        Some("alex"),
        Some("Artist"),
        Some("Song"),
        None,
    );
    stars.hold_song("test", "1", &credential("alex"), Some("alex"));
    tracker.imported("test", "1", Some("Artist"), Some("Song"), Some(&shared));

    until(|| f.star_count() == 1).await;
    let star = &f.calls_to("rest/star")[0];
    assert_eq!(star["id"], "alex-1", "their own linked song");
    assert_eq!(star["u"], "alex");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.star_count(), 1, "the shared song is never starred");
}

/// A heart whose download finds the file already in the library (fetched before, under this
/// outside id) is a heart on a song you have: a favorite even with the setting off.
#[tokio::test]
async fn a_song_already_in_the_folder_is_favorited_with_the_setting_off() {
    let f = Fixture::new();
    f.set_starring(false);
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    begin(&tracker, "abc", "alice", Some("Massive Attack"), Some("Teardrop"));
    stars.hold_starred_song("soulseek", "abc", "ext-abc", &credential("alice"), Some("alice"));

    tracker.already_in_library(
        "soulseek",
        "abc",
        Some("Massive Attack"),
        Some("Teardrop"),
        Some("/music/teardrop.flac"),
    );

    until(|| f.star_count() == 1).await;
    assert_eq!(f.calls_to("rest/star")[0]["id"], "nd-teardrop");
    until(|| stars.landed_copy("ext-abc", "alice").is_some()).await;
    assert_eq!(
        stars.landed_copy("ext-abc", "alice").as_deref(),
        Some("nd-teardrop")
    );
}

/// A download Navidrome had not shown by the end of the row's own watch is still favorited once
/// it does, rather than dropped.
#[tokio::test]
async fn a_favorite_keeps_looking_after_the_row_stopped_watching() {
    let f = Fixture::new();
    let tracker = f.tracker(false);
    let stars = f.stars(&tracker, Clock::system());
    let looks = Arc::new(Mutex::new(0));
    let counted = looks.clone();
    stars.configure(|seams| {
        seams.library_lookup = Some(Arc::new(move |_, _, _| {
            let mut looks = counted.lock();
            *looks += 1;
            let found = (*looks >= 3).then(|| "nd-late".to_string());
            async move { Ok(found) }.boxed()
        }));
    });
    begin(&tracker, "abc", "alice", Some("A"), Some("Song"));
    stars.hold_starred_song("soulseek", "abc", "ext-abc", &credential("alice"), Some("alice"));

    tracker.imported(
        "soulseek",
        "abc",
        Some("A"),
        Some("Song"),
        Some("/music/song.flac"),
    );

    until(|| f.star_count() == 1).await;
    assert_eq!(f.calls_to("rest/star")[0]["id"], "nd-late");
    assert_eq!(*looks.lock(), 3);
    until(|| stars.landed_copy("ext-abc", "alice").is_some()).await;
}

/// With the setting off a waiting heart is not listed as a favorite; on, it is, for its own
/// starrer only; a landed one reads as a favorite until it is taken back, by either id.
#[tokio::test]
async fn marks_follow_the_setting_and_the_landing() {
    let f = Fixture::new();
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    stars.hold_starred_song("soulseek", "abc", "ext-abc", &credential("alice"), Some("alice"));

    assert!(stars.marks_anyone());
    let marked: Vec<String> = stars.marks("alice").into_iter().map(|(id, _)| id).collect();
    assert_eq!(marked, ["ext-abc"]);
    assert!(stars.marks("bob").is_empty());

    f.set_starring(false);
    assert!(stars.marks("alice").is_empty());
    assert!(stars.waiting_songs("alice").is_empty());
    assert!(!stars.marks_anyone());

    stars.remember_landed("ext-abc", "nd-abc", "alice");
    assert!(stars.marks_anyone());
    let marked: Vec<String> = stars.marks("alice").into_iter().map(|(id, _)| id).collect();
    assert_eq!(marked, ["ext-abc"]);
    stars.forget_landed(&["nd-abc"], "bob");
    assert!(stars.landed_copy("ext-abc", "alice").is_some());
    stars.forget_landed(&["nd-abc"], "alice");
    assert!(stars.landed_copy("ext-abc", "alice").is_none());

    stars.remember_landed("ext-abc", "nd-abc", "alice");
    stars.forget_landed(&["ext-abc"], "Alice");
    assert!(!stars.has_landed());
}

/// A landed favorite is remembered for a day, like a hold.
#[tokio::test]
async fn a_landed_favorite_is_remembered_for_a_day() {
    let f = Fixture::new();
    let now = Arc::new(Mutex::new(Utc.with_ymd_and_hms(2026, 10, 14, 18, 0, 0).unwrap()));
    let read = now.clone();
    let stars = f.stars(&f.tracker(true), Clock::new(move || *read.lock()));
    stars.remember_landed("ext-abc", "nd-abc", "alice");

    *now.lock() += TimeDelta::hours(23);
    assert!(stars.landed_copy("ext-abc", "alice").is_some());
    *now.lock() += TimeDelta::hours(2);
    assert!(stars.landed_copy("ext-abc", "alice").is_none());
}

#[tokio::test]
async fn a_waiting_star_names_its_person_and_an_albums_can_be_released() {
    let fixture = Fixture::new();
    let tracker = fixture.tracker(false);
    let stars = fixture.stars(&tracker, Clock::system());
    stars.hold_song("soulseek", "help", &credential("alice"), Some("alice"));
    stars.hold_album("soulseek", "alb", &credential("alice"), Some("alice"));

    assert!(stars.names_song("Soulseek", "help", " ALICE "));
    assert!(!stars.names_song("soulseek", "help", "bob"));
    assert!(stars.holds_album("soulseek", "alb"));
    assert!(stars.names_album("soulseek", "alb", "alice"));
    assert!(!stars.names_album("soulseek", "alb", "bob"));

    assert!(!stars.release_album("soulseek", "alb", "bob"));
    assert!(stars.release_album("soulseek", "alb", "alice"));
    assert!(!stars.holds_album("soulseek", "alb"));
    assert!(
        stars.names_song("soulseek", "help", "alice"),
        "a song's star is not an album's"
    );
}

/// The owner and Alex both wait for a favorite of one song. Alex's own chain lands his copy in his
/// library first: only Alex is starred, and the owner's favorite keeps waiting. When the owner's
/// copy lands in the shared library, the owner is starred there, once (not forever waiting).
#[tokio::test]
async fn a_members_copy_landing_never_uses_up_the_owners_waiting_favorite() {
    use crate::services::family::SharedLibraries;
    use crate::services::family::test_support::{World, member, navidrome_with_songs, song_row, write_file};
    use octo_core::family::abilities::Preset;

    let f = Fixture::new();
    let world = World::new(None);
    let mut alex = member("alex", Preset::Member, 3);
    alex.shared_libraries = SharedLibraries::Ids(vec![2]);
    world.family.upsert_member(alex);
    let relative = "Artist/Album/1.flac";
    let members = world.members();
    let navidrome = navidrome_with_songs(serde_json::json!([
        song_row("shared-1", 1, &world.music(), relative, 10),
        song_row("alex-1", 3, &format!("{members}/alex"), relative, 10),
    ]))
    .await;
    world.point_at(&navidrome.uri());
    world.index.refresh().await.expect("read");
    let alex_copy = format!("{members}/alex/{relative}");
    let shared_copy = format!("{}/{relative}", world.music());
    write_file(&alex_copy, 10);
    write_file(&shared_copy, 10);

    // Navidrome shows each copy in its own library.
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let alex_root = format!("{members}/alex/");
    tracker.configure_watch(move |watch| {
        watch.visibility_poll = Duration::from_millis(10);
        watch.library_lookup = Some(Arc::new(move |_: String, _: String, path: String| {
            let id = if path.starts_with(&alex_root) {
                "alex-1"
            } else {
                "shared-1"
            };
            async move { Ok(Some(id.to_string())) }.boxed()
        }));
    });
    tracker.use_visibility(member_visibility(world.pool.clone()));
    let stars = f.stars(&tracker, Clock::system());
    stars.use_member_copies(world.pool.clone());
    for user in ["winters", "alex"] {
        tracker.begin(
            "test",
            "1",
            Some("1"),
            Some(user),
            Some("Artist"),
            Some("Song"),
            None,
        );
        stars.hold_song("test", "1", &credential(user), Some(user));
    }
    let starred_for = |user: &str| -> Vec<String> {
        f.calls_to("rest/star")
            .iter()
            .filter(|call| call["u"] == user)
            .map(|call| call["id"].clone())
            .collect()
    };

    tracker.imported("test", "1", Some("Artist"), Some("Song"), Some(&alex_copy));
    until(|| !starred_for("alex").is_empty()).await;
    assert!(starred_for("winters").is_empty(), "{:?}", starred_for("winters"));

    assert_eq!(starred_for("alex"), ["alex-1"]);
    tracker.imported("test", "1", Some("Artist"), Some("Song"), Some(&shared_copy));
    until(|| !starred_for("winters").is_empty()).await;
    assert_eq!(starred_for("winters"), ["shared-1"]);
    assert_eq!(
        starred_for("alex"),
        ["alex-1"],
        "the owner's copy stars nobody else"
    );
    assert_eq!(
        tracker.landed_library_id_for("test", "1", "winters").as_deref(),
        Some("shared-1")
    );
}

/// A favorite that waits for Navidrome past the row's own watch finds the song in a library its
/// person does not see: it is not starred there, and it keeps waiting for their own copy.
#[tokio::test]
async fn a_slow_favorite_never_stars_a_copy_in_a_library_its_person_cannot_see() {
    use crate::services::family::SharedLibraries;
    use crate::services::family::test_support::{World, member, navidrome_with_songs, song_row, write_file};
    use octo_core::family::abilities::Preset;

    let f = Fixture::new();
    let world = World::new(None);
    let mut alex = member("alex", Preset::Member, 3);
    alex.shared_libraries = SharedLibraries::Ids(vec![]);
    world.family.upsert_member(alex);
    let relative = "Artist/Album/1.flac";
    let navidrome = navidrome_with_songs(serde_json::json!([song_row(
        "shared-1",
        1,
        &world.music(),
        relative,
        10
    )]))
    .await;
    world.point_at(&navidrome.uri());
    world.index.refresh().await.expect("read");
    let shared_copy = format!("{}/{relative}", world.music());
    write_file(&shared_copy, 10);

    // The row's own watch never finds it; the favorite's own does, in the shared library.
    let tracker = f.tracker(false);
    let stars = f.stars(&tracker, Clock::system());
    stars.use_member_copies(world.pool.clone());
    let looked: Arc<AtomicBool> = Arc::default();
    let found = looked.clone();
    stars.configure(|seams| {
        seams.library_lookup = Some(Arc::new(move |_, _, _| {
            found.store(true, Ordering::SeqCst);
            async { Ok(Some("shared-1".to_string())) }.boxed()
        }));
    });
    tracker.begin(
        "test",
        "1",
        Some("1"),
        Some("alex"),
        Some("Artist"),
        Some("Song"),
        None,
    );
    stars.hold_song("test", "1", &credential("alex"), Some("alex"));

    tracker.imported("test", "1", Some("Artist"), Some("Song"), Some(&shared_copy));

    until(|| looked.load(Ordering::SeqCst)).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert_eq!(f.star_count(), 0, "never starred on a copy they cannot see");
}

/// A kept favorite whose first Navidrome star call fails keeps its held sign-in and song id for
/// the next retry.
#[tokio::test]
async fn a_failed_kept_favorite_retains_the_held_sign_in_and_song_id_for_retry() {
    use std::sync::atomic::AtomicUsize;

    use crate::services::lidarr::{KeptAlbum, KeptKind};

    let f = Fixture::new();
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_call = attempts.clone();
    stars.configure(|seams| {
        seams.call = Some(Arc::new(move |endpoint, params| {
            let attempts = attempts_call.clone();
            async move {
                if endpoint == "rest/getSong" {
                    return Ok(
                        br#"{"subsonic-response":{"status":"ok","song":{"id":"nd-1","albumId":"al-1"}}}"#
                            .to_vec(),
                    );
                }
                if endpoint == "rest/star" && params.get("id").map(String::as_str) == Some("nd-1") {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Ok(br#"{"subsonic-response":{"status":"failed"}}"#.to_vec());
                    }
                    return Ok(br#"{"subsonic-response":{"status":"ok"}}"#.to_vec());
                }
                Ok(br#"{"subsonic-response":{"status":"ok"}}"#.to_vec())
            }
            .boxed()
        }));
    });

    stars.hold_song("soulseek", "song-ext", &credential("alice"), Some("alice"));
    stars.keep(KeptKind::Song, "soulseek", "song-ext", "alice");
    let heart = KeptAlbum {
        provider: "soulseek".into(),
        external_id: "song-ext".into(),
        kind: KeptKind::Song,
        ..Default::default()
    };

    assert_eq!(stars.give(&heart, "alice", "nd-1", None).await, Some(false));
    assert_eq!(stars.give(&heart, "alice", "nd-1", None).await, Some(true));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn added_hold_skips_starring_when_setting_turned_off_before_landing_or_kept() {
    use crate::services::lidarr::{KeptAlbum, KeptKind};

    let f = Fixture::new();
    let tracker = f.tracker(true);
    let stars = f.stars(&tracker, Clock::system());
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            star_downloads_for_requester: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    let live_stars = StarOnArrival::new(tracker.clone(), None, settings.clone(), Clock::system());
    let called = Arc::new(Mutex::new(Vec::<String>::new()));
    let called_in = called.clone();
    live_stars.configure(|seams| {
        seams.call = Some(Arc::new(move |endpoint, params| {
            let called = called_in.clone();
            async move {
                if endpoint == "rest/getSong" {
                    return Ok(
                        br#"{"subsonic-response":{"status":"ok","song":{"id":"nd-1","albumId":"al-1"}}}"#
                            .to_vec(),
                    );
                }
                if endpoint == "rest/star"
                    && let Some(id) = params.get("id").or_else(|| params.get("albumId"))
                {
                    called.lock().push(id.clone());
                }
                Ok(br#"{"subsonic-response":{"status":"ok"}}"#.to_vec())
            }
            .boxed()
        }));
    });

    // Added hold while ON, then toggled OFF before favorite_owned / Lidarr kept.
    live_stars.hold_added_song(
        "soulseek",
        "owned-add",
        "ext-1",
        &credential("alice"),
        Some("alice"),
    );
    live_stars.hold_added_song(
        "soulseek",
        "kept-add",
        "ext-2",
        &credential("alice"),
        Some("alice"),
    );
    live_stars.keep(KeptKind::Song, "soulseek", "kept-add", "alice");
    live_stars.hold_added_song(
        "soulseek",
        "unkept-add",
        "ext-3",
        &credential("alice"),
        Some("alice"),
    );
    live_stars.hold_added_song(
        "soulseek",
        "kept-after-off",
        "ext-4",
        &credential("alice"),
        Some("alice"),
    );

    settings.set(AppSettings::default());
    // Keep called after the setting was turned OFF must still preserve the download_setting_only
    // marker so give(..., Some(sign_in)) does not fall back to starring with the caller credential.
    live_stars.keep(KeptKind::Song, "soulseek", "kept-after-off", "alice");

    assert!(!live_stars.favorite_owned(
        "soulseek",
        "owned-add",
        Some("nd-1"),
        "Artist",
        "Song",
        "/music/a.flac"
    ));
    assert!(!live_stars.wanted(KeptKind::Song, "soulseek", "unkept-add", "alice"));
    let heart = KeptAlbum {
        provider: "soulseek".into(),
        external_id: "kept-add".into(),
        kind: KeptKind::Song,
        ..Default::default()
    };
    assert_eq!(live_stars.give(&heart, "alice", "nd-1", None).await, Some(true));
    let heart_after_off = KeptAlbum {
        provider: "soulseek".into(),
        external_id: "kept-after-off".into(),
        kind: KeptKind::Song,
        ..Default::default()
    };
    assert_eq!(
        live_stars
            .give(&heart_after_off, "alice", "nd-2", Some(&credential("alice")))
            .await,
        Some(true)
    );
    assert!(called.lock().is_empty(), "toggling off suppresses + favorites");

    // An Octo `+` hold after a third-party heart from the same person never downgrades the heart.
    let f2 = Fixture::new();
    let tracker2 = f2.tracker(true);
    let settings2 = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            star_downloads_for_requester: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    let stars2 = StarOnArrival::new(tracker2, None, settings2.clone(), Clock::system());
    let called2 = Arc::new(Mutex::new(Vec::<String>::new()));
    let called2_in = called2.clone();
    stars2.configure(|seams| {
        seams.call = Some(Arc::new(move |endpoint, params| {
            let called = called2_in.clone();
            async move {
                if endpoint == "rest/getSong" {
                    return Ok(br#"{"subsonic-response":{"status":"ok","song":{"id":"nd-9"}}}"#.to_vec());
                }
                if endpoint == "rest/star"
                    && let Some(id) = params.get("id")
                {
                    called.lock().push(id.clone());
                }
                Ok(br#"{"subsonic-response":{"status":"ok"}}"#.to_vec())
            }
            .boxed()
        }));
    });
    stars2.hold_starred_song(
        "soulseek",
        "both",
        "ext-both",
        &credential("alice"),
        Some("alice"),
    );
    stars2.hold_added_song(
        "soulseek",
        "both",
        "ext-both",
        &credential("alice"),
        Some("alice"),
    );
    settings2.set(AppSettings::default());
    assert!(stars2.favorite_owned(
        "soulseek",
        "both",
        Some("nd-9"),
        "Artist",
        "Song",
        "/music/b.flac"
    ));
    until(|| called2.lock().len() == 1).await;
    assert_eq!(*called2.lock(), ["nd-9"]);
    let _ = stars;
}
