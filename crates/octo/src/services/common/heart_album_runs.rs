//! The hearted albums' chains that run now and whom each runs for: taking an album heart back stops
//! the chain once nobody is left in it, what it files for someone who left goes when it ends, and a
//! chain that panicked ends the album's row.

use std::collections::HashMap;
use std::sync::Arc;

use octo_core::common::dotnet::{eq_ignore_case, to_lower_invariant};
use parking_lot::Mutex;

use super::*;
use crate::services::common::heart_take_back::{names, pair_of};

/// The downloads line of a hearted album whose chain panicked.
pub(crate) const ALBUM_ERROR_LINE: &str = "Octo hit an error getting this album.";

/// The downloads line of a hearted album's song no source brought.
pub(crate) const NO_TRACK_SOURCE: &str = "No download source could get this track.";

/// The album chains that run now, each under a number of its own.
#[derive(Default)]
pub(super) struct AlbumRuns {
    next: u64,
    runs: HashMap<u64, RunningAlbum>,
}

/// An album chain that runs now: the album's row key, everyone it was started for, the people it
/// still runs for, those who took their heart of the album back since, and what stops it.
struct RunningAlbum {
    album: String,
    started_for: Vec<String>,
    people: Vec<String>,
    left: Vec<String>,
    stop: CancellationToken,
    /// The number of the saved album heart the chain runs for.
    heart: Option<u64>,
}

/// One album chain's place on the list, given up when the chain ends, however it ends.
pub(crate) struct AlbumRun {
    runs: Arc<Mutex<AlbumRuns>>,
    id: u64,
    stop: CancellationToken,
    /// The saved album heart the chain runs for, and the store it is saved in.
    heart: Option<(Arc<AlbumHeartStore>, u64)>,
    /// Set once the album is whole or every source ran: the chain's end then ends the heart.
    whole: std::sync::atomic::AtomicBool,
    /// Set when the chain ended with Lidarr's follow still bringing the album: the follow's end
    /// then ends the heart.
    followed: std::sync::atomic::AtomicBool,
    /// Whom the chain waited on: only their own sign-in can say whether the album is theirs, and
    /// it has not. The heart is held for them when the chain is over.
    held_for: Mutex<Option<String>>,
    /// Tracks the chain already fetched or holds for a hearted song, left alone by its walk.
    settled: Mutex<Vec<String>>,
}

impl AlbumRun {
    /// The chain ends here with Lidarr's follow still bringing the album.
    pub(super) fn following(&self) {
        self.followed.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Only `user`'s own sign-in can say whether the album is theirs, and it has not: nothing
    /// downloads, and the heart is held for them once the chain is over.
    pub(super) fn hold_for_person(&self, user: &str) {
        *self.held_for.lock() = Some(user.to_string());
    }

    /// Tracks this chain's walk leaves alone because a hearted song of the album already fetched
    /// them.
    pub(super) fn settle_tracks(&self, tracks: impl IntoIterator<Item = String>) {
        let mut settled = self.settled.lock();
        for track in tracks {
            if !track.is_empty() && !settled.contains(&track) {
                settled.push(track);
            }
        }
    }

    /// The tracks the chain already fetched or holds: its album gate adds them to its settled set.
    pub(super) fn settled_tracks(&self) -> Vec<String> {
        self.settled.lock().clone()
    }

    /// Since when a Soulseek outage has been waited out for the saved heart this chain runs for.
    pub(super) fn outage_since(&self) -> Option<DateTime<Utc>> {
        let (store, number) = self.heart.as_ref()?;
        store.get(*number)?.outage_since_utc
    }

    /// Whether a saved album heart is behind the chain.
    pub(super) fn has_heart(&self) -> bool {
        self.heart.is_some()
    }

    /// Canceled once everyone the chain ran for took their heart of the album back.
    pub(super) fn stop(&self) -> &CancellationToken {
        &self.stop
    }

    /// Whether the chain stops before its next step.
    pub(super) fn stopped(&self) -> bool {
        self.stop.is_cancelled()
    }
}

impl Drop for AlbumRun {
    fn drop(&mut self) {
        self.runs.lock().runs.remove(&self.id);
    }
}

impl HeartAcquisitionCoordinator {
    /// Lists a chain of the album for `people` (nobody for one no album heart runs). A chain a
    /// heart starts again keeps what an older chain still files for that person. A chain that
    /// runs on the task of a saved album heart's chain belongs to that heart.
    pub(super) fn album_run<'a>(
        &self,
        provider: &str,
        album_external_id: &str,
        people: impl IntoIterator<Item = &'a str>,
    ) -> AlbumRun {
        self.album_run_with(provider, album_external_id, people, HEART.try_with(|n| *n).ok())
    }

    /// [`Self::album_run`] for the saved album heart `heart`.
    pub(super) fn album_run_with<'a>(
        &self,
        provider: &str,
        album_external_id: &str,
        people: impl IntoIterator<Item = &'a str>,
        heart: Option<u64>,
    ) -> AlbumRun {
        self.list_run(provider, album_external_id, names(people), heart, false)
            .expect("a run is always listed")
    }

    /// The chain of the saved heart `heart` listed, unless the heart was removed meanwhile or its
    /// person already has a chain of the album that runs now. Both are read under the list's lock.
    pub(super) fn album_run_of_heart(&self, heart: &AlbumHeart) -> Option<AlbumRun> {
        self.list_run(
            &heart.provider,
            &heart.album_id,
            names([heart.user.as_str()]),
            Some(heart.number),
            true,
        )
    }

    fn list_run(
        &self,
        provider: &str,
        album_external_id: &str,
        people: Vec<String>,
        heart: Option<u64>,
        only_if_idle: bool,
    ) -> Option<AlbumRun> {
        let album = key_of(provider, album_external_id);
        let stop = CancellationToken::new();
        let mut runs = self.album_runs.lock();
        let heart = heart.and_then(|number| {
            self.hearts()
                .filter(|store| store.get(number).is_some())
                .map(|store| (Arc::clone(store), number))
        });
        if only_if_idle
            && (heart.is_none()
                || runs
                    .runs
                    .values()
                    .any(|run| run.album == album && run.people.iter().any(|person| people.contains(person))))
        {
            return None;
        }
        for run in runs.runs.values_mut().filter(|run| run.album == album) {
            run.left.retain(|person| !people.contains(person));
        }
        runs.next += 1;
        let id = runs.next;
        runs.runs.insert(
            id,
            RunningAlbum {
                album,
                started_for: people.clone(),
                people,
                left: Vec::new(),
                stop: stop.clone(),
                heart: heart.as_ref().map(|(_, number)| *number),
            },
        );
        Some(AlbumRun {
            runs: Arc::clone(&self.album_runs),
            id,
            stop,
            heart,
            whole: std::sync::atomic::AtomicBool::new(false),
            followed: std::sync::atomic::AtomicBool::new(false),
            held_for: Mutex::new(None),
            settled: Mutex::new(Vec::new()),
        })
    }

    /// Whether the host is shutting down (a shutdown cuts chains short without failing rows or
    /// deleting saved album hearts).
    pub(crate) fn is_stopping(&self) -> bool {
        self.tracker().is_some_and(|tracker| tracker.stopping())
    }

    /// Cancels every running album chain's stop token during shutdown so walks awaiting the gate
    /// exit immediately without failing any rows.
    #[allow(dead_code)]
    pub(crate) fn cancel_all_album_runs(&self) {
        let stops: Vec<CancellationToken> = self
            .album_runs
            .lock()
            .runs
            .values()
            .map(|run| run.stop.clone())
            .collect();
        for stop in stops {
            stop.cancel();
        }
    }

    /// The album is whole for the person `run` ran for, or every source ran: the end of the chain
    /// ends their saved heart. Nothing while the app stops, since a chain cut short by the stop is
    /// not one that ran every source.
    pub(super) fn album_whole(&self, run: &AlbumRun) {
        if self.is_stopping() {
            return;
        }
        run.whole.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The saved heart whose chain runs on this task ends: Lidarr took a hearted song on and brings
    /// the whole album, so nothing of the album is left for the chain to fetch. Nothing while the
    /// app stops, or on a task no saved heart runs on.
    pub(super) fn end_task_heart(&self) {
        if self.is_stopping() {
            return;
        }
        if let (Some(store), Ok(number)) = (self.hearts(), HEART.try_with(|number| *number)) {
            store.remove(number);
            self.hearts_parked.lock().remove(&number);
        }
    }

    /// Whether a chain of the album runs now.
    pub(super) fn album_runs_now(&self, provider: &str, album_external_id: &str) -> bool {
        let album = key_of(provider, album_external_id);
        self.album_runs.lock().runs.values().any(|run| run.album == album)
    }

    /// Whether a chain of the album runs now for `user`: listed for them and not left by them.
    pub(crate) fn album_runs_for(&self, provider: &str, album_external_id: &str, user: &str) -> bool {
        let album = key_of(provider, album_external_id);
        let user = to_lower_invariant(user.trim());
        self.album_runs
            .lock()
            .runs
            .values()
            .any(|run| run.album == album && run.people.contains(&user))
    }

    /// `who` hearted the album: its songs are theirs from now on. Under the list's lock, so the end
    /// of a chain they took back reads their new heart whole or not at all.
    pub(crate) fn begin_album(&self, provider: &str, album_external_id: &str, who: Option<&str>) {
        let Some(tracker) = self.tracker() else {
            return;
        };
        #[cfg(test)]
        if self.album_runs.try_lock().is_none() {
            self.book.seams.contended.send_modify(|n| *n += 1);
        }
        let _runs = self.album_runs.lock();
        tracker.begin_album(provider, album_external_id, who);
    }

    /// `user` took their heart of the album back: no chain of it runs for them any more, and one
    /// that ran for nobody else starts nothing more. A chain they left before, and hearted the album
    /// again beside, is left again.
    pub(super) fn leave_album_runs(&self, provider: &str, album_external_id: &str, user: &str) {
        let album = key_of(provider, album_external_id);
        let user = to_lower_invariant(user.trim());
        for run in self
            .album_runs
            .lock()
            .runs
            .values_mut()
            .filter(|run| run.album == album)
        {
            if !run.started_for.contains(&user) {
                continue;
            }
            run.people.retain(|person| *person != user);
            if !run.left.contains(&user) {
                run.left.push(user.clone());
            }
            if run.people.is_empty() {
                info!("{user} took back the heart on album {album}; its chain stops");
                run.stop.cancel();
            }
        }
    }

    /// Cancels every live album walk for `provider:album_external_id`, regardless of owner or
    /// origin, returning everyone the cancelled runs had started for.
    pub(super) fn cancel_album_runs(&self, provider: &str, album_external_id: &str) -> Vec<String> {
        let album = key_of(provider, album_external_id);
        let mut started: Vec<String> = Vec::new();
        for run in self
            .album_runs
            .lock()
            .runs
            .values_mut()
            .filter(|run| run.album == album)
        {
            for person in &run.started_for {
                if !run.left.contains(person) {
                    run.left.push(person.clone());
                }
                if !started.iter().any(|known| eq_ignore_case(known, person)) {
                    started.push(person.clone());
                }
            }
            run.people.clear();
            run.stop.cancel();
        }
        started
    }

    /// What `run` filed for someone who took their heart of the album back while it ran goes now,
    /// unless they hearted the album again. `over`: the chain ended, so the songs it fetched for
    /// them go off their list too.
    pub(super) fn album_run_left(&self, provider: &str, album_external_id: &str, run: &AlbumRun, over: bool) {
        // Under the list's lock, so a chain their new heart starts is listed before or after. A row
        // that ends meanwhile is told once the lock is gone.
        let work = || {
            let runs = self.album_runs.lock();
            let left = runs
                .runs
                .get(&run.id)
                .map(|run| run.left.clone())
                .unwrap_or_default();
            for user in left {
                if self
                    .tracker()
                    .is_some_and(|tracker| tracker.claims_album(provider, album_external_id, &user))
                {
                    continue;
                }
                #[cfg(test)]
                self.book.pause_in_album_left();
                self.leave_album_places(provider, album_external_id, &user);
                self.leave_album_songs(provider, album_external_id, &user, over);
            }
            drop(runs);
        };
        match self.tracker() {
            Some(tracker) => tracker.deferring(work),
            None => work(),
        }
    }

    /// The end of an album chain ([`Self::album_run_left`]), with what it answered: a chain that
    /// panicked goes on unwinding. The songs a stopped chain leaves to nobody, while no other chain
    /// of the album runs, end as a chain that tried every source ends them.
    pub(super) fn album_run_over<T>(
        &self,
        provider: &str,
        album_external_id: &str,
        run: AlbumRun,
        ended: std::thread::Result<T>,
    ) -> T {
        let stopping = self.is_stopping();
        if !stopping {
            self.album_run_left(provider, album_external_id, &run, true);
        }
        let stopped = run.stopped();
        let whole = run.whole.load(std::sync::atomic::Ordering::SeqCst);
        let followed = run.followed.load(std::sync::atomic::Ordering::SeqCst);
        let heart = run.heart.clone();
        let held_for = run.held_for.lock().take();
        drop(run);
        let saved = heart.is_some();
        // A saved heart ends with the chain that ran every source or made the album whole, and
        // only then; one cut short by shutdown or any other stop stays saved on disk. Only this
        // chain's own record goes: a heart made again since has a number of its own.
        if !stopping && let Some((store, number)) = heart {
            if whole && ended.is_ok() {
                store.remove(number);
                self.hearts_parked.lock().remove(&number);
            } else if followed && ended.is_ok() && !stopped {
                self.park_for_follow(&store, provider, album_external_id, number);
            } else if !stopped {
                self.hearts_parked.lock().insert(number);
            }
        }
        // A chain that waited on its person's own sign-in is held for them only now, with its saved
        // heart parked, so the settle their next call starts finds it parked and starts it.
        if !stopping
            && !stopped
            && let Some(user) = held_for
            && let Some(person) = self.extras.owned.as_ref().and_then(|owned| owned.person_albums())
        {
            person.hold(&user, provider, album_external_id, saved);
        }
        match ended {
            Ok(ended) => {
                if !stopping && stopped && !self.album_runs_now(provider, album_external_id) {
                    self.fail_album_songs(provider, album_external_id, NO_TRACK_SOURCE);
                }
                ended
            }
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// `user`'s heart of the album is taken back: no record of it is left, and no start brings it
    /// back.
    pub(super) fn forget_heart(&self, provider: &str, album_external_id: &str, user: &str) {
        if let Some(store) = self.hearts() {
            for heart in store.of_person_album(user, provider, album_external_id) {
                self.hearts_parked.lock().remove(&heart.number);
            }
            store.remove_person_album(user, provider, album_external_id);
        }
    }

    /// Whether anybody has a saved heart of the album.
    pub(crate) fn has_album_heart(&self, provider: &str, album_external_id: &str) -> bool {
        self.hearts()
            .is_some_and(|store| store.any_of_album(provider, album_external_id))
    }

    /// A family member is gone: their saved album hearts go with them, and the places they left
    /// in holds stay.
    pub fn forget_member_hearts(&self, user: &str) {
        if let Some(store) = self.hearts() {
            for heart in store.of_person(user) {
                self.hearts_parked.lock().remove(&heart.number);
            }
            store.remove_person(user);
        }
    }

    /// A take-back of an album heart left songs to someone else: with no chain of the album
    /// running, and neither the album nor a track of it held, each want nothing fetches for ends as
    /// a chain that ran every source ends it.
    pub(super) fn end_orphaned_album_songs(&self, provider: &str, album_external_id: &str) {
        if self.album_runs_now(provider, album_external_id) {
            return;
        }
        if let Some(holds) = self.extras.holds.as_ref() {
            let album_key = key_of(provider, album_external_id);
            let album = HeldAcquisition {
                kind: HeldKind::Album,
                provider: provider.to_string(),
                external_id: album_external_id.to_string(),
                ..Default::default()
            };
            let tracks_wait = holds.snapshot().iter().any(|record| {
                record
                    .album_track
                    .as_ref()
                    .is_some_and(|track| track.album_key == album_key)
            });
            if tracks_wait || !holds.records_for(&album.base_key()).is_empty() {
                return;
            }
        }
        self.fail_album_songs(provider, album_external_id, NO_TRACK_SOURCE);
    }

    /// The album chain `run` ran every source: each want of a song of the album that nothing fetches
    /// for any more ends with `line`, `run`'s own people's among them. A song someone else's own
    /// download, or another chain of the album, still brings stays open for them.
    pub(super) fn end_album_songs(
        &self,
        provider: &str,
        album_external_id: &str,
        run: &AlbumRun,
        line: &str,
    ) {
        self.fail_unfetched_wants(provider, album_external_id, Some(run.id), line);
    }

    /// The wants of the album's songs, not held and not landing, that nothing fetches for fail
    /// with `line`.
    pub(super) fn fail_album_songs(&self, provider: &str, album_external_id: &str, line: &str) {
        self.fail_unfetched_wants(provider, album_external_id, None, line);
    }

    /// [`Self::fail_album_songs`] without the album run `except`, which is the one ending.
    fn fail_unfetched_wants(&self, provider: &str, album_external_id: &str, except: Option<u64>, line: &str) {
        let Some(tracker) = self.tracker() else {
            return;
        };
        let mut ended: Vec<(String, String, Vec<String>)> = Vec::new();
        let mut songs: Vec<(String, String)> = Vec::new();
        for (song_provider, song_id, person) in tracker.album_open_wants(provider, album_external_id) {
            if !songs.iter().any(|(p, id)| *p == song_provider && *id == song_id) {
                songs.push((song_provider.clone(), song_id.clone()));
            }
            if self.fetches(&song_provider, &song_id, &person, except) {
                continue;
            }
            match ended.iter_mut().find(|(known_provider, known_id, _)| {
                *known_provider == song_provider && *known_id == song_id
            }) {
                Some((_, _, people)) => people.push(person),
                None => ended.push((song_provider, song_id, vec![person])),
            }
        }
        for (song_provider, song_id, people) in ended {
            tracker.fail_wants(&song_provider, &song_id, &people, Some(line));
        }
        // A song whose wants Lidarr's follow still holds says so, once the album's chain is over.
        for (song_provider, song_id) in songs {
            self.say_lidarr_holds(&song_provider, &song_id);
        }
    }

    /// Whether something fetches the song for `person`: a song chain of theirs (or of nobody in
    /// particular, a play's), a chain of an album that lists the song running for them, or Lidarr's
    /// follow holding their want. The album run `except` does not count.
    pub(super) fn fetches(
        &self,
        provider: &str,
        external_id: &str,
        person: &str,
        except: Option<u64>,
    ) -> bool {
        let person = to_lower_invariant(person.trim());
        // Lidarr's follow, which brings the song for them, holds their want until it ends.
        if self.lidarr.holds_want(provider, external_id, &person) {
            return true;
        }
        if self.chains.lock().values().any(|chain| {
            chain.external_id == external_id
                && (chain.users.is_empty() || chain.users.iter().any(|user| eq_ignore_case(user, &person)))
        }) {
            return true;
        }
        // A request in the queue (an approved request has no chain) brings the song for the person
        // it names.
        if self.direct_queue.lists_person(provider, external_id, &person) {
            return true;
        }
        let Some(tracker) = self.tracker() else {
            return false;
        };
        let (mut albums, except_heart): (Vec<String>, Option<u64>) = {
            let runs = self.album_runs.lock();
            (
                runs.runs
                    .iter()
                    .filter(|(id, run)| Some(**id) != except && run.people.contains(&person))
                    .map(|(_, run)| run.album.clone())
                    .collect(),
                except.and_then(|id| runs.runs.get(&id)).and_then(|run| run.heart),
            )
        };
        // A saved heart of theirs whose chain has not ended fetches too: it is saved before its
        // chain is listed, and nothing between the two may fail the songs it is about to fetch.
        if let Some(store) = self.hearts() {
            let parked = self.hearts_parked.lock();
            albums.extend(
                store
                    .of_person(&person)
                    .into_iter()
                    .filter(|heart| Some(heart.number) != except_heart && !parked.contains(&heart.number))
                    .map(|heart| key_of(&heart.provider, &heart.album_id)),
            );
        }
        // They wait in the hold of the album itself: its wake runs its chain again, which brings the
        // songs it lists. (A held track's wake only proves its own file.)
        if let Some(holds) = self.extras.holds.as_ref() {
            albums.extend(
                holds
                    .snapshot()
                    .iter()
                    .filter(|record| {
                        record.kind == HeldKind::Album
                            && record
                                .holders
                                .iter()
                                .any(|holder| eq_ignore_case(holder.user.trim(), &person))
                    })
                    .map(|record| key_of(&record.provider, &record.external_id)),
            );
        }
        let song = key_of(provider, external_id);
        albums.iter().any(|album| tracker.album_lists(album, &song))
    }

    /// `user` leaves the rows of the album's songs that only their heart of the album put them on:
    /// those still waiting for their turn, or (`all`, once the chain that fetched them ended) every
    /// one that has not ended. A song they hearted, hold or fetch on its own stays theirs.
    pub(super) fn leave_album_songs(&self, provider: &str, album_external_id: &str, user: &str, all: bool) {
        let Some(tracker) = self.tracker() else {
            return;
        };
        for song in tracker.album_songs(provider, album_external_id, Some(user)) {
            if !all && !song.waits {
                continue;
            }
            let Some(pair) = pair_of(&song.provider, &song.external_id, user) else {
                continue;
            };
            if self.book.lock().lists(&pair) || self.still_theirs(&song.provider, &song.external_id, user) {
                continue;
            }
            tracker.leave_row(&song.provider, &song.external_id, user);
        }
    }

    /// A hearted album's chain panicked: the songs it had not got fail, and the album's row fails
    /// with [`ALBUM_ERROR_LINE`], unless tracks of it or the album itself are held (its row then
    /// says so again). Nothing while another chain of the album runs: that one ends them.
    pub(super) fn album_chain_died(&self, provider: &str, album_external_id: &str) {
        if self.is_stopping() || self.album_runs_now(provider, album_external_id) {
            return;
        }
        let Some(tracker) = self.tracker() else {
            return;
        };
        self.fail_album_songs(provider, album_external_id, SONG_ERROR_LINE);
        if let Some(holds) = self.extras.holds.as_ref() {
            let album_key = key_of(provider, album_external_id);
            let tracks_wait = holds.snapshot().iter().any(|record| {
                record
                    .album_track
                    .as_ref()
                    .is_some_and(|track| track.album_key == album_key)
            });
            if tracks_wait {
                self.album_row(provider, album_external_id);
                return;
            }
            let album = HeldAcquisition {
                kind: HeldKind::Album,
                provider: provider.to_string(),
                external_id: album_external_id.to_string(),
                ..Default::default()
            };
            if let Some(record) = holds
                .records_for(&album.base_key())
                .into_iter()
                .find(|record| record.waiting_for.is_some())
            {
                self.hold_row_for(&record);
                return;
            }
            tracker.release_row(provider, album_external_id, holds);
        }
        tracker.album_failed(provider, album_external_id, Some(ALBUM_ERROR_LINE));
    }
}
