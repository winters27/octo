use std::borrow::Cow;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use futures::FutureExt;
use futures::future::{BoxFuture, join_all};
use rusqlite::{Connection, params};

use super::super::host::{
    AppTrashRow, AttentionHost, Caller, ChangedFile, Done, Effect, FailureRow, HealthFindings,
    InterruptedRun, LibraryRead, PoolTrashRow, RunTrashRow, Sources, SplitRow, SweepSong, TrashList,
    UpgradeRow,
};
use super::super::{CopyRow, DAY_MS, Dismissal, Fix, PAGE_MAX, Refusal, octo_codes, sql, words};
use super::{ActAsk, AttentionHub};
use crate::services::accounts::Principal;
use crate::services::own_library::schema::test_db;

const NOW: i64 = 40 * DAY_MS;
/// Size 1000, written at the Unix epoch, as the sweep stamps it.
const STAMP: &str = "1000:621355968000000000";

#[derive(Default)]
struct World {
    health: Option<HealthFindings>,
    tags: Vec<SweepSong>,
    versions: Vec<SweepSong>,
    upgrades: Vec<UpgradeRow>,
    failures: Vec<FailureRow>,
    runs: Vec<InterruptedRun>,
    changed: Vec<ChangedFile>,
    trash: TrashList,
    closed: bool,
    unread: bool,
    failures_unread: bool,
}

struct FakeHost {
    db: parking_lot::Mutex<Connection>,
    world: parking_lot::Mutex<World>,
    lib: i64,
    base: AtomicU64,
    gathers: AtomicUsize,
    applied: parking_lot::Mutex<Vec<Effect>>,
    quiet_apply: AtomicBool,
}

impl FakeHost {
    /// Something a source reads changed, as a store commit moves the running server's key.
    fn moved(&self) {
        self.base.fetch_add(1, Ordering::SeqCst);
    }

    fn gathers(&self) -> usize {
        self.gathers.load(Ordering::SeqCst)
    }

    fn applied(&self) -> Vec<Effect> {
        self.applied.lock().clone()
    }
}

fn named_ids(world: &World) -> Vec<String> {
    let mut ids: Vec<String> = world
        .tags
        .iter()
        .chain(&world.versions)
        .map(|song| song.id.clone())
        .collect();
    if let Some(health) = &world.health {
        ids.extend(health.duplicates.iter().flatten().map(|copy| copy.id.clone()));
        for split in &health.splits {
            ids.push(split.lead.clone());
            ids.extend(split.moving.iter().cloned());
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

impl AttentionHost for FakeHost {
    fn key(&self) -> BoxFuture<'_, u64> {
        let key = self.base.load(Ordering::SeqCst);
        async move { key }.boxed()
    }

    fn gather(&self) -> BoxFuture<'_, Sources> {
        self.gathers.fetch_add(1, Ordering::SeqCst);
        let world = self.world.lock();
        let library = if world.closed {
            LibraryRead::NotOpen
        } else if world.unread {
            LibraryRead::Failed
        } else {
            LibraryRead::Read(
                sql::read_all(&self.db.lock(), &named_ids(&world)).expect("the database kinds read"),
            )
        };
        let failures = if world.failures_unread {
            Err(Refusal::failed(words::TRY_AGAIN))
        } else {
            Ok(world.failures.clone())
        };
        let sources = Sources {
            library,
            health: world.health.clone(),
            tags: world.tags.clone(),
            versions: world.versions.clone(),
            upgrades: world.upgrades.clone(),
            failures,
            runs: world.runs.clone(),
            changed: world.changed.clone(),
            trash: world.trash.clone(),
            now_ms: NOW,
        };
        async move { sources }.boxed()
    }

    fn trash(&self) -> BoxFuture<'_, Result<TrashList, Refusal>> {
        let trash = self.world.lock().trash.clone();
        async move { Ok(trash) }.boxed()
    }

    fn dismiss(&self, mark: Dismissal) -> BoxFuture<'_, Result<(), Refusal>> {
        let done = sql::dismiss(&self.db.lock(), &mark).map_err(|_| Refusal::failed("mark"));
        async move { done }.boxed()
    }

    fn undismiss(&self, kind: String, key: String) -> BoxFuture<'_, Result<bool, Refusal>> {
        let done = sql::undismiss(&self.db.lock(), &kind, &key).map_err(|_| Refusal::failed("mark"));
        async move { done }.boxed()
    }

    fn apply(&self, effect: Effect, _caller: Caller) -> BoxFuture<'_, Result<Done, Refusal>> {
        self.applied.lock().push(effect);
        if !self.quiet_apply.load(Ordering::SeqCst) {
            self.moved();
        }
        async move { Ok(Done::words("applied")) }.boxed()
    }

    fn now_ms(&self) -> i64 {
        NOW
    }
}

fn caller() -> Caller {
    Caller {
        username: "ana".to_string(),
        principal: Principal::System,
    }
}

/// A present song, read, with every tag, a length, a picture, lyrics and the sweep's stamp.
fn live_song(conn: &Connection, lib: i64, id: &str) -> i64 {
    let sk = test_db::add_song(conn, lib, id, &format!("L/{id}.flac"));
    conn.execute(
        r#"UPDATE song SET read_at = 1000, title = ?2, artist = 'Artist', album = 'Album',
               album_artist = 'Artist', year = 2001, genre = 'Rock', track_number = 1,
               duration = 200, has_cover_art = 1, lyrics = '[{"lang":"eng"}]',
               size = 1000, mtime_ns = 0
           WHERE sk = ?1"#,
        params![sk, format!("Song {id}")],
    )
    .expect("the song reads");
    sk
}

fn sweep(id: &str, stamp: &str, why: &str) -> SweepSong {
    SweepSong {
        id: id.to_string(),
        title: format!("Song {id}"),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        stamp: stamp.to_string(),
        why: why.to_string(),
        is_id: format!("rec-{id}"),
    }
}

fn copy(id: &str, best: bool) -> CopyRow {
    CopyRow {
        id: id.to_string(),
        title: format!("Song {id}"),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        path: format!("L/{id}.flac"),
        suffix: "flac".to_string(),
        bit_rate: 900,
        best,
    }
}

fn upgrade(id: &str, state: &str) -> UpgradeRow {
    UpgradeRow {
        id: id.to_string(),
        title: format!("Song {id}"),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        state: state.to_string(),
        detail: None,
        checks: vec!["Checked Qobuz.".to_string()],
        updated_ms: NOW - 5,
    }
}

fn failure(user: &str, key: &str, import: bool) -> FailureRow {
    FailureRow {
        user: user.to_string(),
        key: key.to_string(),
        import,
        title: format!("Song {key}"),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        why: "No source had it.".to_string(),
        at_ms: NOW - 9,
    }
}

/// One problem of every kind but no-cover and missing-tags (7.30's tests own those), plus the
/// rows the liveness and stamp checks must drop.
fn planted() -> FakeHost {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let gone = test_db::add_missing_song(&conn, lib, "gone1", "L/gone1.flac");
    conn.execute(
        "UPDATE song SET missing_kind = 'gone', title = 'Song gone1' WHERE sk = ?1",
        [gone],
    )
    .expect("missing");
    let bad = live_song(&conn, lib, "bad1");
    conn.execute(
        "UPDATE song SET read_error = 'not a FLAC header', read_error_kind = 'permanent'
         WHERE sk = ?1",
        [bad],
    )
    .expect("unreadable");
    let short = live_song(&conn, lib, "len1");
    conn.execute("UPDATE song SET duration = 0 WHERE sk = ?1", [short])
        .expect("no length");
    let folder = test_db::add_folder(&conn, lib, "fold1", "C/D");
    conn.execute("UPDATE folder SET lyrics = '[]' WHERE fk = ?1", [folder])
        .expect("a walked folder");
    let quiet = live_song(&conn, lib, "lyr1");
    conn.execute(
        "UPDATE song SET folder_fk = ?2, lyrics = '' WHERE sk = ?1",
        [quiet, folder],
    )
    .expect("no lyrics");
    for id in ["t1", "v1", "d1", "d2", "d3", "j1", "j2"] {
        live_song(&conn, lib, id);
    }
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)",
        params![format!("held:{lib}"), r#"{"count":3,"since_pass":7,"files":[]}"#],
    )
    .expect("held absences");

    let world = World {
        health: Some(HealthFindings {
            duplicates: vec![vec![
                copy("d2", true),
                copy("d1", false),
                copy("d3", false),
                copy("gone1", false),
            ]],
            splits: vec![SplitRow {
                title: "Album".to_string(),
                artist: "Artist".to_string(),
                album_ids: vec!["a2".to_string(), "a1".to_string()],
                lead: "j1".to_string(),
                moving: vec!["j2".to_string(), "gone1".to_string()],
                does: "Moves 1 song onto Album.".to_string(),
            }],
        }),
        tags: vec![
            sweep("t1", STAMP, "The tags say Live; the audio is the studio take."),
            sweep(
                "d1",
                "999:621355968000000000",
                "A finding made before the file changed.",
            ),
            sweep("nobody", STAMP, "A song the library no longer holds."),
        ],
        versions: vec![sweep("v1", STAMP, "")],
        upgrades: vec![
            upgrade("u1", "queued"),
            upgrade("u2", "failed"),
            upgrade("u3", "done"),
        ],
        failures: vec![failure("ana", "k1", false), failure("bo", "k2", true)],
        runs: vec![InterruptedRun {
            run_id: "r1".to_string(),
            label: "Fix 40 songs".to_string(),
            started_by: "ana".to_string(),
            at_ms: NOW - 100,
            done: 12,
            total: 40,
        }],
        changed: vec![ChangedFile {
            run_id: "r1".to_string(),
            pk: 5,
            song_id: "t1".to_string(),
            title: "Song t1".to_string(),
            artist: "Artist".to_string(),
            at_ms: NOW - 50,
        }],
        trash: TrashList {
            run: vec![
                RunTrashRow {
                    pk: 11,
                    run_id: "r9".to_string(),
                    song_id: "x11".to_string(),
                    title: "Song x11".to_string(),
                    removed_by: "ana".to_string(),
                    removed_ms: NOW - DAY_MS,
                    ..RunTrashRow::default()
                },
                RunTrashRow {
                    pk: 12,
                    run_id: "r9".to_string(),
                    song_id: "x12".to_string(),
                    title: "Song x12".to_string(),
                    removed_by: "ana".to_string(),
                    removed_ms: NOW - 31 * DAY_MS,
                    ..RunTrashRow::default()
                },
            ],
            app: vec![
                AppTrashRow {
                    id: "a9".to_string(),
                    title: "Song a9".to_string(),
                    removed_by: "bo".to_string(),
                    removed_ms: NOW - 2 * DAY_MS,
                    key: Some("k9".to_string()),
                    blocks_downloads: true,
                    ..AppTrashRow::default()
                },
                AppTrashRow {
                    id: "a8".to_string(),
                    title: "Song a8".to_string(),
                    removed_by: "bo".to_string(),
                    removed_ms: NOW - 1_000,
                    ..AppTrashRow::default()
                },
            ],
            // `pool_row` adds Family trash where a test needs it
            pool: vec![],
        },
        closed: false,
        unread: false,
        failures_unread: false,
    };
    FakeHost {
        db: parking_lot::Mutex::new(conn),
        world: parking_lot::Mutex::new(world),
        lib,
        base: AtomicU64::new(0),
        gathers: AtomicUsize::new(0),
        applied: parking_lot::Mutex::new(Vec::new()),
        quiet_apply: AtomicBool::new(false),
    }
}

/// Every key in the list, walking all its pages.
async fn all_keys(hub: &AttentionHub, host: &FakeHost) -> Vec<String> {
    let mut keys = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = hub
            .list(host, None, cursor.as_deref(), PAGE_MAX)
            .await
            .expect("a page");
        keys.extend(page.items.iter().map(|item| item.key.clone()));
        match page.next {
            Some(next) => cursor = Some(next),
            None => return keys,
        }
    }
}

/// The check the list shows now for this kind and key.
async fn check_of(hub: &AttentionHub, host: &FakeHost, kind: &str, key: &str) -> String {
    hub.snapshot(host)
        .await
        .expect("a snapshot")
        .find(kind, key)
        .map(|item| item.check.clone())
        .unwrap_or_else(|| panic!("{kind} {key} is listed"))
}

async fn act(
    hub: &AttentionHub,
    host: &FakeHost,
    kind: &str,
    key: &str,
    action: &str,
    keep: &str,
) -> Result<Done, Refusal> {
    let check = hub
        .snapshot(host)
        .await
        .ok()
        .and_then(|snapshot| snapshot.find(kind, key).map(|item| item.check.clone()))
        .unwrap_or_default();
    hub.act(
        host,
        ActAsk {
            kind: kind.to_string(),
            key: key.to_string(),
            action: action.to_string(),
            check,
            keep: keep.to_string(),
            ..ActAsk::default()
        },
        caller(),
    )
    .await
}

fn lyrics_ask(ids: &[&str]) -> ActAsk {
    ActAsk {
        kind: "no-lyrics".to_string(),
        action: "findLyrics".to_string(),
        ids: ids.iter().map(|id| id.to_string()).collect(),
        ..ActAsk::default()
    }
}

/// A Family trash file: a pool file no member had any more.
fn pool_row(path: &str, removed_ms: i64) -> PoolTrashRow {
    PoolTrashRow {
        path: path.to_string(),
        title: "Pool song".to_string(),
        removed_by: "family".to_string(),
        removed_ms,
        ..PoolTrashRow::default()
    }
}

fn trash_ask(key: &str, action: &str, count: Option<usize>) -> ActAsk {
    ActAsk {
        kind: "trash".to_string(),
        key: key.to_string(),
        action: action.to_string(),
        count,
        ..ActAsk::default()
    }
}

#[tokio::test]
async fn every_kind_lists_its_item_and_drops_stale_or_dead_findings() {
    let host = planted();
    let hub = AttentionHub::new();
    let page = hub.list(&host, None, None, PAGE_MAX).await.expect("the list");
    let counts: Vec<(&str, usize)> = page.counts.clone();
    assert_eq!(
        counts,
        vec![
            ("missing", 1),
            ("unreadable", 1),
            ("no-cover", 0),
            ("missing-tags", 0),
            ("no-length", 1),
            ("tag-mismatch", 1),
            ("versions", 1),
            ("duplicates", 1),
            ("split-album", 1),
            ("no-lyrics", 1),
            ("better-copy", 2),
            ("held", 1),
            ("failed-download", 1),
            ("not-found-import", 1),
            ("interrupted-edit", 2),
            ("old-trash", 1),
        ]
    );
    assert_eq!(page.total, 16);
    assert_eq!(page.trash, 4);
    assert!(page.capped.is_empty());
    let snapshot = hub.snapshot(&host).await.expect("cached");
    let tags = &snapshot.lists[5].items;
    assert_eq!(tags.len(), 1, "the stale stamp and the unknown song are dropped");
    assert_eq!(tags[0].key, "song:t1");
    let group = snapshot
        .find("duplicates", "dup:d1,d2,d3")
        .expect("the live copies");
    assert_eq!(group.copies.len(), 3, "the missing copy is dropped");
    assert_eq!(group.detail, "Artist · 3 copies");
    let split = snapshot.find("split-album", "split:a1,a2").expect("the split");
    assert_eq!(split.song_ids, vec!["j1", "j2"], "only live songs move");
    assert_eq!(
        snapshot.find("versions", "song:v1").map(|item| item.why.as_str()),
        Some(words::VERSION_WHY)
    );
    assert_eq!(
        snapshot
            .find("interrupted-edit", "changed:r1:5")
            .map(|item| item.why.as_str()),
        Some(words::CHANGED_OUTSIDE)
    );
    for list in &snapshot.lists {
        for item in &list.items {
            assert!(
                matches!(item.fixes.last().map(|fix| fix.id), Some("dismiss" | "keepBoth")),
                "{} ends with This is fine or Keep both",
                item.key
            );
            assert!(!item.why.is_empty(), "{} says why", item.key);
        }
    }
}

#[tokio::test]
async fn each_server_fix_reaches_its_one_effect() {
    let host = planted();
    let lib = host.lib;
    let hub = AttentionHub::new();
    let held = format!("held:{lib}:7");
    let rows: Vec<(&str, &str, &str, &str, Effect)> = vec![
        (
            "missing",
            "song:gone1",
            "lookForIt",
            "",
            Effect::LookFor {
                lib,
                dir: b"L".to_vec(),
            },
        ),
        (
            "missing",
            "song:gone1",
            "remove",
            "",
            Effect::Forget {
                lib,
                id: "gone1".into(),
            },
        ),
        (
            "unreadable",
            "song:bad1",
            "tryAgain",
            "",
            Effect::ReadAgain {
                lib,
                rel: b"L/bad1.flac".to_vec(),
                id: "bad1".into(),
                kind: "unreadable",
            },
        ),
        (
            "unreadable",
            "song:bad1",
            "findReplacement",
            "",
            Effect::Upgrade { id: "bad1".into() },
        ),
        (
            "unreadable",
            "song:bad1",
            "trash",
            "",
            Effect::Trash {
                ids: vec!["bad1".into()],
            },
        ),
        (
            "no-length",
            "song:len1",
            "readAgain",
            "",
            Effect::ReadAgain {
                lib,
                rel: b"L/len1.flac".to_vec(),
                id: "len1".into(),
                kind: "no-length",
            },
        ),
        (
            "no-length",
            "song:len1",
            "trash",
            "",
            Effect::Trash {
                ids: vec!["len1".into()],
            },
        ),
        (
            "versions",
            "song:v1",
            "keepThis",
            "",
            Effect::KeepVersion { id: "v1".into() },
        ),
        (
            "duplicates",
            "dup:d1,d2,d3",
            "keepThis",
            "d2",
            Effect::KeepThis {
                keep: "d2".into(),
                others: vec!["d1".into(), "d3".into()],
            },
        ),
        (
            "split-album",
            "split:a1,a2",
            "join",
            "",
            Effect::Join {
                lead: "j1".into(),
                moving: vec!["j2".into()],
            },
        ),
        (
            "better-copy",
            "song:u1",
            "cancel",
            "",
            Effect::CancelUpgrade { id: "u1".into() },
        ),
        (
            "better-copy",
            "song:u2",
            "getBetter",
            "",
            Effect::Upgrade { id: "u2".into() },
        ),
        ("held", held.as_str(), "checkNow", "", Effect::CheckNow),
        (
            "failed-download",
            "fail:ana:k1",
            "retry",
            "",
            Effect::Retry {
                user: "ana".into(),
                key: "k1".into(),
                another: false,
            },
        ),
        (
            "not-found-import",
            "fail:bo:k2",
            "findAnother",
            "",
            Effect::Retry {
                user: "bo".into(),
                key: "k2".into(),
                another: true,
            },
        ),
    ];
    for (kind, key, action, keep, effect) in rows {
        let before = host.gathers();
        let done = act(&hub, &host, kind, key, action, keep)
            .await
            .unwrap_or_else(|refused| panic!("{kind} {action}: {refused:?}"));
        assert_eq!(done.words, "applied");
        assert_eq!(host.applied().last(), Some(&effect), "{kind} {action}");
        hub.list(&host, None, None, 1).await.expect("the list");
        assert!(host.gathers() > before, "{kind} {action} rebuilds the list");
    }
}

#[tokio::test]
async fn a_fix_that_commits_nothing_to_the_library_still_rebuilds_the_list() {
    let host = planted();
    let hub = AttentionHub::new();
    let held = format!("held:{}:7", host.lib);
    hub.list(&host, None, None, 1).await.expect("the list");
    host.quiet_apply.store(true, Ordering::SeqCst);
    let before = host.gathers();
    act(&hub, &host, "held", &held, "checkNow", "")
        .await
        .expect("check now runs");
    hub.list(&host, None, None, 1).await.expect("the list");
    assert!(host.gathers() > before, "check now rebuilds the list");
}

#[tokio::test]
async fn fixes_the_player_runs_and_strangers_are_refused_here() {
    let host = planted();
    let hub = AttentionHub::new();
    let rows = [
        ("tag-mismatch", "song:t1", "edit", ""),
        ("tag-mismatch", "song:t1", "lookUp", ""),
        ("interrupted-edit", "run:r1", "finish", ""),
        ("interrupted-edit", "run:r1", "putBack", ""),
        ("interrupted-edit", "changed:r1:5", "edit", ""),
        ("missing", "song:gone1", "trash", ""),
        ("missing", "song:gone1", "keepBoth", ""),
        ("old-trash", "old:777600000", "openTrash", ""),
        ("duplicates", "dup:d1,d2,d3", "keepThis", "gone1"),
        ("duplicates", "dup:d1,d2,d3", "keepThis", ""),
    ];
    for (kind, key, action, keep) in rows {
        let refused = act(&hub, &host, kind, key, action, keep)
            .await
            .expect_err("refused");
        assert_eq!(refused.code, 10, "{kind} {action}");
        assert_eq!(refused.words, words::NOT_HERE, "{kind} {action}");
    }
    let unknown = act(&hub, &host, "colors", "song:t1", "edit", "")
        .await
        .expect_err("refused");
    assert_eq!(unknown.words, words::UNKNOWN_KIND);
    assert!(host.applied().is_empty(), "nothing ran");
}

#[tokio::test]
async fn this_is_fine_hides_every_kind_and_undo_brings_each_back() {
    let host = planted();
    let hub = AttentionHub::new();
    let all = all_keys(&hub, &host).await;
    assert_eq!(all.len(), 16);
    let snapshot = hub.snapshot(&host).await.expect("a snapshot");
    let items: Vec<(String, String)> = snapshot
        .lists
        .iter()
        .flat_map(|list| {
            list.items
                .iter()
                .map(|item| (item.kind.to_string(), item.key.clone()))
        })
        .collect();
    drop(snapshot);
    for (n, (kind, key)) in items.iter().enumerate() {
        let done = act(&hub, &host, kind, key, "dismiss", "").await.expect("marked");
        assert_eq!(done.words, words::MARKED_FINE);
        let left = all_keys(&hub, &host).await;
        assert!(!left.contains(key), "{kind} {key} is hidden");
        assert_eq!(left.len(), 15 - n, "one fewer after {kind}");
    }
    let page = hub.list(&host, None, None, PAGE_MAX).await.expect("the list");
    assert_eq!(page.total, 0, "every count drops with its marks");
    for (kind, key) in &items {
        let done = act(&hub, &host, kind, key, "undismiss", "")
            .await
            .expect("lifted");
        assert_eq!(done.words, words::BACK_ON_LIST);
    }
    assert_eq!(all_keys(&hub, &host).await, all, "every item is back, in order");
    let again = act(&hub, &host, "missing", "song:gone1", "undismiss", "")
        .await
        .expect_err("no mark left");
    assert_eq!(again.code, 70);
    assert!(host.applied().is_empty(), "a mark changes nothing in the library");
}

#[tokio::test]
async fn a_smaller_duplicate_group_inside_a_marked_one_stays_hidden() {
    let host = planted();
    let hub = AttentionHub::new();
    act(&hub, &host, "duplicates", "dup:d1,d2,d3", "dismiss", "")
        .await
        .expect("marked");
    let marks = sql::dismissed(&host.db.lock()).expect("marks");
    assert_eq!(marks[0].members.as_deref(), Some("d1,d2,d3"));

    // The health check runs again after d3 left the library
    host.world.lock().health.as_mut().expect("health").duplicates =
        vec![vec![copy("d1", true), copy("d2", false)]];
    host.moved();
    let page = hub
        .list(&host, Some("duplicates"), None, PAGE_MAX)
        .await
        .expect("the list");
    assert!(page.items.is_empty(), "d1,d2 sits inside the marked group");

    // A new copy joins the pair: a group the mark does not cover
    host.world.lock().health.as_mut().expect("health").duplicates =
        vec![vec![copy("d1", true), copy("d2", false), copy("t1", false)]];
    host.moved();
    let page = hub
        .list(&host, Some("duplicates"), None, PAGE_MAX)
        .await
        .expect("the list");
    let keys: Vec<&str> = page.items.iter().map(|item| item.key.as_str()).collect();
    assert_eq!(keys, vec!["dup:d1,d2,t1"]);
}

#[tokio::test]
async fn a_changed_or_gone_item_is_refused_with_this_changed() {
    let host = planted();
    let hub = AttentionHub::new();
    let stale = hub
        .act(
            &host,
            ActAsk {
                kind: "missing".to_string(),
                key: "song:gone1".to_string(),
                action: "remove".to_string(),
                check: "0000000000000000".to_string(),
                ..ActAsk::default()
            },
            caller(),
        )
        .await
        .expect_err("a wrong check");
    assert_eq!(
        (stale.code, stale.octo_code, stale.words.as_str()),
        (70, octo_codes::CHANGED, words::CHANGED)
    );

    let seen = check_of(&hub, &host, "tag-mismatch", "song:t1").await;
    host.world.lock().tags[0].why = "The tags say Remix; the audio is the album take.".to_string();
    host.moved();
    let moved = hub
        .act(
            &host,
            ActAsk {
                kind: "tag-mismatch".to_string(),
                key: "song:t1".to_string(),
                action: "dismiss".to_string(),
                check: seen,
                ..ActAsk::default()
            },
            caller(),
        )
        .await
        .expect_err("what it shows changed");
    assert_eq!(moved.code, 70);

    let gone = act(&hub, &host, "missing", "song:nobody", "remove", "")
        .await
        .expect_err("not listed");
    assert_eq!(gone.code, 70);
    assert!(host.applied().is_empty(), "nothing ran");
    assert!(
        sql::dismissed(&host.db.lock()).expect("marks").is_empty(),
        "nothing marked"
    );
}

#[tokio::test]
async fn the_snapshot_is_reused_until_something_it_reads_moves() {
    let host = planted();
    let hub = AttentionHub::new();
    hub.list(&host, None, None, 10).await.expect("the list");
    hub.list(&host, None, None, 10).await.expect("the list");
    assert_eq!(host.gathers(), 1, "an unchanged library is read once");
    host.moved();
    hub.list(&host, None, None, 10).await.expect("the list");
    assert_eq!(host.gathers(), 2, "a commit rebuilds");
    hub.bump();
    hub.list(&host, None, None, 10).await.expect("the list");
    assert_eq!(host.gathers(), 3, "a bump rebuilds");
    act(
        &hub,
        &host,
        "held",
        &format!("held:{}:7", host.lib),
        "dismiss",
        "",
    )
    .await
    .expect("marked");
    assert_eq!(host.gathers(), 3, "the fix reuses the snapshot it checks against");
    hub.list(&host, None, None, 10).await.expect("the list");
    assert_eq!(host.gathers(), 4, "a mark rebuilds");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_snapshot_is_built_at_a_time() {
    let host = planted();
    let hub = AttentionHub::new();
    let built = join_all((0..8).map(|_| hub.snapshot(&host))).await;
    let first = built[0].as_ref().expect("built").clone();
    for snapshot in &built {
        let snapshot = snapshot.as_ref().expect("built");
        assert!(
            std::sync::Arc::ptr_eq(snapshot, &first),
            "every caller shares one"
        );
    }
    assert_eq!(host.gathers(), 1, "eight callers, one build");
}

#[tokio::test]
async fn paging_walks_every_item_once_and_rejects_strange_cursors() {
    let host = planted();
    let hub = AttentionHub::new();
    let whole = hub.list(&host, None, None, PAGE_MAX).await.expect("the list");
    let mut walked = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = hub.list(&host, None, cursor.as_deref(), 3).await.expect("a page");
        assert!(page.items.len() <= 3);
        walked.extend(page.items.iter().map(|item| item.key.clone()));
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let whole_keys: Vec<String> = whole.items.iter().map(|item| item.key.clone()).collect();
    assert_eq!(walked, whole_keys);
    let one = hub
        .list(&host, Some("better-copy"), None, PAGE_MAX)
        .await
        .expect("a kind");
    let keys: Vec<&str> = one.items.iter().map(|item| item.key.as_str()).collect();
    assert_eq!(keys, vec!["song:u1", "song:u2"], "the finished job is not listed");
    assert_eq!(one.total, 16, "the count stays the whole list's");
    for cursor in ["x", "99|song:a", "|"] {
        let refused = hub
            .list(&host, None, Some(cursor), 10)
            .await
            .expect_err("a strange cursor");
        assert_eq!((refused.code, refused.words.as_str()), (10, words::BAD_CURSOR));
    }
}

#[tokio::test]
async fn trash_lists_both_trashes_newest_first_from_the_snapshot() {
    let host = planted();
    let hub = AttentionHub::new();
    let page = hub.trash_page(&host, None, 3).await.expect("the trash");
    let shown: Vec<&str> = page.rows.iter().map(|row| row.key.as_str()).collect();
    assert_eq!(shown, vec!["app:a8", "run:r9:11", "app:a9"]);
    assert_eq!((page.run_count, page.app_count), (2, 2));
    assert_eq!(page.total, 16, "the kinds' counts come with it");
    assert_eq!(page.next.as_deref(), Some("3"));
    let rest = hub.trash_page(&host, Some("3"), 3).await.expect("the rest");
    let shown: Vec<&str> = rest.rows.iter().map(|row| row.key.as_str()).collect();
    assert_eq!(shown, vec!["run:r9:12"], "a row past 30 days is still listed");
    assert_eq!(rest.next, None);
    assert_eq!(rest.rows[0].item, Some(12));
    assert_eq!(rest.rows[0].run_id.as_deref(), Some("r9"));
    let shown = serde_json::to_value(&rest.rows[0]).expect("json");
    assert!(
        shown.get("goneAt").is_none() && shown.get("daysLeft").is_none(),
        "no end date"
    );
    assert_eq!(
        host.gathers(),
        1,
        "the list and both trash pages share one snapshot"
    );
}

#[tokio::test]
async fn old_trash_is_one_item_that_opens_the_trash_and_waits_for_the_next_old_song() {
    let host = planted();
    let hub = AttentionHub::new();
    let snapshot = hub.snapshot(&host).await.expect("a snapshot");
    let item = snapshot
        .find("old-trash", "old:777600000")
        .expect("x12 is 31 days old");
    assert_eq!(item.title, "Trash holds 1 song from more than 30 days ago");
    assert_eq!(item.why, words::OLD_TRASH_WHY);
    let fixes: Vec<(&str, Option<&str>)> = item.fixes.iter().map(|fix| (fix.id, fix.client)).collect();
    assert_eq!(fixes, vec![("openTrash", Some("trash")), ("dismiss", None)]);
    drop(snapshot);
    act(&hub, &host, "old-trash", "old:777600000", "dismiss", "")
        .await
        .expect("marked");
    let page = hub
        .list(&host, Some("old-trash"), None, PAGE_MAX)
        .await
        .expect("the list");
    assert!(
        page.items.is_empty(),
        "the mark holds while no other song turns old"
    );

    // x11 turns old too: a newer old song, so a new key the mark does not cover
    host.world.lock().trash.run[0].removed_ms = NOW - 30 * DAY_MS - 1;
    host.moved();
    let page = hub
        .list(&host, Some("old-trash"), None, PAGE_MAX)
        .await
        .expect("the list");
    let titles: Vec<&str> = page.items.iter().map(|item| item.title.as_str()).collect();
    assert_eq!(titles, vec!["Trash holds 2 songs from more than 30 days ago"]);
    assert!(host.applied().is_empty(), "nothing is deleted on its own");
}

#[tokio::test]
async fn keep_both_marks_the_pair_and_a_new_copy_or_recording_brings_it_back() {
    let host = planted();
    let hub = AttentionHub::new();
    let snapshot = hub.snapshot(&host).await.expect("a snapshot");
    let group = snapshot.find("duplicates", "dup:d1,d2,d3").expect("the group");
    assert_eq!(
        group
            .fixes
            .iter()
            .map(|fix| (fix.id, fix.label))
            .collect::<Vec<_>>(),
        vec![("keepThis", "Keep this one"), ("keepBoth", "Keep all")],
        "three copies say Keep all"
    );
    let version = snapshot.find("versions", "song:v1").expect("the version");
    assert_eq!(version.members, vec!["v1", "is:rec-v1"]);
    assert_eq!(version.fixes.last().map(|fix| fix.label), Some("Keep both"));
    drop(snapshot);

    let done = act(&hub, &host, "duplicates", "dup:d1,d2,d3", "keepBoth", "")
        .await
        .expect("kept");
    assert_eq!((done.words.as_str(), done.state), (words::KEPT_BOTH, "fixed"));
    let done = act(&hub, &host, "versions", "song:v1", "keepBoth", "")
        .await
        .expect("kept");
    assert_eq!(done.words, words::KEPT_BOTH);
    let left = all_keys(&hub, &host).await;
    assert!(
        left.iter()
            .all(|key| key != "song:v1" && !key.starts_with("dup:"))
    );

    // A third copy joins, and v1 is read as another recording
    {
        let mut world = host.world.lock();
        world.health.as_mut().expect("health").duplicates =
            vec![vec![copy("d1", true), copy("d2", false), copy("t1", false)]];
        world.versions[0].is_id = "rec-other".to_string();
    }
    host.moved();
    let keys = all_keys(&hub, &host).await;
    assert!(
        keys.contains(&"dup:d1,d2,t1".to_string()),
        "a group the mark does not cover"
    );
    assert!(
        keys.contains(&"song:v1".to_string()),
        "a new pair is a new question"
    );

    let refused = act(&hub, &host, "tag-mismatch", "song:t1", "keepBoth", "")
        .await
        .expect_err("tag findings offer no Keep both");
    assert_eq!(refused.words, words::NOT_HERE);
    assert!(host.applied().is_empty(), "Keep both changes no file");
}

#[tokio::test]
async fn find_lyrics_sends_only_listed_songs_and_at_most_fifty() {
    let host = planted();
    let hub = AttentionHub::new();
    let done = hub
        .act(&host, lyrics_ask(&["lyr1", "t1", "nobody"]), caller())
        .await
        .expect("a batch");
    assert_eq!(done.words, "applied");
    assert_eq!(
        host.applied(),
        vec![Effect::FindLyrics {
            ids: vec!["lyr1".into()]
        }]
    );
    let none = hub
        .act(&host, lyrics_ask(&["t1"]), caller())
        .await
        .expect_err("no listed song");
    assert_eq!(none.code, 70);
    let many: Vec<String> = (0..51).map(|n| format!("s{n}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let refused = hub
        .act(&host, lyrics_ask(&many), caller())
        .await
        .expect_err("too many");
    assert_eq!((refused.code, refused.words.as_str()), (10, words::TOO_MANY));
    assert_eq!(host.applied().len(), 1);
}

#[tokio::test]
async fn a_better_copy_search_already_running_offers_no_cancel() {
    let host = planted();
    host.world.lock().upgrades = vec![upgrade("u1", "working"), upgrade("u4", "waiting")];
    let hub = AttentionHub::new();
    let snapshot = hub.snapshot(&host).await.expect("a snapshot");
    let fixes = |key: &str| -> Vec<&'static str> {
        snapshot
            .find("better-copy", key)
            .expect("listed")
            .fixes
            .iter()
            .map(|fix| fix.id)
            .collect()
    };
    assert_eq!(fixes("song:u1"), vec!["dismiss"]);
    assert_eq!(fixes("song:u4"), vec!["cancel", "dismiss"]);
    drop(snapshot);
    let refused = act(&hub, &host, "better-copy", "song:u1", "cancel", "")
        .await
        .expect_err("the queue cannot take back a running search");
    assert_eq!(refused.words, words::NOT_HERE);
}

#[tokio::test]
async fn a_failed_download_offers_search_again() {
    let host = planted();
    let hub = AttentionHub::new();
    let snapshot = hub.snapshot(&host).await.expect("a snapshot");
    let item = snapshot.find("failed-download", "fail:ana:k1").expect("listed");
    let labels: Vec<&str> = item.fixes.iter().map(|fix| fix.label).collect();
    assert_eq!(labels, vec!["Retry", "Search again", "This is fine"]);
    assert_eq!(item.fixes[1].does, words::SEARCH_AGAIN_DOES);
}

#[tokio::test]
async fn the_trash_merges_a_family_pool_row_newest_first_and_counts_it_as_old() {
    let host = planted();
    host.world.lock().trash.pool = vec![
        pool_row("/m/.octo-trash/p.flac", NOW - 500),
        pool_row("/m/.octo-trash/q.flac", NOW - 35 * DAY_MS),
    ];
    let hub = AttentionHub::new();
    let page = hub.trash_page(&host, None, PAGE_MAX).await.expect("the trash");
    let shown: Vec<&str> = page.rows.iter().map(|row| row.key.as_str()).collect();
    assert_eq!(
        shown,
        vec![
            "pool:/m/.octo-trash/p.flac",
            "app:a8",
            "run:r9:11",
            "app:a9",
            "run:r9:12",
            "pool:/m/.octo-trash/q.flac",
        ]
    );
    assert_eq!((page.run_count, page.app_count, page.pool_count), (2, 2, 2));
    let row = serde_json::to_value(&page.rows[0]).expect("json");
    assert_eq!(
        (row["source"].as_str(), row["removedBy"].as_str()),
        (Some("pool"), Some("family"))
    );
    assert!(row.get("runId").is_none() && row.get("item").is_none());
    assert_eq!(row["blocksDownloads"], false);

    // q is 35 days old: Old trash counts it beside x12, keyed by the newer of the two
    let snapshot = hub.snapshot(&host).await.expect("a snapshot");
    let item = snapshot.find("old-trash", "old:777600000").expect("old trash");
    assert_eq!(item.title, "Trash holds 2 songs from more than 30 days ago");
}

#[tokio::test]
async fn put_back_of_a_pool_row_goes_to_the_pool_door() {
    let host = planted();
    host.world.lock().trash.pool = vec![pool_row("/m/.octo-trash/p.flac", NOW - 500)];
    let hub = AttentionHub::new();
    hub.act(
        &host,
        trash_ask("pool:/m/.octo-trash/p.flac", "restore", None),
        caller(),
    )
    .await
    .expect("put back");
    assert_eq!(
        host.applied(),
        vec![Effect::PutBackPool {
            path: "/m/.octo-trash/p.flac".into()
        }]
    );
    let no_downloads = hub
        .act(
            &host,
            trash_ask("pool:/m/.octo-trash/p.flac", "allowDownloads", None),
            caller(),
        )
        .await
        .expect_err("a Family file keeps no download");
    assert_eq!(no_downloads.code, 10);
    let gone = hub
        .act(
            &host,
            trash_ask("pool:/m/.octo-trash/zz.flac", "restore", None),
            caller(),
        )
        .await
        .expect_err("not in the trash");
    assert_eq!(gone.code, 70);
    assert_eq!(host.applied().len(), 1);
}

#[tokio::test]
async fn empty_trash_deletes_every_trash_only_for_the_count_shown() {
    let host = planted();
    host.world.lock().trash.pool = vec![pool_row("/m/.octo-trash/p.flac", NOW - 500)];
    let hub = AttentionHub::new();
    for count in [None, Some(2), Some(4), Some(6)] {
        let refused = hub
            .act(&host, trash_ask("", "empty", count), caller())
            .await
            .expect_err("not the count shown");
        assert_eq!(refused.code, 70, "{count:?}");
    }
    assert!(host.applied().is_empty(), "nothing deleted on a mismatch");
    hub.act(&host, trash_ask("", "empty", Some(5)), caller())
        .await
        .expect("emptied");
    assert_eq!(
        host.applied(),
        vec![Effect::EmptyTrash {
            items: vec![11, 12],
            pool: vec!["/m/.octo-trash/p.flac".to_string()],
            app: 2,
        }]
    );

    // Only app rows left: the run and Family sides have nothing to purge
    host.world.lock().trash.run.clear();
    host.world.lock().trash.pool.clear();
    hub.act(&host, trash_ask("", "empty", Some(2)), caller())
        .await
        .expect("emptied");
    assert_eq!(
        host.applied().last(),
        Some(&Effect::EmptyTrash {
            items: vec![],
            pool: vec![],
            app: 2
        })
    );
    host.world.lock().trash.app.clear();
    let empty = hub
        .act(&host, trash_ask("", "empty", Some(0)), caller())
        .await
        .expect_err("nothing to empty");
    assert_eq!((empty.code, empty.words.as_str()), (0, words::TRASH_EMPTY));
}

#[tokio::test]
async fn trash_put_back_and_allow_downloading_again() {
    let host = planted();
    let hub = AttentionHub::new();
    hub.act(&host, trash_ask("app:a9", "restore", None), caller())
        .await
        .expect("put back");
    hub.act(&host, trash_ask("app:a9", "allowDownloads", None), caller())
        .await
        .expect("allowed");
    assert_eq!(
        host.applied(),
        vec![
            Effect::PutBackApp { id: "a9".into() },
            Effect::AllowDownloads { key: "k9".into() },
        ]
    );
    let not_kept = hub
        .act(&host, trash_ask("app:a8", "allowDownloads", None), caller())
        .await
        .expect_err("a8 does not block downloads");
    assert_eq!(not_kept.words, words::NOT_KEPT);
    let run_row = hub
        .act(&host, trash_ask("run:r9:11", "restore", None), caller())
        .await
        .expect_err("run rows go back through manageUndo");
    assert_eq!(run_row.code, 10);
    let gone = hub
        .act(&host, trash_ask("app:zz", "restore", None), caller())
        .await
        .expect_err("not in the trash");
    assert_eq!(gone.code, 70);
    assert_eq!(host.applied().len(), 2);
}

#[tokio::test]
async fn a_library_that_is_not_open_says_so() {
    let host = planted();
    host.world.lock().closed = true;
    let hub = AttentionHub::new();
    let refused = hub.list(&host, None, None, 10).await.expect_err("not open");
    assert_eq!(
        (refused.code, refused.octo_code, refused.words.as_str()),
        (0, octo_codes::FAILED, words::NOT_OPEN)
    );
}

#[tokio::test]
async fn a_library_read_that_fails_says_try_again_not_not_open() {
    let host = planted();
    host.world.lock().unread = true;
    let hub = AttentionHub::new();
    let refused = hub
        .list(&host, None, None, 10)
        .await
        .expect_err("the read failed");
    assert_eq!(
        (refused.code, refused.octo_code, refused.words.as_str()),
        (0, octo_codes::FAILED, words::TRY_AGAIN),
        "a busy library is not a closed one"
    );
    host.world.lock().unread = false;
    hub.list(&host, None, None, 10)
        .await
        .expect("a failed read is never kept as the list");
}

#[tokio::test]
async fn failures_that_cannot_be_read_refuse_the_list_instead_of_showing_none() {
    let host = planted();
    host.world.lock().failures_unread = true;
    let hub = AttentionHub::new();
    let refused = hub
        .list(&host, None, None, 10)
        .await
        .expect_err("the failures did not read");
    assert_eq!(
        (refused.code, refused.octo_code, refused.words.as_str()),
        (0, octo_codes::FAILED, words::TRY_AGAIN)
    );
}

#[tokio::test]
async fn find_lyrics_batches_rebuild_only_when_the_library_moves() {
    let host = planted();
    let hub = AttentionHub::new();
    host.quiet_apply.store(true, Ordering::SeqCst);
    hub.act(&host, lyrics_ask(&["lyr1"]), caller())
        .await
        .expect("the first batch");
    hub.act(&host, lyrics_ask(&["lyr1"]), caller())
        .await
        .expect("the second batch");
    assert_eq!(
        host.gathers(),
        1,
        "an unmoved library is read once for both batches"
    );
    host.moved();
    hub.list(&host, None, None, 1).await.expect("the list");
    assert_eq!(
        host.gathers(),
        2,
        "the lyrics write moves the key and the list rebuilds"
    );
}

#[test]
fn a_fix_borrows_its_static_words_and_owns_built_ones() {
    assert!(
        matches!(Fix::fine().does, Cow::Borrowed(_)),
        "static words are not copied per item"
    );
    assert!(matches!(
        Fix::new("join", "Join album", String::from("Moves 1 song onto Album.")).does,
        Cow::Owned(_)
    ));
}

#[test]
fn a_stamp_matches_its_size_and_whole_second() {
    use super::super::stamp_matches;
    let second = 1_700_000_000_i64;
    let ticks = 621_355_968_000_000_000 + second * 10_000_000 + 4_000_000;
    let stamp = format!("2048:{ticks}");
    assert!(stamp_matches(&stamp, 2048, second * 1_000_000_000 + 900_000_000));
    assert!(
        !stamp_matches(&stamp, 2049, second * 1_000_000_000),
        "another size"
    );
    assert!(
        !stamp_matches(&stamp, 2048, (second + 1) * 1_000_000_000),
        "another second"
    );
    assert!(!stamp_matches("2048", 2048, 0), "no ticks");
    assert!(!stamp_matches("big:1", 2048, 0), "not numbers");
}

/// Song bytes are read only through `gate::library_read`; this folder reads none itself, so no
/// reader form may appear in it (the 7.8c scan checks the whole crate the same way).
#[test]
fn attention_reads_no_song_file_itself() {
    const FORMS: [&str; 15] = [
        "TagFile::",
        "KeptIdentityTags::",
        "read_facts(",
        "read_album(",
        "read_identity(",
        "read_lyrics(",
        "lofty::",
        "Probe::",
        "Command::new(",
        "fingerprint(",
        "ReaderStream::",
        "File::open(",
        "fs::read(",
        "fs::copy(",
        "symphonia",
    ];
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/services/manage/attention");
    let mut checked = 0;
    for entry in std::fs::read_dir(&folder).expect("the attention folder") {
        let path = entry.expect("an entry").path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        if !name.ends_with(".rs") || name.ends_with("_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("the source");
        for form in FORMS {
            assert!(!text.contains(form), "{name} reads a song file through {form}");
        }
        checked += 1;
    }
    assert!(checked >= 4, "mod, sql, host and hub are checked");
}
