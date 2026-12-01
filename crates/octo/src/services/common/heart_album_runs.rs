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
}

/// One album chain's place on the list, given up when the chain ends, however it ends.
pub(crate) struct AlbumRun {
    runs: Arc<Mutex<AlbumRuns>>,
    id: u64,
    stop: CancellationToken,
}

impl AlbumRun {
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
    /// heart starts again keeps what an older chain still files for that person.
    pub(super) fn album_run<'a>(
        &self,
        provider: &str,
        album_external_id: &str,
        people: impl IntoIterator<Item = &'a str>,
    ) -> AlbumRun {
        let album = key_of(provider, album_external_id);
        let people = names(people);
        let stop = CancellationToken::new();
        let mut runs = self.album_runs.lock();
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
            },
        );
        AlbumRun {
            runs: Arc::clone(&self.album_runs),
            id,
            stop,
        }
    }

    /// Whether a chain of the album runs now.
    fn album_runs_now(&self, provider: &str, album_external_id: &str) -> bool {
        let album = key_of(provider, album_external_id);
        self.album_runs.lock().runs.values().any(|run| run.album == album)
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
        self.album_run_left(provider, album_external_id, &run, true);
        let stopped = run.stopped();
        drop(run);
        match ended {
            Ok(ended) => {
                if stopped && !self.album_runs_now(provider, album_external_id) {
                    self.fail_album_songs(provider, album_external_id, NO_TRACK_SOURCE);
                }
                ended
            }
            Err(panic) => std::panic::resume_unwind(panic),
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
        for (song_provider, song_id, person) in tracker.album_open_wants(provider, album_external_id) {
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
    }

    /// Whether something fetches the song for `person`: a song chain of theirs (or of nobody in
    /// particular, a play's), or a chain of an album that lists the song running for them. The album
    /// run `except` does not count.
    pub(super) fn fetches(
        &self,
        provider: &str,
        external_id: &str,
        person: &str,
        except: Option<u64>,
    ) -> bool {
        let person = to_lower_invariant(person.trim());
        if self.chains.lock().values().any(|chain| {
            chain.external_id == external_id
                && (chain.users.is_empty() || chain.users.iter().any(|user| eq_ignore_case(user, &person)))
        }) {
            return true;
        }
        let Some(tracker) = self.tracker() else {
            return false;
        };
        let albums: Vec<String> = self
            .album_runs
            .lock()
            .runs
            .iter()
            .filter(|(id, run)| Some(**id) != except && run.people.contains(&person))
            .map(|(_, run)| run.album.clone())
            .collect();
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
        if self.album_runs_now(provider, album_external_id) {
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
        tracker.fail(provider, album_external_id, Some(ALBUM_ERROR_LINE));
    }
}
