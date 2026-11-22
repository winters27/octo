//! Taking back a song heart whose download still runs: the take-back at the unstar, the star's
//! section, the stops a fresh heart chain checks, and the cleanup when the person's last heart
//! run ends.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use octo_core::common::dotnet::to_lower_invariant;

use super::*;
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

    /// The unstar's take-back of `songs` by `who`, in place of its removal of their holds: each
    /// song decided under the book's lock from what is stored now.
    pub(crate) fn take_back_songs(
        &self,
        songs: &[(String, String)],
        in_holds: &[(String, String)],
        who: &str,
        arrival: &UnstarArrival,
    ) -> Taken {
        let who = who.trim();
        let mut taken = Taken::default();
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
            if plain && book.starred_after(&pair, arrival.n) {
                info!("{who} hearted {provider}:{external_id} again after this unstar; it stays");
                taken.skipped.push(pair.0.clone());
                taken.reached.push(pair.0);
                continue;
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
                continue;
            }
            if plain {
                if self.leave_song_places(provider, external_id, who, true) > 0 {
                    self.let_row_go(provider, external_id, who);
                }
                self.release_waiting_favorite(provider, external_id, who);
                book.raise_mark(&pair, arrival.n);
                taken.reached.push(pair.0);
                continue;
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
        let book = self.book.lock();
        if pair_of(provider, external_id, who).is_some_and(|pair| book.starred_after(&pair, arrival.n)) {
            return;
        }
        today_call();
        drop(book);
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
                book.marks.remove(&pair);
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
        book.marks.remove(&pair);
        if let Some(tracker) = self.tracker() {
            tracker.unhide(provider, external_id, who, false);
        }
    }

    /// Whether something of `who`'s on the song still runs or holds: a hold record, a request, a
    /// chain or an album listing.
    fn still_theirs(&self, provider: &str, external_id: &str, who: &str) -> bool {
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
        let mut book = self.book.lock();
        let Some(mark) = book.marks.get(pair).cloned() else {
            return;
        };
        if book.lists(pair) {
            return;
        }
        book.marks.remove(pair);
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
        #[cfg(test)]
        self.book.seams.cleaned.send_modify(|n| *n += 1);
    }

    /// Starts the cleaner the first time a heart is taken back.
    fn ensure_cleaner(&self) {
        self.book.cleaner.get_or_init(|| {
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Clean>();
            let me = self.me.clone();
            #[cfg(test)]
            let ended = self.book.seams.ended.clone();
            tokio::spawn(async move {
                while let Some(message) = receiver.recv().await {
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
