#![no_std]
//! Closed state machine and in-memory ledger for library actions.
//!
//! This crate intentionally stays `no_std` with `alloc` and depends only on `octo-gate-ticket`,
//! so the action drivers thread cannot name filesystem, network, process or blocking OS APIs.

extern crate alloc;

pub mod busy;
pub mod driver;
pub mod ledger;
pub mod types;

pub use busy::BusyGuard;
pub use driver::{Driver, DriverParts};
pub use ledger::{Ledger, LedgerHandle, MAX_ENTRIES};
pub use types::{
    ACTION_STOPPED_LINE, AckAnswer, AckSend, AckWait, ActionAnswer, ActionEvent, ActionKey, ActionKind,
    Anomaly, Answer, AnywaySpec, ApplyOutcome, Asks, BUSY_LINE, BusyKey, DeniedPeer, DriverKey, DriverMsg,
    Edit, EditKind, EntryPatch, EntryState, EntryTarget, Facts, Finish, GuardId, GuardRow, LedgerEntry,
    LedgerKey, OpenKey, OpenResult, OpenRow, Outcome, OutcomeState, PICK_SUFFIX, PathMove, PauseWindow,
    Query, QueuedDownload, RecordEdit, RefuseOutcome, RerunAsked, RerunReply, Resolution, Root, SaveLink,
    Saved, Snapshot, SourceChoice, Step, Times, TouchKind, UNRECORDED_LINE, UNSAVED_AFTER_TOUCH_LINE,
    Verdict, VerdictGo, WorkerId, WorkerInput,
};
