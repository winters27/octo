#![no_std]
//! Closed state machine and in-memory ledger for library actions.
//!
//! This crate intentionally stays `no_std` with `alloc` and depends only on `octo-gate-ticket`,
//! so the action drivers thread cannot name filesystem, network, process or blocking OS APIs.

extern crate alloc;

pub mod types;

pub use types::{
    ACTION_STOPPED_LINE, AckAnswer, AckSend, AckWait, ActionAnswer, ActionEvent, ActionKey, ActionKind,
    Anomaly, AnywaySpec, ApplyOutcome, Asks, BusyKey, DeniedPeer, DriverKey, DriverMsg, Edit, EditKind,
    EntryPatch, EntryState, EntryTarget, Facts, Finish, GuardId, GuardRow, LedgerEntry, LedgerKey, OpenKey,
    OpenResult, OpenRow, Outcome, OutcomeState, PICK_SUFFIX, PathMove, PauseWindow, Query, QueuedDownload,
    RecordEdit, RefuseOutcome, RerunAsked, RerunReply, Resolution, Root, SaveLink, Saved, Snapshot,
    SourceChoice, Step, Times, TouchKind, Verdict, VerdictGo, WorkerId, WorkerInput,
};
