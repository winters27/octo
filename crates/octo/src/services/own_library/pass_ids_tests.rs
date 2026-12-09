//! Id moves through whole passes, scoped passes and the batch commits: what each commit records,
//! when an emptied album or artist merges, and the stem tier's fresh side.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use octo_library::LibPath;
use octo_library::ids::{self, OsRandom};
use octo_library::rules::NavidromeVersion;
use parking_lot::Mutex;

use crate::services::own_library::clock::Clock;
use crate::services::own_library::ingest::{Ingest, IngestParts};
use crate::services::own_library::kinds::PassPhase;
use crate::services::own_library::meta::{self, WitnessSet};
use crate::services::own_library::scanner::{
    HookAction, PassError, PassHooks, PassOutcome, PassRequest, PhaseHook, WindowMark,
};
use crate::services::own_library::test_kit::{Kit, KitOptions, song};

type Leaving = Vec<(String, i64, i64, i64)>;

fn door(kit: &Kit) -> Ingest {
    Ingest::new(IngestParts {
        lib: kit.lib,
        store: kit.store.clone(),
        seam: Arc::clone(&kit.seam),
        readers: Arc::clone(&kit.readers),
        state: kit.state.clone(),
        clock: kit.clock.clone(),
        reserved: Arc::new(|_: &str| false),
        ids: Box::new(OsRandom),
    })
}

async fn leaving(kit: &Kit) -> Leaving {
    kit.store
        .read(|conn| {
            conn.prepare("SELECT kind, from_key, to_key, n FROM id_leaving ORDER BY kind, from_key, to_key")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .await
        .expect("reads")
}

async fn merges(kit: &Kit) -> Vec<(String, String, String, String)> {
    kit.store
        .read(|conn| {
            conn.prepare("SELECT kind, old_id, new_id, origin FROM id_merge ORDER BY seq")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .await
        .expect("reads")
}

async fn album_key(kit: &Kit, album: &str) -> i64 {
    kit.query_with(
        "SELECT album_fk FROM song WHERE album = ?1 AND rel_path IS NOT NULL LIMIT 1",
        album.to_owned(),
        |row| row.get(0),
    )
    .await
}

async fn album_id(kit: &Kit, album: &str) -> String {
    kit.query_with(
        "SELECT a.id FROM song s JOIN album a ON a.ak = s.album_fk WHERE s.album = ?1 LIMIT 1",
        album.to_owned(),
        |row| row.get(0),
    )
    .await
}

async fn artist_key(kit: &Kit, name: &str) -> i64 {
    kit.query_with("SELECT rk FROM artist WHERE name = ?1", name.to_owned(), |row| {
        row.get(0)
    })
    .await
}

async fn count(kit: &Kit, sql: &str) -> i64 {
    kit.query(sql, |row| row.get(0)).await
}

/// Whether the library's stored witness list names `path`.
async fn is_witness(kit: &Kit, path: &str) -> bool {
    let lib = kit.lib;
    let stored = kit
        .store
        .read(move |conn| Ok(meta::witnesses(conn, lib)))
        .await
        .expect("reads")
        .expect("a witness list");
    let path = LibPath::from_text(path);
    matches!(stored, Some(WitnessSet::List(list)) if list.iter().any(|witness| witness.path == path))
}

/// A hook for the gap between a batch's two commits.
fn between<F>(f: F) -> PhaseHook
where
    F: Fn() -> Pin<Box<dyn Future<Output = HookAction> + Send>> + Send + Sync + 'static,
{
    Arc::new(move |_phase: PassPhase| f())
}

fn track(i: u32) -> String {
    format!("Alpha/{i:02}.flac")
}

/// A song body with a fixed album artist, so an artist retag moves only the `artist` credit.
fn tags(title: &str, album: &str, artist: &str, n: u32) -> String {
    format!("{};albumartist=Crew", song(title, album, artist, n))
}

/// The live album an album id names, through an alias when it is one.
async fn album_now(kit: &Kit, id: &str) -> Option<String> {
    kit.store
        .read({
            let id = id.to_owned();
            move |conn| {
                use rusqlite::OptionalExtension;
                conn.query_row(
                    "SELECT id FROM album WHERE id = ?1
                     UNION ALL SELECT a.id FROM album_alias x JOIN album a ON a.ak = x.ak WHERE x.id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()
            }
        })
        .await
        .expect("reads")
}

#[tokio::test]
async fn a_batch_counts_credits_in_its_rows_commit_and_albums_in_its_refresh() {
    let kit = Kit::new().await;
    for i in 1..=14 {
        kit.fs
            .put(&track(i), &tags(&format!("Song {i}"), "Alpha", "Drake", i));
    }
    kit.whole_pass().await;
    let alpha = album_key(&kit, "Alpha").await;
    let drake = artist_key(&kit, "Drake").await;
    for i in 1..=12 {
        kit.fs.put(
            &track(i),
            &tags(&format!("Song {i}"), "Alpha Deluxe", "Future", i),
        );
    }
    let ingest = door(&kit);
    let seen: Arc<Mutex<Option<Leaving>>> = Arc::new(Mutex::new(None));
    let once = Arc::new(AtomicBool::new(false));
    let hook = {
        let (store, fs, seen, once) = (
            kit.store.clone(),
            Arc::clone(&kit.fs),
            Arc::clone(&seen),
            Arc::clone(&once),
        );
        between(move || {
            let (store, fs, seen, once, ingest) = (
                store.clone(),
                Arc::clone(&fs),
                Arc::clone(&seen),
                Arc::clone(&once),
                ingest.clone(),
            );
            Box::pin(async move {
                if once.swap(true, Ordering::SeqCst) {
                    return HookAction::Continue;
                }
                let now: Leaving = store
                    .read(|conn| {
                        conn.prepare("SELECT kind, from_key, to_key, n FROM id_leaving ORDER BY kind")?
                            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
                            .collect::<rusqlite::Result<_>>()
                    })
                    .await
                    .expect("reads");
                *seen.lock() = Some(now);
                // A door commit lands between the two: one more song moves to the deluxe album.
                let path = "Alpha/14.flac";
                let before = fs.stat_of(path);
                fs.put(path, &tags("Song 14", "Alpha Deluxe", "Drake", 14));
                ingest
                    .replaced(&LibPath::from_text(path), before)
                    .await
                    .expect("the door commits");
                HookAction::Continue
            })
        })
    };
    kit.scanner.set_between_commits_hook(Some(hook));
    kit.whole_pass().await;
    kit.scanner.set_between_commits_hook(None);
    let future = artist_key(&kit, "Future").await;
    let deluxe = album_key(&kit, "Alpha Deluxe").await;
    let between_commits = seen.lock().clone().expect("the hook ran");
    assert_eq!(
        between_commits,
        vec![("artist".to_owned(), drake, future, 12)],
        "credit moves are in the rows commit; album moves are not yet"
    );
    assert_eq!(
        leaving(&kit).await,
        vec![
            ("album".to_owned(), alpha, deluxe, 13),
            ("artist".to_owned(), drake, future, 12),
        ],
        "13: twelve from the batch's refresh commit and one from the door, none twice"
    );
    assert!(
        merges(&kit).await.is_empty(),
        "Alpha and Drake still have song 13"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_stop_between_batch_commits_keeps_the_credit_moves() {
    let kit = Kit::new().await;
    for i in 1..=12 {
        kit.fs.put(
            &track(i),
            &format!(
                "{};composer=Drake",
                tags(&format!("Song {i}"), "Alpha", "Drake", i)
            ),
        );
    }
    kit.whole_pass().await;
    let drake = artist_key(&kit, "Drake").await;
    for i in 1..=12 {
        kit.fs.put(
            &track(i),
            &format!(
                "{};composer=Drake",
                tags(&format!("Song {i}"), "Alpha", "Future", i)
            ),
        );
    }
    kit.scanner
        .set_between_commits_hook(Some(between(|| Box::pin(async { HookAction::Stop }))));
    let stopped = kit
        .pass(crate::services::own_library::scanner::PassRequest::Whole {
            full: false,
            accept: crate::services::own_library::scanner::AcceptMode::No,
        })
        .await;
    assert!(matches!(stopped, Err(PassError::Stopped)));
    kit.scanner.set_between_commits_hook(None);
    let future = artist_key(&kit, "Future").await;
    assert_eq!(
        leaving(&kit).await,
        vec![("artist".to_owned(), drake, future, 12)],
        "the rows commit kept its credit moves"
    );
    kit.whole_pass().await;
    assert!(merges(&kit).await.is_empty(), "case F: Drake is still a composer");
    kit.close().await;
}

#[tokio::test]
async fn albums_merge_in_their_refresh_commit_and_artists_at_pass_end() {
    // Album: every song of Alpha moves in one batch; the refresh commit merges it.
    let kit = Kit::new().await;
    for i in 1..=12 {
        kit.fs
            .put(&track(i), &tags(&format!("Song {i}"), "Alpha", "Drake", i));
    }
    kit.whole_pass().await;
    let alpha_id = album_id(&kit, "Alpha").await;
    for i in 1..=12 {
        kit.fs.put(
            &track(i),
            &tags(&format!("Song {i}"), "Alpha Deluxe", "Future", i),
        );
    }
    let paused = kit.whole_pass_paused(PassPhase::Reconciling).await;
    let before_reconcile = merges(&kit).await;
    assert_eq!(
        before_reconcile.len(),
        1,
        "the album merged in its refresh commit: {before_reconcile:?}"
    );
    assert_eq!(before_reconcile[0].0, "album");
    assert_eq!(before_reconcile[0].1, alpha_id);
    paused.resume().await;
    let after = merges(&kit).await;
    assert_eq!(after.len(), 2, "Drake merged at the pass end: {after:?}");
    assert_eq!(after[1].0, "artist");
    assert_eq!(after[1].1, ids::artist_id("Drake"));
    assert_eq!(after[1].2, ids::artist_id("Future"));
    assert_eq!(after[1].3, "scan");
    assert_eq!(
        album_now(&kit, &alpha_id).await,
        Some(album_id(&kit, "Alpha Deluxe").await)
    );
    kit.close().await;

    // F: the composer credit keeps Drake present, so Drake never merges.
    let kit = Kit::new().await;
    for i in 1..=12 {
        kit.fs.put(
            &track(i),
            &format!(
                "{};composer=Drake",
                tags(&format!("Song {i}"), "Alpha", "Drake", i)
            ),
        );
    }
    kit.whole_pass().await;
    for i in 1..=12 {
        kit.fs.put(
            &track(i),
            &format!(
                "{};composer=Drake",
                tags(&format!("Song {i}"), "Alpha", "Future", i)
            ),
        );
    }
    kit.whole_pass().await;
    assert!(merges(&kit).await.is_empty());
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM artist WHERE name = 'Drake'").await,
        1
    );
    kit.close().await;
}

#[tokio::test]
async fn an_unjudged_pass_commits_retags_and_merges_nothing() {
    let kit = Kit::new().await;
    for i in 1..=12 {
        kit.fs
            .put(&track(i), &tags(&format!("Song {i}"), "Alpha", "Drake", i));
    }
    // A song of another album that sorts after the witnesses and never changes: the scoped pass
    // below cannot judge, and the whole pass after it proves the mount on this file (rows the
    // scoped pass re-read in place carry taint and prove nothing).
    kit.fs
        .put("Alpha/99 Keep.flac", &tags("Keep", "Keep", "Keeper", 99));
    kit.whole_pass().await;
    assert!(!is_witness(&kit, "Alpha/99 Keep.flac").await);
    let alpha = album_key(&kit, "Alpha").await;
    // An outside tool retags every file and deletes song 12: every witness fails.
    for i in 1..=11 {
        kit.fs
            .put(&track(i), &tags(&format!("Song {i}"), "Beta", "Drake", i));
    }
    kit.fs.remove(&track(12));
    let scoped = kit.watcher_pass(&["Alpha"], WindowMark::Closes).await;
    assert_eq!(scoped.marked, 0, "the scoped pass does not judge absences");
    let beta = album_key(&kit, "Beta").await;
    assert_eq!(leaving(&kit).await, vec![("album".to_owned(), alpha, beta, 11)]);
    assert!(merges(&kit).await.is_empty(), "song 12 still counts present");
    let judged = kit.whole_pass().await;
    assert_eq!(judged.marked, 1, "the next judged pass marks song 12");
    assert!(leaving(&kit).await.is_empty(), "the loss ended Alpha's episode");
    assert!(merges(&kit).await.is_empty(), "nothing merges");
    kit.close().await;
}

#[tokio::test]
async fn an_unjudged_pass_leaves_a_moved_file_to_its_own_absence_not_a_missing_stem_twin() {
    let kit = Kit::new().await;
    kit.fs.put(
        "A/01 Song.mp3",
        "title=Song;album=Alpha;artist=Drake;track=1;dur=200",
    );
    let flac = "title=Song;album=Alpha;artist=Drake;track=1;dur=200.4;mbz=6f1d2c3b-4a5e-4f60-8b7c-9d0e1f2a3b4c";
    kit.fs.put("A/Old/01 Song.flac", flac);
    let fill = |i: u32, extra: &str| {
        (
            format!("A/{i:02} Fill.mp3"),
            format!("title=Fill {i};album=Alpha;artist=Drake;track={i};dur=100{extra}"),
        )
    };
    for i in 2..=9 {
        let (path, body) = fill(i, "");
        kit.fs.put(&path, &body);
    }
    kit.fs.put(
        "A/99 Keep.mp3",
        "title=Keep;album=Alpha;artist=Drake;track=99;dur=90",
    );
    kit.whole_pass().await;
    let mp3_id = kit.id_at("A/01 Song.mp3").await.expect("the mp3 row");
    let flac_id = kit
        .id_at("A/Old/01 Song.flac")
        .await
        .expect("the flac row");
    kit.fs.remove("A/01 Song.mp3");
    let judged = kit.whole_pass().await;
    assert_eq!(judged.marked, 1, "the mp3 is judged missing");
    assert!(!is_witness(&kit, "A/99 Keep.mp3").await);
    kit.fs.remove("A/Old/01 Song.flac");
    kit.fs.put("A/01 Song.flac", flac);
    for i in 2..=9 {
        let (path, body) = fill(i, ";comment=x");
        kit.fs.put(&path, &body);
    }
    let scoped = kit.watcher_pass(&["A"], WindowMark::Closes).await;
    assert_eq!(scoped.marked, 0, "the scoped pass does not judge absences");
    kit.whole_pass().await;
    assert_eq!(
        kit.id_at("A/01 Song.flac").await.as_deref(),
        Some(flac_id.as_str()),
        "the moved flac keeps its own id, not the missing mp3's beside it"
    );
    assert_eq!(
        kit.query_with(
            "SELECT COUNT(*) FROM song WHERE id = ?1 AND rel_path IS NULL",
            mp3_id,
            |row| row.get::<_, i64>(0)
        )
        .await,
        1,
        "the mp3 stays missing"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_replacement_pairs_by_stem_and_counts_its_album_move_once() {
    let kit = Kit::new().await;
    kit.fs.put(
        "A/01 Song.mp3",
        "title=Song;album=Alpha;artist=Drake;track=1;dur=200",
    );
    kit.fs.put(
        "A/02 Other.mp3",
        "title=Other;album=Alpha;artist=Drake;track=2;dur=180",
    );
    kit.fs.put(
        "A/03 Third.mp3",
        "title=Third;album=Alpha;artist=Drake;track=3;dur=150",
    );
    kit.whole_pass().await;
    let old_id = kit.id_at("A/01 Song.mp3").await.expect("the mp3 row");
    let alpha = album_key(&kit, "Alpha").await;
    // An outside tool replaces the mp3 with a flac carrying MusicBrainz ids: a new track PID.
    kit.fs.remove("A/01 Song.mp3");
    kit.fs.put(
        "A/01 Song.flac",
        "title=Song;album=Alpha Deluxe;artist=Drake;track=1;dur=200.6;mbz=rt-1",
    );
    let outcome = kit.whole_pass().await;
    assert!(outcome.branches.contains(&octo_library::matcher::Branch::Stem));
    assert_eq!(
        kit.id_at("A/01 Song.flac").await.as_deref(),
        Some(old_id.as_str()),
        "the id is kept"
    );
    let young: String = kit
        .query_with(
            "SELECT a.id FROM song_alias a JOIN song s ON s.sk = a.sk WHERE s.id = ?1",
            old_id.clone(),
            |row| row.get(0),
        )
        .await;
    assert_eq!(
        kit.resolve(&young).await.map(|(live, _)| live),
        Some(old_id.clone())
    );
    let deluxe = album_key(&kit, "Alpha Deluxe").await;
    assert_eq!(
        leaving(&kit).await,
        vec![("album".to_owned(), alpha, deluxe, 1)],
        "the pairing's album move is counted once, in the reconcile commit"
    );
    assert_eq!(
        merges(&kit).await,
        vec![("song".to_owned(), young, old_id, "scan".to_owned())]
    );
    kit.close().await;
}

#[tokio::test]
async fn a_retitle_in_another_container_keeps_its_id_and_a_remaster_does_not() {
    let kit = Kit::new().await;
    kit.fs.put(
        "A/02 Dont.mp3",
        "title=Don\u{2019}t;album=Alpha;artist=Drake;track=2;dur=180",
    );
    kit.fs.put(
        "A/05 Intro.mp3",
        "title=Intro;album=Alpha;artist=Drake;track=5;dur=60",
    );
    kit.fs.put(
        "A/09 Keep.mp3",
        "title=Keep;album=Alpha;artist=Drake;track=9;dur=90",
    );
    kit.whole_pass().await;
    let dont = kit.id_at("A/02 Dont.mp3").await.expect("row");
    let intro = kit.id_at("A/05 Intro.mp3").await.expect("row");
    kit.fs.remove("A/02 Dont.mp3");
    kit.fs.put(
        "A/02 Dont.flac",
        "title=Don't;album=Alpha;artist=Drake;track=2;dur=181",
    );
    kit.fs.remove("A/05 Intro.mp3");
    kit.fs.put(
        "A/05 Intro.flac",
        "title=Intro (Remastered);album=Alpha;artist=Drake;track=5;dur=63",
    );
    kit.whole_pass().await;
    assert_eq!(
        kit.id_at("A/02 Dont.flac").await.as_deref(),
        Some(dont.as_str()),
        "2c keeps its id"
    );
    assert_ne!(
        kit.id_at("A/05 Intro.flac").await.as_deref(),
        Some(intro.as_str()),
        "2d gets a new id"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_stem_pair_waits_for_the_next_judged_pass() {
    let kit = Kit::new().await;
    kit.fs.put(
        "A/01 Dont.mp3",
        "title=Don\u{2019}t;album=Alpha;artist=Drake;track=1;dur=180",
    );
    kit.fs.put(
        "A/02 Two.mp3",
        "title=Two;album=Alpha;artist=Drake;track=2;dur=120",
    );
    let fill = |i: u32, extra: &str| {
        (
            format!("A/{i:02} Fill.mp3"),
            format!("title=Fill {i};album=Alpha;artist=Drake;track={i};dur=100{extra}"),
        )
    };
    for i in 3..=8 {
        let (path, body) = fill(i, "");
        kit.fs.put(&path, &body);
    }
    // Sorts after the eight witnesses and never changes: the whole pass proves the mount on it
    // (rows the scoped pass re-read in place carry taint and prove nothing).
    kit.fs.put(
        "A/99 Keep.mp3",
        "title=Keep;album=Alpha;artist=Drake;track=99;dur=90",
    );
    kit.whole_pass().await;
    assert!(!is_witness(&kit, "A/99 Keep.mp3").await);
    let old_id = kit.id_at("A/01 Dont.mp3").await.expect("row");
    // Every witness changes in one go, so the scoped pass cannot judge the mp3's absence.
    kit.fs.remove("A/01 Dont.mp3");
    kit.fs.put(
        "A/01 Dont.flac",
        "title=Don't;album=Alpha Deluxe;artist=Drake;track=1;dur=180.5",
    );
    kit.fs.put(
        "A/02 Two.mp3",
        "title=Two;album=Alpha;artist=Drake;track=2;dur=120;comment=x",
    );
    for i in 3..=8 {
        let (path, body) = fill(i, ";comment=x");
        kit.fs.put(&path, &body);
    }
    kit.watcher_pass(&["A"], WindowMark::Closes).await;
    let young = kit.id_at("A/01 Dont.flac").await.expect("the flac has a row");
    assert_ne!(young, old_id, "an unjudged pass keeps the new id for now");
    kit.whole_pass().await;
    assert_eq!(
        kit.id_at("A/01 Dont.flac").await.as_deref(),
        Some(old_id.as_str())
    );
    assert_eq!(
        kit.resolve(&young).await.map(|(live, _)| live),
        Some(old_id.clone())
    );
    assert_eq!(
        merges(&kit).await,
        vec![("song".to_owned(), young, old_id, "scan".to_owned())],
        "the young id's merge is queued so its stars carry"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_new_file_with_a_merged_artist_name_gets_its_own_row() {
    let kit = Kit::new().await;
    for i in 1..=12 {
        kit.fs
            .put(&track(i), &tags(&format!("Song {i}"), "Alpha", "Drake", i));
    }
    kit.whole_pass().await;
    for i in 1..=12 {
        kit.fs
            .put(&track(i), &tags(&format!("Song {i}"), "Alpha", "Future", i));
    }
    kit.whole_pass().await;
    let drake_id = ids::artist_id("Drake");
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM id_merge WHERE kind = 'artist'").await,
        1,
        "the artist merge ran"
    );
    let future = artist_key(&kit, "Future").await;
    kit.fs.put("New/01.flac", &tags("New One", "New", "Drake", 1));
    kit.whole_pass().await;
    assert_eq!(
        kit.query_with("SELECT name FROM artist WHERE rk = ?1", future, |row| row
            .get::<_, String>(0))
            .await,
        "Future"
    );
    assert_eq!(
        count(
            &kit,
            "SELECT COUNT(*) FROM song s JOIN song_artist sa ON sa.sk = s.sk JOIN artist a ON a.rk = sa.rk
             WHERE a.name = 'Future' AND sa.role = 'artist'"
        )
        .await,
        12
    );
    let fresh: String = kit
        .query(
            "SELECT a.id FROM song s JOIN song_artist sa ON sa.sk = s.sk JOIN artist a ON a.rk = sa.rk
             WHERE s.title = 'New One' AND sa.role = 'artist'",
            |row| row.get(0),
        )
        .await;
    assert_eq!(fresh, drake_id, "a fresh Drake row with the old Drake id");
    assert_eq!(
        kit.query_with(
            "SELECT COUNT(*) FROM artist_alias WHERE id = ?1",
            drake_id,
            |row| row.get::<_, i64>(0)
        )
        .await,
        0,
        "the insert dropped the alias"
    );
    kit.close().await;
}

#[tokio::test]
async fn an_outside_retag_queues_the_album_merge_from_scan() {
    let kit = Kit::new().await;
    for i in 1..=3 {
        kit.fs.put(
            &format!("X/{i:02}.flac"),
            &tags(&format!("Song {i}"), "Old Name", "Band", i),
        );
    }
    kit.whole_pass().await;
    let old_id = album_id(&kit, "Old Name").await;
    for i in 1..=3 {
        kit.fs.put(
            &format!("X/{i:02}.flac"),
            &tags(&format!("Song {i}"), "New Name", "Band", i),
        );
    }
    kit.whole_pass().await;
    let new_id = album_id(&kit, "New Name").await;
    assert_eq!(
        merges(&kit).await,
        vec![(
            "album".to_owned(),
            old_id.clone(),
            new_id.clone(),
            "scan".to_owned()
        )]
    );
    assert_eq!(album_now(&kit, &old_id).await, Some(new_id));
    kit.close().await;
}

#[tokio::test]
async fn an_album_a_pairing_empties_merges_at_the_pass_end() {
    let kit = Kit::new().await;
    kit.fs.put(
        "A/01 Song.mp3",
        "title=Song;album=Solo;artist=Drake;track=1;dur=200",
    );
    kit.fs.put(
        "A/02 Other.mp3",
        "title=Other;album=Alpha;artist=Drake;track=2;dur=180",
    );
    kit.fs.put(
        "A/03 Third.mp3",
        "title=Third;album=Alpha;artist=Drake;track=3;dur=150",
    );
    kit.whole_pass().await;
    let solo_id = album_id(&kit, "Solo").await;
    kit.fs.remove("A/01 Song.mp3");
    kit.fs.put(
        "A/01 Song.flac",
        "title=Song;album=Solo Deluxe;artist=Drake;track=1;dur=200.6;mbz=rt-1",
    );
    let outcome = kit.whole_pass().await;
    assert!(outcome.branches.contains(&octo_library::matcher::Branch::Stem));
    let deluxe_id = album_id(&kit, "Solo Deluxe").await;
    let album_merges: Vec<(String, String, String, String)> = merges(&kit)
        .await
        .into_iter()
        .filter(|merge| merge.0 == "album")
        .collect();
    assert_eq!(
        album_merges,
        vec![(
            "album".to_owned(),
            solo_id.clone(),
            deluxe_id.clone(),
            "scan".to_owned()
        )],
        "the album the pairing emptied merges at the pass end"
    );
    assert_eq!(album_now(&kit, &solo_id).await, Some(deluxe_id));
    kit.close().await;
}

#[tokio::test]
async fn a_file_the_newer_reader_cannot_read_is_tried_once_not_on_every_pass() {
    let kit = Kit::new().await;
    kit.fs.put(
        "X/01.wav",
        &format!("{};v2.unreadable=1", tags("Song", "Album", "Band", 1)),
    );
    kit.whole_pass().await;
    kit.extractor.set_version(octo_library::read::Container::Wav, 2);
    kit.fs.reset_counters();
    kit.whole_pass().await;
    assert_eq!(
        kit.fs.counters().opens,
        1,
        "the first pass after the bump tries it"
    );
    kit.fs.reset_counters();
    kit.whole_pass().await;
    assert_eq!(
        kit.fs.counters().opens,
        0,
        "a failed read is not tried again until the file changes"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_reader_version_bump_reads_its_files_again_on_the_scanners_own_start() {
    let kit = Kit::new().await;
    for i in 1..=3 {
        kit.fs.put(
            &format!("X/{i:02}.wav"),
            &format!(
                "{};v2.album=Auflösen",
                tags(&format!("Song {i}"), "Aufl?sen", "Band", i)
            ),
        );
    }
    kit.fs.put("Y/01.flac", &tags("Other", "Other", "Band", 1));
    kit.whole_pass().await;
    let old_id = album_id(&kit, "Aufl?sen").await;
    kit.fs.reset_counters();
    // Nothing on disk changed; only the WAV reader is newer. The loop's own start pass, with no
    // other request, reads the WAV files again.
    kit.extractor.set_version(octo_library::read::Container::Wav, 2);
    let cancel = tokio_util::sync::CancellationToken::new();
    let scanner = kit.scanner.clone();
    let stop = cancel.clone();
    let task = tokio::spawn(async move { scanner.run(stop).await });
    kit.timer.wait_sleepers(1).await;
    cancel.cancel();
    task.await.expect("the loop ends");
    assert_eq!(
        kit.fs.counters().opens,
        3,
        "the three WAV files, not the FLAC one"
    );
    let wav = LibPath::from_text("X/01.wav");
    let key: String = kit
        .query_with(
            "SELECT extract_key FROM song WHERE rel_path = ?1",
            b"X/01.wav".to_vec(),
            |row| row.get(0),
        )
        .await;
    assert_eq!(Some(key), kit.readers.extract_key_for(&wav));
    let new_id = album_id(&kit, "Auflösen").await;
    assert_ne!(new_id, old_id);
    assert_eq!(
        album_now(&kit, &old_id).await,
        Some(new_id),
        "the album's old id names it under its real name"
    );
    kit.close().await;
}

#[tokio::test]
async fn navidrome_rules_record_nothing() {
    let kit = Kit::with(KitOptions {
        version: Some(NavidromeVersion::new(0, 65, 0)),
        ..KitOptions::default()
    })
    .await;
    for i in 1..=3 {
        kit.fs
            .put(&track(i), &tags(&format!("Song {i}"), "Alpha", "Drake", i));
    }
    kit.whole_pass().await;
    for i in 1..=3 {
        kit.fs
            .put(&track(i), &tags(&format!("Song {i}"), "Beta", "Future", i));
    }
    kit.whole_pass().await;
    assert!(leaving(&kit).await.is_empty());
    assert!(merges(&kit).await.is_empty());
    kit.close().await;
}

/// Alpha's three songs retagged to album Beta, artist Future: a full move of one album and one
/// artist.
async fn retag_alpha_to_beta(kit: &Kit) {
    for i in 1..=3 {
        kit.fs
            .put(&track(i), &tags(&format!("Song {i}"), "Alpha", "Drake", i));
    }
    kit.whole_pass().await;
    for i in 1..=3 {
        kit.fs
            .put(&track(i), &tags(&format!("Song {i}"), "Beta", "Future", i));
    }
}

#[tokio::test]
async fn a_navidrome_mode_reader_set_with_no_stored_version_records_nothing() {
    let kit = Kit::new().await;
    kit.scanner.set_readers(Arc::new(
        crate::services::own_library::test_kit::readers_for(Arc::clone(&kit.extractor), &kit.options, 1)
            .with_octo_ids(false),
    ));
    assert!(
        kit.scanner.readers().version.is_none(),
        "no stored Navidrome version"
    );
    retag_alpha_to_beta(&kit).await;
    kit.whole_pass().await;
    assert!(
        leaving(&kit).await.is_empty(),
        "a Navidrome-mode pass records no move"
    );
    assert!(
        merges(&kit).await.is_empty(),
        "a Navidrome-mode pass queues no merge"
    );
    kit.close().await;
}

#[tokio::test]
async fn an_octo_mode_reader_set_with_a_stored_navidrome_version_records_ids() {
    let kit = Kit::with(KitOptions {
        version: Some(NavidromeVersion::new(0, 65, 0)),
        ..KitOptions::default()
    })
    .await;
    kit.scanner.set_readers(Arc::new(
        crate::services::own_library::test_kit::readers_for(Arc::clone(&kit.extractor), &kit.options, 1)
            .with_octo_ids(true),
    ));
    retag_alpha_to_beta(&kit).await;
    kit.whole_pass().await;
    let merged = merges(&kit).await;
    assert!(
        merged
            .iter()
            .any(|(kind, _, _, origin)| kind == "album" && origin == "scan"),
        "an Octo-mode library that kept Navidrome's stored version still merges its emptied album: {merged:?}"
    );
    kit.close().await;
}

async fn stale_album_links(kit: &Kit) -> i64 {
    count(
        kit,
        "SELECT COUNT(*) FROM song s JOIN album a ON a.ak = s.album_fk
          WHERE s.rel_path IS NOT NULL AND a.name != s.album",
    )
    .await
}

async fn refresh_marks(kit: &Kit) -> i64 {
    kit.query_with(
        "SELECT COUNT(*) FROM meta WHERE key = ?1",
        crate::services::own_library::scanner::album_refresh_pending_key(kit.lib),
        |row| row.get(0),
    )
    .await
}

/// Retags Alpha to Beta and runs a whole pass that stops between its batch's two commits.
async fn stop_between_commits(kit: &Kit) {
    retag_alpha_to_beta(kit).await;
    kit.scanner
        .set_between_commits_hook(Some(between(|| Box::pin(async { HookAction::Stop }))));
    let stopped = kit
        .pass(crate::services::own_library::scanner::PassRequest::Whole {
            full: false,
            accept: crate::services::own_library::scanner::AcceptMode::No,
        })
        .await;
    assert!(matches!(stopped, Err(PassError::Stopped)));
    kit.scanner.set_between_commits_hook(None);
    assert_eq!(refresh_marks(kit).await, 1, "the rows commit left its mark");
    assert_eq!(
        stale_album_links(kit).await,
        3,
        "the songs read Beta and still link Alpha"
    );
}

#[tokio::test]
async fn recovery_finishes_a_batch_stopped_between_its_commits() {
    let kit = Kit::new().await;
    stop_between_commits(&kit).await;
    let readers = kit.scanner.readers();
    let (lib, now) = (kit.lib, kit.clock.now_ms());
    let finished = crate::services::own_library::scanner::write_lib(&kit.store, false, move |conn| {
        crate::services::own_library::scanner::recover_album_refresh(conn, &readers, lib, now)
    })
    .await
    .expect("recovery commits");
    assert!(finished, "there was a batch to finish");
    assert_eq!(
        stale_album_links(&kit).await,
        0,
        "every song links the album its tags name"
    );
    assert_eq!(refresh_marks(&kit).await, 0, "the mark is cleared");
    assert!(
        merges(&kit)
            .await
            .iter()
            .any(|(kind, _, _, origin)| kind == "album" && origin == "scan"),
        "the emptied album's merge is queued as the refresh commit would have queued it"
    );
    kit.close().await;
}

#[tokio::test]
async fn the_next_pass_finishes_a_stopped_batch_before_it_reads() {
    let kit = Kit::new().await;
    stop_between_commits(&kit).await;
    kit.whole_pass().await;
    assert_eq!(
        stale_album_links(&kit).await,
        0,
        "the files did not change again, so only the pass-start recovery can fix the links"
    );
    assert_eq!(refresh_marks(&kit).await, 0);
    kit.close().await;
}

/// Hooks that do what the service's do around a pass: unheld intents settle first, a whole pass
/// marks the intents, and a proven whole pass drops the unresolved ones up to its mark.
struct Around(Ingest);

#[async_trait::async_trait]
impl PassHooks for Around {
    async fn pass_starting(&self) {
        self.0.finish_pending().await.expect("settles");
    }
    async fn whole_starting(&self) -> Option<i64> {
        Some(self.0.intent_mark().await.expect("marks"))
    }
    async fn pass_done(
        &self,
        request: &PassRequest,
        result: &Result<PassOutcome, PassError>,
        whole_mark: Option<i64>,
    ) {
        if matches!(request, PassRequest::Whole { .. })
            && let Ok(outcome) = result
            && outcome.end.proven
            && let Some(mark) = whole_mark
        {
            self.0.drop_unresolved(mark).await.expect("drops");
        }
    }
}

#[tokio::test]
async fn a_held_root_that_lists_nothing_stays_unproven_and_keeps_its_intent() {
    let kit = Kit::new().await;
    kit.fs
        .put("A/one.mp3", "title=One;album=Alpha;artist=Drake;track=1;dur=100");
    kit.whole_pass().await;
    let ingest = door(&kit);
    kit.scanner.set_pass_hooks(Some(Arc::new(Around(ingest.clone()))));
    let pending = ingest
        .begin_replace(
            &LibPath::from_text("A/one.mp3"),
            &LibPath::from_text("A/one.flac"),
        )
        .await
        .expect("records");
    // The caller is gone and so is the share: the root lists nothing at all, and the intent's
    // settle before the pass cannot tell what happened, so it stays.
    drop(pending);
    kit.fs.remove("A/one.mp3");
    let outcome = kit.whole_pass().await;
    assert_eq!(outcome.proof, "Unproven", "an empty listing proves nothing");
    assert_eq!(outcome.marked, 0);
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM pending_move").await,
        1,
        "the replace intent that held the row survives the pass"
    );
    kit.close().await;
}

#[tokio::test]
async fn held_rows_beside_a_missing_unheld_row_stay_unproven() {
    let kit = Kit::new().await;
    kit.fs
        .put("A/one.mp3", "title=One;album=Alpha;artist=Drake;track=1;dur=100");
    kit.fs
        .put("B/two.mp3", "title=Two;album=Beta;artist=Drake;track=1;dur=100");
    kit.whole_pass().await;
    let ingest = door(&kit);
    let pending = ingest
        .begin_replace(
            &LibPath::from_text("A/one.mp3"),
            &LibPath::from_text("A/one.flac"),
        )
        .await
        .expect("records");
    kit.fs.put(
        "A/one.flac",
        "title=One;album=Alpha;artist=Drake;track=1;dur=100;comment=flac",
    );
    kit.fs.remove("A/one.mp3");
    kit.fs.remove("B/two.mp3");
    let outcome = kit.whole_pass().await;
    assert_eq!(
        outcome.proof, "Unproven",
        "the unheld row is gone, so nothing proves the mount"
    );
    assert_eq!(outcome.marked, 0);
    drop(pending);
    kit.close().await;
}

#[tokio::test]
async fn a_proven_empty_pass_over_rows_leaves_the_stem_mark_where_it_was() {
    let kit = Kit::new().await;
    kit.fs.put(
        "A/01 Dont.mp3",
        "title=Don\u{2019}t;album=Alpha;artist=Drake;track=1;dur=180",
    );
    kit.fs.put(
        "A/02 Two.mp3",
        "title=Two;album=Alpha;artist=Drake;track=2;dur=120",
    );
    kit.whole_pass().await;
    let old_id = kit.id_at("A/01 Dont.mp3").await.expect("row");
    // An outside tool retags both files: every witness fails and the scoped pass re-reads them
    // in place, which taints both rows.
    kit.fs.put(
        "A/01 Dont.mp3",
        "title=Don\u{2019}t;album=Alpha;artist=Drake;track=1;dur=180;comment=x",
    );
    kit.fs.put(
        "A/02 Two.mp3",
        "title=Two;album=Alpha;artist=Drake;track=2;dur=120;comment=x",
    );
    kit.watcher_pass(&["A"], WindowMark::Closes).await;
    // Then the mp3 becomes a flac: this scoped pass cannot judge either and mints the flac a row.
    kit.fs.remove("A/01 Dont.mp3");
    kit.fs.put(
        "A/01 Dont.flac",
        "title=Don't;album=Alpha;artist=Drake;track=1;dur=180.5",
    );
    kit.watcher_pass(&["A"], WindowMark::Closes).await;
    let young = kit.id_at("A/01 Dont.flac").await.expect("the flac has a row");
    assert_ne!(young, old_id, "an unjudged pass keeps the new id for now");
    // Every present row is tainted: this whole pass proves empty and judges nothing.
    let empty = kit.whole_pass().await;
    assert_eq!(empty.proof, "ProvenEmpty");
    assert_eq!(kit.id_at("A/01 Dont.flac").await.as_deref(), Some(young.as_str()));
    // The next whole pass judges, and the flac minted before the empty pass is still offered to
    // the stem tier.
    let judged = kit.whole_pass().await;
    assert_eq!(judged.proof, "Proven");
    assert_eq!(
        kit.id_at("A/01 Dont.flac").await.as_deref(),
        Some(old_id.as_str()),
        "the young row pairs with the mp3's row"
    );
    kit.close().await;
}
