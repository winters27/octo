//! The searches a person waits on, raced against Apple's catalog when Deezer goes quiet
//! mid-search (see `crate::services::metadata::deezer_race`). Only these two entries race:
//! identity work, top songs, browsing, For You and row lookups keep the plain calls.

use octo_core::common::dotnet;
use octo_core::common::dotnet::is_blank;
use serde_json::Value;

use super::{AlbumHit, ArtistHit, AskFor, Cached, DeezerMetadataService, album_hits, artist_hits};
use crate::services::metadata::deezer_race::{Raced, race_with_apple};
use crate::services::metadata::deezer_stand_in::Question;

impl DeezerMetadataService {
    /// [`Self::search_artists`] for a search a person is waiting on: when Deezer's answer has not
    /// come a head start after its request left, or it could not ask, Apple's catalog is asked
    /// for the artists too and the first usable answer is this one's. Apple's artists are for
    /// this answer only: they are never remembered, so Deezer's own answer (which the normal call
    /// still gets and caches) is what the next search reads.
    pub async fn search_artists_raced(&self, query: &str, limit: i32) -> Raced<Vec<ArtistHit>> {
        if is_blank(query) || limit <= 0 {
            return Raced::deezer(Vec::new());
        }
        let key = dotnet::to_lower_invariant(&format!("ars|{query}|{limit}"));
        if let Some(Cached::ArtistHits(cached)) = self.get_cached(&key) {
            return Raced::deezer(cached);
        }
        let watch = self
            .inner
            .http
            .watch_sent(&self.artist_search_url(query, limit), false);
        let normal = {
            let (this, query) = (self.clone(), query.to_string());
            async move { this.search_artists_checked(&query, limit, false).await }
        };
        let apple = {
            let this = self.clone();
            let question = Question::Artists {
                q: query.to_string(),
                limit: u32::try_from(limit).unwrap_or(0),
            };
            async move {
                let doc = this.ask_apple_for_rows(&question).await?;
                let hits = artist_hits(Some(&doc)).ok()?;
                (!hits.is_empty()).then_some(hits)
            }
        };
        race_with_apple(&self.inner.http, watch, normal, apple).await
    }

    /// [`Self::search_albums`] for a search a person is waiting on, raced as
    /// [`Self::search_artists_raced`] is. Apple's albums come with no Deezer twin looked up.
    pub async fn search_albums_raced(&self, query: &str, limit: i32) -> Raced<Vec<AlbumHit>> {
        if is_blank(query) || limit <= 0 {
            return Raced::deezer(Vec::new());
        }
        let key = dotnet::to_lower_invariant(&format!("as|{query}|{limit}|False"));
        if let Some(Cached::AlbumHits(cached)) = self.get_cached(&key) {
            return Raced::deezer(cached);
        }
        let watch = self
            .inner
            .http
            .watch_sent(&self.album_search_url(query, limit), false);
        let normal = {
            let (this, query) = (self.clone(), query.to_string());
            async move {
                this.search_albums_checked(&query, limit, false, AskFor::page())
                    .await
            }
        };
        let apple = {
            let this = self.clone();
            let question = Question::Albums {
                q: query.to_string(),
                limit: u32::try_from(limit).unwrap_or(0),
                index: 0,
            };
            async move {
                let doc = this.ask_apple_for_rows(&question).await?;
                let hits = album_hits(Some(&doc), false).ok()?;
                (!hits.is_empty()).then_some(hits)
            }
        };
        race_with_apple(&self.inner.http, watch, normal, apple).await
    }

    /// Apple's catalog's answer to a search, as the document Deezer would have sent, on the
    /// interactive lane; None when Apple did not answer.
    async fn ask_apple_for_rows(&self, question: &Question) -> Option<Value> {
        let answer = self
            .inner
            .http
            .ask_apple(question, self.base(), AskFor::page())
            .await?;
        serde_json::from_slice::<Value>(&answer.body)
            .ok()
            .filter(|doc| doc.get("error").is_none())
    }
}
