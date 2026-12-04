//! Octo's own library: the store's schema, the id rules over its rows, its meta values, and the
//! state and seams the scanner, ingest and the dashboard share.

pub mod clock;
pub mod disk_fs;
pub mod error;
pub mod facts_sql;
#[cfg(test)]
mod golden_tests;
pub mod id_authority;
pub mod kinds;
#[cfg(test)]
pub mod mem_fs;
pub mod meta;
#[cfg(test)]
mod model_tests;
pub mod proof;
pub mod reconcile;
pub mod rows;
pub mod scanner;
pub mod schema;
pub mod seam;
pub mod seam_types;
pub mod skips;
pub mod state;
#[cfg(test)]
pub mod test_kit;
pub mod timer;
pub mod walk;
pub mod watcher;
