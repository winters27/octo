//! Octo Connect: a person sees their own devices that have Octo open, controls one from
//! another, and moves playback between them (`/rest/octoConnect*`).

pub mod hub;
pub mod types;

#[cfg(test)]
mod tests;

pub use hub::{AckOutcome, ConnectError, ConnectHub, ConnectSession, OpenRefusal, Subscription};
