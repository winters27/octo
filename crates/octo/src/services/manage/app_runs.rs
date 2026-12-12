//! App `libraryAction` edits in Octo mode. `retag` runs as a one-song Manage run of kind `app`,
//! `joinAlbum` as one of kind `app_join`, and `cover` as an art run of kind `app_cover`; `undo`
//! puts back the caller's newest such run on the song, and `restore` puts a song back from a
//! Manage remove run's trash. Manage claims, writes, stops and records them like any run. The app
//! still gets the answer it always got: the handler waits up to [`APP_WAIT`] for the run, then
//! answers its pending state. Every other edit stays with the library edit service.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use octo_store::Store;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::art::CoverSources;
use super::errors::ManageError;
use super::image_in::Picture;
use super::inspect;
use super::ledger::{error_kind, file_state, run_state};
use super::rules_sql::ListKind;
use super::run_store::RunKind;
use super::runs::StartRun;
use super::service::ManageService;
use super::tag_write;
use crate::services::health::health_words::{CROSS_LIBRARY_LINE, OLD_APP_LINE};
use crate::services::library::album_rule::{Merge, MergeReason};
use crate::services::library::library_action_policy::LibraryActionPolicy;
use crate::services::library::{LibraryEditOutcome, LibraryEditService};

/// How long an app's `libraryAction` waits for its run before answering pending.
pub const APP_WAIT: Duration = Duration::from_secs(30);
/// How often the wait looks at the run, on the Manage clock.
pub const APP_LOOK_MS: u64 = 250;

/// The label of a `retag` run.
pub const RETAG_LABEL: &str = "Tag change from an app";

/// The answer of an app run an admin stopped before it reached its song.
pub const STOPPED: &str = "An admin stopped this change before it reached this song.";
/// The answer when the run is still going after the wait.
pub const STILL_WORKING: &str = "Octo is still making this change. It will show shortly.";
/// A `retag` that changed the file.
pub const CHANGED: &str = "Changed the song's tags.";
/// An `undo` that put the file back.
pub const PUT_BACK: &str = "Put back as it was.";
/// A `restore` that took the song out of the library's trash.
pub const RESTORED: &str = "Put back from the library's trash.";
/// The edit service's own words for an edit with nothing to change.
pub const SAME: &str = "Nothing to change: the file already says that.";
/// The edit service's own words for an undo of a song changed since.
pub const UNDO_CHANGED: &str = "The file has changed since, so it was left as it is.";
/// A run that ended without its song's row saying how.
pub const NOT_FINISHED: &str = "The change did not finish.";
/// The label of a `joinAlbum` run.
pub const JOIN_LABEL: &str = "Album join from an app";
/// A `joinAlbum` that wrote the lead song's album tags.
pub const JOINED: &str = "Gave the song the album's tags.";
/// A `joinAlbum` whose song keeps a release id of its own, said beside [`JOINED`].
pub const STILL_APART: &str =
    "It and the album do not have the same MusicBrainz release id, so it still shows apart.";
/// A `joinAlbum` of a song onto itself.
pub const ALREADY_THERE: &str = "The song is already on that album.";
/// A `cover` that put the found cover inside the file.
pub const COVER_ADDED: &str = "Added a cover inside the song.";
/// The edit service's own words for a `cover` of a song with a picture.
pub const HAS_PICTURE: &str = "The song has a picture of its own already, so it was left alone.";
/// The edit service's own words when no source has a cover.
pub const NO_COVER: &str = "No cover for this album could be found.";

/// The app's tag fields and the Manage keys they write.
const APP_KEYS: [(&str, &str); 9] = [
    ("title", "title"),
    ("artist", "artist"),
    ("album", "album"),
    ("albumArtist", "albumartist"),
    ("year", "year"),
    ("genre", "genre"),
    ("track", "track"),
    ("disc", "disc"),
    ("isrc", "isrc"),
];

/// What the app asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEdit {
    Retag(IndexMap<String, Option<String>>),
    JoinAlbum {
        like: String,
        marker: bool,
    },
    Cover,
    /// `cover` with `preview=true`: says what was found and writes nothing.
    CoverPreview,
    Undo,
    Restore,
}

/// One app edit: the song as the app names it, who asked, and what.
#[derive(Debug, Clone)]
pub struct AppAsk {
    pub song_id: String,
    pub username: String,
    pub edit: AppEdit,
    pub policy: LibraryActionPolicy,
}

/// What the answer of a finished run says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnswerKind {
    Retag,
    Undo,
    Restore,
    /// A `joinAlbum`; `apart` when the song keeps a release id of its own.
    Join {
        apart: bool,
    },
    Cover,
}

/// How an app edit started.
#[derive(Debug)]
pub(crate) enum Started {
    /// A run: its id and what its answer says.
    Run(String, AnswerKind),
    /// Answered without a run.
    Answered(LibraryEditOutcome),
    /// Not a run: the library edit service makes it.
    Elsewhere,
}

impl ManageService {
    /// An app's `libraryAction` edit in Octo mode, answered as the app's envelope. `covers` and
    /// `http` find and fetch the cover a `cover` puts in.
    pub async fn app_edit(
        self: &Arc<Self>,
        edits: &Arc<LibraryEditService>,
        covers: CoverSources<'_>,
        http: &reqwest::Client,
        ask: AppAsk,
        wait: Duration,
    ) -> LibraryEditOutcome {
        let Ok(store) = self.library() else {
            return by_edit_service(edits, &ask).await;
        };
        let started = match &ask.edit {
            AppEdit::Retag(changes) => self.start_app_retag(&store, &ask, changes).await,
            AppEdit::Undo => self.start_app_undo(&store, &ask).await,
            AppEdit::Restore => self.start_app_restore(&store, &ask).await,
            AppEdit::JoinAlbum { like, marker } => self.start_app_join(&store, &ask, like, *marker).await,
            AppEdit::Cover => self.start_app_cover(&store, &ask, covers, http, false).await,
            AppEdit::CoverPreview => self.start_app_cover(&store, &ask, covers, http, true).await,
        };
        match started {
            Started::Run(run, kind) => self.app_answer(&store, &run, kind, wait).await,
            Started::Answered(outcome) => outcome,
            Started::Elsewhere => by_edit_service(edits, &ask).await,
        }
    }

    /// `retag`: a one-song `app` run whose set is the app's fields, checked as Manage checks them.
    pub(crate) async fn start_app_retag(
        &self,
        store: &Store,
        ask: &AppAsk,
        changes: &IndexMap<String, Option<String>>,
    ) -> Started {
        let set = match app_set(changes) {
            Ok(set) => set,
            Err(error) => return Started::Answered(LibraryEditOutcome::new("failed", error.message)),
        };
        let Some(song) = read_or_warn(store, &ask.song_id, song_file).await else {
            return Started::Elsewhere;
        };
        let start = StartRun {
            kind: RunKind::App,
            label: RETAG_LABEL.to_string(),
            by: ask.username.clone(),
            run_id: None,
            set,
            songs: vec![song.id],
            stamps: HashMap::new(),
        };
        match self.start_run(start).await {
            Ok(run) => Started::Run(run, AnswerKind::Retag),
            Err(error) => Started::Answered(refused(error)),
        }
    }

    /// `joinAlbum`: a one-song `app_join` run giving the song the album tags song `like` holds
    /// now, as Needs attention's Join album does. Songs in different libraries are never joined.
    /// An app that cannot say "still shows apart" (`marker` false) is told to use Octo's dashboard
    /// when the two songs' release ids differ, since the tags alone would not join them.
    pub(crate) async fn start_app_join(
        &self,
        store: &Store,
        ask: &AppAsk,
        like: &str,
        marker: bool,
    ) -> Started {
        let lead_id = like.to_string();
        let pair = read_or_warn(store, &ask.song_id, move |conn, id| {
            let (Some(song), Some(lead)) = (song_file(conn, id)?, song_file(conn, &lead_id)?) else {
                return Ok(None);
            };
            let facts = |sk: i64| {
                conn.query_row("SELECT lib, mbz_album_id FROM song WHERE sk = ?1", [sk], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
            };
            let (song_facts, lead_facts) = (facts(song.sk)?, facts(lead.sk)?);
            Ok(Some((song, lead, song_facts, lead_facts)))
        })
        .await;
        let Some((song, lead, song_at, lead_at)) = pair else {
            return Started::Elsewhere;
        };
        let apart = match join_check(&song, &lead, &song_at, &lead_at, marker) {
            Ok(apart) => apart,
            Err(outcome) => return Started::Answered(*outcome),
        };
        let set = match self.engine.album_set_of(&lead.id).await {
            Ok(read) => match tag_write::parse_set(ListKind::Song, &read) {
                Ok(fields) => tag_write::set_to_value(&fields),
                Err(error) => return Started::Answered(refused(error)),
            },
            Err(error) => return Started::Answered(refused(error)),
        };
        self.start_app_join_run(ask, song.id, set, apart).await
    }

    /// The `app_join` run that writes album tag set `set` into song `song_id`.
    pub(crate) async fn start_app_join_run(
        &self,
        ask: &AppAsk,
        song_id: String,
        set: Value,
        apart: bool,
    ) -> Started {
        let start = StartRun {
            kind: RunKind::AppJoin,
            label: JOIN_LABEL.to_string(),
            by: ask.username.clone(),
            run_id: None,
            set,
            songs: vec![song_id],
            stamps: HashMap::new(),
        };
        match self.start_run(start).await {
            Ok(run) => Started::Run(run, AnswerKind::Join { apart }),
            Err(error) => Started::Answered(refused(error)),
        }
    }

    /// `cover`: finds a cover for the song's album through Manage's cover sources and puts it
    /// inside the song as an `app_cover` run, when the song has no picture of its own. With
    /// `preview` it only says what it found, so the preview and the cover put in are the same.
    pub(crate) async fn start_app_cover(
        self: &Arc<Self>,
        store: &Store,
        ask: &AppAsk,
        covers: CoverSources<'_>,
        http: &reqwest::Client,
        preview: bool,
    ) -> Started {
        let Some(song) = read_or_warn(store, &ask.song_id, |conn, id| {
            inspect::song_by_id(conn, id, &None)
        })
        .await
        else {
            return Started::Elsewhere;
        };
        if song.has_cover_art {
            return Started::Answered(LibraryEditOutcome::new("skipped", HAS_PICTURE));
        }
        match self.first_cover(covers, http, &song.id).await {
            Ok(Some((picture, source))) if preview => {
                Started::Answered(LibraryEditOutcome::new("found", found_words(&picture, source)))
            }
            Ok(Some((picture, _))) => self.start_app_picture(ask, &song.id, picture).await,
            Ok(None) => Started::Answered(LibraryEditOutcome::new("failed", NO_COVER)),
            Err(error) => Started::Answered(refused(error)),
        }
    }

    /// The `app_cover` run that puts `picture` inside song `id`.
    pub(crate) async fn start_app_picture(
        self: &Arc<Self>,
        ask: &AppAsk,
        id: &str,
        picture: Picture,
    ) -> Started {
        match self.set_app_cover(&ask.username, id, picture).await {
            Ok(run) => Started::Run(run, AnswerKind::Cover),
            Err(error) => Started::Answered(refused(error)),
        }
    }

    /// `undo`: the whole Undo of the caller's newest changed `app`, `app_join` or `app_cover` run
    /// on the song; a cover run is put back as Manage puts back any cover run.
    pub(crate) async fn start_app_undo(self: &Arc<Self>, store: &Store, ask: &AppAsk) -> Started {
        let user = ask.username.clone();
        let target = read_or_warn(store, &ask.song_id, move |conn, id| match song_file(conn, id)? {
            Some(song) => undo_target(conn, &user, song.sk).map(Some),
            None => Ok(None),
        })
        .await;
        let run = match target {
            None | Some(UndoTarget::Nothing) => return Started::Elsewhere,
            Some(UndoTarget::ChangedSince) => return Started::Answered(changed_since()),
            Some(UndoTarget::Run(run)) => run,
        };
        let undone = match self.is_art_run(&run).await {
            Ok(true) => self.undo_art(&ask.username, &run).await,
            Ok(false) => self.engine.undo(&run, None, &ask.username).await,
            Err(error) => Err(error),
        };
        match undone {
            Ok(undo) => Started::Run(undo, AnswerKind::Undo),
            Err(error) => Started::Answered(refused(error)),
        }
    }

    /// `restore` of a song a Manage `remove` run trashed: the Undo of that one item.
    pub(crate) async fn start_app_restore(&self, store: &Store, ask: &AppAsk) -> Started {
        let Some(item) = read_or_warn(store, &ask.song_id, trashed_item).await else {
            return Started::Elsewhere;
        };
        match self
            .engine
            .undo(&item.run, Some(vec![item.pk]), &ask.username)
            .await
        {
            Ok(undo) => Started::Run(undo, AnswerKind::Restore),
            Err(error) => Started::Answered(refused(error)),
        }
    }

    /// Waits up to `wait` for `run` to end, looking every [`APP_LOOK_MS`] on the Manage clock, and
    /// answers the app's envelope for it; pending when it is still going.
    pub(crate) async fn app_answer(
        &self,
        store: &Store,
        run: &str,
        kind: AnswerKind,
        wait: Duration,
    ) -> LibraryEditOutcome {
        let limit = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        let mut waited = 0u64;
        loop {
            let wanted = run.to_string();
            match store.read(move |conn| run_end(conn, &wanted)).await {
                Ok(Some(end)) => return answer_of(&end, kind),
                Ok(None) => {}
                Err(error) => {
                    warn!("Could not read app run {run}: {error}");
                    return pending();
                }
            }
            if waited >= limit {
                return pending();
            }
            let clock = Arc::clone(&self.parts.clock);
            let looked =
                tokio::task::spawn_blocking(move || clock.wait(APP_LOOK_MS, &CancellationToken::new())).await;
            if looked.is_err() {
                return pending();
            }
            waited = waited.saturating_add(APP_LOOK_MS);
        }
    }
}

/// The edit as the library edit service makes it, without a run.
async fn by_edit_service(edits: &Arc<LibraryEditService>, ask: &AppAsk) -> LibraryEditOutcome {
    let (id, user, policy) = (ask.song_id.as_str(), ask.username.as_str(), &ask.policy);
    match &ask.edit {
        AppEdit::Retag(changes) => edits.retag(id, user, changes.clone(), policy).await,
        AppEdit::JoinAlbum { like, marker } => edits.join_album(id, like, user, *marker, policy).await,
        AppEdit::Cover => edits.add_cover(id, user, false, policy).await,
        AppEdit::CoverPreview => edits.add_cover(id, user, true, policy).await,
        AppEdit::Undo => edits.undo(id, user, policy).await,
        AppEdit::Restore => edits.restore(id, user, policy).await,
    }
}

/// Reads with `read` for the song id; a store error is logged and reads as None.
async fn read_or_warn<T, F>(store: &Store, id: &str, read: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection, &str) -> rusqlite::Result<Option<T>> + Send + 'static,
{
    let wanted = id.to_string();
    match store.read(move |conn| read(conn, &wanted)).await {
        Ok(found) => found,
        Err(error) => {
            warn!("Could not read song {id} from the library: {error}");
            None
        }
    }
}

/// The app's fields as a checked Manage set: an empty field clears it.
pub(crate) fn app_set(changes: &IndexMap<String, Option<String>>) -> Result<Value, ManageError> {
    let mut raw = Map::new();
    for (app, key) in APP_KEYS {
        if let Some(value) = changes.get(app) {
            let value = value
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map_or(Value::Null, |text| Value::String(text.to_string()));
            raw.insert(key.to_string(), value);
        }
    }
    let fields = tag_write::parse_set(ListKind::Song, &Value::Object(raw))?;
    Ok(tag_write::set_to_value(&fields))
}

/// Whether a `joinAlbum` of `song` onto `lead` may run, each with its `(lib, release id)`: the
/// answer without a run when it may not, else whether the song keeps a release id of its own and
/// so still shows apart. An app without `marker` cannot be told that, so it is sent to Octo's
/// dashboard first and nothing is written.
pub(crate) fn join_check(
    song: &SongFile,
    lead: &SongFile,
    song_at: &(i64, String),
    lead_at: &(i64, String),
    marker: bool,
) -> Result<bool, Box<LibraryEditOutcome>> {
    if song.sk == lead.sk {
        let mut outcome = LibraryEditOutcome::new("skipped", ALREADY_THERE);
        join_merges(&mut outcome, Merge::Yes, None);
        return Err(Box::new(outcome));
    }
    if song_at.0 != lead_at.0 {
        let mut outcome = LibraryEditOutcome::new("skipped", CROSS_LIBRARY_LINE);
        join_merges(&mut outcome, Merge::No, Some(MergeReason::Libraries));
        return Err(Box::new(outcome));
    }
    let apart = song_at.1.trim() != lead_at.1.trim();
    if apart && !marker {
        let mut outcome = LibraryEditOutcome::new("skipped", OLD_APP_LINE);
        join_merges(&mut outcome, Merge::No, Some(MergeReason::ReleaseIds));
        return Err(Box::new(outcome));
    }
    Ok(apart)
}

/// The edit service's join fields on `outcome`: whether the song now shows on the lead's album,
/// and why not. Octo's own library groups an album by its release id with its album tags, so a
/// join in one library merges unless the two release ids differ.
pub(crate) fn join_merges(outcome: &mut LibraryEditOutcome, merge: Merge, reason: Option<MergeReason>) {
    outcome.merges = Some(merge.name().to_string());
    outcome.merge_reason = reason.map(|reason| reason.name().to_string());
}

/// [`join_merges`] for a join run that ran: apart when the release ids differ.
fn join_ran(outcome: &mut LibraryEditOutcome, apart: bool) {
    if apart {
        join_merges(outcome, Merge::No, Some(MergeReason::ReleaseIds));
    } else {
        join_merges(outcome, Merge::Yes, None);
    }
}

/// A `cover` preview's words, in the edit service's own form.
pub(crate) fn found_words(picture: &Picture, source: &str) -> String {
    format!(
        "Found a {} pixel cover from {source}.",
        picture.width.max(picture.height)
    )
}

/// A start the engine refused, in the app's envelope.
fn refused(error: ManageError) -> LibraryEditOutcome {
    let state = if error.code == 70 { "unresolved" } else { "failed" };
    LibraryEditOutcome::new(state, error.message)
}

fn pending() -> LibraryEditOutcome {
    LibraryEditOutcome::new("pending", STILL_WORKING)
}

fn changed_since() -> LibraryEditOutcome {
    let mut outcome = LibraryEditOutcome::new("failed", UNDO_CHANGED);
    outcome.unchanged = true;
    outcome
}

/// An ended run and its song's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunEnd {
    pub run_state: String,
    pub item: Option<ItemEnd>,
}

/// How the run's song row ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ItemEnd {
    pub state: String,
    pub changed: bool,
    pub before: Option<String>,
    pub after: Option<String>,
    pub message: Option<String>,
    pub error_kind: Option<String>,
}

/// The run's end, or None while it may still write.
pub(crate) fn run_end(conn: &Connection, run: &str) -> rusqlite::Result<Option<RunEnd>> {
    let state: Option<String> = conn
        .query_row("SELECT state FROM edit_run WHERE run = ?1", [run], |row| {
            row.get(0)
        })
        .optional()?;
    let Some(state) = state else {
        return Ok(None);
    };
    let ended = matches!(
        state.as_str(),
        run_state::DONE | run_state::CANCELLED | run_state::PARTIAL | run_state::INTERRUPTED
    );
    if !ended {
        return Ok(None);
    }
    let item = conn
        .query_row(
            "SELECT state, changed, before, after, message, error_kind FROM edit_file \
             WHERE run = ?1 AND role = 'song' AND sk IS NOT NULL ORDER BY seq, pk LIMIT 1",
            [run],
            |row| {
                Ok(ItemEnd {
                    state: row.get(0)?,
                    changed: row.get(1)?,
                    before: row.get(2)?,
                    after: row.get(3)?,
                    message: row.get(4)?,
                    error_kind: row.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(Some(RunEnd {
        run_state: state,
        item,
    }))
}

/// The app's envelope for an ended run.
pub(crate) fn answer_of(end: &RunEnd, kind: AnswerKind) -> LibraryEditOutcome {
    let Some(item) = &end.item else {
        let words = if end.run_state == run_state::CANCELLED {
            STOPPED
        } else {
            NOT_FINISHED
        };
        return LibraryEditOutcome::new("failed", words);
    };
    let stopped_before = item.state == file_state::CANCELLED
        || (end.run_state == run_state::CANCELLED
            && matches!(item.state.as_str(), file_state::QUEUED | file_state::INTENT));
    if stopped_before {
        return LibraryEditOutcome::new("failed", STOPPED);
    }
    if item.error_kind.as_deref() == Some(error_kind::CHANGED_SINCE) {
        return changed_since();
    }
    let mut outcome = match item.state.as_str() {
        file_state::DONE if item.changed => {
            let words = match kind {
                AnswerKind::Retag => CHANGED.to_string(),
                AnswerKind::Undo => PUT_BACK.to_string(),
                AnswerKind::Restore => RESTORED.to_string(),
                AnswerKind::Join { apart: false } => JOINED.to_string(),
                AnswerKind::Join { apart: true } => format!("{JOINED} {STILL_APART}"),
                AnswerKind::Cover => COVER_ADDED.to_string(),
            };
            let mut outcome = LibraryEditOutcome::new("applied", words);
            // A cover's values name no tag field: no values, rather than an empty set.
            outcome.before = item
                .before
                .as_deref()
                .map(app_values)
                .filter(|values| !values.is_empty());
            outcome.after = item
                .after
                .as_deref()
                .map(app_values)
                .filter(|values| !values.is_empty());
            outcome
        }
        file_state::DONE => {
            let mut outcome = LibraryEditOutcome::new("skipped", SAME);
            outcome.unchanged = true;
            outcome
        }
        file_state::SKIPPED => LibraryEditOutcome::new(
            "skipped",
            item.message.clone().unwrap_or_else(|| SAME.to_string()),
        ),
        _ => LibraryEditOutcome::new(
            "failed",
            item.message.clone().unwrap_or_else(|| NOT_FINISHED.to_string()),
        ),
    };
    // A join that wrote or had nothing to write says whether the song now shows on the album, as
    // the edit service's join does.
    if let AnswerKind::Join { apart } = kind
        && matches!(outcome.state.as_str(), "applied" | "skipped")
    {
        join_ran(&mut outcome, apart);
    }
    outcome
}

/// A row's Manage values as the app's fields: lists joined with "; ", a blank value as None.
pub(crate) fn app_values(json: &str) -> IndexMap<String, Option<String>> {
    let Ok(Value::Object(values)) = serde_json::from_str::<Value>(json) else {
        return IndexMap::new();
    };
    APP_KEYS
        .iter()
        .filter_map(|(app, key)| {
            let value = values.get(*key)?;
            let text = match value {
                Value::String(text) => text.clone(),
                Value::Array(items) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("; "),
                Value::Number(number) => number.to_string(),
                _ => String::new(),
            };
            Some(((*app).to_string(), Some(text).filter(|text| !text.is_empty())))
        })
        .collect()
}

/// The song row an id names, directly or through an alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SongFile {
    pub sk: i64,
    pub id: String,
}

pub(crate) fn song_file(conn: &Connection, id: &str) -> rusqlite::Result<Option<SongFile>> {
    conn.query_row(
        "SELECT sk, id FROM song WHERE id = ?1 \
         UNION ALL \
         SELECT s.sk, s.id FROM song_alias a JOIN song s ON s.sk = a.sk WHERE a.id = ?1 \
         LIMIT 1",
        [id],
        |row| {
            Ok(SongFile {
                sk: row.get(0)?,
                id: row.get(1)?,
            })
        },
    )
    .optional()
}

/// What an app `undo` of one song by one person puts back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UndoTarget {
    /// The person's newest changed `app`, `app_join` or `app_cover` run on the song.
    Run(String),
    /// That run exists, but a later run changed the song since.
    ChangedSince,
    /// The person has no changed app run on the song still to put back.
    Nothing,
}

pub(crate) fn undo_target(conn: &Connection, user: &str, sk: i64) -> rusqlite::Result<UndoTarget> {
    let newest: Option<(String, i64)> = conn
        .query_row(
            "SELECT r.run, f.pk FROM edit_run r JOIN edit_file f ON f.run = r.run \
             WHERE r.kind IN ('app', 'app_join', 'app_cover') AND r.started_by = ?1 AND r.undone_by IS NULL \
               AND f.sk = ?2 AND f.state = 'done' AND f.changed = 1 \
             ORDER BY f.pk DESC LIMIT 1",
            params![user, sk],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((run, pk)) = newest else {
        return Ok(UndoTarget::Nothing);
    };
    let later: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM edit_file f JOIN edit_run r ON r.run = f.run \
         WHERE f.sk = ?1 AND f.pk > ?2 AND f.state = 'done' AND f.changed = 1 \
           AND r.undone_by IS NULL AND r.kind <> 'undo')",
        params![sk, pk],
        |row| row.get(0),
    )?;
    Ok(if later {
        UndoTarget::ChangedSince
    } else {
        UndoTarget::Run(run)
    })
}

/// A song a Manage `remove` run put in the library's trash and nothing has put back yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrashedItem {
    pub run: String,
    pub pk: i64,
}

/// The newest such item of `song_id`; "put back" is the ledger's `undo_targets` rule (an undo item
/// waiting, or one that changed the file).
pub(crate) fn trashed_item(conn: &Connection, song_id: &str) -> rusqlite::Result<Option<TrashedItem>> {
    conn.query_row(
        "SELECT f.run, f.pk FROM edit_file f JOIN edit_run r ON r.run = f.run \
         WHERE r.kind = 'remove' AND f.role = 'song' AND f.song_id = ?1 \
           AND f.state = 'done' AND f.changed = 1 AND f.trash_path IS NOT NULL \
           AND coalesce(f.error_kind, '') <> 'purged' \
           AND NOT EXISTS (SELECT 1 FROM edit_file u WHERE u.undo_of = f.pk \
                           AND (u.state IN ('queued', 'intent') OR (u.state = 'done' AND u.changed = 1))) \
         ORDER BY f.pk DESC LIMIT 1",
        [song_id],
        |row| {
            Ok(TrashedItem {
                run: row.get(0)?,
                pk: row.get(1)?,
            })
        },
    )
    .optional()
}
