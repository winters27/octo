//! Writes a previewed source into Octo, one person at a time: whose marks, plays, playlists,
//! bookmarks and queue go to which account, and what of it has to wait for its music.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::super::matcher::MigrationLibraryIndex;
use super::super::model::{
    AnnotationKind, MigrationBundle, SourceAnnotation, SourcePlaylist, TrackMatch, UniversalRunRequest,
};
use super::super::reader::MigrationError;
use super::super::sources::{counted, names_list};
use super::brought::{Brought, Put};
use super::playlists::{PlaylistNames, PlaylistPlace, songs_to_add};
use super::plays::{FavoriteDays, SongMark, SongPlaces, roll_up_plays, song_marks};
use super::{
    allowed_libraries_for_user, commit_item_stars, import_key_for_source_track, item_stars_note,
    library_index, match_item_stars,
};
use crate::app::AppState;
use crate::services::library_server::routing_for_external_track;
use crate::services::user_data::utc::{earlier_utc, later_utc};
use crate::services::user_data::{
    ExternalTrackRecord, ItemType, MigrationJobItemError, PlayQueueRecord, PlaylistRecord,
    UpdatePlaylistPatch, UserAnnotation, UserDataError,
};

/// The name Octo gives as the device that last changed a queue it brought over.
const QUEUE_CHANGED_BY: &str = "Octo move";

/// One person of the source (everyone when there is none) and the account their things go to.
#[derive(Debug, Clone)]
pub(super) struct Person {
    pub source: Option<String>,
    pub target: String,
}

#[derive(Debug, Default)]
pub(super) struct Counts {
    pub streaming_hybrid_tracks: usize,
    pub playlists_imported: usize,
    pub playlists_merged: usize,
    pub smart_playlists_imported: usize,
    pub annotations_imported: usize,
    pub pending_favorites_saved: usize,
    pub play_events_imported: usize,
    pub bookmarks_imported: usize,
    pub play_queues_imported: usize,
    pub songs_dated: usize,
    pub albums_dated: usize,
}

/// What a source song became in Octo: one of its own songs, or one it only knows of.
#[derive(Debug, Clone)]
struct Landed {
    id: String,
    owned: bool,
}

type Landings = HashMap<usize, Landed>;

/// Song matches made for one set of libraries, reused for everyone who sees the same ones.
pub(super) struct Matched {
    pub libraries: Option<Vec<i64>>,
    pub matches: Arc<Vec<TrackMatch>>,
}

pub(super) struct Carrier<'a> {
    pub state: &'a AppState,
    pub bundle: &'a MigrationBundle,
    pub req: &'a UniversalRunRequest,
    pub prefix_from: Option<String>,
    pub prefix_to: String,
    pub started_utc: String,
    /// Whether the report names who each note is about.
    pub several_people: bool,
    pub counts: Counts,
    pub notes: Vec<String>,
    pub item_errors: Vec<MigrationJobItemError>,
    /// Source songs that landed on one of Octo's own.
    pub owned: HashSet<usize>,
    /// Source songs Octo doesn't have, in the source's order, with whose move needs them.
    pub missing: Vec<(usize, String)>,
    /// Octo's song for every source song it has, needed by a person or not.
    pub matched: HashMap<usize, String>,
    seen_missing: HashSet<usize>,
    outside: HashMap<usize, String>,
    given_playlists: HashSet<&'a str>,
}

impl<'a> Carrier<'a> {
    pub fn new(
        state: &'a AppState,
        bundle: &'a MigrationBundle,
        req: &'a UniversalRunRequest,
        prefix: (Option<String>, String),
        started_utc: String,
        several_people: bool,
    ) -> Self {
        Self {
            state,
            bundle,
            req,
            prefix_from: prefix.0,
            prefix_to: prefix.1,
            started_utc,
            several_people,
            counts: Counts::default(),
            notes: Vec::new(),
            item_errors: Vec::new(),
            owned: HashSet::new(),
            missing: Vec::new(),
            matched: HashMap::new(),
            seen_missing: HashSet::new(),
            outside: HashMap::new(),
            given_playlists: HashSet::new(),
        }
    }

    pub fn fail(&mut self, phase: &str, key: &str, label: impl Into<String>, error: impl ToString) {
        self.item_errors.push(MigrationJobItemError {
            phase: phase.to_string(),
            item_key: key.to_string(),
            item_label: label.into(),
            error_message: error.to_string(),
        });
    }

    fn note(&mut self, person: &Person, words: String) {
        self.notes.push(if self.several_people {
            format!("{}: {words}", person.target)
        } else {
            words
        });
    }

    pub async fn carry(&mut self, person: &Person, known: &mut Vec<Matched>) -> Result<(), MigrationError> {
        let libraries = allowed_libraries_for_user(&self.state.accounts, &person.target).await?;
        let index = Arc::new(library_index(self.state, libraries.as_deref()).await?);
        let matches = self.matches_in(&libraries, &index, known).await?;
        for found in matches.iter() {
            if let Some(id) = &found.matched_song_id
                && index.contains_song_id(id)
            {
                self.matched.entry(found.track_idx).or_insert_with(|| id.clone());
            }
        }

        let playlists = self.playlists_of(person);
        let bundle = self.bundle;
        let mine = |name: &Option<String>| is_theirs(person, name.as_deref());
        let marks = song_marks(
            bundle.annotations.iter().filter(|ann| mine(&ann.username)),
            bundle.play_events.iter().filter(|event| mine(&event.username)),
        );
        let landings = self.land(person, &index, &matches, &marks, &playlists).await;
        let places = self.places().await;
        let user_data = &self.state.user_data;
        let mut brought = Brought::read(user_data, bundle.source_kind.id(), &person.target)
            .await
            .map_err(|e| MigrationError::Failed(e.to_string()))?;

        self.song_marks(person, &marks, &landings, &places, &mut brought)
            .await;
        self.item_marks(person, libraries.as_deref(), &places, &mut brought)
            .await;
        if let Err(e) = brought.save(&self.state.user_data).await {
            self.fail("annotations", "brought", "Which likes this move brought", e);
        }
        self.history(person, &landings).await;
        self.playlists(person, &playlists, &landings).await;
        self.bookmarks(person, &landings).await;
        self.queue(person, &landings).await;
        Ok(())
    }

    pub async fn places(&mut self) -> SongPlaces {
        let Some(store) = self.state.own_library.live_store() else {
            return SongPlaces::default();
        };
        match SongPlaces::read(&store).await {
            Ok(places) => places,
            Err(e) => {
                self.fail("library", "songs", "Albums and artists of your songs", e);
                SongPlaces::default()
            }
        }
    }

    async fn matches_in(
        &self,
        libraries: &Option<Vec<i64>>,
        index: &Arc<MigrationLibraryIndex>,
        known: &mut Vec<Matched>,
    ) -> Result<Arc<Vec<TrackMatch>>, MigrationError> {
        if let Some(same) = known.iter().find(|matched| matched.libraries == *libraries) {
            return Ok(Arc::clone(&same.matches));
        }
        let index = Arc::clone(index);
        let tracks = self.bundle.tracks.clone();
        let roots = self.bundle.source_roots.clone();
        let kind = self.bundle.source_kind;
        let (from, to) = (self.prefix_from.clone(), self.prefix_to.clone());
        let matches = tokio::task::spawn_blocking(move || {
            let prefix = from.as_deref().map(|from| (from, to.as_str()));
            index.match_all(&tracks, kind, &roots, prefix).0
        })
        .await
        .map_err(|e| MigrationError::Failed(format!("Track re-matching task failed: {e}")))?;
        let matches = Arc::new(matches);
        known.push(Matched {
            libraries: libraries.clone(),
            matches: Arc::clone(&matches),
        });
        Ok(matches)
    }

    /// The chosen playlists that are this person's. One whose owner the source doesn't tell goes
    /// to the first person of the move who sees it.
    fn playlists_of(&mut self, person: &Person) -> Vec<&'a SourcePlaylist> {
        let bundle = self.bundle;
        let chosen = self.req.selected_playlist_ids.as_ref();
        let theirs: Vec<&'a SourcePlaylist> = bundle
            .playlists
            .iter()
            .filter(|list| chosen.is_none_or(|ids| ids.contains(&list.source_playlist_id)))
            .filter(|list| match (&list.owner_username, &person.source) {
                (None, Some(source)) => {
                    let seen = list.visible_to.is_empty()
                        || list
                            .visible_to
                            .iter()
                            .any(|name| name.eq_ignore_ascii_case(source));
                    seen && !self.given_playlists.contains(list.source_playlist_id.as_str())
                }
                (owner, _) => is_theirs(person, owner.as_deref()),
            })
            .collect();
        self.given_playlists.extend(
            theirs
                .iter()
                .filter(|list| list.owner_username.is_none())
                .map(|list| list.source_playlist_id.as_str()),
        );
        theirs
    }

    /// Finds what each song this person needs became in Octo. One that isn't in the library is
    /// kept as an outside song when the move keeps those, or when the library isn't read yet.
    async fn land(
        &mut self,
        person: &Person,
        index: &MigrationLibraryIndex,
        matches: &[TrackMatch],
        marks: &[SongMark],
        playlists: &[&SourcePlaylist],
    ) -> Landings {
        let bundle = self.bundle;
        let needed = self.needed_songs(person, marks, playlists);
        let keep_outside = self.req.hybrid_stream_unmatched
            || (index.is_empty() && bundle.source_kind.descriptor().is_server);
        let mut landings = Landings::new();
        let mut outside = Vec::new();
        let mut left_out = HashSet::new();

        for found in matches {
            let idx = found.track_idx;
            let Some(track) = bundle.tracks.get(idx).filter(|_| needed.contains(&idx)) else {
                continue;
            };
            let chosen = self.req.track_overrides.get(&idx).map(|id| id.trim());
            if let Some(id) = chosen.filter(|id| !id.is_empty()) {
                if index.contains_song_id(id) {
                    self.matched.insert(idx, id.to_string());
                    self.owned.insert(idx);
                    let id = id.to_string();
                    landings.insert(idx, Landed { id, owned: true });
                } else {
                    let label = format!("{} - {}", track.artist, track.title);
                    let words = format!(
                        "Manual match target '{id}' is not in {}'s accessible library.",
                        person.target
                    );
                    self.fail("overrides", id, label, words);
                }
                continue;
            }
            if let Some(id) = found.matched_song_id.clone()
                && index.contains_song_id(&id)
            {
                self.owned.insert(idx);
                landings.insert(idx, Landed { id, owned: true });
                continue;
            }
            if self.seen_missing.insert(idx) {
                self.missing.push((idx, person.target.clone()));
            }
            if !keep_outside {
                left_out.insert(idx);
                continue;
            }
            let id = match self.outside.get(&idx) {
                Some(id) => id.clone(),
                None => {
                    let record = self.outside_record(track);
                    let id = record.ext_id.clone();
                    outside.push(record);
                    self.outside.insert(idx, id.clone());
                    id
                }
            };
            landings.insert(idx, Landed { id, owned: false });
        }
        if !outside.is_empty() {
            match self.state.user_data.upsert_external_tracks(&outside).await {
                Ok(written) => self.counts.streaming_hybrid_tracks += written,
                Err(e) => {
                    let label = format!("{} hybrid streaming tracks", outside.len());
                    self.fail("external_tracks", "batch", label, e);
                }
            }
        }
        self.note_left_out(person, &left_out, marks);
        landings
    }

    fn needed_songs(
        &self,
        person: &Person,
        marks: &[SongMark],
        playlists: &[&SourcePlaylist],
    ) -> HashSet<usize> {
        let theirs = |name: &Option<String>| is_theirs(person, name.as_deref());
        let bookmarks = self.bundle.bookmarks.iter().filter(|mark| theirs(&mark.username));
        let queues = self.bundle.queues.iter().filter(|queue| theirs(&queue.username));
        marks
            .iter()
            .map(|mark| mark.track_idx)
            .chain(
                playlists
                    .iter()
                    .flat_map(|list| list.track_indices.iter().copied()),
            )
            .chain(bookmarks.map(|mark| mark.track_idx))
            .chain(queues.flat_map(|queue| queue.track_indices.iter().copied()))
            .collect()
    }

    fn outside_record(&self, track: &super::SourceTrack) -> ExternalTrackRecord {
        let roots = &self.bundle.source_roots;
        let mut record = ExternalTrackRecord {
            ext_id: String::new(),
            track_key: import_key_for_source_track(track),
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone().unwrap_or_default(),
            duration_secs: track.duration_secs,
            isrc: track.isrc.clone(),
            spotify_uri: track.spotify_uri.clone(),
            youtube_video_id: track.youtube_video_id.clone(),
            source_kind: self.bundle.source_kind.id().to_string(),
            bound_song_id: None,
            bound_utc: None,
            created_utc: self.started_utc.clone(),
            source_path: track.file_path.clone(),
            source_roots_json: (!roots.is_empty())
                .then(|| serde_json::to_string(roots).ok())
                .flatten(),
            path_prefix_from: self.prefix_from.clone(),
            path_prefix_to: self.prefix_from.as_ref().map(|_| self.prefix_to.clone()),
        };
        record.ext_id = self
            .state
            .external_id_registry
            .register(routing_for_external_track(&record));
        record
    }

    fn note_left_out(&mut self, person: &Person, left_out: &HashSet<usize>, marks: &[SongMark]) {
        if left_out.is_empty() {
            return;
        }
        let gone = || marks.iter().filter(|mark| left_out.contains(&mark.track_idx));
        let favorites = gone().filter(|mark| mark.starred).count();
        let plays = gone().map(|mark| mark.plays).sum::<i64>();
        let one = left_out.len() == 1;
        let words = format!(
            "{} {} in your library, so {} left out, with {} and {}. Turn on \"Keep missing tracks streamable\" to bring those too.",
            counted(left_out.len(), "song", "songs"),
            if one { "isn't" } else { "aren't" },
            if one { "it was" } else { "they were" },
            counted(favorites, "favorite", "favorites"),
            counted(usize::try_from(plays).unwrap_or(0), "play", "plays"),
        );
        self.note(person, words);
    }

    async fn song_marks(
        &mut self,
        person: &Person,
        marks: &[SongMark],
        landings: &Landings,
        places: &SongPlaces,
        brought: &mut Brought,
    ) {
        let now = self.state.user_data.now_utc();
        let dated = marks.iter().filter_map(|mark| mark.starred_utc.as_deref());
        let mut days = FavoriteDays::new(now, dated);
        let mut joined = JoinedMarks::default();
        let outside_likes = match self
            .state
            .user_data
            .list_pending_favorite_states(&person.target)
            .await
        {
            Ok(states) => states,
            Err(e) => {
                let words =
                    format!("Octo couldn't read the ones already here, so none were carried over: {e}");
                return self.fail(
                    "pending_favorites",
                    "read",
                    "Song stars, ratings and plays",
                    words,
                );
            }
        };
        for mark in marks {
            let Some(landed) = landings.get(&mark.track_idx) else {
                continue;
            };
            let made_up_day = (mark.starred && mark.starred_utc.is_none()).then(|| days.take());
            let liked_as = mark.starred.then(|| self.song_key(mark.track_idx));
            if landed.owned {
                joined.add(&landed.id, mark, made_up_day, liked_as);
                continue;
            }
            let mut mark = mark.clone();
            let mut day = mark.starred_utc.clone().or(made_up_day);
            if let Some(key) = liked_as {
                let still_liked = outside_likes
                    .get(&landed.id)
                    .is_some_and(|(starred, _)| starred.is_some());
                if brought.taken_back_outside(&key, still_liked) {
                    mark.starred = false;
                    day = None;
                }
                brought.note(ItemType::Song, &key, Put::Outside);
            }
            self.outside_mark(person, &landed.id, &mark, day).await;
        }
        if joined.songs.is_empty() {
            return;
        }
        let user_data = &self.state.user_data;
        let held = match user_data.annotations_map(&person.target, ItemType::Song).await {
            Ok(held) => held,
            Err(e) => {
                let words =
                    format!("Octo couldn't read the ones already here, so none were carried over: {e}");
                return self.fail("annotations", "read", "Song stars, ratings and plays", words);
            }
        };
        let played: HashSet<String> = joined
            .songs
            .iter()
            .filter(|song| song.mark.plays > 0)
            .map(|song| song.id.clone())
            .collect();
        let mut liked = Vec::new();
        let batch: Vec<UserAnnotation> = joined
            .songs
            .into_iter()
            .map(|mut song| {
                let (here, day) = (held.get(&song.id), song.mark.starred_utc.as_deref());
                let taken_back = song
                    .liked_as
                    .iter()
                    .any(|key| brought.taken_back(ItemType::Song, key, here, day));
                if taken_back {
                    song.mark.starred = false;
                }
                liked.append(&mut song.liked_as);
                self.merge_song(song, &held)
            })
            .collect();
        match user_data
            .upsert_annotations_batch(&person.target, ItemType::Song, &batch)
            .await
        {
            Ok(written) => {
                self.counts.annotations_imported += written;
                for key in &liked {
                    brought.note(ItemType::Song, key, Put::Here);
                }
            }
            Err(e) => {
                let label = format!("{} song annotations", batch.len());
                return self.fail("annotations", "batch", label, e);
            }
        }
        if let Err(e) = roll_up_plays(user_data, places, &person.target, &played).await {
            self.fail("annotations", "albums", "Play counts of albums and artists", e);
        }
    }

    async fn outside_mark(&mut self, person: &Person, id: &str, mark: &SongMark, day: Option<String>) {
        let written = self
            .state
            .user_data
            .upsert_pending_annotation(
                &person.target,
                id,
                mark.starred,
                mark.rating,
                mark.plays,
                day.as_deref(),
                mark.last_played.as_deref(),
            )
            .await;
        match written {
            Ok(()) if mark.starred || mark.rating > 0 => self.counts.pending_favorites_saved += 1,
            Ok(()) => {}
            Err(e) => {
                let track = &self.bundle.tracks[mark.track_idx];
                let label = format!("{} - {}", track.artist, track.title);
                self.fail("pending_favorites", id, label, e);
            }
        }
    }

    fn merge_song(&self, song: JoinedSong, held: &HashMap<String, UserAnnotation>) -> UserAnnotation {
        let JoinedSong {
            id,
            mark,
            made_up_day,
            ..
        } = song;
        let held = held.get(&id);
        let held_rating = held.map_or(0, |held| held.rating);
        let held_plays = held.map_or(0, |held| held.play_count);
        let held_day = held.and_then(|held| held.starred_utc.clone());
        let starred = mark.starred || held.is_some_and(|held| held.starred);
        let keeps_rating = mark.rating == 0 || (self.req.keep_existing_ratings && held_rating > 0);
        let starred_utc = mark
            .starred_utc
            .or(held_day)
            .or(made_up_day)
            .or_else(|| Some(self.started_utc.clone()))
            .filter(|_| starred);
        UserAnnotation {
            item_id: id,
            starred,
            starred_utc,
            rating: if keeps_rating { held_rating } else { mark.rating },
            play_count: if self.req.keep_highest_play_count {
                mark.plays.max(held_plays)
            } else {
                mark.plays.saturating_add(held_plays)
            },
            last_played_utc: later_utc(
                mark.last_played,
                held.and_then(|held| held.last_played_utc.clone()),
            ),
        }
    }

    /// Stars and ratings of albums and artists. One that isn't in the library yet waits under
    /// the source's id, and moves onto the album or artist once Octo has it.
    async fn item_marks(
        &mut self,
        person: &Person,
        libraries: Option<&[i64]>,
        places: &SongPlaces,
        brought: &mut Brought,
    ) {
        let bundle = self.bundle;
        let mut marks: Vec<SourceAnnotation> = bundle
            .annotations
            .iter()
            .filter(|ann| ann.kind != AnnotationKind::Song && is_theirs(person, ann.username.as_deref()))
            .cloned()
            .collect();
        if marks.is_empty() {
            return;
        }
        let label = format!("{} album and artist stars", marks.len());
        let found = match self.find_items(&marks, libraries, places).await {
            Ok(found) => found,
            Err(e) => return self.fail("item_stars", "library", label, e),
        };
        if let Err(e) = self.settle_item_likes(person, &mut marks, &found, brought).await {
            return self.fail("item_stars", "read", label, e);
        }
        let refs: Vec<&SourceAnnotation> = marks.iter().collect();
        if let Some(note) = item_stars_note(&refs, &found) {
            self.note(person, note);
        }
        self.counts.annotations_imported += self.write_item_marks(person, &refs, &found).await;

        let waiting: Vec<&SourceAnnotation> = refs
            .iter()
            .zip(&found)
            .filter(|(_, ids)| ids.is_empty())
            .map(|(mark, _)| *mark)
            .collect();
        if waiting.is_empty() {
            return;
        }
        let library = libraries.and_then(|ids| ids.first().copied()).unwrap_or(1);
        let aliases: Vec<_> = waiting
            .iter()
            .map(|mark| self.item_alias(&mark.kind, mark.source_item_id.as_deref(), library))
            .collect();
        if let Err(e) = self.state.user_data.upsert_pending_source_aliases(&aliases).await {
            let label = format!("{} album and artist stars", waiting.len());
            return self.fail("item_stars", "waiting", label, e);
        }
        let ids: Vec<Vec<String>> = aliases.into_iter().map(|alias| vec![alias.source_id]).collect();
        self.counts.pending_favorites_saved += self.write_item_marks(person, &waiting, &ids).await;
    }

    /// Leaves out the likes of albums and artists the person took back in Octo since an earlier
    /// run, and gives a day to each the source gives none for: the one it has here already, or
    /// else its place in the source's order.
    async fn settle_item_likes(
        &self,
        person: &Person,
        marks: &mut [SourceAnnotation],
        found: &[Vec<String>],
        brought: &mut Brought,
    ) -> Result<(), UserDataError> {
        let user_data = &self.state.user_data;
        let albums = user_data.annotations_map(&person.target, ItemType::Album).await?;
        let artists = user_data
            .annotations_map(&person.target, ItemType::Artist)
            .await?;
        let dated = marks.iter().filter_map(|mark| mark.starred_utc.as_deref());
        let mut days = FavoriteDays::new(user_data.now_utc(), dated);
        for (mark, ids) in marks.iter_mut().zip(found).filter(|(mark, _)| mark.starred) {
            let item_type = item_type(&mark.kind);
            let held = if item_type == ItemType::Album {
                &albums
            } else {
                &artists
            };
            let key = self
                .item_alias(&mark.kind, mark.source_item_id.as_deref(), 1)
                .source_id;
            let liked = mark.starred_utc.as_deref();
            let taken_back = ids
                .iter()
                .any(|id| brought.taken_back(item_type, &key, held.get(id), liked));
            brought.note(item_type, &key, Put::Here);
            if taken_back {
                mark.starred = false;
                mark.starred_utc = None;
            } else if mark.starred_utc.is_none() {
                let held_day = ids
                    .iter()
                    .find_map(|id| held.get(id).filter(|held| held.starred)?.starred_utc.clone());
                mark.starred_utc = Some(held_day.unwrap_or_else(|| days.take()));
            }
        }
        Ok(())
    }

    async fn write_item_marks(
        &mut self,
        person: &Person,
        marks: &[&SourceAnnotation],
        ids: &[Vec<String>],
    ) -> usize {
        commit_item_stars(
            &self.state.user_data,
            &person.target,
            marks,
            ids,
            self.req.keep_existing_ratings,
            &self.started_utc,
            &mut self.item_errors,
        )
        .await
    }

    async fn find_items(
        &self,
        marks: &[SourceAnnotation],
        libraries: Option<&[i64]>,
        places: &SongPlaces,
    ) -> Result<Vec<Vec<String>>, String> {
        let Some(store) = self.state.own_library.live_store() else {
            return Ok(vec![Vec::new(); marks.len()]);
        };
        let kinds: Vec<AnnotationKind> = marks.iter().map(|mark| mark.kind.clone()).collect();
        let scope = libraries.map(<[i64]>::to_vec);
        let mut found = store
            .read(move |conn| match_item_stars(conn, &kinds, scope.as_deref()))
            .await
            .map_err(|e| e.to_string())?;
        let by_songs = self.items_by_songs(places);
        for (mark, ids) in marks.iter().zip(&mut found) {
            let by_name_is_enough = matches!(mark.kind, AnnotationKind::Artist { .. }) && !ids.is_empty();
            if let Some(source_id) = mark.source_item_id.as_deref().filter(|_| !by_name_is_enough)
                && let Some(id) = by_songs.get(&(item_type(&mark.kind), source_id))
            {
                *ids = vec![(*id).to_string()];
            }
        }
        Ok(found)
    }

    /// The Octo album and artist most songs of each source album and artist landed in, which
    /// holds where the two servers write a name differently.
    pub fn items_by_songs<'p>(&self, places: &'p SongPlaces) -> HashMap<(ItemType, &'a str), &'p str> {
        let bundle = self.bundle;
        let mut votes: HashMap<(ItemType, &'a str), HashMap<&'p str, usize>> = HashMap::new();
        for (idx, song) in &self.matched {
            let track = &bundle.tracks[*idx];
            let album = (track.album_source_id.as_deref(), places.album_of(song));
            let artist = (track.artist_source_id.as_deref(), places.album_artist_of(song));
            for (item_type, (source, here)) in [(ItemType::Album, album), (ItemType::Artist, artist)] {
                if let (Some(source), Some(here)) = (source, here) {
                    let votes = votes.entry((item_type, source)).or_default();
                    *votes.entry(here).or_default() += 1;
                }
            }
        }
        votes
            .into_iter()
            .filter_map(|(source, here)| {
                here.into_iter()
                    .max_by_key(|(id, count)| (*count, std::cmp::Reverse(*id)))
                    .map(|(id, _)| (source, id))
            })
            .collect()
    }

    async fn history(&mut self, person: &Person, landings: &Landings) {
        let plays: Vec<(String, String)> = self
            .bundle
            .play_events
            .iter()
            .filter(|event| is_theirs(person, event.username.as_deref()))
            .filter_map(|event| {
                let landed = landings.get(&event.track_idx)?;
                Some((landed.id.clone(), event.played_utc.clone()))
            })
            .collect();
        if plays.is_empty() {
            return;
        }
        let user_data = &self.state.user_data;
        match user_data
            .insert_scrobble_history_dedup(&person.target, &plays)
            .await
        {
            Ok(written) => self.counts.play_events_imported += written,
            Err(e) => {
                let label = format!("{} play history events", plays.len());
                self.fail("scrobble_history", "batch", label, e);
            }
        }
    }

    async fn playlists(&mut self, person: &Person, lists: &[&SourcePlaylist], landings: &Landings) {
        if lists.is_empty() {
            return;
        }
        let user_data = &self.state.user_data;
        let visible = match user_data
            .list_visible_playlists(&person.target, Some(&person.target))
            .await
        {
            Ok(visible) => visible,
            Err(e) => {
                let label = format!("{} playlists", lists.len());
                let words =
                    format!("Octo couldn't read the ones already here, so none were carried over: {e}");
                return self.fail("playlists", "read", label, words);
            }
        };
        let mut names = PlaylistNames::new(visible, &person.target, self.bundle.source_kind.display_name());
        let mut songless = Vec::new();
        for list in lists {
            let song_ids: Vec<String> = list
                .track_indices
                .iter()
                .filter_map(|idx| landings.get(idx).map(|landed| landed.id.clone()))
                .collect();
            if song_ids.is_empty() && !list.track_indices.is_empty() && list.smart_rules.is_none() {
                songless.push(list.name.clone());
                continue;
            }
            match names.place(&list.name, self.req.merge_playlists && list.smart_rules.is_none()) {
                PlaylistPlace::Into(held) => self.merge_playlist(person, list, &held, song_ids).await,
                PlaylistPlace::New(name) => self.create_playlist(person, list, &name, song_ids).await,
            }
        }
        if !songless.is_empty() {
            let words = format!(
                "Playlists left out, because none of their songs are in your library: {}.",
                names_list(&songless)
            );
            self.note(person, words);
        }
    }

    async fn create_playlist(
        &mut self,
        person: &Person,
        list: &SourcePlaylist,
        name: &str,
        song_ids: Vec<String>,
    ) {
        let user_data = &self.state.user_data;
        let owner = &person.target;
        if let Some(rules) = &list.smart_rules {
            let created = user_data
                .create_smart_playlist(owner, name, &list.comment, list.public, rules)
                .await;
            match created {
                Ok(_) => self.counts.smart_playlists_imported += 1,
                Err(e) => self.fail("smart_playlists", &list.source_playlist_id, name, e),
            }
            return;
        }
        let known_day = list.created_utc.as_ref().or(list.changed_utc.as_ref());
        let created_utc = known_day.unwrap_or(&self.started_utc);
        let changed_utc = list.changed_utc.as_ref().unwrap_or(created_utc);
        let store = user_data.store();
        let created = store
            .create_manual_playlist(owner, name, &list.comment, list.public, song_ids, created_utc)
            .await;
        let written = match created {
            Ok(made) if made.updated_utc != *changed_utc => {
                let same = UpdatePlaylistPatch::default();
                store
                    .update_playlist(&made.id, owner, true, same, changed_utc)
                    .await
            }
            made => made,
        };
        match written {
            Ok(_) => self.counts.playlists_imported += 1,
            Err(e) => self.fail("playlists", &list.source_playlist_id, name, e),
        }
    }

    async fn merge_playlist(
        &mut self,
        person: &Person,
        list: &SourcePlaylist,
        held: &PlaylistRecord,
        song_ids: Vec<String>,
    ) {
        let patch = UpdatePlaylistPatch {
            add_song_ids: songs_to_add(&held.song_ids, song_ids),
            ..Default::default()
        };
        if !patch.add_song_ids.is_empty() {
            let user_data = &self.state.user_data;
            if let Err(e) = user_data
                .update_playlist(&held.id, &person.target, true, patch)
                .await
            {
                return self.fail("playlists", &list.source_playlist_id, list.name.clone(), e);
            }
        }
        self.counts.playlists_merged += 1;
    }

    /// Bookmarks of songs that have none here yet, so a newer place in a song is never undone.
    async fn bookmarks(&mut self, person: &Person, landings: &Landings) {
        let theirs: Vec<_> = self
            .bundle
            .bookmarks
            .iter()
            .filter(|mark| is_theirs(person, mark.username.as_deref()))
            .filter_map(|mark| Some((mark, landings.get(&mark.track_idx)?)))
            .collect();
        if theirs.is_empty() {
            return;
        }
        let user_data = &self.state.user_data;
        let mut held: HashSet<String> = match user_data.list_bookmarks(&person.target).await {
            Ok(held) => held.into_iter().map(|mark| mark.song_id).collect(),
            Err(e) => {
                let label = counted(theirs.len(), "bookmark", "bookmarks");
                return self.fail("bookmarks", "read", label, e);
            }
        };
        for (mark, landed) in theirs {
            if !held.insert(landed.id.clone()) {
                continue;
            }
            let written = user_data
                .upsert_bookmark(&person.target, &landed.id, mark.position_ms, &mark.comment)
                .await;
            match written {
                Ok(()) => self.counts.bookmarks_imported += 1,
                Err(e) => self.fail("bookmarks", &landed.id, "Bookmark", e),
            }
        }
    }

    /// The queue the person left off at, when they have none in Octo yet.
    async fn queue(&mut self, person: &Person, landings: &Landings) {
        let queues = &self.bundle.queues;
        let Some(queue) = queues
            .iter()
            .find(|queue| is_theirs(person, queue.username.as_deref()))
        else {
            return;
        };
        let user_data = &self.state.user_data;
        match user_data.get_play_queue(&person.target).await {
            Ok(Some(held)) if !held.song_ids.is_empty() => return,
            Ok(_) => {}
            Err(e) => return self.fail("play_queue", "read", "Play queue", e),
        }
        let mut song_ids: Vec<String> = Vec::new();
        let mut current = None;
        for (at, idx) in queue.track_indices.iter().enumerate() {
            if let Some(landed) = landings.get(idx) {
                if queue.current == Some(at) {
                    current = Some(song_ids.len());
                }
                song_ids.push(landed.id.clone());
            }
        }
        if song_ids.is_empty() {
            return;
        }
        let record = PlayQueueRecord {
            username: person.target.clone(),
            current_id: current.map(|at| song_ids[at].clone()),
            current_index: current.and_then(|at| i64::try_from(at).ok()),
            position_ms: current.map_or(0, |_| queue.position_ms),
            changed_by: QUEUE_CHANGED_BY.to_string(),
            changed_utc: user_data.now_utc_str(),
            song_ids,
        };
        match user_data.save_play_queue(record).await {
            Ok(()) => self.counts.play_queues_imported += 1,
            Err(e) => self.fail("play_queue", "save", "Play queue", e),
        }
    }
}

fn is_theirs(person: &Person, owner: Option<&str>) -> bool {
    match (&person.source, owner) {
        (Some(source), Some(owner)) => owner.eq_ignore_ascii_case(source),
        _ => true,
    }
}

pub(super) fn item_type(kind: &AnnotationKind) -> ItemType {
    match kind {
        AnnotationKind::Song => ItemType::Song,
        AnnotationKind::Album { .. } => ItemType::Album,
        AnnotationKind::Artist { .. } => ItemType::Artist,
    }
}

/// The marks of every source song that landed on one Octo song, as one.
struct JoinedSong {
    id: String,
    mark: SongMark,
    made_up_day: Option<String>,
    counted: HashSet<String>,
    /// The source's songs whose like this is, by [`Brought`]'s key.
    liked_as: Vec<String>,
}

#[derive(Default)]
struct JoinedMarks {
    songs: Vec<JoinedSong>,
    slots: HashMap<String, usize>,
}

impl JoinedMarks {
    fn add(&mut self, id: &str, mark: &SongMark, made_up_day: Option<String>, liked_as: Option<String>) {
        let slot = *self.slots.entry(id.to_string()).or_insert_with(|| {
            self.songs.push(JoinedSong {
                id: id.to_string(),
                mark: SongMark::default(),
                made_up_day: None,
                counted: HashSet::new(),
                liked_as: Vec::new(),
            });
            self.songs.len() - 1
        });
        let song = &mut self.songs[slot];
        song.liked_as.extend(liked_as);
        let counts_here = mark
            .shared_count
            .as_ref()
            .is_none_or(|shared| song.counted.insert(shared.clone()));
        if counts_here {
            song.mark.plays = song.mark.plays.saturating_add(mark.plays);
        }
        song.mark.starred |= mark.starred;
        song.mark.starred_utc = earlier_utc(song.mark.starred_utc.take(), mark.starred_utc.clone());
        song.mark.rating = song.mark.rating.max(mark.rating);
        song.mark.last_played = later_utc(song.mark.last_played.take(), mark.last_played.clone());
        song.made_up_day = song.made_up_day.take().or(made_up_day);
    }
}
