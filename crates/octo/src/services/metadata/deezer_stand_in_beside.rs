//! An artist's albums in Apple's catalog, read beside Deezer's list while Deezer is answering, for
//! the releases Deezer's list is missing. The Apple artist is one their releases prove (see
//! `artist_releases`) or one MusicBrainz links to the Deezer artist, never one a name picked.

use std::sync::Arc;

use futures::StreamExt;
use octo_core::metadata::apple_as_deezer::apple_id;
use octo_core::metadata::deezer_metadata_service::AlbumHit;
use serde_json::Value;

use super::{
    AskFor, DeezerStandIn, KEPT_FOR, Twin, album_by_barcode, is_same_record, key, key_text, without_tracks,
};
use crate::services::metadata::artist_releases::{
    AppleRelease, CERTAIN, PROVEN, apple_release, shared_releases,
};

/// Artists of one name whose albums are compared with Deezer's list.
const ARTISTS_COMPARED: usize = 4;
const BARCODES_AT_ONCE: usize = 4;

/// What Deezer holds under an Apple album's barcode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BarcodeAlbum {
    deezer_id: String,
    same_record: bool,
}

/// Apple's side of an artist's page.
pub(crate) enum Beside {
    /// Apple did not answer.
    NoAnswer,
    /// No Apple artist is proven to be this one.
    NobodyProven,
    Releases(Vec<AppleRelease>),
}

impl DeezerStandIn {
    /// Remembers that a Deezer artist and an Apple artist are one, as MusicBrainz links them.
    pub(crate) fn link_artists(&self, deezer_id: &str, apple: u64) {
        self.keep_proven(deezer_id, apple, self.reach.generation());
    }

    /// The Apple artist proven to be a Deezer artist, when one is known.
    pub(crate) fn proven_artist(&self, deezer_id: &str) -> Option<u64> {
        self.artist_ids
            .get(&key_text(self.reach.generation(), "proven", deezer_id))?
            .parse()
            .ok()
    }

    fn keep_proven(&self, deezer_id: &str, apple: u64, generation: u64) {
        for kind in ["proven", "d2a"] {
            self.artist_ids.set(
                key_text(generation, kind, deezer_id),
                apple.to_string(),
                1,
                KEPT_FOR,
            );
        }
        self.artist_ids
            .set(key(generation, "a2d", apple), deezer_id.to_string(), 1, KEPT_FOR);
    }

    /// The albums Apple lists for the Deezer artist `deezer_id`, whose own list is `listed`.
    pub(crate) async fn albums_beside(
        &self,
        deezer_id: &str,
        name: &str,
        listed: &[AlbumHit],
        purpose: AskFor,
    ) -> Beside {
        let generation = self.reach.generation();
        if let Some(apple) = self.proven_artist(deezer_id) {
            return match self.releases_of(apple, purpose, generation).await {
                Some(releases) => Beside::Releases(releases),
                None => Beside::NoAnswer,
            };
        }
        let Some(named) = self.exact_apple_artists(name, purpose.class).await else {
            return Beside::NoAnswer;
        };
        let mut best: Option<(u32, u64, Vec<AppleRelease>)> = None;
        for apple in named.into_iter().take(ARTISTS_COMPARED) {
            let Some(releases) = self.releases_of(apple, purpose, generation).await else {
                return Beside::NoAnswer;
            };
            let score = shared_releases(name, listed, &releases);
            if score >= PROVEN && best.as_ref().is_none_or(|(known, ..)| score > *known) {
                best = Some((score, apple, releases));
            }
            if score >= CERTAIN {
                break;
            }
        }
        match best {
            Some((_, apple, releases)) => {
                self.keep_proven(deezer_id, apple, generation);
                Beside::Releases(releases)
            }
            None => Beside::NobodyProven,
        }
    }

    async fn releases_of(&self, apple: u64, purpose: AskFor, generation: u64) -> Option<Vec<AppleRelease>> {
        let albums = self.artist_album_list(apple, purpose.class).await?;
        Some(
            albums
                .iter()
                .inspect(|album| self.seed("album", album, generation))
                .filter_map(|album| apple_release(album, apple))
                .collect(),
        )
    }

    /// `releases` checked against Deezer by the barcode their artwork names: one Deezer lists under
    /// another title (its id is among `listed`) goes, and one Deezer holds but leaves off the
    /// artist's list takes Deezer's id. One whose barcode went unanswered is left out, since it may
    /// be listed. Also whether every barcode was answered.
    pub(crate) async fn settle_barcodes(
        &self,
        releases: Vec<AppleRelease>,
        listed: &[AlbumHit],
        origin: &str,
        purpose: AskFor,
    ) -> (Vec<AppleRelease>, bool) {
        let generation = self.reach.generation();
        let kept = |release: &AppleRelease| {
            self.barcode_albums
                .get(&key_text(generation, "barcode", &release.hit.deezer_id))
        };
        let unasked: Vec<AppleRelease> = releases
            .iter()
            .filter(|release| !release.barcodes.is_empty() && kept(release).is_none())
            .cloned()
            .collect();
        let answers: Vec<bool> = futures::stream::iter(unasked.into_iter().map(|release| {
            let origin = origin.to_string();
            async move { self.ask_barcode(&release, &origin, purpose, generation).await }
        }))
        .buffer_unordered(BARCODES_AT_ONCE)
        .collect()
        .await;
        let whole = answers.into_iter().all(|answered| answered);

        let settled = releases
            .into_iter()
            .filter_map(|mut release| {
                if !release.barcodes.is_empty()
                    && let Some(album) = kept(&release)?
                {
                    if listed.iter().any(|hit| hit.deezer_id == album.deezer_id) {
                        return None;
                    }
                    if album.same_record {
                        release.hit.deezer_id = album.deezer_id;
                    }
                }
                Some(release)
            })
            .collect();
        (settled, whole)
    }

    async fn ask_barcode(
        &self,
        release: &AppleRelease,
        origin: &str,
        purpose: AskFor,
        generation: u64,
    ) -> bool {
        let door = self.door.get().cloned();
        let Some(found) = album_by_barcode(door, &release.barcodes, origin, purpose).await else {
            return false;
        };
        let Some(apple) = apple_id(&release.hit.deezer_id) else {
            return true;
        };
        let apple_album = self.seeds.get(&key(generation, "album", apple));
        let album = found.map(|doc| {
            let deezer_id = doc.get("id").map(Value::to_string).unwrap_or_default();
            let playable = doc.get("available").and_then(Value::as_bool).unwrap_or(true);
            let same_record = playable
                && apple_album
                    .as_deref()
                    .is_some_and(|apple| is_same_record(apple, &doc));
            if same_record {
                self.twins.record(
                    generation,
                    apple,
                    Twin::Found {
                        deezer_id: deezer_id.clone(),
                        album: Arc::new(without_tracks(doc)),
                    },
                );
            }
            BarcodeAlbum {
                deezer_id,
                same_record,
            }
        });
        self.barcode_albums.set(
            key_text(generation, "barcode", &release.hit.deezer_id),
            album,
            1,
            KEPT_FOR,
        );
        true
    }
}
