//! Manage: the library lists and edits an admin or listener works through, and the rules
//! language smart playlists share with them.

pub mod counts;
pub mod paging;
pub mod rules;
pub mod rules_sql;

#[cfg(test)]
mod paging_tests;
#[cfg(test)]
mod parity_tests;
#[cfg(test)]
mod rules_sql_tests;
#[cfg(test)]
mod rules_tests;
#[cfg(test)]
pub(crate) mod test_lib;
