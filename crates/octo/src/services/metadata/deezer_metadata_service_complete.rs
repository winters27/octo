//! An artist's whole album list for their page: Deezer's further pages of a long career, and the
//! albums Deezer's list is missing, from Apple's catalog. Neither is waited for here: a page shows
//! Deezer's first page at once, and the whole list on the next ask, kept as long as Deezer's own.

use chrono::Utc;
use futures::future::{BoxFuture, Shared};
use octo_core::metadata::apple_as_deezer::apple_id;
use octo_core::settings::ExplicitFilter;
use tracing::debug;

use super::{
    ARTIST_ALBUMS_LIMIT, AlbumHit, AskFor, Cached, DeezerMetadataService, PARTIAL_TTL, POSITIVE_TTL,
    fold_editions_preferring, in_generation, is_blank, sort_releases,
};
use crate::services::apple::AppleClass;
use crate::services::metadata::artist_releases::{missing_releases, one_of_each};
use crate::services::metadata::deezer_stand_in::Beside;

/// Pages of a long career the whole list reads: 500 releases.
const ARTIST_PAGES: i32 = 5;
/// Releases that weigh as one cache entry.
const RELEASES_PER_ENTRY: usize = 25;

/// An artist's whole list: known now, or on its way.
pub enum WholeList {
    Known(Vec<AlbumHit>),
    Coming(Shared<BoxFuture<'static, Vec<AlbumHit>>>),
}

impl DeezerMetadataService {
    /// Remembers that a Deezer artist and an Apple artist are one, as MusicBrainz links them.
    pub fn link_artists(&self, deezer_artist_id: &str, apple_artist_id: u64) {
        let Some(stand_in) = self.inner.http.stand_in() else {
            return;
        };
        if stand_in.proven_artist(deezer_artist_id) == Some(apple_artist_id) {
            return;
        }
        stand_in.link_artists(deezer_artist_id, apple_artist_id);
        for clean_only in [false, true] {
            let key = whole_key(deezer_artist_id, clean_only);
            self.inner.cache.forget(&in_generation(self.generation(), &key));
        }
    }

    /// The whole list of the artist whose page shows `listed` ([`Self::get_artist_albums`]). While
    /// Apple answers for Deezer the page is Apple's already, and nothing is added to it.
    pub fn whole_artist_list(&self, deezer_artist_id: &str, name: &str, listed: Vec<AlbumHit>) -> WholeList {
        if is_blank(deezer_artist_id) || apple_id(deezer_artist_id).is_some() || self.searches_stand_in() {
            return WholeList::Known(listed);
        }
        let generation = self.generation();
        let stand_in = self.inner.http.stand_in().cloned();
        let linked = stand_in
            .as_ref()
            .and_then(|stand_in| stand_in.proven_artist(deezer_artist_id));
        if listed.is_empty() && linked.is_none() {
            return WholeList::Known(listed);
        }
        let clean_only = self.inner.settings.current().subsonic.explicit_filter == ExplicitFilter::CleanOnly;
        let key = whole_key(deezer_artist_id, clean_only);
        if let Some(Cached::AlbumHits(whole)) = self.get_cached(&key) {
            return WholeList::Known(whole);
        }
        let longer = matches!(
            self.get_cached(&total_key(deezer_artist_id)),
            Some(Cached::Number(Some(total))) if total > ARTIST_ALBUMS_LIMIT
        );
        if stand_in.is_none() && !longer {
            return WholeList::Known(listed);
        }
        let (this, id, name) = (self.clone(), deezer_artist_id.to_string(), name.to_string());
        let flight = in_generation(generation, &key);
        WholeList::Coming(self.inner.whole_lists.run(&flight, async move {
            let pages = if longer { ARTIST_PAGES } else { 1 };
            let mut releases = this.get_artist_albums_on(&id, &name, longer, pages).await;
            let mut complete = !(longer && releases.is_empty()) && !this.stopped_short(&id, pages);
            if releases.is_empty() {
                releases = listed;
            }
            if let Some(stand_in) = stand_in {
                let purpose = AskFor {
                    class: AppleClass::Page,
                    background: true,
                };
                match stand_in.albums_beside(&id, &name, &releases, purpose).await {
                    Beside::NoAnswer => complete = false,
                    Beside::NobodyProven => {}
                    Beside::Releases(theirs) => {
                        let today = Utc::now().format("%Y-%m-%d").to_string();
                        let missing = missing_releases(&name, &releases, theirs, &today);
                        let (missing, answered) = stand_in
                            .settle_barcodes(missing, &releases, this.base(), purpose)
                            .await;
                        complete &= answered;
                        let added = one_of_each(&name, missing);
                        debug!(
                            "artist '{name}' ({id}): {} release(s) Deezer does not list, added from Apple's catalog",
                            added.len()
                        );
                        releases.extend(added.into_iter().map(|release| AlbumHit {
                            artist: name.clone(),
                            ..release.hit
                        }));
                    }
                }
            }
            let mut whole = fold_editions_preferring(releases, false, clean_only);
            sort_releases(&mut whole);
            let ttl = if complete { POSITIVE_TTL } else { PARTIAL_TTL };
            this.inner.cache.set(
                in_generation(generation, &key),
                Cached::AlbumHits(whole.clone()),
                1 + (whole.len() / RELEASES_PER_ENTRY) as u64,
                ttl,
            );
            whole
        }))
    }

    /// The whole list of an artist when it was already put together.
    pub fn known_whole_list(&self, deezer_artist_id: &str) -> Option<Vec<AlbumHit>> {
        let clean_only = self.inner.settings.current().subsonic.explicit_filter == ExplicitFilter::CleanOnly;
        match self.get_cached(&whole_key(deezer_artist_id, clean_only)) {
            Some(Cached::AlbumHits(whole)) => Some(whole),
            _ => None,
        }
    }

    fn stopped_short(&self, deezer_artist_id: &str, pages: i32) -> bool {
        self.get_cached(&short_key(deezer_artist_id, pages)).is_some()
    }
}

fn whole_key(deezer_artist_id: &str, clean_only: bool) -> String {
    format!(
        "arw|{deezer_artist_id}|{}",
        if clean_only { "clean" } else { "any" }
    )
}

/// Where an artist's release count, as the catalog gives it, is kept.
pub(super) fn total_key(deezer_artist_id: &str) -> String {
    format!("art|{deezer_artist_id}")
}

/// Where it is noted that a list of `pages` pages ended on one the catalog refused.
pub(super) fn short_key(deezer_artist_id: &str, pages: i32) -> String {
    format!("ars-short|{deezer_artist_id}|{pages}")
}

#[cfg(test)]
#[path = "deezer_metadata_service_complete_tests.rs"]
mod tests;
