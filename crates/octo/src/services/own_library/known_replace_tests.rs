//! Known replacements: Octo says which songs a new file replaces before it lands, so the ids stay
//! whatever the file's tags, in any pass order, across libraries and members.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use octo_library::LibPath;
use octo_library::ids::OsRandom;
use octo_library::read::{AlbumSong, DeriveInput, Deriver, ReadError};
use octo_library::{AlbumFacts, LibraryRules, NavidromeSettings, SongFacts};

use super::*;
use crate::services::own_library::scanner::{PassError, PassHooks, PassOutcome, PassRequest, WindowMark};
use crate::services::own_library::test_kit::{Kit, Root, song};

fn p(text: &str) -> LibPath {
    LibPath::from_text(text)
}

fn door_for(kit: &Kit, lib: i64, root: Option<&Root>) -> Ingest {
    let (seam, readers, state) = match root {
        Some(root) => (
            Arc::clone(&root.seam),
            Arc::clone(&root.readers),
            root.state.clone(),
        ),
        None => (Arc::clone(&kit.seam), Arc::clone(&kit.readers), kit.state.clone()),
    };
    Ingest::new(IngestParts {
        lib,
        store: kit.store.clone(),
        seam,
        readers,
        state,
        clock: kit.clock.clone(),
        reserved: Arc::new(|_: &str| false),
        ids: Box::new(OsRandom),
    })
}

/// Hooks that settle stale intents before each pass, as the service's do.
struct Settles(Ingest);

#[async_trait::async_trait]
impl PassHooks for Settles {
    async fn pass_starting(&self) {
        self.0.finish_pending().await.expect("settles");
    }
    async fn whole_starting(&self) -> Option<i64> {
        None
    }
    async fn pass_done(&self, _: &PassRequest, _: &Result<PassOutcome, PassError>, _: Option<i64>) {}
}

async fn sk_of(kit: &Kit, id: &str) -> i64 {
    kit.query_with("SELECT sk FROM song WHERE id = ?1", id.to_owned(), |row| {
        row.get(0)
    })
    .await
}

async fn count(kit: &Kit, sql: &str) -> i64 {
    kit.query(sql, |row| row.get(0)).await
}

/// The library's stored witness list as text; `None` when it has none.
async fn witnesses(kit: &Kit, lib: i64) -> Option<String> {
    let key = crate::services::own_library::meta::keys::witnesses(lib);
    kit.store
        .read(move |conn| {
            use rusqlite::OptionalExtension;
            conn.query_row("SELECT value FROM meta WHERE key = ?1", [&key], |row| row.get(0))
                .optional()
        })
        .await
        .expect("reads")
}

/// A stored witness list, parsed.
fn parsed(text: Option<&str>) -> Option<Vec<serde_json::Value>> {
    text.map(|text| serde_json::from_str(text).expect("a witness list"))
}

/// Whether `octo_written` holds `path` in library `lib`.
async fn written(kit: &Kit, lib: i64, path: &str) -> bool {
    let path = path.as_bytes().to_vec();
    kit.store
        .read(move |conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM octo_written WHERE lib = ?1 AND rel_path = ?2)",
                rusqlite::params![lib, path],
                |row| row.get(0),
            )
        })
        .await
        .expect("reads")
}

/// A member library holding `Member/01 Song.mp3`; the main library is the pool.
async fn member_rig() -> (Kit, Root, String) {
    let kit = Kit::new().await;
    kit.fs.put("Pool/keep.flac", &song("Keep", "Pool", "Band", 9));
    let member = kit.second_root("member", 2).await;
    member.fs.put(
        "Member/01 Song.mp3",
        "title=Song;album=Alpha;artist=Band;track=1;dur=200",
    );
    member.fs.put(
        "Member/02 Other.mp3",
        "title=Other;album=Alpha;artist=Band;track=2;dur=100",
    );
    kit.whole_pass().await;
    member.whole_pass(&kit.clock).await;
    let id = crate::services::own_library::test_kit::id_at(&kit.store, member.lib, "Member/01 Song.mp3")
        .await
        .expect("the member's row");
    (kit, member, id)
}

/// The promote: the flac lands in the pool, the member's mp3 is removed.
fn land(kit: &Kit, member: &Root) {
    kit.fs.put(
        "Pool/01 Song.flac",
        "title=Song;album=Alpha;artist=Band;track=1;dur=200;comment=shared",
    );
    member.fs.remove("Member/01 Song.mp3");
}

#[tokio::test]
async fn a_known_replacement_keeps_the_id_in_any_pass_order() {
    for order in ["source first", "destination first", "scoped between"] {
        let (kit, member, id) = member_rig().await;
        let pool = door_for(&kit, kit.lib, None);
        let sk = sk_of(&kit, &id).await;
        let pending = pool
            .begin_replace_song(sk, &p("Pool/01 Song.flac"))
            .await
            .expect("records");
        land(&kit, &member);
        match order {
            "source first" => {
                member.whole_pass(&kit.clock).await;
                kit.whole_pass().await;
            }
            "destination first" => {
                kit.whole_pass().await;
                member.whole_pass(&kit.clock).await;
            }
            _ => {
                kit.watcher_pass(&["Pool"], WindowMark::Closes).await;
                member
                    .pass(
                        &kit.clock,
                        PassRequest::Watcher {
                            targets: std::collections::BTreeSet::from([p("Member")]),
                            window: WindowMark::Closes,
                        },
                    )
                    .await
                    .expect("the member's scoped pass");
            }
        }
        pool.replaced_by(pending).await.expect("settles");
        assert_eq!(
            kit.id_at("Pool/01 Song.flac").await.as_deref(),
            Some(id.as_str()),
            "{order}"
        );
        assert_eq!(
            kit.query_with("SELECT lib FROM song WHERE id = ?1", id.clone(), |row| row
                .get::<_, i64>(0))
                .await,
            kit.lib,
            "{order}"
        );
        assert_eq!(
            count(&kit, "SELECT COUNT(*) FROM song WHERE missing_since IS NOT NULL").await,
            0,
            "{order}"
        );
        kit.close().await;
    }
}

#[tokio::test]
async fn passes_between_begin_and_settle_hold_both_paths() {
    let (kit, member, id) = member_rig().await;
    let pool = door_for(&kit, kit.lib, None);
    let sk = sk_of(&kit, &id).await;
    let member_witnesses = witnesses(&kit, member.lib).await;
    let pool_witnesses = witnesses(&kit, kit.lib).await;
    let pending = pool
        .begin_replace_song(sk, &p("Pool/01 Song.flac"))
        .await
        .expect("records");
    land(&kit, &member);
    kit.watcher_pass(&["Pool"], WindowMark::Closes).await;
    member
        .pass(
            &kit.clock,
            PassRequest::Watcher {
                targets: std::collections::BTreeSet::from([p("Member")]),
                window: WindowMark::Closes,
            },
        )
        .await
        .expect("scoped");
    kit.whole_pass().await;
    member.whole_pass(&kit.clock).await;
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM song WHERE missing_since IS NOT NULL").await,
        0,
        "nothing marked"
    );
    assert_eq!(
        count(
            &kit,
            "SELECT COUNT(*) FROM song WHERE rel_path = CAST('Pool/01 Song.flac' AS BLOB)"
        )
        .await,
        0,
        "no row at the held new path"
    );
    // A held path is never a witness: the member's old path left its list and the rest stayed.
    let mut kept = parsed(member_witnesses.as_deref()).expect("the member had witnesses");
    let before = kept.len();
    kept.retain(|witness| witness["path"] != "Member/01 Song.mp3");
    assert_eq!(kept.len() + 1, before, "the held path was a witness");
    assert_eq!(
        parsed(witnesses(&kit, member.lib).await.as_deref()),
        Some(kept),
        "the member's witnesses lost only the held path"
    );
    assert_eq!(
        witnesses(&kit, kit.lib).await,
        pool_witnesses,
        "the pool's witnesses did not drift"
    );
    let settled = pool.replaced_by(pending).await.expect("settles");
    assert_eq!(settled.moved[0].id, id);
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM song").await,
        3,
        "keep, other and the promoted song"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_stale_intent_is_settled_before_the_pass_reads_its_hold() {
    let (kit, member, id) = member_rig().await;
    let pool = door_for(&kit, kit.lib, None);
    kit.scanner.set_pass_hooks(Some(Arc::new(Settles(pool.clone()))));
    let sk = sk_of(&kit, &id).await;
    let pending = pool
        .begin_replace_song(sk, &p("Pool/01 Song.flac"))
        .await
        .expect("records");
    land(&kit, &member);
    // The caller died: nothing holds the intent any more.
    drop(pending);
    kit.watcher_pass(&["Pool"], WindowMark::Closes).await;
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM pending_move").await,
        0,
        "settled before the hold was read"
    );
    assert_eq!(kit.id_at("Pool/01 Song.flac").await.as_deref(), Some(id.as_str()));
    kit.close().await;
}

/// Two members link one pool song; the older row keeps its id.
async fn two_members() -> (Kit, Root, Root, String, String) {
    let kit = Kit::new().await;
    kit.fs.put("Pool/keep.flac", &song("Keep", "Pool", "Band", 9));
    let first = kit.second_root("first", 2).await;
    let second = kit.second_root("second", 3).await;
    first.fs.put(
        "M1/01 Song.mp3",
        "title=Song;album=Alpha;artist=Band;track=1;dur=200",
    );
    first.fs.put(
        "M1/02 Stay.mp3",
        "title=Stay;album=Alpha;artist=Band;track=2;dur=100",
    );
    kit.whole_pass().await;
    first.whole_pass(&kit.clock).await;
    kit.advance(60_000);
    second.fs.put(
        "M2/01 Song.mp3",
        "title=Song;album=Alpha;artist=Band;track=1;dur=200",
    );
    second.fs.put(
        "M2/02 Stay.mp3",
        "title=Stay;album=Alpha;artist=Band;track=2;dur=100",
    );
    second.whole_pass(&kit.clock).await;
    let older = crate::services::own_library::test_kit::id_at(&kit.store, first.lib, "M1/01 Song.mp3")
        .await
        .expect("first");
    let younger = crate::services::own_library::test_kit::id_at(&kit.store, second.lib, "M2/01 Song.mp3")
        .await
        .expect("second");
    (kit, first, second, older, younger)
}

fn land_shared(kit: &Kit, first: &Root, second: &Root) {
    kit.fs.put(
        "Pool/01 Song.flac",
        "title=Song;album=Alpha;artist=Band;track=1;dur=200;comment=shared",
    );
    first.fs.remove("M1/01 Song.mp3");
    second.fs.remove("M2/01 Song.mp3");
}

async fn assert_settled_forward(kit: &Kit, first: &Root, second: &Root, older: &str, younger: &str) {
    assert_eq!(kit.id_at("Pool/01 Song.flac").await.as_deref(), Some(older));
    assert_eq!(
        kit.resolve(younger).await.map(|(live, _)| live).as_deref(),
        Some(older)
    );
    assert_eq!(
        kit.query_with(
            "SELECT COUNT(*) FROM id_merge WHERE kind = 'song' AND old_id = ?1",
            younger.to_owned(),
            |row| row.get::<_, i64>(0)
        )
        .await,
        1
    );
    assert_eq!(
        kit.query_with("SELECT lib FROM song WHERE id = ?1", older.to_owned(), |row| row
            .get::<_, i64>(
            0
        ))
        .await,
        kit.lib
    );
    for (lib, path) in [(first.lib, "M1/01 Song.mp3"), (second.lib, "M2/01 Song.mp3")] {
        let witnessed = witnesses(kit, lib).await.unwrap_or_default();
        assert!(!witnessed.contains(path), "{path} is no witness");
        assert!(!written(kit, lib, path).await, "{path} lost its written mark");
    }
    assert!(
        written(kit, kit.lib, "Pool/01 Song.flac").await,
        "the new path is marked written"
    );
    assert_eq!(
        count(kit, "SELECT COUNT(*) FROM song WHERE missing_since IS NOT NULL").await,
        0,
        "no member left on a missing row"
    );
    // Every row's album is in the row's own library, and each source library's remaining song
    // still has one.
    assert_eq!(
        count(
            kit,
            "SELECT COUNT(*) FROM song s JOIN album a ON a.ak = s.album_fk WHERE a.lib != s.lib"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            kit,
            "SELECT COUNT(*) FROM song WHERE title = 'Stay' AND album_fk IS NOT NULL"
        )
        .await,
        2
    );
}

#[tokio::test]
async fn several_members_settle_in_one_transaction() {
    let (kit, first, second, older, younger) = two_members().await;
    let pool = door_for(&kit, kit.lib, None);
    let sks = [sk_of(&kit, &younger).await, sk_of(&kit, &older).await];
    let pending = pool
        .begin_replace_songs(&sks, &p("Pool/01 Song.flac"))
        .await
        .expect("records");
    land_shared(&kit, &first, &second);
    pool.replaced_by(pending).await.expect("settles");
    assert_settled_forward(&kit, &first, &second, &older, &younger).await;
    kit.close().await;
}

#[tokio::test]
async fn a_crash_before_the_settle_settles_every_member_forward() {
    let (kit, first, second, older, younger) = two_members().await;
    let pool = door_for(&kit, kit.lib, None);
    let sks = [sk_of(&kit, &older).await, sk_of(&kit, &younger).await];
    let pending = pool
        .begin_replace_songs(&sks, &p("Pool/01 Song.flac"))
        .await
        .expect("records");
    land_shared(&kit, &first, &second);
    std::mem::forget(pending);
    // After a restart a new door finds the intent.
    let restarted = door_for(&kit, kit.lib, None);
    let settled = restarted.finish_pending().await.expect("finishes");
    assert_eq!(settled.len(), 1);
    assert_settled_forward(&kit, &first, &second, &older, &younger).await;
    kit.close().await;
}

#[tokio::test]
async fn a_crash_after_the_settle_finds_nothing_left() {
    let (kit, first, second, older, younger) = two_members().await;
    let pool = door_for(&kit, kit.lib, None);
    let sks = [sk_of(&kit, &older).await, sk_of(&kit, &younger).await];
    let pending = pool
        .begin_replace_songs(&sks, &p("Pool/01 Song.flac"))
        .await
        .expect("records");
    land_shared(&kit, &first, &second);
    pool.replaced_by(pending).await.expect("settles");
    let restarted = door_for(&kit, kit.lib, None);
    assert!(restarted.finish_pending().await.expect("finishes").is_empty());
    assert_settled_forward(&kit, &first, &second, &older, &younger).await;
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM id_merge WHERE carried = 0").await,
        1,
        "one queued merge"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_crash_before_the_file_lands_rolls_the_intent_back() {
    let (kit, _first, _second, older, younger) = two_members().await;
    let pool = door_for(&kit, kit.lib, None);
    let sks = [sk_of(&kit, &older).await, sk_of(&kit, &younger).await];
    let pending = pool
        .begin_replace_songs(&sks, &p("Pool/01 Song.flac"))
        .await
        .expect("records");
    std::mem::forget(pending);
    let restarted = door_for(&kit, kit.lib, None);
    restarted.finish_pending().await.expect("finishes");
    assert_eq!(count(&kit, "SELECT COUNT(*) FROM pending_move").await, 0);
    assert_eq!(count(&kit, "SELECT COUNT(*) FROM id_merge").await, 0);
    for id in [&older, &younger] {
        let present: i64 = kit
            .query_with(
                "SELECT rel_path IS NOT NULL FROM song WHERE id = ?1",
                id.to_string(),
                |row| row.get(0),
            )
            .await;
        assert_eq!(present, 1, "{id} keeps its path");
    }
    kit.close().await;
}

#[tokio::test]
async fn a_settle_counts_its_album_move_once() {
    let kit = Kit::new().await;
    kit.fs.put(
        "A/01 Song.mp3",
        "title=Song;album=Alpha;albumartist=Crew;artist=Band;track=1;dur=200",
    );
    kit.fs.put(
        "A/02 Stay.mp3",
        "title=Stay;album=Alpha;albumartist=Crew;artist=Band;track=2;dur=100",
    );
    kit.whole_pass().await;
    let id = kit.id_at("A/01 Song.mp3").await.expect("row");
    let alpha: i64 = kit
        .query("SELECT album_fk FROM song WHERE title = 'Stay'", |row| row.get(0))
        .await;
    let ingest = door_for(&kit, kit.lib, None);
    let pending = ingest
        .begin_replace_song(sk_of(&kit, &id).await, &p("A/01 Song.flac"))
        .await
        .expect("records");
    kit.fs.put(
        "A/01 Song.flac",
        "title=Song;album=Alpha Deluxe;albumartist=Crew;artist=Band;track=1;dur=200",
    );
    kit.fs.remove("A/01 Song.mp3");
    ingest.replaced_by(pending).await.expect("settles");
    let deluxe: i64 = kit
        .query("SELECT album_fk FROM song WHERE title = 'Song'", |row| row.get(0))
        .await;
    let leaving: Vec<(i64, i64, i64)> = kit
        .store
        .read(|conn| {
            conn.prepare("SELECT from_key, to_key, n FROM id_leaving WHERE kind = 'album'")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .await
        .expect("reads");
    assert_eq!(leaving, vec![(alpha, deluxe, 1)]);
    assert_eq!(kit.id_at("A/01 Song.flac").await.as_deref(), Some(id.as_str()));
    kit.close().await;
}

/// Derives as `inner` does and counts the album refreshes it answers.
struct CountingDeriver {
    inner: Arc<dyn Deriver>,
    albums: AtomicUsize,
}

impl Deriver for CountingDeriver {
    fn derive(
        &self,
        input: &DeriveInput<'_>,
        settings: &NavidromeSettings,
        rules: &LibraryRules,
    ) -> Result<SongFacts, ReadError> {
        self.inner.derive(input, settings, rules)
    }

    fn derive_key(&self, settings: &NavidromeSettings, rules: &LibraryRules) -> String {
        self.inner.derive_key(settings, rules)
    }

    fn album_of(&self, songs: &[AlbumSong<'_>], settings: &NavidromeSettings) -> AlbumFacts {
        self.albums.fetch_add(1, Ordering::SeqCst);
        self.inner.album_of(songs, settings)
    }

    fn album_ids(
        &self,
        input: &DeriveInput<'_>,
        settings: &NavidromeSettings,
        candidates: &[LibraryRules],
    ) -> Result<Vec<String>, ReadError> {
        self.inner.album_ids(input, settings, candidates)
    }
}

#[tokio::test]
async fn a_settle_refreshes_each_source_library_with_its_own_readers() {
    let (kit, member, id) = member_rig().await;
    // The member runs with its own album rules: releases grouped the other way from the pool.
    let spy = Arc::new(CountingDeriver {
        inner: Arc::clone(&member.readers.deriver),
        albums: AtomicUsize::new(0),
    });
    let mut rules = member.readers.rules.clone();
    rules.group_album_releases = !kit.readers.rules.group_album_releases;
    let member_readers = Arc::new(
        ReaderSet::new(
            Arc::clone(&member.readers.extractor),
            Arc::clone(&spy) as Arc<dyn Deriver>,
            member.readers.settings.clone(),
            rules,
            member.readers.version,
            member.readers.skips.clone(),
            member.readers.navidrome_library_id,
            member.readers.navidrome_prefix.clone(),
        )
        .with_octo_ids(member.readers.octo_ids),
    );
    let member_lib = member.lib;
    let pool = door_for(&kit, kit.lib, None);
    pool.set_readers_of(Arc::new(move |lib: i64| {
        (lib == member_lib).then(|| Arc::clone(&member_readers))
    }));
    let sk = sk_of(&kit, &id).await;
    let pending = pool
        .begin_replace_song(sk, &p("Pool/01 Song.flac"))
        .await
        .expect("records");
    land(&kit, &member);
    pool.replaced_by(pending).await.expect("settles");
    assert!(
        spy.albums.load(Ordering::SeqCst) >= 1,
        "the member's album Alpha was refreshed with the member's own reader set"
    );
    assert_eq!(kit.id_at("Pool/01 Song.flac").await.as_deref(), Some(id.as_str()));
    assert_eq!(
        count(
            &kit,
            "SELECT COUNT(*) FROM song WHERE title = 'Other' AND album_fk IS NOT NULL"
        )
        .await,
        1,
        "the member's remaining song keeps an album"
    );
    kit.close().await;
}
