//! Octo Connect: a person sees their own devices that have Octo open, controls one from
//! another, moves playback between them, and picks up where another of their devices left off
//! (`/rest/octoConnect*`).

pub mod hub;
pub mod place;
pub mod types;

#[cfg(test)]
mod place_tests;
#[cfg(test)]
mod tests;

pub use hub::{
    AckOutcome, ConnectError, ConnectHub, ConnectSession, HubClock, OpenRefusal, ResumeOutcome, Rows,
    Subscription, wall_clock,
};
pub use place::{MemoryPlaceStore, PlaceOp, PlaceStore, SqlitePlaceStore, StoredPlace};
