//! Taking back a song heart whose download still runs: the take-back at the unstar, the star's
//! section, the stops a fresh heart chain checks, and the cleanup when the person's last heart
//! run ends.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use octo_core::common::dotnet::to_lower_invariant;

use super::*;
use crate::services::common::acquisition_tracker::acquisition_kinds;
use crate::services::common::heart_take_back::{Clean, HeartRun, Mark, Pair, UnstarArrival, names, pair_of};
use crate::services::common::soulseek_hold_store::HoldRoute;

/// What one unstar's take-back did, by song row key.
#[derive(Debug, Default)]
pub(crate) struct Taken {
    /// Taken back while a run of the person was live: marked, row hidden.
    pub acted: Vec<String>,
    /// Hearted again after this unstar arrived: left as it is.
    pub skipped: Vec<String>,
    /// Every song whose removal this take-back did under the book's lock.
    pub reached: Vec<String>,
}

/// Lets a taken-back pair's row show again if a cleanup unwinds before it does.
struct UnhideOnUnwind<'a> {
    tracker: Option<&'a Arc<AcquisitionTracker>>,
    provider: &'a str,
    external_id: &'a str,
    who: &'a str,
    #[cfg(test)]
    unwind_unhides: &'a std::sync::atomic::AtomicU64,
}

impl Drop for UnhideOnUnwind<'_> {
    fn drop(&mut self) {
        if let Some(tracker) = self.tracker {
            #[cfg(test)]
            self.unwind_unhides
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tracker.unhide(self.provider, self.external_id, self.who, false);
        }
    }
}

impl HeartAcquisitionCoordinator {
    /// The book, for tests.
    #[cfg(test)]
    pub(crate) fn heart_book(&self) -> &Arc<HeartBook> {
        &self.book
    }

    /// Whether a run lists `who` for the song or a held pass of the song is claimed or owed
    /// another turn, read at one moment under the book's lock, for tests: a pass handed to its
    /// task registers its run only once that task first runs, and its run outlives its claim.
    #[cfg(test)]
    pub(crate) fn run_or_pass_due(&self, provider: &str, external_id: &str, who: &str) -> bool {
        let pair = pair_of(provider, external_id, who).expect("a pair");
        let book = self.book.lock();
        if book.lists(&pair) {
            return true;
        }
        let base = track_base_key(provider, external_id);
        let of_song = |key: &String| *key == base || key.starts_with(&format!("{base}:"));
        let again = self.again.lock();
        let resuming = self.resuming.lock();
        let due = again.iter().chain(resuming.iter()).any(of_song);
        drop(book);
        due
    }

    /// Numbers an unstar of `songs` as it arrives.
    pub(crate) fn arrive_unstar(&self, songs: &[(String, String)]) -> UnstarArrival {
        self.book
            .arrive_unstar(songs.iter().map(|(provider, id)| key_of(provider, id)).collect())
    }

    /// Numbers a star as it arrives.
    pub(crate) fn arrive_star(&self) -> u64 {
        self.book.lock().number()
    }

    /// Whether `requested_by`'s heart of the song is taken back now: a fresh heart chain stops at
    /// its next step when it is.
    pub(super) fn taken_back(&self, provider: &str, external_id: &str, requested_by: Option<&str>) -> bool {
        #[cfg(test)]
        if !self.book.seams.stops.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let Some(person) = requested_by.map(str::trim).filter(|person| !person.is_empty()) else {
            return false;
        };
        let Some(pair) = pair_of(provider, external_id, person) else {
            return false;
        };
        let taken = self.book.lock().marks.contains_key(&pair);
        if taken {
            info!("{person} took back the heart on {provider}:{external_id}; its chain stops");
        }
        taken
    }

    /// A live run of the song listing `persons`, or None when nobody is named.
    pub(super) fn book_run<'a>(
        &self,
        provider: &str,
        external_id: &str,
        persons: impl IntoIterator<Item = &'a str>,
    ) -> Option<HeartRun> {
        let persons = names(persons);
        if persons.is_empty() || external_id.trim().is_empty() {
            return None;
        }
        let id = self.book.lock().register(&key_of(provider, external_id), persons);
        Some(self.book.wrap(id))
    }

    /// The held record `key` read under the book's lock, with a run listing its holders for a
    /// track's record, so a take-back sees the run or runs wholly before the read.
    pub(super) fn read_held_run(&self, key: &str) -> (Option<HeldAcquisition>, Option<HeartRun>) {
        let Some(holds) = self.extras.holds.as_ref() else {
            return (None, None);
        };
        let (record, id) = {
            let mut book = self.book.lock();
            let record = holds.get(key).filter(|record| record.waiting_for.is_some());
            let id = record
                .as_ref()
                .filter(|record| record.kind == HeldKind::Track)
                .and_then(|record| {
                    let persons = names(record.holders.iter().map(|holder| holder.user.as_str()));
                    (!persons.is_empty())
                        .then(|| book.register(&key_of(&record.provider, &record.external_id), persons))
                });
            (record, id)
        };
        (record, id.map(|id| self.book.wrap(id)))
    }

    /// The resumer's snapshot, taken under the book's lock with a run for each person of each
    /// track waiting out a Soulseek outage, by record key.
    pub(crate) fn resume_snapshot(
        &self,
        store: &SoulseekHoldStore,
    ) -> (Vec<HeldAcquisition>, HashMap<String, Vec<(String, HeartRun)>>) {
        let (held, ids) = {
            let mut book = self.book.lock();
            let held = store.snapshot();
            let mut ids = Vec::new();
            for record in held
                .iter()
                .filter(|record| record.waiting_for.is_none() && record.kind == HeldKind::Track)
            {
                let song = key_of(&record.provider, &record.external_id);
                for user in Self::outage_people(record).into_iter().flatten() {
                    let person = to_lower_invariant(user.trim());
                    if person.is_empty() {
                        continue;
                    }
                    let id = book.register(&song, vec![person.clone()]);
                    ids.push((record.key(), person, id));
                }
            }
            (held, ids)
        };
        let mut runs: HashMap<String, Vec<(String, HeartRun)>> = HashMap::new();
        for (key, person, id) in ids {
            runs.entry(key).or_default().push((person, self.book.wrap(id)));
        }
        (held, runs)
    }

    /// Whether `who`'s take-back of the song is the plain case: every chain, hold record, queued
    /// request and album listing of the song that names them is their own heart's alone. Read
    /// under the book's lock.
    fn plain_take_back(&self, provider: &str, external_id: &str, who: &str) -> bool {
        let who = who.trim();
        let me = |name: &str| eq_ignore_case(name.trim(), who);
        let chains_alone = self
            .chains
            .lock()
            .values()
            .filter(|chain| chain.external_id == external_id && chain.users.iter().any(|user| me(user)))
            .all(|chain| chain.origin == AcquisitionOrigin::Heart && chain.users.len() == 1);
        if !chains_alone {
            return false;
        }
        if let Some(holds) = self.extras.holds.as_ref() {
            let records_alone = holds
                .records_for(&track_base_key(provider, external_id))
                .iter()
                .filter(|record| {
                    record.holders.iter().any(|holder| me(&holder.user))
                        || record.requested_by.as_deref().is_some_and(me)
                        || record.keep_requested.iter().any(|keeper| me(keeper))
                })
                .all(|record| {
                    record.album_track.is_none()
                        && record.origin() == AcquisitionOrigin::Heart
                        && record.requested_by.as_deref().is_some_and(me)
                        && record.holders.len() == 1
                        && me(&record.holders[0].user)
                        && record.holders[0].routes_in(record) == [HoldRoute::Song]
                        && record.keep_requested.is_empty()
                });
            if !records_alone {
                return false;
            }
        }
        if !self.direct_queue.only_hearts_of(provider, external_id, who) {
            return false;
        }
        !self
            .tracker()
            .is_some_and(|tracker| tracker.claims_list(provider, external_id, who))
    }

    /// Whether the take-back of any of `songs` by `name` would act or skip for a re-heart: read
    /// only, before any call to Navidrome.
    pub(crate) fn take_back_wanted(
        &self,
        songs: &[(String, String)],
        name: &str,
        arrival: &UnstarArrival,
    ) -> bool {
        songs.iter().any(|(provider, external_id)| {
            let Some(pair) = pair_of(provider, external_id, name) else {
                return false;
            };
            let book = self.book.lock();
            (book.lists(&pair) || book.starred_after(&pair, arrival.n))
                && self.plain_take_back(provider, external_id, name)
        })
    }

    /// Drops `who`'s waiting favorite of the song, as the unstar does.
    fn release_waiting_favorite(&self, provider: &str, external_id: &str, who: &str) {
        if let Some(stars) = self.extras.stars.as_ref()
            && stars.release_song(provider, external_id, who)
        {
            info!("{who} took back the heart on {provider}:{external_id} before it arrived");
        }
    }

    /// Runs `work`, which takes the book's lock itself: every row end it raises is told once it
    /// returns, with that lock gone.
    fn without_locks<R>(&self, work: impl FnOnce() -> R) -> R {
        match self.tracker() {
            Some(tracker) => tracker.deferring(work),
            None => work(),
        }
    }

    /// The unstar's take-back of `songs` by `who`, in place of its removal of their holds: each
    /// song decided under the book's lock from what is stored now.
    pub(crate) fn take_back_songs(
        &self,
        songs: &[(String, String)],
        in_holds: &[(String, String)],
        who: &str,
        arrival: &UnstarArrival,
    ) -> Taken {
        self.without_locks(|| self.take_back_songs_under_lock(songs, in_holds, who, arrival))
    }

    fn take_back_songs_under_lock(
        &self,
        songs: &[(String, String)],
        in_holds: &[(String, String)],
        who: &str,
        arrival: &UnstarArrival,
    ) -> Taken {
        let who = who.trim();
        let mut taken = Taken::default();
        let mut runs_to_drop: Vec<HeartRun> = Vec::new();
        let mut songs_to_leave: Vec<(String, String)> = Vec::new();
        let mut flush_parked_store = false;
        #[cfg(test)]
        let mut first = true;
        for (provider, external_id) in songs {
            let Some(pair) = pair_of(provider, external_id, who) else {
                continue;
            };
            let mut book = self.book.lock();
            #[cfg(test)]
            if std::mem::take(&mut first) {
                self.book.pause_in_take_back();
            }
            let plain = self.plain_take_back(provider, external_id, who);
            if book.starred_after(&pair, arrival.n) {
                info!("{who} hearted {provider}:{external_id} again after this unstar; it stays");
                taken.skipped.push(pair.0.clone());
                taken.reached.push(pair.0);
                continue;
            }
            // Cancel any album-mode walk triggered by this song and person, and remove any loaded
            // parked records for this person under the book lock (dropping removed HeartRuns only
            // after the book lock is released).
            if !book.starred_after(&pair, arrival.n) {
                book.cancel_stops(&pair);
                runs_to_drop.extend(self.take_pending_reentry_runs_for(&pair));
                if let Some(store) = self.direct_queue.parked_store()
                    && store.take_back_person(provider, external_id, who).is_some()
                {
                    flush_parked_store = true;
                }
            }
            if plain && book.lists(&pair) {
                self.ensure_cleaner();
                self.leave_holds(provider, external_id, who);
                self.release_waiting_favorite(provider, external_id, who);
                if let Some(tracker) = self.tracker() {
                    tracker.take_back_row(provider, external_id, who);
                }
                book.set_mark(
                    pair.clone(),
                    Mark {
                        n: arrival.n,
                        provider: provider.clone(),
                        external_id: external_id.clone(),
                        who: who.to_string(),
                    },
                );
                info!(
                    "{who} took back the heart on {provider}:{external_id} while its download runs; what it files meanwhile goes when it ends"
                );
                taken.acted.push(pair.0.clone());
                taken.reached.push(pair.0);
                songs_to_leave.push((provider.clone(), external_id.clone()));
                continue;
            }
            if plain {
                if self.leave_song_places(provider, external_id, who, true) > 0 {
                    self.let_row_go(provider, external_id, who);
                }
                self.release_waiting_favorite(provider, external_id, who);
                book.raise_mark(&pair, arrival.n);
                taken.reached.push(pair.0);
                songs_to_leave.push((provider.clone(), external_id.clone()));
                continue;
            }
            if !book.starred_after(&pair, arrival.n)
                && self
                    .direct_queue
                    .has_parked_running_or_settling_heart(provider, external_id, who)
            {
                songs_to_leave.push((provider.clone(), external_id.clone()));
            }
            if in_holds
                .iter()
                .any(|(known, id)| eq_ignore_case(known, provider) && id == external_id)
            {
                self.leave_holds(provider, external_id, who);
            }
        }
        for (provider, external_id) in in_holds {
            if !songs
                .iter()
                .any(|(known, id)| eq_ignore_case(known, provider) && id == external_id)
            {
                self.leave_holds(provider, external_id, who);
            }
        }
        // Drop collected pending re-entry runs and call queue.leave outside the book lock.
        drop(runs_to_drop);
        for (provider, external_id) in songs_to_leave {
            let queue_runs = self.direct_queue.leave(&provider, &external_id, who);
            drop(queue_runs);
        }
        if flush_parked_store && let Some(store) = self.direct_queue.parked_store() {
            store.trigger_background_flush();
        }
        taken
    }

    /// Today's later removal for a song this take-back reached (`today_call`, built by the
    /// unstar from its own services), run under the book's lock unless a star of the pair that
    /// arrived after this unstar already ran its section.
    pub(crate) fn finish_reached(
        &self,
        provider: &str,
        external_id: &str,
        who: &str,
        arrival: &UnstarArrival,
        today_call: impl FnOnce(),
    ) {
        self.without_locks(|| {
            let book = self.book.lock();
            if pair_of(provider, external_id, who).is_some_and(|pair| book.starred_after(&pair, arrival.n)) {
                return;
            }
            today_call();
            drop(book);
        });
    }

    /// A star's section: its favorite, lifted Delete and row (`adds`) made together with its run.
    /// None when an unstar that arrived after this star already took the heart back; Some(None)
    /// for a heart nobody can be named for.
    pub(crate) fn star_section(
        &self,
        provider: &str,
        external_id: &str,
        who: &str,
        n: u64,
        adds: impl FnOnce(),
    ) -> Option<Option<HeartRun>> {
        let Some(pair) = pair_of(provider, external_id, who) else {
            adds();
            return Some(None);
        };
        let id = {
            let mut book = self.book.lock();
            book.note_star(&pair, n);
            if let Some(mark) = book.marks.get(&pair) {
                if mark.n > n {
                    return None;
                }
                book.remove_mark(&pair);
            }
            if let Some(tracker) = self.tracker() {
                tracker.unhide(provider, external_id, who, false);
            }
            adds();
            book.register(&pair.0, vec![pair.1.clone()])
        };
        Some(Some(self.book.wrap(id)))
    }

    /// A star of a song already in the library: it ends an older take-back's wait, as a section
    /// would, with nothing to add.
    pub(crate) fn re_hearted(&self, provider: &str, external_id: &str, who: &str, n: u64) {
        let Some(pair) = pair_of(provider, external_id, who) else {
            return;
        };
        let mut book = self.book.lock();
        book.note_star(&pair, n);
        if book.marks.get(&pair).is_some_and(|mark| mark.n > n) {
            // An unstar that arrived after this star already took the heart back.
            return;
        }
        book.remove_mark(&pair);
        if let Some(tracker) = self.tracker() {
            tracker.unhide(provider, external_id, who, false);
        }
    }

    /// Whether something of `who`'s on the song still runs or holds: a hold record, a request, a
    /// chain or an album listing.
    pub(super) fn still_theirs(&self, provider: &str, external_id: &str, who: &str) -> bool {
        let me = |name: &str| eq_ignore_case(name.trim(), who.trim());
        self.extras.holds.as_ref().is_some_and(|holds| {
            holds
                .records_for(&track_base_key(provider, external_id))
                .iter()
                .any(|record| record.holders.iter().any(|holder| me(&holder.user)))
        }) || self.direct_queue.lists_person(provider, external_id, who)
            || self
                .chains
                .lock()
                .values()
                .any(|chain| chain.external_id == external_id && chain.users.iter().any(|user| me(user)))
            || self
                .tracker()
                .is_some_and(|tracker| tracker.claims_list(provider, external_id, who))
    }

    /// Today's removal once more for a pair whose last run ended while it was taken back, unless
    /// a re-heart ended the wait or a run of theirs started again.
    fn clean_up(&self, pair: &Pair) {
        // The rows it ends are told once the book's lock is gone, before the cleanup is called done.
        let cleaned = self.without_locks(|| self.clean_up_under_lock(pair));
        #[cfg(test)]
        if cleaned {
            self.book.seams.cleaned.send_modify(|n| *n += 1);
        }
        let _ = cleaned;
    }

    /// [`Self::clean_up`] under the book's lock: true when it removed what the pair's heart filed.
    fn clean_up_under_lock(&self, pair: &Pair) -> bool {
        let mut book = self.book.lock();
        let Some(mark) = book.marks.get(pair).cloned() else {
            // No mark: a person who took back a hold while a run of theirs listed them leaves the
            // row now that the run has ended, unless something of theirs is left on the song.
            if !book.lists(pair)
                && book.leaving.remove(pair)
                && let Some((provider, external_id)) = pair.0.split_once(':')
                && !self.still_theirs(provider, external_id, &pair.1)
                && let Some(tracker) = self.tracker()
            {
                tracker.leave_owner(provider, external_id, &pair.1);
                tracker.unhide(provider, external_id, &pair.1, false);
            }
            return false;
        };
        if book.lists(pair) {
            return false;
        }
        book.remove_mark(pair);
        book.leaving.remove(pair);
        let (provider, external_id, who) = (
            mark.provider.as_str(),
            mark.external_id.as_str(),
            mark.who.as_str(),
        );
        let mut unhide = UnhideOnUnwind {
            tracker: self.tracker(),
            provider,
            external_id,
            who,
            #[cfg(test)]
            unwind_unhides: &self.book.seams.unwind_unhides,
        };
        #[cfg(test)]
        if self
            .book
            .seams
            .panic_next_clean_up
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            panic!("a cleanup panic a test asked for");
        }
        self.leave_song_places(provider, external_id, who, true);
        self.release_waiting_favorite(provider, external_id, who);
        let still = self.still_theirs(provider, external_id, who);
        if let Some(tracker) = self.tracker() {
            if let Some(holds) = self.extras.holds.as_ref() {
                tracker.release_row(provider, external_id, holds);
                if !still
                    && holds
                        .records_for(&track_base_key(provider, external_id))
                        .is_empty()
                    && !self.direct_queue.is_in_flight(provider, external_id)
                {
                    tracker.leave_row(provider, external_id, who);
                }
            }
            tracker.unhide(provider, external_id, who, still);
        }
        // Done: the guard is only for an unwind, never for a normal end after the lock is gone.
        unhide.tracker = None;
        info!("What {who}'s taken-back heart on {provider}:{external_id} filed is removed");
        drop(book);
        true
    }

    /// Starts the cleaner the first time a heart is taken back.
    fn ensure_cleaner(&self) {
        self.book.cleaner.get_or_init(|| {
            #[allow(
                clippy::disallowed_types,
                clippy::disallowed_methods,
                reason = "a worker's inbox, received at the loop's top holding nothing"
            )]
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Clean>();
            let me = self.me.clone();
            #[cfg(test)]
            let ended = self.book.seams.ended.clone();
            tokio::spawn(async move {
                loop {
                    #[allow(
                        clippy::disallowed_methods,
                        reason = "a worker's inbox, received at the loop's top holding nothing"
                    )]
                    let Some(message) = receiver.recv().await else {
                        break;
                    };
                    match message {
                        Clean::Pair(pair) => {
                            let Some(coordinator) = me.upgrade() else {
                                break;
                            };
                            if catch_unwind(AssertUnwindSafe(|| coordinator.clean_up(&pair))).is_err() {
                                warn!(
                                    "Removing what {}'s taken-back heart on {} filed failed",
                                    pair.1, pair.0
                                );
                            }
                        }
                        #[cfg(test)]
                        Clean::Settle(done) => {
                            let _ = done.send(());
                        }
                    }
                }
                #[cfg(test)]
                ended.send_modify(|ended| *ended = true);
            });
            sender
        });
    }
}

/// One look at the holds, for the Remove control's reads of a whole list.
#[derive(Debug, Clone, Default)]
pub struct RemoveRead {
    records: Vec<HeldAcquisition>,
}

/// What a Remove of a row takes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveKind {
    /// A song's row: the person's heart of the song.
    Song,
    /// A hearted album's row: their heart of the album and its held tracks.
    Album,
}

impl HeartAcquisitionCoordinator {
    /// A row key as `(provider in lower case, id)`.
    fn split_row(key: &str) -> Option<(String, String)> {
        let (provider, id) = key.trim().split_once(':')?;
        (!provider.trim().is_empty() && !id.is_empty())
            .then(|| (to_lower_invariant(provider.trim()), id.to_string()))
    }

    /// One look at the holds for a whole list of rows: a list reads them once, as `keep_marks`
    /// does, and asks [`Self::removable_in`] and [`Self::removers_in`] of each row.
    pub fn remove_read(&self) -> RemoveRead {
        RemoveRead {
            records: self
                .extras
                .holds
                .as_ref()
                .map(|holds| holds.snapshot())
                .unwrap_or_default(),
        }
    }

    /// Every hold of `read` the row `row` (`provider:id`, the provider in lower case) is listed
    /// under: its own acquisition's, and a held album track's album row.
    fn records_of(read: &RemoveRead, row: &str) -> Vec<HeldAcquisition> {
        read.records
            .iter()
            .filter(|record| {
                key_of(&record.provider, &record.external_id) == row
                    || record.album_track.as_ref().is_some_and(|track| {
                        match track.album_key.trim().split_once(':') {
                            Some((provider, id)) => key_of(provider, id) == row,
                            None => track.album_key.trim() == row,
                        }
                    })
            })
            .cloned()
            .collect()
    }

    /// The holds of a song's own that someone is in by their heart of the album `provider:id`,
    /// whatever the record's own key or held files: no album track, a holder who lists the Album
    /// route, and a context naming this album. The ones `leave_album_holds` leaves by the Album
    /// route in its second block.
    fn album_route_records(read: &RemoveRead, provider: &str, id: &str) -> Vec<HeldAcquisition> {
        let row = key_of(provider, id);
        read.records
            .iter()
            .filter(|record| {
                record.album_track.is_none()
                    && record.holders.iter().any(|holder| {
                        by_album(holder, record)
                            && holder
                                .context
                                .as_ref()
                                .is_some_and(|context| key_of(provider, &context.catalog_album_id) == row)
                    })
            })
            .cloned()
            .collect()
    }

    /// Whether the person has a heart on the row `key` that the take-back acts on, and so what a
    /// Remove of it takes back. The take-back's own read and nothing else: the row has not ended and
    /// is a download or a hearted album's row, and the person has
    ///
    /// - a hold of origin Heart or AlbumHeart that lists them by the row's route (a song's row only
    ///   when Song is their only route in it; an album's row by its Album route, or a hearted album
    ///   held before any track was fetched), or
    /// - a waiting favorite (a star of another app) on the song, or on an album whose row is held or
    ///   that lists them in a hold (one that downloads with nothing held is not taken back), or
    /// - for a song, a live run listing them that the take-back would mark (`plain_take_back`), or
    /// - for a song, an open Lidarr follow with their heart on it, on a row they own, or
    /// - for an album, a heart Lidarr was handed for good, on a row they own.
    ///
    /// A replacement, a copy picked in Find songs, a play, a request and an import are never
    /// removable.
    pub fn removable_by(&self, key: &str, user: &str) -> Option<RemoveKind> {
        self.removable_in(&self.remove_read(), key, user)
    }

    /// [`Self::removable_by`] over one look at the holds, for a list of rows.
    pub fn removable_in(&self, read: &RemoveRead, key: &str, user: &str) -> Option<RemoveKind> {
        let user = user.trim();
        if user.is_empty() {
            return None;
        }
        let (provider, id) = Self::split_row(key)?;
        let row = key_of(&provider, &id);
        let open = self.tracker()?.open_row(&row)?;
        let album = match open.kind.as_str() {
            acquisition_kinds::DOWNLOAD => false,
            acquisition_kinds::ALBUM => true,
            _ => return None,
        };
        let me = |name: &str| eq_ignore_case(name.trim(), user);
        let records = Self::records_of(read, &row);
        let held = records.iter().any(|record| {
            record
                .holders
                .iter()
                .filter(|holder| me(&holder.user))
                .any(|holder| {
                    matches!(
                        route_origin(holder, record),
                        AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart
                    ) && if album {
                        record.kind == HeldKind::Album || holder.routes_in(record).contains(&HoldRoute::Album)
                    } else {
                        record.kind == HeldKind::Track && holder.routes_in(record) == [HoldRoute::Song]
                    }
                })
        });
        let held = held
            || (album
                && Self::album_route_records(read, &provider, &id)
                    .iter()
                    .any(|record| {
                        record
                            .holders
                            .iter()
                            .any(|holder| me(&holder.user) && by_album(holder, record))
                    }));
        // An album's star is taken back only with what waits for it: a walk that fetches the album
        // with nothing held goes on whoever stars it.
        let waits = || {
            open.held
                || records
                    .iter()
                    .any(|record| record.holders.iter().any(|holder| me(&holder.user)))
        };
        let starred = !self.lidarr.follows_heart(&provider, &id)
            && self.extras.stars.as_ref().is_some_and(|stars| {
                if album {
                    (held || waits()) && stars.names_album(&provider, &id, user)
                } else {
                    stars.names_song(&provider, &id, user)
                }
            });
        let running = !album
            && pair_of(&provider, &id, user).is_some_and(|pair| {
                let book = self.book.lock();
                book.lists(&pair) && self.plain_take_back(&provider, &id, user)
            });
        // A song Lidarr's follow brings for them, whose row is theirs: the follow may never finish,
        // so the row always offers Remove, which takes their heart off the follow, whichever app
        // they hearted the song in.
        let followed = !album
            && open.owners.iter().any(|owner| me(owner))
            && self.lidarr.follows_for(&provider, &id, user);
        let kept = album
            && open.owners.iter().any(|owner| me(owner))
            && self.lidarr.keeps_heart_of(&provider, &id, user);
        (held || starred || running || followed || kept).then_some(if album {
            RemoveKind::Album
        } else {
            RemoveKind::Song
        })
    }

    /// Everyone whose heart of the row `key` a Remove can take back: the row's owners, the people
    /// in its holds and the people a live run lists, each through [`Self::removable_by`], in that
    /// order, first spelling kept. The dashboard's remove menu.
    pub fn removers(&self, key: &str) -> Vec<String> {
        self.removers_in(&self.remove_read(), key)
    }

    /// [`Self::removers`] over one look at the holds, for a list of rows.
    pub fn removers_in(&self, read: &RemoveRead, key: &str) -> Vec<String> {
        let Some((provider, id)) = Self::split_row(key) else {
            return Vec::new();
        };
        let row = key_of(&provider, &id);
        let mut people: Vec<String> = Vec::new();
        let mut add = |name: &str| {
            let name = name.trim();
            if !name.is_empty() && !people.iter().any(|known| eq_ignore_case(known, name)) {
                people.push(name.to_string());
            }
        };
        if let Some(open) = self.tracker().and_then(|tracker| tracker.open_row(&row)) {
            for owner in &open.owners {
                add(owner);
            }
        }
        for record in Self::records_of(read, &row) {
            for holder in &record.holders {
                add(&holder.user);
            }
        }
        for record in Self::album_route_records(read, &provider, &id) {
            for holder in &record.holders {
                if by_album(holder, &record) {
                    add(&holder.user);
                }
            }
        }
        let runners = self.book.lock().people_of(&row);
        for name in &runners {
            add(name);
        }
        people.retain(|person| self.removable_in(read, &row, person).is_some());
        people
    }

    /// `who` took back every heart that kept them in the song: once no live run lists them and
    /// nothing of theirs on it holds or runs, they leave the owners of its row, which stays held
    /// for whoever else it holds. A run that still lists them flags the pair, and they leave when it
    /// ends. With `after`, nothing happens for a heart that came back after that unstar arrived.
    pub(crate) fn owner_leaves_if_gone(
        &self,
        provider: &str,
        external_id: &str,
        who: &str,
        after: Option<&UnstarArrival>,
    ) {
        let Some(pair) = pair_of(provider, external_id, who) else {
            return;
        };
        let mut book = self.book.lock();
        if after.is_some_and(|arrival| book.starred_after(&pair, arrival.n)) {
            return;
        }
        if book.lists(&pair) {
            book.leaving.insert(pair);
            drop(book);
            self.ensure_cleaner();
            return;
        }
        if !self.still_theirs(provider, external_id, who)
            && let Some(tracker) = self.tracker()
        {
            tracker.leave_owner(provider, external_id, who);
        }
        drop(book);
    }

    /// A waiting favorite `who` took back on a song whose download runs for others too (the
    /// take-back left the run alone): the row leaves their list at once, and shows them again, or
    /// lets them go, when their run ends. Nothing for a heart that came back after that unstar
    /// arrived, or for a person no run lists.
    pub(crate) fn hide_shared_row(
        &self,
        provider: &str,
        external_id: &str,
        who: &str,
        arrival: &UnstarArrival,
    ) {
        let Some(pair) = pair_of(provider, external_id, who) else {
            return;
        };
        let hidden = self.without_locks(|| {
            let mut book = self.book.lock();
            if book.starred_after(&pair, arrival.n) || !book.lists(&pair) {
                return false;
            }
            if let Some(tracker) = self.tracker() {
                tracker.take_back_row(provider, external_id, who);
            }
            book.leaving.insert(pair);
            drop(book);
            true
        });
        if hidden {
            self.ensure_cleaner();
        }
    }

    /// Force-cancels an in-progress row for an admin across all origins and holders: cancels live
    /// runs, stops album walks, releases holds, removes Lidarr follows, clears waiting favorites,
    /// and cancels queued/active transfers in `direct_queue`.
    pub(crate) fn cancel_all_for_row(
        &self,
        provider: &str,
        id: &str,
        is_album: bool,
        extra_owners: &[String],
        child_songs: &[(String, String)],
    ) {
        let row = key_of(provider, id);
        let read = self.remove_read();
        let mut people: Vec<String> = Vec::new();
        let mut add = |name: &str| {
            let name = name.trim();
            if !name.is_empty() && !people.iter().any(|known| eq_ignore_case(known, name)) {
                people.push(name.to_string());
            }
        };
        for owner in extra_owners {
            add(owner);
        }
        for remover in self.removers_in(&read, &row) {
            add(&remover);
        }
        for record in Self::records_of(&read, &row) {
            for holder in &record.holders {
                add(&holder.user);
            }
        }
        if is_album {
            for record in Self::album_route_records(&read, provider, id) {
                for holder in &record.holders {
                    add(&holder.user);
                }
            }
        }
        let runners = self.book.lock().people_of(&row);
        for runner in &runners {
            add(runner);
        }

        if is_album {
            for started in self.cancel_album_runs(provider, id) {
                add(&started);
            }
            for person in &people {
                self.leave_album_holds(provider, id, person);
                self.lidarr.unhearted(provider, id, person);
            }
            if let Some(stars) = &self.extras.stars {
                stars.release_all_for_album(provider, id);
            }
            for (child_provider, child_id) in child_songs {
                let mut child_owners = people.clone();
                if let Some(tracker) = self.tracker()
                    && let Some(cancelled_child) = tracker.cancel_row(&key_of(child_provider, child_id))
                {
                    for owner in cancelled_child.owners {
                        if !child_owners.iter().any(|known| eq_ignore_case(known, &owner)) {
                            child_owners.push(owner);
                        }
                    }
                }
                self.cancel_all_for_row(child_provider, child_id, false, &child_owners, &[]);
            }
            return;
        }

        // Raise take-back marks & cancel run stops under book lock, drop runs outside locks.
        let mut runs_to_drop: Vec<HeartRun> = Vec::new();
        self.without_locks(|| {
            let mut book = self.book.lock();
            let n = book.number();
            for person in &people {
                if let Some(pair) = pair_of(provider, id, person) {
                    book.cancel_stops(&pair);
                    runs_to_drop.extend(self.take_pending_reentry_runs_for(&pair));
                    book.set_mark(
                        pair,
                        Mark {
                            n,
                            provider: provider.to_string(),
                            external_id: id.to_string(),
                            who: person.clone(),
                        },
                    );
                }
            }
        });
        drop(runs_to_drop);

        self.release_all_song_holds(provider, id);
        for person in &people {
            self.lidarr.unhearted(provider, id, person);
        }
        if let Some(stars) = &self.extras.stars {
            stars.release_all_for_song(provider, id);
        }
        let queue_runs = self.direct_queue.cancel_song(provider, id);
        drop(queue_runs);
    }
}
