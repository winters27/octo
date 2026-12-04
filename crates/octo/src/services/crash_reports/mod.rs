//! Crash reports: the store of what the apps upload, the issue draft made from a group, and the
//! folder and name scrubbing only the server can do.

pub mod issue_draft;
pub mod model;
pub mod needles;
pub mod server_panic;
pub mod signature;
pub mod store;

#[cfg(test)]
mod issue_draft_tests;
#[cfg(test)]
mod model_tests;
#[cfg(test)]
mod needles_tests;
#[cfg(test)]
mod server_panic_tests;
#[cfg(test)]
mod signature_tests;
#[cfg(test)]
mod store_tests;
