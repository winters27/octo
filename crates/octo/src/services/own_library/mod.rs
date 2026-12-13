//! Octo's own library: the store's schema, the id rules over its rows, its meta values, and the
//! state and seams the scanner, ingest and the dashboard share.

pub mod adoption;
pub mod album_rule;
pub mod card;
pub mod carry;
pub mod clock;
pub mod cover;
pub mod cover_v;
pub mod disk_fs;
pub mod drain;
pub mod error;
#[cfg(test)]
mod extract_seam_tests;
pub mod facts_sql;
#[cfg(test)]
mod gate_hooks_tests;
#[cfg(test)]
mod golden_tests;
pub mod id_authority;
pub mod id_moves;
pub mod ingest;
pub mod kinds;
pub mod libraries;
#[cfg(test)]
pub mod mem_fs;
pub mod meta;
#[cfg(test)]
mod model_tests;
pub mod navidrome_walk;
pub mod pass_reports;
pub mod pending_move;
pub mod placement;
pub mod proof;
pub mod reconcile;
pub mod report;
#[cfg(test)]
mod report_tests;
pub mod reports;
pub mod root_change;
pub mod rows;
pub mod scan_follow;
pub mod scanner;
pub mod schema;
pub mod seam;
pub mod seam_types;
pub mod service;
pub mod skips;
pub mod state;
#[cfg(test)]
pub mod test_kit;
pub mod timer;
pub mod upkeep;
pub mod walk;
pub mod watcher;
pub mod witness_copy;
