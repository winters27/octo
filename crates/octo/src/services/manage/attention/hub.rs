//! The Needs attention list: one snapshot built at a time and reused until anything it reads
//! moves, paged by kind and key, every fix checked against the item it was shown for, and the
//! trash beside it.

use std::collections::{BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use serde::Serialize;

use super::host::{
    AttentionHost, Caller, ChangedFile, Done, Effect, FailureRow, FailureSource, InterruptedRun, LibraryRead,
    Sources, SplitRow, SweepSong, TrashList, UpgradeRow,
};
use super::{
    CopyRow, DAY_MS, Dismissal, Fix, Item, KIND_CAP, KINDS, LYRICS_BATCH, OLD_TRASH_DAYS, PAGE_MAX, Refusal,
    TRASH, Target, canonical_kind, fix_ids as ids, kind_index, meta_line, plural, stamp_matches, words,
};
use crate::services::library::quarantine_sweep_worker::QuarantineSweepWorker;

/// One kind: its items in key order (at most `KIND_CAP`) and how many there are.
#[derive(Debug, Default)]
pub struct KindList {
    pub items: Vec<Item>,
    pub total: usize,
}

/// The whole list at one moment, one `KindList` per kind in `KINDS` order, and the trash read
/// with it, newest first.
#[derive(Debug)]
pub struct Snapshot {
    pub key: u64,
    pub lists: Vec<KindList>,
    pub trash: Vec<TrashRow>,
    pub run_count: usize,
    pub app_count: usize,
    pub pool_count: usize,
}

impl Snapshot {
    pub fn find(&self, kind: &str, key: &str) -> Option<&Item> {
        let list = self.lists.get(kind_index(kind)?)?;
        let at = list
            .items
            .binary_search_by(|item| item.key.as_str().cmp(key))
            .ok()?;
        list.items.get(at)
    }

    pub fn counts(&self) -> Vec<(&'static str, usize)> {
        KINDS
            .iter()
            .zip(&self.lists)
            .map(|(kind, list)| (*kind, list.total))
            .collect()
    }

    pub fn total(&self) -> usize {
        self.lists.iter().map(|list| list.total).sum()
    }
}

/// One page of the list.
#[derive(Debug)]
pub struct Page {
    pub counts: Vec<(&'static str, usize)>,
    pub trash: usize,
    pub total: usize,
    pub items: Vec<Item>,
    pub next: Option<String>,
    /// Kinds with more than `KIND_CAP` items: only the first ones can be shown.
    pub capped: Vec<&'static str>,
}

/// One row of the trash as the player shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashRow {
    pub key: String,
    pub source: &'static str,
    pub song_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub removed_by: String,
    pub removed_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<i64>,
    pub blocks_downloads: bool,
}

/// One page of the trash, with the kinds' counts for the chips.
#[derive(Debug)]
pub struct TrashPage {
    pub counts: Vec<(&'static str, usize)>,
    pub total: usize,
    pub rows: Vec<TrashRow>,
    pub next: Option<String>,
    pub run_count: usize,
    pub app_count: usize,
    pub pool_count: usize,
}

/// An `attentionAction` as it came in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActAsk {
    pub kind: String,
    pub key: String,
    pub action: String,
    pub check: String,
    /// The copy a duplicates "Keep this one" keeps.
    pub keep: String,
    /// The trash count (run, app and Family rows) an Empty trash was confirmed for.
    pub count: Option<usize>,
    /// The songs one Find lyrics batch names.
    pub ids: Vec<String>,
}

pub struct AttentionHub {
    counter: AtomicU64,
    cache: parking_lot::Mutex<Option<Arc<Snapshot>>>,
    /// Held while one snapshot is built, so only one is built at a time.
    building: tokio::sync::Mutex<()>,
    failures: OnceLock<Arc<dyn FailureSource>>,
    /// The trash sweep Empty trash uses for the app trash; only a running server has one.
    trash_sweep: OnceLock<Arc<QuarantineSweepWorker>>,
}

impl Default for AttentionHub {
    fn default() -> Self {
        AttentionHub::new()
    }
}

impl AttentionHub {
    pub fn new() -> AttentionHub {
        AttentionHub {
            counter: AtomicU64::new(0),
            cache: parking_lot::Mutex::new(None),
            building: tokio::sync::Mutex::new(()),
            failures: OnceLock::new(),
            trash_sweep: OnceLock::new(),
        }
    }

    /// Something the list reads changed: the next read builds a new snapshot.
    pub fn bump(&self) {
        self.counter.fetch_add(1, Ordering::SeqCst);
    }

    /// Wanted's failures; the first one registered stays.
    pub fn set_failures(&self, source: Arc<dyn FailureSource>) {
        let _first = self.failures.set(source);
    }

    pub fn failure_source(&self) -> Option<Arc<dyn FailureSource>> {
        self.failures.get().cloned()
    }

    /// The running server's trash sweep; the first one handed over stays.
    pub fn set_trash_sweep(&self, sweep: Arc<QuarantineSweepWorker>) {
        let _first = self.trash_sweep.set(sweep);
    }

    pub fn trash_sweep(&self) -> Option<Arc<QuarantineSweepWorker>> {
        self.trash_sweep.get().cloned()
    }

    /// The host's key, the hub's counter and the day: trash turns old as days pass, with no
    /// commit to move the key.
    async fn key_of(&self, host: &dyn AttentionHost) -> u64 {
        let mut hasher = DefaultHasher::new();
        (
            host.key().await,
            self.counter.load(Ordering::SeqCst),
            host.now_ms().div_euclid(DAY_MS),
        )
            .hash(&mut hasher);
        hasher.finish()
    }

    fn cached(&self, key: u64) -> Option<Arc<Snapshot>> {
        self.cache
            .lock()
            .as_ref()
            .filter(|snapshot| snapshot.key == key)
            .cloned()
    }

    /// The snapshot for what the sources hold now, built when nothing cached matches.
    pub async fn snapshot(&self, host: &dyn AttentionHost) -> Result<Arc<Snapshot>, Refusal> {
        if let Some(snapshot) = self.cached(self.key_of(host).await) {
            return Ok(snapshot);
        }
        let _one = self.building.lock().await;
        let key = self.key_of(host).await;
        if let Some(snapshot) = self.cached(key) {
            return Ok(snapshot);
        }
        let sources = host.gather().await;
        let snapshot = tokio::task::spawn_blocking(move || build(sources, key))
            .await
            .map_err(|_| Refusal::failed(words::TRY_AGAIN))??;
        let snapshot = Arc::new(snapshot);
        *self.cache.lock() = Some(Arc::clone(&snapshot));
        Ok(snapshot)
    }

    /// One page of every kind, or of one, after `cursor`.
    pub async fn list(
        &self,
        host: &dyn AttentionHost,
        kind: Option<&'static str>,
        cursor: Option<&str>,
        size: usize,
    ) -> Result<Page, Refusal> {
        let snapshot = self.snapshot(host).await?;
        let from = cursor.map(parse_cursor).transpose()?;
        let size = size.clamp(1, PAGE_MAX);
        let mut items: Vec<Item> = Vec::new();
        let mut next = None;
        'kinds: for (index, list) in snapshot.lists.iter().enumerate() {
            if kind.is_some_and(|only| KINDS[index] != only) {
                continue;
            }
            let start = match &from {
                Some((at, _)) if index < *at => continue,
                Some((at, after)) if index == *at => list
                    .items
                    .partition_point(|item| item.key.as_str() <= after.as_str()),
                _ => 0,
            };
            for item in &list.items[start..] {
                if items.len() == size {
                    next = items.last().map(cursor_of);
                    break 'kinds;
                }
                items.push(item.clone());
            }
        }
        let capped = KINDS
            .iter()
            .zip(&snapshot.lists)
            .filter(|(_, list)| list.total > list.items.len())
            .map(|(kind, _)| *kind)
            .collect();
        Ok(Page {
            counts: snapshot.counts(),
            trash: snapshot.trash.len(),
            total: snapshot.total(),
            items,
            next,
            capped,
        })
    }

    /// One page of the trash, newest first, from the snapshot.
    pub async fn trash_page(
        &self,
        host: &dyn AttentionHost,
        cursor: Option<&str>,
        size: usize,
    ) -> Result<TrashPage, Refusal> {
        let snapshot = self.snapshot(host).await?;
        let rows = &snapshot.trash;
        let start = match cursor {
            Some(cursor) => cursor
                .parse::<usize>()
                .map_err(|_| Refusal::bad(words::BAD_CURSOR))?,
            None => 0,
        }
        .min(rows.len());
        let end = start.saturating_add(size.clamp(1, PAGE_MAX)).min(rows.len());
        Ok(TrashPage {
            counts: snapshot.counts(),
            total: snapshot.total(),
            rows: rows[start..end].to_vec(),
            next: (end < rows.len()).then(|| end.to_string()),
            run_count: snapshot.run_count,
            app_count: snapshot.app_count,
            pool_count: snapshot.pool_count,
        })
    }

    /// Runs one fix, mark or trash action.
    pub async fn act(&self, host: &dyn AttentionHost, ask: ActAsk, caller: Caller) -> Result<Done, Refusal> {
        if ask.kind == TRASH {
            return self.act_on_trash(host, ask, caller).await;
        }
        let kind = canonical_kind(&ask.kind).ok_or_else(|| Refusal::bad(words::UNKNOWN_KIND))?;
        if ask.action == ids::UNDISMISS {
            let lifted = host.undismiss(kind.to_string(), ask.key).await?;
            self.bump();
            return if lifted {
                Ok(Done::words(words::BACK_ON_LIST))
            } else {
                Err(Refusal::changed())
            };
        }
        let snapshot = self.snapshot(host).await?;
        if kind == "no-lyrics" && ask.action == ids::FIND_LYRICS {
            return self.find_lyrics(host, &snapshot, ask.ids, caller).await;
        }
        let item = snapshot
            .find(kind, &ask.key)
            .filter(|item| item.check == ask.check)
            .ok_or_else(Refusal::changed)?;
        let keep_both = ask.action == ids::KEEP_BOTH && item.fixes.iter().any(|fix| fix.id == ids::KEEP_BOTH);
        if ask.action == ids::DISMISS || keep_both {
            host.dismiss(Dismissal {
                kind: kind.to_string(),
                key: item.key.clone(),
                members: (!item.members.is_empty()).then(|| item.members.join(",")),
                by: caller.username.clone(),
                at: host.now_ms(),
            })
            .await?;
            self.bump();
            let said = if keep_both {
                words::KEPT_BOTH
            } else {
                words::MARKED_FINE
            };
            return Ok(Done::fixed(said));
        }
        let fix = item
            .fixes
            .iter()
            .find(|fix| fix.id == ask.action && fix.client.is_none())
            .ok_or_else(|| Refusal::bad(words::NOT_HERE))?;
        let effect = effect_for(item, fix.id, &ask.keep)?;
        let done = host.apply(effect, caller).await;
        self.bump();
        done
    }

    /// One Find lyrics batch: only songs the no-lyrics list names now, at most `LYRICS_BATCH`.
    async fn find_lyrics(
        &self,
        host: &dyn AttentionHost,
        snapshot: &Snapshot,
        asked: Vec<String>,
        caller: Caller,
    ) -> Result<Done, Refusal> {
        if asked.len() > LYRICS_BATCH {
            return Err(Refusal::bad(words::TOO_MANY));
        }
        let listed: Vec<String> = asked
            .into_iter()
            .filter(|id| snapshot.find("no-lyrics", &format!("song:{id}")).is_some())
            .collect();
        if listed.is_empty() {
            return Err(Refusal::changed());
        }
        host.apply(Effect::FindLyrics { ids: listed }, caller).await
    }

    async fn act_on_trash(
        &self,
        host: &dyn AttentionHost,
        ask: ActAsk,
        caller: Caller,
    ) -> Result<Done, Refusal> {
        let trash = host.trash().await?;
        let effect = match ask.action.as_str() {
            // A Family trash file goes back through its own door; it keeps no download
            ids::RESTORE if ask.key.starts_with("pool:") => {
                let path = &ask.key["pool:".len()..];
                let row = trash
                    .pool
                    .iter()
                    .find(|row| row.path == path)
                    .ok_or_else(Refusal::changed)?;
                Effect::PutBackPool {
                    path: row.path.clone(),
                }
            }
            ids::RESTORE | ids::ALLOW_DOWNLOADS => {
                let id = ask
                    .key
                    .strip_prefix("app:")
                    .ok_or_else(|| Refusal::bad(words::NOT_HERE))?;
                let row = trash
                    .app
                    .iter()
                    .find(|row| row.id == id)
                    .ok_or_else(Refusal::changed)?;
                if ask.action == ids::RESTORE {
                    Effect::PutBackApp { id: row.id.clone() }
                } else {
                    let key = row
                        .key
                        .clone()
                        .filter(|_| row.blocks_downloads)
                        .ok_or_else(|| Refusal::failed(words::NOT_KEPT))?;
                    Effect::AllowDownloads { key }
                }
            }
            ids::EMPTY => {
                let total = trash.run.len() + trash.app.len() + trash.pool.len();
                if total == 0 {
                    return Err(Refusal::failed(words::TRASH_EMPTY));
                }
                if ask.count != Some(total) {
                    return Err(Refusal::changed());
                }
                Effect::EmptyTrash {
                    items: trash.run.iter().map(|row| row.pk).collect(),
                    pool: trash.pool.iter().map(|row| row.path.clone()).collect(),
                    app: trash.app.len(),
                }
            }
            _ => return Err(Refusal::bad(words::NOT_HERE)),
        };
        let done = host.apply(effect, caller).await;
        self.bump();
        done
    }
}

fn cursor_of(item: &Item) -> String {
    format!("{}|{}", kind_index(item.kind).unwrap_or(0), item.key)
}

fn parse_cursor(cursor: &str) -> Result<(usize, String), Refusal> {
    cursor
        .split_once('|')
        .and_then(|(index, key)| Some((index.parse::<usize>().ok()?, key.to_string())))
        .filter(|(index, _)| *index < KINDS.len())
        .ok_or_else(|| Refusal::bad(words::BAD_CURSOR))
}

/// The folder a library path sits in; the root for a path with no folder.
fn parent_of(rel: &[u8]) -> Vec<u8> {
    match rel.iter().rposition(|byte| *byte == b'/') {
        Some(at) => rel[..at].to_vec(),
        None => Vec::new(),
    }
}

/// The one effect a server fix of this item has.
fn effect_for(item: &Item, fix: &'static str, keep: &str) -> Result<Effect, Refusal> {
    let not_here = || Refusal::bad(words::NOT_HERE);
    Ok(match (fix, &item.target) {
        (ids::LOOK_FOR_IT, Target::Song { lib, rel, .. }) => Effect::LookFor {
            lib: *lib,
            dir: parent_of(rel),
        },
        (ids::REMOVE, Target::Song { lib, id, .. }) => Effect::Forget {
            lib: *lib,
            id: id.clone(),
        },
        (ids::TRY_AGAIN | ids::READ_AGAIN, Target::Song { lib, rel, id }) => Effect::ReadAgain {
            lib: *lib,
            rel: rel.clone(),
            id: id.clone(),
            kind: item.kind,
        },
        (ids::FIND_REPLACEMENT, Target::Song { id, .. }) | (ids::GET_BETTER, Target::Upgrade { id }) => {
            Effect::Upgrade { id: id.clone() }
        }
        (ids::CANCEL, Target::Upgrade { id }) => Effect::CancelUpgrade { id: id.clone() },
        (ids::TRASH, Target::Song { id, .. }) => Effect::Trash {
            ids: vec![id.clone()],
        },
        (ids::KEEP_THIS, Target::Version { id }) => Effect::KeepVersion { id: id.clone() },
        (ids::KEEP_THIS, Target::Duplicates { ids: copies }) => {
            if !copies.iter().any(|copy| copy.as_str() == keep) {
                return Err(not_here());
            }
            Effect::KeepThis {
                keep: keep.to_string(),
                others: copies
                    .iter()
                    .filter(|copy| copy.as_str() != keep)
                    .cloned()
                    .collect(),
            }
        }
        (ids::JOIN, Target::Join { lead, moving }) => Effect::Join {
            lead: lead.clone(),
            moving: moving.clone(),
        },
        (ids::CHECK_NOW, Target::Held) => Effect::CheckNow,
        (ids::RETRY, Target::Failure { user, key }) => Effect::Retry {
            user: user.clone(),
            key: key.clone(),
            another: false,
        },
        (ids::FIND_ANOTHER, Target::Failure { user, key }) => Effect::Retry {
            user: user.clone(),
            key: key.clone(),
            another: true,
        },
        _ => return Err(not_here()),
    })
}

/// The trash rows, newest first; ties by key. Nothing here says when a row goes: the trash keeps
/// everything until someone puts it back or empties it.
pub fn trash_rows(trash: &TrashList) -> Vec<TrashRow> {
    let mut rows: Vec<TrashRow> = trash
        .run
        .iter()
        .map(|row| TrashRow {
            key: format!("run:{}:{}", row.run_id, row.pk),
            source: "run",
            song_id: row.song_id.clone(),
            title: row.title.clone(),
            artist: row.artist.clone(),
            album: row.album.clone(),
            removed_by: row.removed_by.clone(),
            removed_at: row.removed_ms,
            run_id: Some(row.run_id.clone()),
            item: Some(row.pk),
            blocks_downloads: false,
        })
        .chain(trash.app.iter().map(|row| TrashRow {
            key: format!("app:{}", row.id),
            source: "app",
            song_id: row.id.clone(),
            title: row.title.clone(),
            artist: row.artist.clone(),
            album: row.album.clone(),
            removed_by: row.removed_by.clone(),
            removed_at: row.removed_ms,
            run_id: None,
            item: None,
            blocks_downloads: row.blocks_downloads,
        }))
        .chain(trash.pool.iter().map(|row| TrashRow {
            key: format!("pool:{}", row.path),
            source: "pool",
            song_id: String::new(),
            title: row.title.clone(),
            artist: row.artist.clone(),
            album: row.album.clone(),
            removed_by: row.removed_by.clone(),
            removed_at: row.removed_ms,
            run_id: None,
            item: None,
            blocks_downloads: false,
        }))
        .collect();
    rows.sort_by(|a, b| b.removed_at.cmp(&a.removed_at).then_with(|| a.key.cmp(&b.key)));
    rows
}

/// One "Old trash" item when the trash holds rows removed more than `OLD_TRASH_DAYS` ago. Its key
/// names the newest such removal, so a mark lasts until another song turns old.
fn old_trash_item(rows: &[TrashRow], now_ms: i64) -> Option<Item> {
    let cutoff = now_ms.saturating_sub(OLD_TRASH_DAYS * DAY_MS);
    let old: Vec<&TrashRow> = rows.iter().filter(|row| row.removed_at < cutoff).collect();
    let newest = old.iter().map(|row| row.removed_at).max()?;
    let mut item = Item::new("old-trash", format!("old:{newest}"));
    item.title = format!(
        "Trash holds {} from more than {OLD_TRASH_DAYS} days ago",
        plural(old.len(), "song", "songs")
    );
    item.why = words::OLD_TRASH_WHY.to_string();
    item.at = Some(newest);
    item.state = old.len().to_string();
    item.fixes = vec![
        Fix::on_client(ids::OPEN_TRASH, "Open the trash", words::OPEN_TRASH_DOES, "trash"),
        Fix::fine(),
    ];
    Some(item.seal())
}

/// The marks, for the kinds the database does not filter itself.
struct Marks {
    /// Each mark's members by kind and key.
    exact: HashMap<(String, String), Option<String>>,
    groups: Vec<BTreeSet<String>>,
}

impl Marks {
    fn new(marks: &[Dismissal]) -> Marks {
        Marks {
            exact: marks
                .iter()
                .map(|mark| ((mark.kind.clone(), mark.key.clone()), mark.members.clone()))
                .collect(),
            groups: marks
                .iter()
                .filter(|mark| mark.kind == "duplicates")
                .filter_map(|mark| mark.members.as_deref())
                .map(|members| members.split(',').map(str::to_string).collect())
                .collect(),
        }
    }

    /// Marked itself (a version only while it is still the same pair), or a duplicate group
    /// whose every id is inside a marked group.
    fn covers(&self, item: &Item) -> bool {
        let same_pair = |stored: &Option<String>| {
            item.kind != "versions" || stored.as_deref() == Some(item.members.join(",").as_str())
        };
        self.exact
            .get(&(item.kind.to_string(), item.key.clone()))
            .is_some_and(same_pair)
            || (item.kind == "duplicates"
                && !item.members.is_empty()
                && self
                    .groups
                    .iter()
                    .any(|group| item.members.iter().all(|id| group.contains(id))))
    }
}

fn slot(kind: &str) -> usize {
    kind_index(kind).unwrap_or(0)
}

/// Puts a kind's items in: unmarked ones only, in key order, one per key, the count whole.
fn fill(list: &mut KindList, mut items: Vec<Item>, marks: &Marks) {
    items.retain(|item| !marks.covers(item));
    items.sort_by(|a, b| a.key.cmp(&b.key));
    items.dedup_by(|a, b| a.key == b.key);
    let total = list.total + items.len();
    list.items.extend(items);
    list.items.sort_by(|a, b| a.key.cmp(&b.key));
    list.items.truncate(KIND_CAP);
    list.total = total;
}

/// The snapshot `sources` make, under `key`.
pub fn build(sources: Sources, key: u64) -> Result<Snapshot, Refusal> {
    let library = match sources.library {
        LibraryRead::Read(library) => library,
        LibraryRead::NotOpen => return Err(Refusal::failed(words::NOT_OPEN)),
        LibraryRead::Failed => return Err(Refusal::failed(words::TRY_AGAIN)),
    };
    let failures = sources.failures?;
    let marks = Marks::new(&library.dismissed);
    let mut lists: Vec<KindList> = KINDS.iter().map(|_| KindList::default()).collect();
    for rows in library.kinds {
        if let Some(index) = kind_index(rows.kind) {
            lists[index] = KindList {
                items: rows.items,
                total: rows.total,
            };
        }
    }
    let facts = &library.facts;
    let live = |id: &str| facts.get(id).is_some_and(|row| row.live());
    let fresh = |song: &SweepSong| {
        facts
            .get(&song.id)
            .is_some_and(|row| row.live() && stamp_matches(&song.stamp, row.size, row.mtime_ns))
    };

    let tags = sources
        .tags
        .iter()
        .filter(|song| fresh(song))
        .map(tag_item)
        .collect();
    fill(&mut lists[slot("tag-mismatch")], tags, &marks);
    let versions = sources
        .versions
        .iter()
        .filter(|song| fresh(song))
        .map(version_item)
        .collect();
    fill(&mut lists[slot("versions")], versions, &marks);

    if let Some(health) = sources.health {
        let groups = health
            .duplicates
            .into_iter()
            .map(|copies| {
                copies
                    .into_iter()
                    .filter(|copy| live(&copy.id))
                    .collect::<Vec<_>>()
            })
            .filter(|copies| copies.len() > 1)
            .map(duplicate_item)
            .collect();
        fill(&mut lists[slot("duplicates")], groups, &marks);
        let splits = health
            .splits
            .into_iter()
            .filter(|split| live(&split.lead))
            .filter_map(|split| {
                let moving: Vec<String> = split.moving.iter().filter(|id| live(id)).cloned().collect();
                (!moving.is_empty()).then(|| split_item(split, moving))
            })
            .collect();
        fill(&mut lists[slot("split-album")], splits, &marks);
    }

    let upgrades = sources.upgrades.iter().filter_map(upgrade_item).collect();
    fill(&mut lists[slot("better-copy")], upgrades, &marks);
    let (imports, downloads): (Vec<&FailureRow>, Vec<&FailureRow>) =
        failures.iter().partition(|row| row.import);
    fill(
        &mut lists[slot("failed-download")],
        downloads.into_iter().map(failure_item).collect(),
        &marks,
    );
    fill(
        &mut lists[slot("not-found-import")],
        imports.into_iter().map(failure_item).collect(),
        &marks,
    );
    let interrupted = sources
        .runs
        .iter()
        .map(run_item)
        .chain(
            sources
                .changed
                .iter()
                .filter(|file| !file.song_id.is_empty())
                .map(changed_item),
        )
        .collect();
    fill(&mut lists[slot("interrupted-edit")], interrupted, &marks);

    let trash = trash_rows(&sources.trash);
    let old = old_trash_item(&trash, sources.now_ms).into_iter().collect();
    fill(&mut lists[slot("old-trash")], old, &marks);
    Ok(Snapshot {
        key,
        lists,
        run_count: sources.trash.run.len(),
        app_count: sources.trash.app.len(),
        pool_count: sources.trash.pool.len(),
        trash,
    })
}

fn sweep_item(kind: &'static str, song: &SweepSong) -> Item {
    let mut item = Item::new(kind, format!("song:{}", song.id));
    item.title = song.title.clone();
    item.detail = meta_line(&song.artist, &song.album);
    item.song_ids = vec![song.id.clone()];
    item.state = song.stamp.clone();
    item
}

fn tag_item(song: &SweepSong) -> Item {
    let mut item = sweep_item("tag-mismatch", song);
    item.why = song.why.clone();
    item.fixes = vec![
        Fix::on_client(ids::LOOK_UP, "Look up", words::LOOK_UP_DOES, "lookup"),
        Fix::on_client(ids::EDIT, "Edit", words::EDIT_DOES, "edit"),
        Fix::fine(),
    ];
    item.seal()
}

fn version_item(song: &SweepSong) -> Item {
    let mut item = sweep_item("versions", song);
    item.why = if song.why.trim().is_empty() {
        words::VERSION_WHY.to_string()
    } else {
        song.why.clone()
    };
    item.target = Target::Version { id: song.id.clone() };
    // The pair this item is about: the song and the recording it was read as. "Keep both" stores
    // it, so the item comes back when the song is read as another recording.
    item.members = vec![song.id.clone(), format!("is:{}", song.is_id)];
    item.fixes = vec![
        Fix::new(ids::KEEP_THIS, "Keep this one", words::KEEP_VERSION_DOES),
        Fix::on_client(ids::EDIT, "Edit", words::EDIT_DOES, "edit"),
        Fix::keep_both("Keep both", words::KEEP_BOTH_VERSIONS_DOES),
    ];
    item.seal()
}

fn duplicate_item(copies: Vec<CopyRow>) -> Item {
    let mut members: Vec<String> = copies.iter().map(|copy| copy.id.clone()).collect();
    members.sort();
    let mut item = Item::new("duplicates", format!("dup:{}", members.join(",")));
    if let Some(first) = copies.first() {
        item.title = first.title.clone();
        item.detail = meta_line(&first.artist, &plural(copies.len(), "copy", "copies"));
    }
    item.why = words::DUPLICATES_WHY.to_string();
    item.song_ids = copies.iter().map(|copy| copy.id.clone()).collect();
    item.target = Target::Duplicates { ids: members.clone() };
    item.members = members;
    let label = if copies.len() == 2 {
        "Keep both"
    } else {
        "Keep all"
    };
    item.copies = copies;
    item.fixes = vec![
        Fix::new(ids::KEEP_THIS, "Keep this one", words::KEEP_COPY_DOES),
        Fix::keep_both(label, words::KEEP_BOTH_COPIES_DOES),
    ];
    item.seal()
}

fn split_item(split: SplitRow, moving: Vec<String>) -> Item {
    let mut albums = split.album_ids.clone();
    albums.sort();
    let mut item = Item::new("split-album", format!("split:{}", albums.join(",")));
    item.title = split.title;
    item.detail = split.artist;
    item.why = format!("This album is split into {} parts.", split.album_ids.len());
    item.song_ids = std::iter::once(split.lead.clone())
        .chain(moving.iter().cloned())
        .collect();
    item.state = moving.join(",");
    item.target = Target::Join {
        lead: split.lead,
        moving,
    };
    item.fixes = vec![Fix::new(ids::JOIN, "Join album", split.does), Fix::fine()];
    item.seal()
}

fn upgrade_item(row: &UpgradeRow) -> Option<Item> {
    let open = matches!(row.state.as_str(), "queued" | "waiting" | "working");
    if !open && !matches!(row.state.as_str(), "failed" | "notFound") {
        return None;
    }
    let mut item = Item::new("better-copy", format!("song:{}", row.id));
    item.title = row.title.clone();
    item.detail = meta_line(&row.artist, &row.album);
    item.why = match row.state.as_str() {
        "queued" | "waiting" => "Waiting its turn to look for a better copy.".to_string(),
        "working" => "Looking for a better copy now.".to_string(),
        "notFound" => "No better copy was found.".to_string(),
        _ => row
            .detail
            .clone()
            .filter(|detail| !detail.trim().is_empty())
            .unwrap_or_else(|| "Octo couldn't get a better copy.".to_string()),
    };
    item.notes = row.checks.clone();
    item.song_ids = vec![row.id.clone()];
    item.at = Some(row.updated_ms);
    item.state = format!("{}:{}", row.state, row.updated_ms);
    item.target = Target::Upgrade { id: row.id.clone() };
    // The queue can only take back a request that has not started.
    item.fixes = if matches!(row.state.as_str(), "queued" | "waiting") {
        vec![Fix::new(ids::CANCEL, "Cancel", words::CANCEL_DOES), Fix::fine()]
    } else if open {
        vec![Fix::fine()]
    } else {
        vec![
            Fix::new(ids::GET_BETTER, "Get a better copy", words::GET_BETTER_DOES),
            Fix::fine(),
        ]
    };
    Some(item.seal())
}

fn failure_item(row: &FailureRow) -> Item {
    let kind = if row.import {
        "not-found-import"
    } else {
        "failed-download"
    };
    let mut item = Item::new(kind, format!("fail:{}:{}", row.user, row.key));
    item.title = row.title.clone();
    item.detail = meta_line(&row.artist, &row.album);
    item.why = row.why.clone();
    item.notes = vec![format!("Asked for by {}", row.user)];
    item.at = Some(row.at_ms);
    item.state = row.at_ms.to_string();
    item.target = Target::Failure {
        user: row.user.clone(),
        key: row.key.clone(),
    };
    item.fixes = vec![
        Fix::new(ids::RETRY, "Retry", words::RETRY_DOES),
        Fix::new(ids::FIND_ANOTHER, "Search again", words::SEARCH_AGAIN_DOES),
        Fix::fine(),
    ];
    item.seal()
}

fn run_item(run: &InterruptedRun) -> Item {
    let mut item = Item::new("interrupted-edit", format!("run:{}", run.run_id));
    item.title = run.label.clone();
    item.detail = format!(
        "Started by {}. {} of {} done.",
        run.started_by,
        run.done,
        plural(usize::try_from(run.total).unwrap_or(0), "song", "songs")
    );
    item.why = words::INTERRUPTED_WHY.to_string();
    item.run_id = Some(run.run_id.clone());
    item.at = Some(run.at_ms);
    item.state = run.done.to_string();
    item.fixes = vec![
        Fix::on_client(ids::FINISH, "Finish it", words::FINISH_DOES, "finish"),
        Fix::on_client(ids::PUT_BACK, "Put back", words::PUT_BACK_RUN_DOES, "putBack"),
        Fix::on_client(ids::KEEP, "Keep", words::KEEP_RUN_DOES, "keep"),
        Fix::fine(),
    ];
    item.seal()
}

fn changed_item(file: &ChangedFile) -> Item {
    let mut item = Item::new("interrupted-edit", format!("changed:{}:{}", file.run_id, file.pk));
    item.title = file.title.clone();
    item.detail = file.artist.clone();
    item.why = words::CHANGED_OUTSIDE.to_string();
    item.song_ids = vec![file.song_id.clone()];
    item.run_id = Some(file.run_id.clone());
    item.at = Some(file.at_ms);
    item.fixes = vec![
        Fix::on_client(ids::EDIT, "Edit", words::EDIT_DOES, "edit"),
        Fix::fine(),
    ];
    item.seal()
}

#[cfg(test)]
#[path = "hub_tests.rs"]
mod tests;
