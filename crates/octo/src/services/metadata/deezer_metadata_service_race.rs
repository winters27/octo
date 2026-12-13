//! The searches a person waits on, raced against Apple's catalog when Deezer goes quiet
//! mid-search (see `crate::services::metadata::deezer_race`). Only these two entries race:
//! identity work, top songs, browsing, For You and row lookups keep the plain calls.

use std::time::Duration;

use octo_core::common::dotnet;
use octo_core::common::dotnet::is_blank;
use serde_json::Value;

use super::{AlbumHit, ArtistHit, AskFor, Cached, DeezerMetadataService, album_hits, artist_hits};
use crate::services::metadata::artist_releases::{lacks_the_album, with_lacking_albums};
use crate::services::metadata::deezer_race::{Raced, race_with_apple};
use crate::services::metadata::deezer_stand_in::Question;

/// How long a search rests before Apple is asked for an album Deezer lacks: the next letter typed
/// ends the search before it.
const TYPING_PAUSE: Duration = Duration::from_millis(250);
/// The longest a search waits for that album, the pause included.
const LACKING_ALBUM_WAIT: Duration = Duration::from_millis(1400);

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
    /// [`Self::search_artists_raced`] is. Apple's albums come with no Deezer twin looked up. When
    /// Deezer answers but lists no album of the words searched, the albums Apple's catalog has of
    /// them lead the list.
    pub async fn search_albums_raced(&self, query: &str, limit: i32) -> Raced<Vec<AlbumHit>> {
        let mut found = self.album_search_raced(query, limit).await;
        if found.from_apple || self.searches_stand_in() || !lacks_the_album(query, &found.rows) {
            return found;
        }
        let asked = async {
            tokio::time::sleep(TYPING_PAUSE).await;
            let question = Question::Albums {
                q: query.to_string(),
                limit: u32::try_from(limit).unwrap_or(0),
                index: 0,
            };
            self.ask_apple_for(&question, AskFor::row()).await
        };
        let Ok(Some(doc)) = tokio::time::timeout(LACKING_ALBUM_WAIT, asked).await else {
            return found;
        };
        let lacking = album_hits(Some(&doc), false).unwrap_or_default();
        found.rows = with_lacking_albums(query, lacking, found.rows, limit);
        found
    }

    async fn album_search_raced(&self, query: &str, limit: i32) -> Raced<Vec<AlbumHit>> {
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
        self.ask_apple_for(question, AskFor::page()).await
    }

    async fn ask_apple_for(&self, question: &Question, purpose: AskFor) -> Option<Value> {
        let answer = self.inner.http.ask_apple(question, self.base(), purpose).await?;
        serde_json::from_slice::<Value>(&answer.body)
            .ok()
            .filter(|doc| doc.get("error").is_none())
    }
}
