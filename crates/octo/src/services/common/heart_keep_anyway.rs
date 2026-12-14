//! Keep anyway: a person's own way out of a hold nothing can prove. A held album track lands the
//! file its hold kept, and a song held while AcoustID is off keeps the very audio its person heard;
//! either is marked "kept by you, version not proven" and stays on the path that checks kept files
//! again, so a copy proven later replaces it. The request is saved with the hold before anything
//! is carried out, so a restart in the middle finishes it.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use octo_core::common::dotnet::eq_ignore_case;
use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, ClipReading, ExpectedSeconds, HeardReading, HeartGate, WaitingFor,
};
use octo_core::settings::DownloadSource;
use tracing::{debug, info, warn};

use super::{
    ChainWait, HEARD_GONE, HEARD_GONE_BY_OCTO, HELD_FILE_GONE, HeartAcquisitionCoordinator, HeartTarget,
    VIDEO_CHANGED, track_base_key,
};
use crate::services::common::acquisition_tracker::{AcquisitionSnapshot, key_of};
use crate::services::common::base_download_service::placement::fatal_storage_message;
use crate::services::common::folder_token::FileState;
use crate::services::common::soulseek_hold_store::{Holder, KEPT_FOR_PREFIX};
use crate::services::common::{AcquisitionHeld, HeldAcquisition, HeldKind};
use crate::services::fingerprint::checked_videos::{CheckedAnswer, NoteKey};
use crate::services::fingerprint::download_verification_service::{
    ANOTHER_SONG_OR_TAKE, ANOTHER_SONG_OR_TAKE_FINAL, COULD_NOT_TELL, COULD_NOT_TELL_FINAL, NEVER_PLAYED,
    NEVER_PLAYED_OCTO_FINAL,
};
use crate::services::fingerprint::heard_length::recorded_seconds;
use crate::services::gate::{
    self, Exit, GateCancel, LoopOutcome, TargetSet, UNROOTED, Unlocked, gated_fs, is_gate_cancelled,
};

/// The downloads line of a song whose keep waits for YouTube to answer for the heard video.
pub const KEEP_WAITS_FOR_YOUTUBE: &str = "Keeping the version you heard once YouTube answers";
/// [`KEEP_WAITS_FOR_YOUTUBE`] for the version Octo plays, which nobody heard.
pub const KEEP_WAITS_FOR_YOUTUBE_BY_OCTO: &str =
    "Keeping the version Octo plays for this song once YouTube answers";

/// What asking to keep a held row anyway came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepAnyway {
    /// Saved with its holds, and being carried out.
    Keeping,
    /// The person holds the row, and nothing of it waits to be kept for them now: it does not
    /// offer Keep anyway, or they asked already.
    NothingWaiting,
    /// The row's holds list other people, never this person.
    NotAHolder,
    /// Nothing of the row is held.
    NothingHeld,
}

/// What one person's downloads list shows of the holds: the rows they may keep anyway now, how
/// many held tracks each hearted album's row holds, and the rows whose line says a replay will not
/// change it (the line their holds keep, and the one shown in its place).
#[derive(Debug, Clone, Default)]
pub struct KeepMarks {
    keepable: HashSet<String>,
    held_tracks: HashMap<String, usize>,
    lines: HashMap<String, (String, &'static str)>,
}

impl KeepMarks {
    /// Whether the person may keep the row `key` anyway now.
    pub fn keeps(&self, key: &str) -> bool {
        self.keepable.contains(&row_key(key))
    }

    /// How many held tracks the album row `key` holds, when it holds any.
    pub fn held_tracks(&self, key: &str) -> Option<usize> {
        self.held_tracks.get(&row_key(key)).copied()
    }

    /// The row as this person sees it: Keep anyway only when they may, an album row's count of
    /// held tracks, and its line ([`Self::mark_line`]).
    pub fn mark(&self, row: &mut AcquisitionSnapshot) {
        row.keep_anyway = self.keeps(&row.key);
        row.held_tracks = self
            .held_tracks(&row.key)
            .map(|held| i32::try_from(held).unwrap_or(i32::MAX));
        self.mark_line(row);
    }

    /// The row's line says a replay will not change it while that holds for everyone in its holds
    /// ([`HeartAcquisitionCoordinator::keep_marks`]); any other line stays as the row has it.
    pub fn mark_line(&self, row: &mut AcquisitionSnapshot) {
        if let Some((kept, shown)) = self.lines.get(&row_key(&row.key))
            && row.note.as_deref() == Some(kept.as_str())
        {
            row.note = Some((*shown).to_string());
        }
    }
}

/// The line shown in place of a hold's own while a replay would not change it: could not tell,
/// another song or take, and a heart nobody played whose imitation of a play proved nothing.
fn final_words(kept: &str) -> Option<&'static str> {
    match kept {
        COULD_NOT_TELL => Some(COULD_NOT_TELL_FINAL),
        ANOTHER_SONG_OR_TAKE => Some(ANOTHER_SONG_OR_TAKE_FINAL),
        NEVER_PLAYED => Some(NEVER_PLAYED_OCTO_FINAL),
        _ => None,
    }
}

/// A row's key as the downloads list writes it, `provider:id` with the provider in lower case.
fn row_key(key: &str) -> String {
    match key.trim().split_once(':') {
        Some((provider, id)) => key_of(provider, id),
        None => key.trim().to_string(),
    }
}

/// The rows a hold is listed under: its own acquisition's, and a held album track's album row.
fn rows_of(record: &HeldAcquisition) -> Vec<String> {
    let mut rows = vec![key_of(&record.provider, &record.external_id)];
    if let Some(track) = &record.album_track {
        rows.push(row_key(&track.album_key));
    }
    rows
}

/// Whether `user` waits in the hold.
fn holds_it(record: &HeldAcquisition, user: &str) -> bool {
    record
        .holders
        .iter()
        .any(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
}

/// Whether `user` asked to keep the hold anyway.
fn asked(record: &HeldAcquisition, user: &str) -> bool {
    record
        .keep_requested
        .iter()
        .any(|asker| eq_ignore_case(asker.trim(), user.trim()))
}

/// Whether `user` may keep the hold anyway now: they wait in it, it offers Keep anyway, and they
/// have not asked yet.
fn keepable_by(record: &HeldAcquisition, user: &str) -> bool {
    record.keeps_anyway() && holds_it(record, user) && !asked(record, user)
}

impl HeartAcquisitionCoordinator {
    /// What `user`'s downloads list shows of the holds now, from one look at them: each row a hold
    /// of theirs offering Keep anyway is listed under (dropped once they asked), each hearted album
    /// row's count of held tracks, whoever holds them, and each row whose line a replay would not
    /// change ([`Self::final_line`]).
    pub fn keep_marks(&self, user: &str) -> KeepMarks {
        let mut marks = KeepMarks::default();
        let Some(holds) = &self.extras.holds else {
            return marks;
        };
        let snapshot = holds.snapshot();
        let mut by_row: HashMap<String, Vec<&HeldAcquisition>> = HashMap::new();
        for record in &snapshot {
            if let Some(track) = &record.album_track {
                *marks.held_tracks.entry(row_key(&track.album_key)).or_default() += 1;
            }
            if !user.trim().is_empty() && keepable_by(record, user) {
                marks.keepable.extend(rows_of(record));
            }
            for row in rows_of(record) {
                by_row.entry(row).or_default().push(record);
            }
        }
        for (row, records) in by_row {
            if let Some(line) = self.final_line(&records) {
                marks.lines.insert(row, line);
            }
        }
        marks
    }

    /// The line a row's holds keep, and the words shown in its place while a replay would not
    /// change it: every hold of the row keeps the same line and is a song's own hold (no album
    /// track) whose every holder runs by their heart of the song, and each holder's note of their
    /// last check is fresh
    /// ([`crate::services::fingerprint::checked_videos::CheckedVideos::fresh`]). For could not
    /// tell and another song or take,
    /// that is their own play's note of that kind, read with AcoustID answering and a shim that
    /// names the channel's links, of the very video they heard last; for a heart nobody played,
    /// the note of Octo's own imitation of a play, nobody having played it since.
    fn final_line(&self, records: &[&HeldAcquisition]) -> Option<(String, &'static str)> {
        let checked = self.extras.checked.as_ref()?;
        let kept = records.first()?.line.clone()?;
        let shown = final_words(&kept)?;
        let never_played = kept == NEVER_PLAYED;
        for record in records {
            if record.line.as_deref() != Some(kept.as_str())
                || record.album_track.is_some()
                || record.holders.is_empty()
            {
                return None;
            }
            for holder in &record.holders {
                if super::route_origin(holder, record) != AcquisitionOrigin::Heart {
                    return None;
                }
                let heard = self
                    .current_heard(&record.external_id, holder)
                    .filter(|heard| !heard.server_made);
                let note = checked.fresh(&NoteKey::new(&record.external_id, &holder.user, never_played))?;
                let fits = if never_played {
                    heard.is_none()
                } else {
                    let kind = if kept == ANOTHER_SONG_OR_TAKE {
                        matches!(note.reading, ClipReading::AnotherSongOrTake)
                    } else {
                        matches!(note.reading, ClipReading::Unclear | ClipReading::NoClip)
                    };
                    kind && note.answer == CheckedAnswer::Answered
                        && note.shim_channels
                        && heard
                            .as_ref()
                            .and_then(|heard| self.video_of(heard))
                            .is_some_and(|video| video == note.video)
                };
                if !fits {
                    return None;
                }
            }
        }
        Some((kept, shown))
    }

    /// Who may keep the row `key` anyway now: each person waiting in a hold of it that offers Keep
    /// anyway and has not asked yet, in the order they joined. The dashboard's holder menu.
    pub fn keepers(&self, key: &str) -> Vec<String> {
        let mut keepers: Vec<String> = Vec::new();
        for record in self.records_of_row(key) {
            for holder in &record.holders {
                let user = holder.user.trim();
                if !user.is_empty()
                    && keepable_by(&record, user)
                    && !keepers.iter().any(|known| eq_ignore_case(known, user))
                {
                    keepers.push(user.to_string());
                }
            }
        }
        keepers
    }

    /// Every row (as `provider:id`, the provider in lower case) someone waiting in its holds may
    /// keep anyway now, from one look at the holds: a list of rows asks once for all of them.
    pub fn keepable_rows(&self) -> HashSet<String> {
        let mut rows = HashSet::new();
        let Some(holds) = &self.extras.holds else {
            return rows;
        };
        for record in holds.snapshot() {
            if record.holders.iter().any(|holder| {
                let user = holder.user.trim();
                !user.is_empty() && keepable_by(&record, user)
            }) {
                rows.extend(rows_of(&record));
            }
        }
        rows
    }

    /// Every hold the row `key` lists, oldest first.
    fn records_of_row(&self, key: &str) -> Vec<HeldAcquisition> {
        let key = row_key(key);
        self.extras
            .holds
            .as_ref()
            .map(|holds| {
                holds
                    .snapshot()
                    .into_iter()
                    .filter(|record| rows_of(record).contains(&key))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `user` keeps the row `key` anyway: Keep anyway on a song's row, Keep these anyway on a
    /// hearted album's. Each hold of the row they wait in that offers it is saved with their request
    /// before anything else, and then carried out: a held album track's file lands for everyone who
    /// holds it (the files are one set), and a song keeps only this person's own heard audio. The
    /// one action behind both the apps' call and the dashboard's button.
    pub fn keep_anyway(self: &Arc<Self>, key: &str, user: &str) -> KeepAnyway {
        let user = user.trim();
        let Some(holds) = self.extras.holds.clone() else {
            return KeepAnyway::NothingHeld;
        };
        let records = self.records_of_row(key);
        if records.is_empty() {
            return KeepAnyway::NothingHeld;
        }
        if user.is_empty() || !records.iter().any(|record| holds_it(record, user)) {
            return KeepAnyway::NotAHolder;
        }
        let mut saved = Vec::new();
        for record in records.iter().filter(|record| keepable_by(record, user)) {
            let kept = holds.update(&record.key(), |kept| {
                if !asked(kept, user) {
                    kept.keep_requested.push(user.to_string());
                }
            });
            if kept.is_some() {
                saved.push(record.key());
            }
        }
        if saved.is_empty() {
            return KeepAnyway::NothingWaiting;
        }
        info!("{user} keeps {} anyway: {}", row_key(key), saved.join(", "));
        self.keep_saved(saved);
        KeepAnyway::Keeping
    }

    /// Carries out the keeps saved in these holds, one hold after another.
    pub(crate) fn keep_saved(self: &Arc<Self>, keys: Vec<String>) {
        let coordinator = Arc::clone(self);
        self.spawn_chain_root(Vec::new(), Vec::new(), move |mut unlocked| async move {
            coordinator.finish_keeps_unlocked(&mut unlocked, keys).await
        });
    }

    /// [`Self::keep_saved`], run to its end here.
    pub(crate) async fn finish_keeps(&self, keys: Vec<String>) {
        self.run_in_root(move |me, mut unlocked| async move {
            me.finish_keeps_unlocked(&mut unlocked, keys).await;
        })
        .await;
    }

    pub(crate) async fn finish_keeps_unlocked(&self, unlocked: &mut Unlocked, keys: Vec<String>) {
        for key in keys {
            self.keeps_after_unlocked(unlocked, &key, &[]).await;
        }
    }

    /// Carries out every keep saved in the hold `key` that `done` does not name, until none is
    /// left. Nothing while the hold runs again: that pass carries them out when it ends. A wake of
    /// the hold that came while the keeps were carried out runs it now, and that run carries out
    /// any keep still saved.
    pub(crate) async fn keeps_after_unlocked(&self, unlocked: &mut Unlocked, key: &str, done: &[String]) {
        let Some(holds) = self.extras.holds.clone() else {
            return;
        };
        let mut done = done.to_vec();
        loop {
            let Some(record) = holds.get(key) else {
                return;
            };
            let fresh: Vec<String> = record
                .keep_requested
                .iter()
                .filter(|user| !done.iter().any(|known| eq_ignore_case(known.trim(), user.trim())))
                .cloned()
                .collect();
            if fresh.is_empty() || !self.resuming.lock().insert(key.to_string()) {
                return;
            }
            self.note_claim(key);
            self.carry_out_unlocked(unlocked, &record, &fresh).await;
            self.release_run(key);
            if self.again.lock().contains(key) {
                debug!("Held {key} was woken while a keep was carried out; it runs now");
                if let Some(me) = self.me.upgrade() {
                    me.resume_held(key);
                }
                return;
            }
            done.extend(fresh);
        }
    }

    /// The keeps saved in `record`, carried out before it runs again: what is left of it for the
    /// people who did not ask to keep it, or None when nobody is.
    pub(crate) async fn keeps_first_unlocked(
        &self,
        unlocked: &mut Unlocked,
        record: &HeldAcquisition,
    ) -> Option<HeldAcquisition> {
        if record.keep_requested.is_empty() {
            return Some(record.clone());
        }
        self.carry_out_unlocked(unlocked, record, &record.keep_requested)
            .await;
        let mut rest = self.extras.holds.as_ref()?.get(&record.key())?;
        let waiting_to_keep = rest.clone();
        rest.holders
            .retain(|holder| !asked(&waiting_to_keep, &holder.user));
        (!rest.holders.is_empty()).then_some(rest)
    }

    /// One hold's keeps: its held files when any is left, landed for each asker on their own,
    /// else each asker's own heard audio.
    async fn carry_out_unlocked(&self, unlocked: &mut Unlocked, record: &HeldAcquisition, users: &[String]) {
        let told = match self.extras.holds.as_ref() {
            Some(holds) => holds.tell_async(record).await,
            None => Vec::new(),
        };
        if !told.iter().any(|(_, judged)| judged.state == FileState::Present)
            && told
                .iter()
                .any(|(_, judged)| judged.state == FileState::CannotTell)
        {
            // Its files' folder cannot be read now: the keeps wait, their requests kept, and run once it is back.
            info!(
                "The keeps of {} wait for its download folder to come back",
                record.key()
            );
            self.park_for_folder(record);
            return;
        }
        if told.iter().any(|(_, judged)| judged.state == FileState::Present) {
            for user in users {
                let current = self
                    .extras
                    .holds
                    .as_ref()
                    .and_then(|holds| holds.get(&record.key()));
                let Some(current) = current else {
                    return;
                };
                // The library keeps a copy kept anyway for this person: their keep landed before
                // Octo stopped, while others still hold the files, and only their place in the
                // hold was left to end.
                if self.kept_before_unlocked(unlocked, &current, user).await {
                    info!(
                        "The keep of {} for {user} landed before; they leave its hold",
                        record.key()
                    );
                    self.ended_as_kept_unlocked(unlocked, &current, user).await;
                    continue;
                }
                self.keep_held_files_unlocked(unlocked, &current, user).await;
            }
            return;
        }
        for user in users {
            // Its files are gone and the library keeps a copy kept anyway for this person: their
            // keep landed before Octo stopped, and only their place in the hold was left to end.
            if !record.held_files.is_empty() && self.kept_before_unlocked(unlocked, record, user).await {
                info!(
                    "The keep of {} for {user} landed before; they leave its hold",
                    record.key()
                );
                self.ended_as_kept_unlocked(unlocked, record, user).await;
                continue;
            }
            self.keep_heard_audio_unlocked(unlocked, record, user).await;
        }
    }

    /// Whether the library keeps a file of the song of `record` kept anyway, unproven, for `user`:
    /// their own keep, never another copy of the song or anyone else's. Awaits the initial
    /// mappings load (never stalling on a failed load) so a keep is not landed twice.
    pub(super) async fn kept_before_unlocked(
        &self,
        unlocked: &mut Unlocked,
        record: &HeldAcquisition,
        user: &str,
    ) -> bool {
        let Some(library) = &self.extras.library else {
            return false;
        };
        let _ = library.await_loaded(unlocked).await;
        library.get_mappings().await.iter().any(|mapping| {
            eq_ignore_case(&mapping.external_provider, &record.provider)
                && mapping.external_id == record.external_id
                && mapping.kept_unproven()
                && mapping.heart.as_ref().is_some_and(|heart| heart.is_for(user))
        })
    }

    /// `user`'s keep of `record` landed before: they leave the hold as their keep's landing would
    /// have left it, and a hold nobody is left in ends.
    async fn ended_as_kept_unlocked(&self, unlocked: &mut Unlocked, record: &HeldAcquisition, user: &str) {
        let current = self
            .extras
            .holds
            .as_ref()
            .and_then(|holds| holds.get(&record.key()))
            .unwrap_or_else(|| record.clone());
        match current
            .holders
            .iter()
            .find(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
        {
            Some(holder) => {
                self.leave_after_keep_unlocked(unlocked, &current, holder, None)
                    .await;
            }
            None => {
                if let Some(holds) = &self.extras.holds {
                    holds.update(&record.key(), |kept| {
                        kept.keep_requested
                            .retain(|asker| !eq_ignore_case(asker.trim(), user.trim()))
                    });
                }
            }
        }
    }

    /// A hold's file lands as it is for `user` alone: into their own library, counted as theirs by
    /// no proof (nothing heard is read), and they leave the hold. Anyone else in the hold keeps
    /// waiting with the held files, so while someone else is left `user` lands a copy of them; the
    /// last one lands the files themselves. A keep that cannot land clears this person's request,
    /// so their row offers it again; a hold with no file left ends.
    async fn keep_held_files_unlocked(&self, unlocked: &mut Unlocked, record: &HeldAcquisition, user: &str) {
        let Some(holds) = self.extras.holds.clone() else {
            return;
        };
        let user = user.trim();
        let Some(holder) = record
            .holders
            .iter()
            .find(|holder| eq_ignore_case(holder.user.trim(), user))
            .cloned()
        else {
            holds.update(&record.key(), |kept| {
                kept.keep_requested
                    .retain(|asker| !eq_ignore_case(asker.trim(), user))
            });
            return;
        };
        let key = record.key();
        let origin = record.origin();
        let target = match self.target_for(user) {
            HeartTarget::Library(target) => target,
            // Their music may not be fetched now: nothing is kept, their place stays, and the row
            // offers the keep again.
            HeartTarget::Refused(until) => {
                info!("The keep of {key} for {user} waits: Octo is waiting until {until}");
                if let Some(still) = holds.update(&key, |kept| {
                    kept.keep_requested
                        .retain(|asker| !eq_ignore_case(asker.trim(), user))
                }) {
                    self.show_hold(still);
                }
                return;
            }
        };
        let gate = HeartGate {
            user: user.to_string(),
            origin,
            r: record.album_track.as_ref().map(|track| track.r.clone()),
            heard: None,
            heard_seconds: None,
            expected_seconds: ExpectedSeconds::None,
            legacy_heard_seconds: None,
            keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
            reading: HeardReading::NotHeard,
        };
        for attempt in 0..2 {
            let current = holds.get(&key).unwrap_or_else(|| record.clone());
            let told = holds.tell_async(&current).await;
            let files: Vec<String> = told
                .iter()
                .filter(|(_, judged)| judged.state == FileState::Present)
                .map(|(file, _)| file.clone())
                .collect();
            if files.is_empty()
                && told
                    .iter()
                    .any(|(_, judged)| judged.state == FileState::CannotTell)
            {
                // Its files' folder cannot be read now: the keep waits, its request kept.
                info!("The keep of {key} for {user} waits for its download folder to come back");
                self.park_for_folder(record);
                return;
            }
            if files.is_empty() {
                info!("Held {key} has no file left to keep; it ends");
                let gone: Vec<String> = told.into_iter().map(|(file, _)| file).collect();
                self.end_kept(record, &gone);
                return;
            }
            let others = current
                .holders
                .iter()
                .any(|other| !eq_ignore_case(other.user.trim(), user));
            let handed = if others {
                match self.copies_for_unlocked(unlocked, &files, user).await {
                    Ok(copies) => copies,
                    Err(e) => {
                        warn!("The keep of {key} for {user} could not copy its files: {e}");
                        break;
                    }
                }
            } else {
                files
            };
            let (completion, joined) = self.direct_queue.enqueue_keeping(
                origin,
                vec![gate.clone()],
                handed.clone(),
                &target,
                &record.provider,
                &record.external_id,
                Some(DownloadSource::Soulseek),
                Some(user),
            );
            let landed = match self.wait_completion_unlocked(unlocked, &completion, None).await {
                ChainWait::Outcome(outcome) => outcome,
                ChainWait::TakenBack | ChainWait::Cancelled => {
                    if others {
                        self.remove_copies_unlocked(unlocked, &handed).await;
                    }
                    return;
                }
            };
            // The copies the keep did not land go: a failed keep's, or every one of them when the
            // person's own check passed a file that landed for someone else first.
            if others {
                self.remove_copies_unlocked(unlocked, &handed).await;
            }
            match landed {
                Ok(path) => {
                    info!("Held {key} is kept anyway for {user}: {path}");
                    self.leave_after_keep_unlocked(unlocked, record, &holder, None)
                        .await;
                    return;
                }
                Err(failure) if is_gate_cancelled(&failure) => {
                    return;
                }
                // The download's held files could not be told: the keep waits for their folder, its request kept.
                Err(failure)
                    if failure
                        .downcast_ref::<AcquisitionHeld>()
                        .is_some_and(AcquisitionHeld::waits_for_folder) =>
                {
                    info!("The keep of {key} for {user} waits for its download folder to come back");
                    self.park_for_folder(record);
                    return;
                }
                // It joined a download already running for the song, which is not a keep: the
                // keep runs again on its own.
                Err(failure) if joined && attempt == 0 => {
                    debug!("The keep of {key} joined another download ({failure}); it runs again");
                }
                Err(failure) if fatal_storage_message(&failure).is_some() => {
                    let msg = fatal_storage_message(&failure).expect("checked above");
                    warn!("The keep of {key} failed due to storage error: {failure}");
                    if let Some(still) = holds.update(&key, |kept| {
                        kept.keep_requested
                            .retain(|asker| !eq_ignore_case(asker.trim(), user))
                    }) {
                        self.hold_row_saying(&still, &msg);
                    }
                    return;
                }
                Err(failure) => {
                    warn!("The keep of {key} could not land its file: {failure}");
                    break;
                }
            }
        }
        // Not kept: this person's request is cleared, and the row offers the keep again.
        if let Some(still) = holds.update(&key, |kept| {
            kept.keep_requested
                .retain(|asker| !eq_ignore_case(asker.trim(), user))
        }) {
            self.hold_row_for(&still);
        }
    }

    /// A hold with no file left to keep ends, and an album track's album row is counted again; a
    /// held album track goes on as the song's own hold for anyone in it by their heart of the song.
    /// The song's row lets go, or is held again for another hold of the song still waiting.
    /// `gone`: the held files the async caller told gone.
    fn end_kept(&self, record: &HeldAcquisition, gone: &[String]) {
        if record.album_track.is_some() {
            self.album_track_over(record, &[], true, Some(HELD_FILE_GONE), gone);
            return;
        }
        let Some(holds) = self.extras.holds.clone() else {
            return;
        };
        holds.release(&record.key());
        for holder in &record.holders {
            self.let_go_of_copies(&record.provider, &record.external_id, holder);
        }
        let song = track_base_key(&record.provider, &record.external_id);
        match holds.records_for(&song).into_iter().next() {
            Some(still) => self.hold_row_for(&still),
            None => {
                if let Some(tracker) = self.tracker() {
                    tracker.release_row(&record.provider, &record.external_id, &holds);
                }
            }
        }
    }

    /// `user` keeps their own heard audio of a held song: the whole copy of the very stream that
    /// played (or the very copy fetched ahead that played), nothing else. Kept, they leave the
    /// hold and the others stay; with YouTube not answering for the heard video, the request waits
    /// in a hold of its own for the shim's rounds; with the video gone, their heart ends.
    async fn keep_heard_audio_unlocked(&self, unlocked: &mut Unlocked, record: &HeldAcquisition, user: &str) {
        let Some(holds) = self.extras.holds.clone() else {
            return;
        };
        let key = record.key();
        let Some(holder) = record
            .holders
            .iter()
            .find(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
            .cloned()
        else {
            holds.update(&key, |kept| {
                kept.keep_requested
                    .retain(|asker| !eq_ignore_case(asker.trim(), user.trim()))
            });
            return;
        };
        if holder.heard.is_none() {
            info!("{user} asked to keep {key}, and nothing they heard of it is known");
            self.heard_gone_unlocked(unlocked, record, &holder).await;
            return;
        }
        let origin = record.origin();
        let target = match self.target_for(&holder.user) {
            HeartTarget::Library(target) => target,
            // Their music may not be fetched now: nothing is kept, their place stays, and the row
            // offers the keep again.
            HeartTarget::Refused(until) => {
                info!("The keep of {key} for {user} waits: Octo is waiting until {until}");
                if let Some(still) = holds.update(&key, |kept| {
                    kept.keep_requested
                        .retain(|asker| !eq_ignore_case(asker.trim(), user.trim()))
                }) {
                    self.show_hold(still);
                }
                return;
            }
        };
        let gate = HeartGate {
            user: holder.user.trim().to_string(),
            origin,
            r: record.album_track.as_ref().map(|track| track.r.clone()),
            heard: holder.heard.clone(),
            // The heard audio's own length: its record's, else the length the song knows for the
            // heard video.
            heard_seconds: recorded_seconds(
                self.extras.id_registry.as_deref(),
                &record.external_id,
                holder.heard.as_ref(),
            ),
            expected_seconds: ExpectedSeconds::None,
            legacy_heard_seconds: None,
            keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
            reading: HeardReading::OnlyHeardOrMaster,
        };
        for attempt in 0..2 {
            let (completion, joined) = self.direct_queue.enqueue_keeping(
                origin,
                vec![gate.clone()],
                Vec::new(),
                &target,
                &record.provider,
                &record.external_id,
                Some(DownloadSource::YouTube),
                Some(holder.user.trim()),
            );
            let outcome = match self.wait_completion_unlocked(unlocked, &completion, None).await {
                ChainWait::Outcome(outcome) => outcome,
                ChainWait::TakenBack | ChainWait::Cancelled => return,
            };
            match outcome {
                Ok(path) => {
                    self.kept_heard_unlocked(unlocked, record, &holder, &path).await;
                    return;
                }
                Err(failure) if is_gate_cancelled(&failure) => {
                    return;
                }
                Err(failure)
                    if failure.downcast_ref::<AcquisitionHeld>().is_some_and(|held| {
                        held.waiting_for == WaitingFor::Shim
                            && (held.line == KEEP_WAITS_FOR_YOUTUBE
                                || held.line == KEEP_WAITS_FOR_YOUTUBE_BY_OCTO)
                    }) =>
                {
                    self.keep_waits_for_youtube(record, &holder);
                    return;
                }
                // The song plays another video than the one Octo made its record of: the keep is
                // let go, and the row offers it again once that video is checked.
                Err(failure)
                    if failure
                        .downcast_ref::<AcquisitionHeld>()
                        .is_some_and(|held| held.line == VIDEO_CHANGED) =>
                {
                    info!("The song of {key} plays another video now; the keep of {user} is let go");
                    if let Some(still) = holds.update(&key, |kept| {
                        kept.keep_requested
                            .retain(|asker| !eq_ignore_case(asker.trim(), user.trim()))
                    }) {
                        self.hold_row_for(&still);
                    }
                    return;
                }
                Err(failure) if joined && attempt == 0 => {
                    debug!("The keep of {key} for {user} joined another download ({failure}); it runs again");
                }
                Err(failure) if fatal_storage_message(&failure).is_some() => {
                    let msg = fatal_storage_message(&failure).expect("checked above");
                    warn!("The keep of {key} for {user} failed due to storage error: {failure}");
                    if let Some(still) = holds.update(&key, |kept| {
                        kept.keep_requested
                            .retain(|asker| !eq_ignore_case(asker.trim(), user.trim()))
                    }) {
                        self.hold_row_saying(&still, &msg);
                    }
                    return;
                }
                Err(failure) => {
                    info!("The audio {user} heard of {key} cannot be had: {failure}");
                    self.heard_gone_unlocked(unlocked, record, &holder).await;
                    return;
                }
            }
        }
    }

    /// `holder`'s heard audio was kept: they leave the hold, which stays for whoever else waits in
    /// it, its row held again for them.
    async fn kept_heard_unlocked(
        &self,
        unlocked: &mut Unlocked,
        record: &HeldAcquisition,
        holder: &Holder,
        path: &str,
    ) {
        info!(
            "{} kept the version they heard of {}: {path}",
            holder.user,
            record.key()
        );
        self.leave_after_keep_unlocked(unlocked, record, holder, None)
            .await;
    }

    /// `holder` leaves the hold their keep was asked in; when nobody is left it ends, and an album
    /// track's album row is counted again. While another hold of the song waits (this one, or one
    /// for something else), the song's row is held again for it, with `ended` in its log; once
    /// nothing of the song is held, the row says `ended`.
    async fn leave_after_keep_unlocked(
        &self,
        unlocked: &mut Unlocked,
        record: &HeldAcquisition,
        holder: &Holder,
        ended: Option<&str>,
    ) {
        let Some(holds) = self.extras.holds.clone() else {
            return;
        };
        let files = holds
            .get(&record.key())
            .map_or_else(|| record.held_files.clone(), |current| current.held_files);
        let left = holds.release_holder(&record.key(), &holder.user);
        self.let_go_of_copies(&record.provider, &record.external_id, holder);
        if left.is_none() {
            // Nobody waits in the hold any more: what it held goes with it.
            for file in &files {
                match self.remove_gated_file(unlocked, Path::new(file)).await {
                    Ok(()) => debug!("Deleted the held {file}: nobody waits for it"),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => warn!("Could not delete the held {file}: {e}"),
                }
            }
            if record.album_track.is_some() {
                self.end_album_track(record);
            }
        }
        let song = track_base_key(&record.provider, &record.external_id);
        let waiting = left.or_else(|| holds.records_for(&song).into_iter().next());
        let Some(tracker) = self.tracker() else {
            return;
        };
        match waiting {
            Some(still) => {
                self.hold_row_for(&still);
                if let Some(line) = ended {
                    tracker.log(
                        &record.provider,
                        &record.external_id,
                        crate::services::common::acquisition_tracker::acquisition_event_kinds::NOTE,
                        line,
                        None,
                    );
                }
            }
            None => {
                tracker.release_row(&record.provider, &record.external_id, &holds);
                if let Some(line) = ended {
                    // Only the wants nothing else fetches for end with the keep's line.
                    self.fail_unheld_row(&record.provider, &record.external_id, line);
                }
            }
        }
    }

    /// The heard video does not answer now: `holder` waits in a hold for the shim with their keep
    /// saved there, so the round that finds the video answering keeps it.
    fn keep_waits_for_youtube(&self, record: &HeldAcquisition, holder: &Holder) {
        let Some(holds) = self.extras.holds.clone() else {
            return;
        };
        let user = holder.user.trim();
        info!(
            "YouTube does not answer for what {user} heard of {}; the keep waits for it",
            record.key()
        );
        let line = if holder.heard.as_ref().is_some_and(|heard| heard.server_made) {
            KEEP_WAITS_FOR_YOUTUBE_BY_OCTO
        } else {
            KEEP_WAITS_FOR_YOUTUBE
        };
        self.file_hold(
            &record.provider,
            &record.external_id,
            Some(user),
            record.origin(),
            WaitingFor::Shim,
            vec![holder.clone()],
            line,
            None,
            None,
            &mut Vec::new(),
        );
        let waiting = HeldAcquisition {
            kind: HeldKind::Track,
            provider: record.provider.clone(),
            external_id: record.external_id.clone(),
            waiting_for: Some(WaitingFor::Shim),
            ..Default::default()
        }
        .key();
        let filed = holds.update(&waiting, |kept| {
            if !asked(kept, user) {
                kept.keep_requested.push(user.to_string());
            }
        });
        if filed.is_none() {
            // Nothing of this origin waits for the shim: the keep is let go, and the row offers it
            // again.
            holds.update(&record.key(), |kept| {
                kept.keep_requested
                    .retain(|asker| !eq_ignore_case(asker.trim(), user))
            });
            return;
        }
        if waiting != record.key() && holds.release_holder(&record.key(), user).is_none() {
            debug!("{} ends: its last holder waits for the shim", record.key());
        }
    }

    /// The audio `holder` heard cannot be had: their heart of the song ends with the plain line.
    async fn heard_gone_unlocked(&self, unlocked: &mut Unlocked, record: &HeldAcquisition, holder: &Holder) {
        info!(
            "The version {} heard of {} is gone; their heart ends",
            holder.user,
            record.key()
        );
        let line = if holder.heard.as_ref().is_some_and(|heard| heard.server_made) {
            HEARD_GONE_BY_OCTO
        } else {
            HEARD_GONE
        };
        self.leave_after_keep_unlocked(unlocked, record, holder, Some(line))
            .await;
    }

    /// Copies a hold's files for one person's keep, beside them in a folder of that person's own,
    /// routing gated-root paths through `gated_fs` under an outer loop and external paths through
    /// `gate::unrooted`.
    pub(super) async fn copies_for_unlocked(
        &self,
        unlocked: &mut Unlocked,
        files: &[String],
        user: &str,
    ) -> std::io::Result<Vec<String>> {
        let folder_name = kept_for_folder(user);
        let mut plan: Vec<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> =
            Vec::with_capacity(files.len());
        for file in files {
            let source = Path::new(file);
            let (Some(parent), Some(name)) = (source.parent(), source.file_name()) else {
                return Err(std::io::Error::other(format!("{file} names no file")));
            };
            let folder = parent.join(&folder_name);
            let copy = folder.join(name);
            plan.push((source.to_path_buf(), folder, copy));
        }

        if let Some(parts) = self.direct_queue.gate_parts() {
            let mut targets = TargetSet::empty();
            for (src, _, dst) in &plan {
                if let Some(t) = parts.gate.root_of(src) {
                    targets.insert(t);
                }
                if let Some(t) = parts.gate.root_of(dst) {
                    targets.insert(t);
                }
            }
            if !targets.is_empty() {
                return match parts
                    .gate
                    .outer_loop(
                        unlocked,
                        targets,
                        &GateCancel::none(),
                        &mut (),
                        |_locks, passes, ()| {
                            let plan = plan.clone();
                            Box::pin(async move {
                                let mut receipts = Vec::new();
                                let mut out = Vec::with_capacity(plan.len());
                                for (src, folder, dst) in &plan {
                                    match gated_fs::create_dir_all(passes, folder) {
                                        Ok(made_dirs) => receipts.extend(made_dirs),
                                        Err(err) => {
                                            for made in receipts.iter().rev() {
                                                let _ = gated_fs::undo_create(made);
                                            }
                                            return Err(Exit::from(err));
                                        }
                                    }
                                    match gated_fs::copy(passes, src, dst) {
                                        Ok((_, made_file)) => {
                                            receipts.push(made_file);
                                            out.push(dst.to_string_lossy().into_owned());
                                        }
                                        Err(err) => {
                                            for made in receipts.iter().rev() {
                                                let _ = gated_fs::undo_create(made);
                                            }
                                            return Err(Exit::from(err));
                                        }
                                    }
                                }
                                Ok(out)
                            })
                        },
                    )
                    .await
                {
                    LoopOutcome::Done(copies) => Ok(copies),
                    LoopOutcome::JudgedError(err) => Err(std::io::Error::other(err.to_string())),
                    LoopOutcome::GateClosed(wait) => Err(std::io::Error::other(wait.line)),
                    LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                        Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "canceled"))
                    }
                };
            }
        }

        let mut copies = Vec::with_capacity(plan.len());
        for (src, folder, dst) in &plan {
            let _allow_src = UNROOTED.allow(src);
            let _allow_folder = UNROOTED.allow(folder);
            let _allow_dst = UNROOTED.allow(dst);
            let folder_c = folder.clone();
            let src_c = src.clone();
            let dst_c = dst.clone();
            let res = tokio::task::spawn_blocking(move || {
                gated_fs::unrooted_create_dir_all(&folder_c)?;
                gated_fs::unrooted_copy(&src_c, &dst_c)?;
                Ok::<(), crate::services::gate::GatedFsError>(())
            })
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))
            .and_then(|inner| inner.map_err(|err| std::io::Error::other(err.to_string())));
            if let Err(err) = res {
                self.remove_copies_unlocked(unlocked, &copies).await;
                return Err(err);
            }
            copies.push(dst.to_string_lossy().into_owned());
        }
        Ok(copies)
    }

    /// Deletes the copies a keep could not land, and their folder once it is empty, routing
    /// through `gated_fs` when under a gated root and `gate::unrooted` otherwise.
    pub(super) async fn remove_copies_unlocked(&self, unlocked: &mut Unlocked, copies: &[String]) {
        for copy in copies {
            let path = Path::new(copy);
            if let Some(parts) = self.direct_queue.gate_parts()
                && let Some(target) = parts.gate.root_of(path)
            {
                let file_path = path.to_path_buf();
                let folder_path = path.parent().map(Path::to_path_buf);
                let _ = parts
                    .gate
                    .outer_loop(
                        unlocked,
                        TargetSet::single(target),
                        &GateCancel::none(),
                        &mut (),
                        |_locks, passes, ()| {
                            let file_path = file_path.clone();
                            let folder_path = folder_path.clone();
                            Box::pin(async move {
                                let _ = gated_fs::remove_file(passes, &file_path);
                                if let Some(folder) = &folder_path {
                                    let _ = gated_fs::remove_dir(passes, folder);
                                }
                                Ok(())
                            })
                        },
                    )
                    .await;
                continue;
            }
            let _allow_file = UNROOTED.allow(path);
            let _ = gate::unrooted(path, |p| std::fs::remove_file(p)).await;
            if let Some(folder) = path.parent() {
                let _allow_dir = UNROOTED.allow(folder);
                let _ = gate::unrooted(folder, |p| std::fs::remove_dir(p)).await;
            }
        }
    }
}

/// The folder of `user`'s keep copies: named by a hash of who they are (ignoring case), so no two
/// people share one and no name shows in it.
fn kept_for_folder(user: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(octo_core::common::dotnet::to_lower_invariant(user.trim()).as_bytes());
    let hex: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    format!("{KEPT_FOR_PREFIX}{hex}")
}

/// Copies of a hold's files for one person's keep, beside them in a folder of that person's own,
/// used by unit tests asserting folder-naming invariants.
#[cfg(test)]
fn copies_for(files: &[String], user: &str) -> std::io::Result<Vec<String>> {
    let folder_name = kept_for_folder(user);
    let mut copies = Vec::new();
    for file in files {
        let source = Path::new(file);
        let (Some(parent), Some(name)) = (source.parent(), source.file_name()) else {
            return Err(std::io::Error::other(format!("{file} names no file")));
        };
        let folder = parent.join(&folder_name);
        let copy = folder.join(name);
        std::fs::create_dir_all(&folder)?;
        std::fs::copy(source, &copy)?;
        copies.push(copy.to_string_lossy().into_owned());
    }
    Ok(copies)
}

#[cfg(test)]
#[path = "heart_keep_anyway_tests.rs"]
mod tests;
