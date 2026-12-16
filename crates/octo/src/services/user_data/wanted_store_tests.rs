//! Wanted's rows: the v4 tables, the caps, merged artist and group ids, and account removal.

use std::sync::{Arc, Mutex};

use octo_store::{Schema, Store};

use super::*;
use crate::services::user_data::UserDataService;
use crate::services::user_data::store::{USERDATA_DB, USERDATA_SCHEMA};

const OLD: &str = "11111111-1111-1111-1111-111111111111";
const NEW: &str = "22222222-2222-2222-2222-222222222222";
const RG_OLD: &str = "33333333-3333-3333-3333-333333333333";
const RG_NEW: &str = "44444444-4444-4444-4444-444444444444";

async fn open() -> (tempfile::TempDir, Arc<UserDataService>, Store) {
    let dir = tempfile::tempdir().expect("tempdir");
    let service = UserDataService::new(dir.path(), octo_core::common::Clock::system());
    service.open_store().await.expect("userdata opens");
    let store = service.live_store().expect("userdata is open");
    (dir, service, store)
}

fn fact(rg: &str, artist: &str) -> ReleaseFact {
    ReleaseFact {
        rg_mbid: rg.to_string(),
        artist_mbid: artist.to_string(),
        artist: "Beyonce".to_string(),
        title: "Renaissance".to_string(),
        date: "2026-12-08".to_string(),
        precision: DatePrecision::Day,
        primary_type: "Album".to_string(),
        secondary_types: Vec::new(),
        first_credited: true,
        first_seen_utc: 1,
        checked_utc: 1,
        source: SourceKind::MusicBrainz,
    }
}

#[tokio::test]
async fn v4_creates_the_wanted_tables() {
    let (_dir, _service, store) = open().await;
    let names: Vec<String> = store
        .read(|conn| {
            let mut statement = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
            let rows = statement.query_map([], |row| row.get(0))?;
            rows.collect()
        })
        .await
        .expect("reads");
    for table in [
        "watched_artist",
        "watched_artist_check",
        "wanted_watch_alias",
        "release_source",
        "release_request",
        "wanted_failure",
        "wanted_meta",
    ] {
        assert!(names.iter().any(|n| n == table), "{table} exists");
    }
    assert_eq!(USERDATA_SCHEMA.version, 10);
    assert_eq!(USERDATA_SCHEMA.migrations.last().map(|m| m.to_version), Some(10));
    assert_eq!(USERDATA_SCHEMA.min_reader_version, 1);
}

#[tokio::test]
async fn a_person_watches_at_most_500_artists_and_hears_why() {
    let (_dir, _service, store) = open().await;
    let outcome = store
        .write(|tx| {
            for n in 0..WATCH_CAP {
                let mbid = format!("{n:08}-0000-0000-0000-000000000000");
                assert_eq!(watch(tx, "sam", &mbid, "Someone", false, 1)?, Watched::Added);
            }
            Ok(watch(tx, "sam", NEW, "One more", false, 1)?)
        })
        .await
        .expect("writes");
    assert_eq!(outcome, Watched::Full);
    assert!(WATCH_FULL.contains("500 artists"));
}

#[tokio::test]
async fn a_merged_artist_moves_every_watch_and_merges_a_duplicate() {
    let (_dir, _service, store) = open().await;
    let (sam, alex, alias) = store
        .write(|tx| {
            watch(tx, "sam", OLD, "Beyonce", true, 10)?;
            watch(tx, "sam", NEW, "Beyoncé", false, 5)?;
            watch(tx, "alex", OLD, "Beyonce", false, 7)?;
            put_source(tx, &fact(RG_OLD, OLD), true)?;
            assert_eq!(rekey_artist(tx, OLD, NEW, 99)?, 2);
            Ok((
                watches_of(tx, Some("sam"))?,
                watches_of(tx, Some("alex"))?,
                watched_artist_for(tx, OLD)?,
            ))
        })
        .await
        .expect("writes");
    assert_eq!(sam.len(), 1, "one row once the two ids are one artist");
    assert_eq!(sam[0].mbid, NEW);
    assert!(sam[0].auto_get, "auto-get kept from either row");
    assert_eq!(sam[0].created_utc, 5, "the earlier start is kept");
    assert_eq!(alex[0].mbid, NEW);
    assert_eq!(
        alias.as_deref(),
        Some(NEW),
        "a ListenBrainz release under the old id still matches"
    );
    let moved = store
        .read(|conn| sources_of_artist(conn, NEW))
        .await
        .expect("reads");
    assert_eq!(moved.len(), 1, "the artist's groups follow the new id");
}

#[tokio::test]
async fn a_merged_group_moves_its_request_and_a_row_already_there_wins() {
    let (_dir, _service, store) = open().await;
    let (sam, alex) = store
        .write(|tx| {
            put_source(tx, &fact(RG_OLD, NEW), true)?;
            let mut held =
                Request::for_fact("sam", &fact(RG_OLD, NEW), Origin::Manual, WantedState::Getting, 1);
            held.provider = Some("soulseek".into());
            held.external_id = Some("ext-album".into());
            insert_request(tx, &held)?;
            insert_request(
                tx,
                &Request::for_fact("sam", &fact(RG_NEW, NEW), Origin::Auto, WantedState::Waiting, 1),
            )?;
            insert_request(
                tx,
                &Request::for_fact(
                    "alex",
                    &fact(RG_OLD, NEW),
                    Origin::Manual,
                    WantedState::Waiting,
                    1,
                ),
            )?;
            rekey_group(tx, RG_OLD, RG_NEW)?;
            Ok((requests_of(tx, Some("sam"))?, requests_of(tx, Some("alex"))?))
        })
        .await
        .expect("writes");
    assert_eq!(sam.len(), 1);
    assert_eq!(sam[0].rg_mbid, RG_NEW);
    assert_eq!(
        sam[0].origin,
        Origin::Auto,
        "the row already under the new id wins"
    );
    assert_eq!(
        sam[0].external_id.as_deref(),
        Some("ext-album"),
        "the hold stays known"
    );
    assert_eq!(alex[0].rg_mbid, RG_NEW, "a request with no twin just moves");
}

#[tokio::test]
async fn a_gone_group_drops_requests_but_not_one_already_here() {
    let (_dir, _service, store) = open().await;
    let rows = store
        .write(|tx| {
            put_source(tx, &fact(RG_OLD, NEW), true)?;
            insert_request(
                tx,
                &Request::for_fact("sam", &fact(RG_OLD, NEW), Origin::Manual, WantedState::Waiting, 1),
            )?;
            insert_request(
                tx,
                &Request::for_fact("alex", &fact(RG_OLD, NEW), Origin::Manual, WantedState::Here, 1),
            )?;
            drop_group(tx, RG_OLD, 5)?;
            Ok((
                request(tx, "sam", RG_OLD)?,
                request(tx, "alex", RG_OLD)?,
                source(tx, RG_OLD)?,
            ))
        })
        .await
        .expect("writes");
    assert_eq!(rows.0.map(|r| r.state), Some(WantedState::Dropped));
    assert_eq!(rows.1.map(|r| r.state), Some(WantedState::Here));
    assert!(rows.2.is_none());
}

#[tokio::test]
async fn unwatching_removes_only_automatic_requests_nothing_fetches_yet() {
    let (_dir, _service, store) = open().await;
    let left = store
        .write(|tx| {
            watch(tx, "sam", NEW, "Beyonce", true, 1)?;
            let a = fact(RG_OLD, NEW);
            let b = fact(RG_NEW, NEW);
            let mut c = fact("55555555-5555-5555-5555-555555555555", NEW);
            c.title = "Lemonade".into();
            insert_request(
                tx,
                &Request::for_fact("sam", &a, Origin::Auto, WantedState::Waiting, 1),
            )?;
            insert_request(
                tx,
                &Request::for_fact("sam", &b, Origin::Auto, WantedState::Getting, 1),
            )?;
            insert_request(
                tx,
                &Request::for_fact("sam", &c, Origin::Manual, WantedState::Waiting, 1),
            )?;
            let removed = unwatch(tx, "sam", NEW)?;
            assert_eq!(removed.len(), 1);
            Ok(requests_of(tx, Some("sam"))?)
        })
        .await
        .expect("writes");
    let states: Vec<_> = left.iter().map(|r| (r.origin, r.state)).collect();
    assert!(states.contains(&(Origin::Auto, WantedState::Getting)));
    assert!(states.contains(&(Origin::Manual, WantedState::Waiting)));
    assert_eq!(left.len(), 2);
}

#[tokio::test]
async fn removing_an_account_drops_its_wanted_rows_and_leaves_its_holds() {
    let (_dir, service, store) = open().await;
    let told: Arc<Mutex<Vec<(String, Vec<(String, String)>)>>> = Arc::default();
    let sink = Arc::clone(&told);
    service.set_leave_holds(Arc::new(move |user, keys| {
        sink.lock().expect("told").push((user.to_string(), keys.to_vec()));
    }));
    store
        .write(|tx| {
            watch(tx, "sam", NEW, "Beyonce", false, 1)?;
            let mut held =
                Request::for_fact("sam", &fact(RG_OLD, NEW), Origin::Manual, WantedState::Getting, 1);
            held.provider = Some("soulseek".into());
            held.external_id = Some("ext-album".into());
            insert_request(tx, &held)?;
            insert_request(
                tx,
                &Request::for_fact(
                    "alex",
                    &fact(RG_OLD, NEW),
                    Origin::Manual,
                    WantedState::Waiting,
                    1,
                ),
            )?;
            Ok(())
        })
        .await
        .expect("writes");
    service.purge_user("sam").await.expect("purges");
    let (sam, alex, checks) = store
        .read(|conn| {
            let checks: i64 =
                conn.query_row("SELECT COUNT(*) FROM watched_artist_check", [], |r| r.get(0))?;
            Ok((
                requests_of(conn, Some("sam"))?,
                requests_of(conn, Some("alex"))?,
                checks,
            ))
        })
        .await
        .expect("reads");
    assert!(sam.is_empty());
    assert_eq!(alex.len(), 1, "another person's request stays");
    assert_eq!(checks, 0, "no schedule is left for an artist nobody watches");
    let told = told.lock().expect("told");
    assert_eq!(
        *told,
        vec![(
            "sam".to_string(),
            vec![("soulseek".to_string(), "ext-album".to_string())]
        )]
    );
}

#[tokio::test]
async fn a_musicbrainz_answer_moves_an_open_requests_artist_to_the_first_credit() {
    let (_dir, _service, store) = open().await;
    let (open, here) = store
        .write(|tx| {
            let mut heard = fact(RG_OLD, NEW);
            heard.artist = "Beyonce feat. JAY-Z".into();
            heard.source = SourceKind::ListenBrainz;
            put_source(tx, &heard, false)?;
            insert_request(
                tx,
                &Request::for_fact("sam", &heard, Origin::Auto, WantedState::NotOnProviderYet, 1),
            )?;
            insert_request(
                tx,
                &Request::for_fact("alex", &heard, Origin::Manual, WantedState::Here, 1),
            )?;
            put_source(tx, &fact(RG_OLD, NEW), true)?;
            Ok((request(tx, "sam", RG_OLD)?, request(tx, "alex", RG_OLD)?))
        })
        .await
        .expect("writes");
    assert_eq!(
        open.map(|r| r.artist).as_deref(),
        Some("Beyonce"),
        "store searches use the first credit"
    );
    assert_eq!(
        here.map(|r| r.artist).as_deref(),
        Some("Beyonce feat. JAY-Z"),
        "a settled request keeps what it showed"
    );
}

#[tokio::test]
async fn a_match_keeps_its_explicit_mark_and_a_hidden_refusal_takes_no_open_slot() {
    let (_dir, _service, store) = open().await;
    let (kept, extra) = store
        .write(|tx| {
            insert_request(
                tx,
                &Request::for_fact(
                    "sam",
                    &fact(RG_OLD, NEW),
                    Origin::Manual,
                    WantedState::NotOnProviderYet,
                    1,
                ),
            )?;
            set_match(
                tx,
                "sam",
                RG_OLD,
                WantedState::NotOnProviderYet,
                &Matched {
                    provider: "soulseek".into(),
                    external_id: "ext-album".into(),
                    acquisition_key: "soulseek:ext-album".into(),
                    family_request_id: None,
                    state: WantedState::Refused,
                    detail: "blocked".into(),
                    explicit: Some(true),
                    tracks_known: Some(false),
                },
                2,
            )?;
            for n in 1..OPEN_CAP {
                let mut blocked = Request::for_fact(
                    "sam",
                    &fact(&format!("{n:08}-0000-0000-0000-000000000000"), NEW),
                    Origin::Auto,
                    WantedState::Refused,
                    1,
                );
                blocked.explicit = Some(true);
                insert_request(tx, &blocked)?;
            }
            Ok((
                request(tx, "sam", RG_OLD)?,
                insert_request(
                    tx,
                    &Request::for_fact("sam", &fact(RG_NEW, NEW), Origin::Manual, WantedState::Waiting, 1),
                )?,
            ))
        })
        .await
        .expect("writes");
    let kept = kept.expect("row");
    assert_eq!((kept.explicit, kept.tracks_known), (Some(true), Some(false)));
    assert_eq!(
        extra,
        Inserted::Added,
        "500 hidden refusals leave the person free to ask"
    );
}

#[tokio::test]
async fn a_match_is_written_only_over_the_state_it_was_made_from() {
    let (_dir, _service, store) = open().await;
    let matched = Matched {
        provider: "soulseek".into(),
        external_id: "ext-album".into(),
        acquisition_key: "soulseek:ext-album".into(),
        family_request_id: None,
        state: WantedState::Getting,
        detail: String::new(),
        explicit: None,
        tracks_known: None,
    };
    let (stale, fresh, row) = store
        .write(move |tx| {
            insert_request(
                tx,
                &Request::for_fact("sam", &fact(RG_OLD, NEW), Origin::Manual, WantedState::Here, 1),
            )?;
            let stale = set_match(tx, "sam", RG_OLD, WantedState::NotOnProviderYet, &matched, 2)?;
            let fresh = set_match(tx, "sam", RG_OLD, WantedState::Here, &matched, 3)?;
            Ok((stale, fresh, request(tx, "sam", RG_OLD)?))
        })
        .await
        .expect("writes");
    assert!(!stale, "a request that moved on is left as it is");
    assert!(
        fresh,
        "a request still in the state the match was made from takes it"
    );
    assert_eq!(row.map(|r| r.state), Some(WantedState::Getting));
}

#[tokio::test]
async fn move_wanted_moves_a_former_names_rows_and_merges_a_duplicate() {
    let (_dir, _service, store) = open().await;
    let (moved, sam, old_left) = store
        .write(|tx| {
            watch(tx, "oldsam", NEW, "Beyonce", true, 5)?;
            watch(tx, "sam", NEW, "Beyonce", false, 9)?;
            watch(tx, "oldsam", OLD, "Solange", false, 3)?;
            insert_request(
                tx,
                &Request::for_fact(
                    "oldsam",
                    &fact(RG_OLD, NEW),
                    Origin::Manual,
                    WantedState::Getting,
                    2,
                ),
            )?;
            insert_request(
                tx,
                &Request::for_fact("sam", &fact(RG_OLD, NEW), Origin::Auto, WantedState::Waiting, 8),
            )?;
            insert_request(
                tx,
                &Request::for_fact(
                    "oldsam",
                    &fact(RG_NEW, NEW),
                    Origin::Manual,
                    WantedState::Waiting,
                    4,
                ),
            )?;
            let moved = move_user(tx, "oldsam", "sam", false, true)?;
            Ok((
                moved,
                (watches_of(tx, Some("sam"))?, requests_of(tx, Some("sam"))?),
                users(tx)?,
            ))
        })
        .await
        .expect("writes");
    assert_eq!(moved, 4, "every row of the old name moved or merged");
    assert!(
        !old_left.iter().any(|u| u.eq_ignore_ascii_case("oldsam")),
        "nothing stays under the old name"
    );
    let (watches, requests) = sam;
    assert_eq!(watches.len(), 2);
    let merged = watches.iter().find(|w| w.mbid == NEW).expect("merged watch");
    assert_eq!(
        (merged.created_utc, merged.auto_get),
        (5, true),
        "older start, auto-get from either"
    );
    assert_eq!(requests.len(), 2);
    let twin = requests
        .iter()
        .find(|r| r.rg_mbid == RG_OLD)
        .expect("merged request");
    assert_eq!(twin.created_utc, 2, "the older since is kept");
    assert_eq!(
        twin.origin,
        Origin::Auto,
        "the row already under the current account stays"
    );
}

#[tokio::test]
async fn a_person_mark_is_asked_a_few_at_a_time_in_turn() {
    let (_dir, _service, store) = open().await;
    let (first, second, cleared) = store
        .write(|tx| {
            for rg in [RG_OLD, RG_NEW] {
                insert_request(
                    tx,
                    &Request::for_fact("sam", &fact(rg, NEW), Origin::Manual, WantedState::Getting, 1),
                )?;
                set_ask_person(tx, "sam", rg, true)?;
            }
            let first = asked_of_person(tx, "sam", 1)?;
            note_person_asked(tx, "sam", &first[0].rg_mbid, 50)?;
            set_ask_person(tx, "sam", RG_NEW, true)?;
            let second = asked_of_person(tx, "sam", 1)?;
            set_ask_person(tx, "sam", RG_OLD, false)?;
            set_ask_person(tx, "sam", RG_NEW, false)?;
            Ok((first, second, asked_of_person(tx, "sam", 10)?))
        })
        .await
        .expect("writes");
    assert_ne!(
        first[0].rg_mbid, second[0].rg_mbid,
        "the one just asked waits its turn"
    );
    assert!(cleared.is_empty(), "a cleared mark is never asked");
}

#[test]
fn a_date_says_how_much_it_knows() {
    assert_eq!(DatePrecision::of("2026-12-08"), DatePrecision::Day);
    assert_eq!(DatePrecision::of("2026-12"), DatePrecision::Month);
    assert_eq!(DatePrecision::of("2026"), DatePrecision::Year);
    assert_eq!(DatePrecision::of(""), DatePrecision::Unknown);
    assert_eq!(DatePrecision::of("Dec 2026"), DatePrecision::Unknown);
    for state in WantedState::ALL {
        assert_eq!(WantedState::parse(state.as_str()), Some(state));
    }
}

#[tokio::test]
async fn a_group_two_watched_artists_share_keeps_a_row_for_each_in_either_order() {
    let (_dir, _service, store) = open().await;
    for order in [[OLD, NEW], [NEW, OLD]] {
        let (olds, news) = store
            .write(move |tx| {
                tx.execute("DELETE FROM release_source", [])?;
                for artist in order {
                    put_source(tx, &fact(RG_OLD, artist), true)?;
                }
                Ok((sources_of_artist(tx, OLD)?, sources_of_artist(tx, NEW)?))
            })
            .await
            .expect("writes");
        assert_eq!(olds.len(), 1, "{OLD} still lists the group after {order:?}");
        assert_eq!(news.len(), 1, "{NEW} still lists the group after {order:?}");
    }
}

#[tokio::test]
async fn merges_keep_one_row_per_artist_when_both_ids_already_list_a_group() {
    let (_dir, _service, store) = open().await;
    let (artist_rows, group_rows) = store
        .write(|tx| {
            put_source(tx, &fact(RG_OLD, OLD), true)?;
            put_source(tx, &fact(RG_OLD, NEW), true)?;
            rekey_artist(tx, OLD, NEW, 99)?;
            let artist_rows = sources_of_artist(tx, NEW)?;
            put_source(tx, &fact(RG_NEW, NEW), true)?;
            rekey_group(tx, RG_OLD, RG_NEW)?;
            Ok((artist_rows, sources_of_artist(tx, NEW)?))
        })
        .await
        .expect("writes");
    assert_eq!(artist_rows.len(), 1, "the merged artist lists the group once");
    let groups: Vec<&str> = group_rows.iter().map(|f| f.rg_mbid.as_str()).collect();
    assert_eq!(
        groups,
        vec![RG_NEW],
        "the merged group is listed once, under its new id"
    );
}

#[tokio::test]
async fn a_merged_group_keeps_each_artists_row_when_another_artist_already_lists_the_new_id() {
    let (_dir, _service, store) = open().await;
    let (firsts, seconds) = store
        .write(|tx| {
            put_source(tx, &fact(RG_OLD, OLD), true)?;
            put_source(tx, &fact(RG_NEW, NEW), true)?;
            rekey_group(tx, RG_OLD, RG_NEW)?;
            Ok((sources_of_artist(tx, OLD)?, sources_of_artist(tx, NEW)?))
        })
        .await
        .expect("writes");
    let groups = |rows: Vec<ReleaseFact>| -> Vec<String> { rows.into_iter().map(|f| f.rg_mbid).collect() };
    assert_eq!(
        groups(firsts),
        vec![RG_NEW.to_string()],
        "the first artist's row follows its group to the new id"
    );
    assert_eq!(
        groups(seconds),
        vec![RG_NEW.to_string()],
        "the second artist's row under the new id stays"
    );
}

#[tokio::test]
async fn a_person_is_asked_only_about_their_own_marks() {
    let (_dir, _service, store) = open().await;
    let (sam, alex) = store
        .write(|tx| {
            for (user, rg) in [("sam", RG_OLD), ("alex", RG_NEW)] {
                insert_request(
                    tx,
                    &Request::for_fact(user, &fact(rg, NEW), Origin::Manual, WantedState::Getting, 1),
                )?;
                set_ask_person(tx, user, rg, true)?;
            }
            Ok((asked_of_person(tx, "sam", 10)?, asked_of_person(tx, "alex", 10)?))
        })
        .await
        .expect("writes");
    let whose = |asked: Vec<Request>| -> Vec<(String, String)> {
        asked.into_iter().map(|r| (r.username, r.rg_mbid)).collect()
    };
    assert_eq!(
        whose(sam),
        vec![("sam".to_string(), RG_OLD.to_string())],
        "sam is asked only about sam's mark"
    );
    assert_eq!(
        whose(alex),
        vec![("alex".to_string(), RG_NEW.to_string())],
        "alex is asked only about alex's mark"
    );
}

const V4: Schema = Schema {
    version: 4,
    min_reader_version: 1,
    migrations: USERDATA_SCHEMA.migrations.split_at(4).0,
};

const ONE_COLUMN_KEY: &str = "
    DROP TABLE release_source;
    CREATE TABLE release_source (
        rg_mbid TEXT PRIMARY KEY NOT NULL,
        artist_mbid TEXT NOT NULL,
        artist TEXT NOT NULL DEFAULT '',
        title TEXT NOT NULL,
        date TEXT NOT NULL DEFAULT '',
        date_precision TEXT NOT NULL CHECK (date_precision IN ('day', 'month', 'year', 'unknown')),
        primary_type TEXT NOT NULL DEFAULT '',
        secondary_types TEXT NOT NULL DEFAULT '[]',
        first_credited INTEGER NOT NULL DEFAULT 1 CHECK (first_credited IN (0, 1)),
        first_seen_utc INTEGER NOT NULL,
        checked_utc INTEGER NOT NULL,
        source TEXT NOT NULL CHECK (source IN ('musicbrainz', 'listenbrainz'))
    ) STRICT;
    CREATE INDEX idx_release_source_artist ON release_source(artist_mbid);
";

#[tokio::test]
async fn v5_gives_a_one_column_release_source_the_two_column_key_and_keeps_its_row() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(USERDATA_DB);
    let v4 = Store::open(&path, V4).expect("opens at v4");
    v4.opened().await.expect("v4 is ready");
    v4.write(|tx| {
        tx.execute_batch(ONE_COLUMN_KEY)?;
        put_source(tx, &fact(RG_OLD, OLD), false)?;
        Ok(())
    })
    .await
    .expect("writes the table as HEAD's v4 made it");
    v4.close().await;

    let v5 = Store::open(&path, USERDATA_SCHEMA).expect("opens at v5");
    v5.opened().await.expect("v5 is ready");
    assert_eq!(v5.status().migrated_from, Some(4), "the file came up from v4");
    let (olds, news) = v5
        .write(|tx| {
            put_source(tx, &fact(RG_OLD, NEW), true)?;
            Ok((sources_of_artist(tx, OLD)?, sources_of_artist(tx, NEW)?))
        })
        .await
        .expect("the second artist's row saves");
    assert_eq!(olds.len(), 1, "the row from before the upgrade is still there");
    assert_eq!(news.len(), 1, "a second artist of the same group has its own row");
    v5.close().await;
}

const V5: Schema = Schema {
    version: 5,
    min_reader_version: 1,
    migrations: USERDATA_SCHEMA.migrations.split_at(5).0,
};

#[tokio::test]
async fn v5_to_v6_adds_migration_columns_and_pending_source_alias_table() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(USERDATA_DB);
    let v5 = Store::open(&path, V5).expect("opens at v5");
    v5.opened().await.expect("v5 is ready");
    v5.write(|tx| {
        tx.execute(
            "INSERT INTO external_track (
                 ext_id, track_key, title, artist, album, duration_secs,
                 isrc, spotify_uri, youtube_video_id, source_kind,
                 bound_song_id, bound_utc, created_utc
             ) VALUES (
                 'ext-pre-v6', 'k1', 'Track', 'Artist', 'Album', 200,
                 NULL, NULL, NULL, 'plex', NULL, NULL, '2026-12-01T00:00:00Z'
             )",
            [],
        )?;
        tx.execute(
            "INSERT INTO pending_favorite (username, ext_id, starred, rating, starred_utc)
             VALUES ('alice', 'ext-pre-v6', 1, 5, '2026-12-01T00:00:00Z')",
            [],
        )?;
        Ok(())
    })
    .await
    .expect("seeds v5 rows");
    v5.close().await;

    let v6 = Store::open(&path, USERDATA_SCHEMA).expect("opens at v6");
    v6.opened().await.expect("v6 is ready");
    assert_eq!(v6.status().migrated_from, Some(5), "migrated cleanly from v5");

    let (source_path, play_count, last_played, has_alias_table, has_alias_index): (
        Option<String>,
        i64,
        Option<String>,
        bool,
        bool,
    ) = v6
        .read(|conn| {
            let source_path: Option<String> = conn.query_row(
                "SELECT source_path FROM external_track WHERE ext_id = 'ext-pre-v6'",
                [],
                |r| r.get(0),
            )?;
            let (play_count, last_played): (i64, Option<String>) = conn.query_row(
                "SELECT play_count, last_played_utc FROM pending_favorite
                 WHERE username = 'alice' AND ext_id = 'ext-pre-v6'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let has_alias_table: bool = conn.query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master
                 WHERE type = 'table' AND name = 'pending_source_alias'",
                [],
                |r| r.get(0),
            )?;
            let has_alias_index: bool = conn.query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_pending_source_alias_unbound'",
                [],
                |r| r.get(0),
            )?;
            Ok((
                source_path,
                play_count,
                last_played,
                has_alias_table,
                has_alias_index,
            ))
        })
        .await
        .expect("reads v6 schema");

    assert_eq!(source_path, None);
    assert_eq!(play_count, 0);
    assert_eq!(last_played, None);
    assert!(has_alias_table);
    assert!(has_alias_index);
    v6.close().await;
}
