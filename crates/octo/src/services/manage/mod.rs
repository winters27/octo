//! Manage: the library lists and edits an admin or listener works through, and the rules
//! language smart playlists share with them.

pub mod attention;
pub mod counts;
pub mod paging;
pub mod rules;
pub mod rules_sql;

pub mod errors;
#[cfg(test)]
mod paging_tests;
#[cfg(test)]
mod parity_tests;
#[cfg(test)]
mod rules_sql_tests;
#[cfg(test)]
mod rules_tests;
pub mod run_store;
pub mod selection;
pub mod service;
pub mod stage;
#[cfg(test)]
pub(crate) mod test_lib;

#[cfg(test)]
#[path = "run_store_tests.rs"]
mod run_store_tests;

pub mod bulk;
pub mod catalog;
pub mod smart;

#[cfg(test)]
#[path = "catalog_tests.rs"]
mod catalog_tests;
#[cfg(test)]
#[path = "stage_tests.rs"]
mod stage_tests;
#[cfg(test)]
#[allow(
    dead_code,
    reason = "shared by the Manage tests; not every test uses every helper"
)]
pub(crate) mod test_fixture;

pub mod edit_journal;
pub mod mem_room;
pub mod tag_write;

#[cfg(test)]
mod edit_journal_tests;
#[cfg(test)]
mod mem_room_tests;
#[cfg(test)]
mod tag_write_tests;

pub mod app_trash;
pub mod claims;
pub mod copies;
pub mod io;
pub mod ledger;
pub mod pool_trash;
pub mod remove;
pub mod runs;
pub mod worker;

#[cfg(test)]
mod app_trash_tests;
#[cfg(test)]
mod ledger_tests;
#[cfg(test)]
mod pool_trash_tests;
#[cfg(test)]
mod runs_tests;

pub mod inspect;
pub mod lookup;
pub mod merge;

#[cfg(test)]
mod inspect_tests;
#[cfg(test)]
mod merge_tests;

pub mod art;
pub mod artist_images;
pub mod candidates;
pub mod image_in;
pub mod item_pictures;

#[cfg(test)]
mod art_tests;
#[cfg(test)]
mod image_in_tests;

pub mod app_runs;

#[cfg(test)]
mod app_runs_tests;

pub mod wanted;
#[cfg(test)]
pub(crate) mod wanted_fake;
#[cfg(test)]
mod wanted_tests;

pub mod release_worker;
#[cfg(test)]
mod release_worker_tests;

pub mod wanted_live;
#[cfg(test)]
mod wanted_live_tests;

pub mod wanted_attention;
#[cfg(test)]
mod wanted_attention_tests;

pub mod wanted_hearts;
#[cfg(test)]
mod wanted_hearts_tests;
