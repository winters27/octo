//! The Soulseek hold resumer, a worker of the supervisor.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use octo_core::fingerprint::heart_gate::WaitingFor;
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::heart_acquisition_coordinator::{StartPhase, waits_for_a_person};
use super::{HeartAcquisitionCoordinator, HeldKind, SoulseekHoldStore};
use crate::services::prefetch::HeardSamples;

/// Picks up the held acquisitions a restart interrupted, and resumes a held one when what it
/// waits for arrives.
pub struct SoulseekHoldResumer {
    store: Arc<SoulseekHoldStore>,
    hearts: Arc<HeartAcquisitionCoordinator>,
    /// The heard samples: at start the holds take their copies again and the shim's holds wait
    /// for a round.
    heard: Option<Arc<HeardSamples>>,
    /// Whether Octo has no usable AcoustID account at start; None never takes that path.
    keyless: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl SoulseekHoldResumer {
    pub fn new(store: Arc<SoulseekHoldStore>, hearts: Arc<HeartAcquisitionCoordinator>) -> Self {
        SoulseekHoldResumer {
            store,
            hearts,
            heard: None,
            keyless: None,
        }
    }

    /// The same resumer, told whether the install is keyless when it starts.
    pub fn with_keyless_start(mut self, keyless: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.keyless = Some(keyless);
        self
    }

    /// The same resumer, with the heard samples' start work.
    pub fn with_heard(mut self, heard: Arc<HeardSamples>) -> Self {
        self.heard = Some(heard);
        self
    }

    /// Runs the held acquisition `key` again now: one acquisition, each other holder joining
    /// with their own gate.
    pub fn resume(self: &Arc<Self>, key: &str) {
        self.hearts.resume_held(key);
    }

    /// Runs again now every held acquisition that waits for `waiting_for`.
    pub fn resume_waiting(self: &Arc<Self>, waiting_for: WaitingFor) {
        for record in self
            .store
            .snapshot()
            .into_iter()
            .filter(|record| record.waiting_for == Some(waiting_for))
        {
            self.hearts.resume_held(&record.key());
        }
    }

    /// Starts every held chain again and finishes at once. A heart waiting out a Soulseek outage
    /// keeps its saved start, so its deadline stays; every other hold gets its downloads row back
    /// (held, with its line and its holders) and runs again. A keep a person asked for before the
    /// restart is carried out first. The holds a person waits on ("not yet proven" hearts and held
    /// album tracks) are then checked again once each, oldest first, one at a time, at the AcoustID
    /// lane's lowest place; files kept as heard are never checked at start. With no AcoustID
    /// account (`with_keyless_start`) the track holds waiting for AcoustID, for AcoustID being off,
    /// or not yet proven join that chain too: each runs once, oldest first, by the catalog's clip.
    pub async fn run(self: Arc<Self>, _stopping: CancellationToken) -> anyhow::Result<()> {
        // A hold parked because its held files could not be told runs again once they can. Set before the start
        // pass, so a hold parked in it has its wake.
        let hearts = Arc::downgrade(&self.hearts);
        self.store.set_wake(Arc::new(move |key: &str| {
            if let Some(hearts) = hearts.upgrade() {
                hearts.resume_held(key);
            }
        }));
        // Every live hold holds its heard copies again, and saved copy holds no hold names go;
        // a hold that waits on the shim joins the round queue instead of running now.
        if let Some(heard) = &self.heard {
            heard.rehold_copies();
            heard.rejoin_holds();
        }
        // The album hearts a restart interrupted start before any hold runs: a hold wakes the
        // heart of its album instead (nothing here runs a heart twice), and the members' hearts
        // wait for Family's places.
        self.hearts.start_album_hearts(StartPhase::Owners);
        let (held, mut runs) = self.hearts.resume_snapshot(&self.store);
        if !held.is_empty() {
            info!("Resuming {} held downloads after the restart", held.len());
        }
        // Each with since when it waits, so the chain below goes oldest first.
        let mut waiting_on_people: Vec<(DateTime<Utc>, String)> = Vec::new();
        // Keeps saved before the restart, of holds that wait for the shim's round or for a person.
        let mut keeps = Vec::new();
        let keyless = self.keyless.as_ref().is_some_and(|keyless| keyless());
        for entry in held {
            let keeping = !entry.keep_requested.is_empty();
            match (entry.waiting_for, entry.kind) {
                (None, HeldKind::Album) => self.hearts.resume_album(entry),
                // No AcoustID account: what waited for one is judged by the catalog's clip, once, in
                // the chain below, not run here as well.
                (
                    Some(WaitingFor::AcoustId | WaitingFor::AcoustIdOff | WaitingFor::NotYetProven),
                    HeldKind::Track,
                ) if keyless => {
                    self.hearts.hold_row_for(&entry);
                    if keeping {
                        keeps.push(entry.key());
                    }
                    waiting_on_people.push((entry.held_since_utc, entry.key()));
                }
                (None, HeldKind::Track) => {
                    let runs = runs.remove(&entry.key()).unwrap_or_default();
                    self.hearts.resume_track(entry, runs)
                }
                (Some(WaitingFor::Shim), _) if self.heard.is_some() => {
                    self.hearts.hold_row_for(&entry);
                    if keeping {
                        keeps.push(entry.key());
                    }
                }
                (Some(_), _) if waits_for_a_person(&entry) => {
                    self.hearts.hold_row_for(&entry);
                    if keeping {
                        keeps.push(entry.key());
                    }
                    waiting_on_people.push((entry.held_since_utc, entry.key()));
                }
                // It runs again now, its saved keeps first.
                (Some(_), _) => {
                    self.hearts.hold_row_for(&entry);
                    self.hearts.resume_held(&entry.key());
                }
            }
        }
        // Only the keyless chain is put oldest first; a keyed start keeps the order it always had.
        if keyless {
            waiting_on_people.sort_by_key(|(since, _)| *since);
        }
        let waiting_on_people: Vec<String> = waiting_on_people.into_iter().map(|(_, key)| key).collect();
        if !keeps.is_empty() || !waiting_on_people.is_empty() {
            let hearts = self.hearts.clone();
            let chain = hearts.clone();
            hearts.spawn_chain(Vec::new(), Vec::new(), async move {
                chain.finish_keeps(keeps).await;
                chain.recheck_at_start(waiting_on_people).await;
            });
        }
        // Octo's start is one of the shim's round events.
        if let Some(heard) = &self.heard {
            heard.shim_event();
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "soulseek_hold_resumer_tests.rs"]
mod tests;
