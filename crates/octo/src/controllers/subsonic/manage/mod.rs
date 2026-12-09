//! The Manage actions under `/rest`: `octoLibrary` (every person in Octo mode) and `octoManage`
//! (admins). Each action answers JSON when `f=json` and XML otherwise, and in Navidrome mode
//! answers "This needs Octo to run its own library".

use crate::http::routes::RouteSet;

mod art;
#[cfg(test)]
mod art_route_tests;
mod catalog;
pub mod common;
mod items;
mod runs;
mod stage;

#[cfg(test)]
#[path = "catalog_tests.rs"]
mod catalog_tests;
#[cfg(test)]
#[path = "common_tests.rs"]
mod common_tests;

pub fn routes() -> RouteSet {
    RouteSet::new()
        .merge(stage::routes())
        .merge(catalog::routes())
        .merge(runs::routes())
        .merge(items::routes())
        .merge(art::routes())
}
