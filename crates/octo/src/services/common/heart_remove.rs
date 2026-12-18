//! Taking hearts back: the steps `unstar` and Remove share, and Remove itself. The caller decides
//! who is asking and what they name; this runs what follows, in the order `unstar` always ran it,
//! with the names already settled, so a take-back decided under the heart book's lock sees the same
//! arrival numbers whichever call started it. It is `async` only for the two test pauses that sit
//! between the take-back of songs and the steps after it; a release build never awaits here.

use octo_core::common::dotnet::{eq_ignore_case, to_lower_invariant};
use tracing::info;

use crate::app::AppState;
use crate::services::common::acquisition_tracker::key_of;
use crate::services::common::heart_acquisition_coordinator::{RemoveKind, Taken, track_base_key};
#[cfg(test)]
use crate::services::common::heart_take_back::HeartBook;
use crate::services::common::heart_take_back::UnstarArrival;

/// The outside ids one take-back names, each as provider and id.
#[derive(Default)]
pub(crate) struct Hearts<'a> {
    /// The outside songs whose hearts run or hold (after the landed mapping).
    pub songs: &'a [(String, String)],
    /// The songs with a hold record of any kind, today's list.
    pub in_holds: &'a [(String, String)],
    /// The songs a waiting favorite names.
    pub held: &'a [(String, String)],
    /// The hearted albums with held tracks, or held before any track was fetched.
    pub album_holds: &'a [(String, String)],
    /// The albums a waiting favorite names.
    pub albums: &'a [(String, String)],
    /// The songs and albums on a Lidarr follow.
    pub followed: &'a [(String, String)],
    /// The ids a family member saved that this take-back forgets.
    pub saved: &'a [String],
}

/// The names a take-back acts as, already resolved.
pub(crate) struct TakeBackWho<'a> {
    /// The name the take-back of songs acts as, bound to the credential the sign-in check read.
    /// None skips the take-back of songs; the caller leaves each hold of `in_holds` as `signed_in`.
    pub bound: Option<&'a str>,
    /// Who the request signed in as. None when nothing asked, or when the lookup failed: then the
    /// album, follow and favorite steps are skipped.
    pub signed_in: Option<&'a str>,
    /// The name the person's waiting favorites are filed under.
    pub holder: Option<&'a str>,
}

/// What a Remove came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveOutcome {
    /// The person's heart on the row was taken back.
    Removed,
    /// Nothing of theirs on the row can be taken back.
    NothingToRemove,
}

/// The take-back, in the order `unstar` runs it: the songs, the held tracks of the hearted albums,
/// the Lidarr follows, the waiting favorites, and a family member's saved links. Where a star
/// arrives between steps, `arrival` keeps it as the newer heart.
pub(crate) async fn take_back_hearts(
    state: &AppState,
    who: &TakeBackWho<'_>,
    hearts: &Hearts<'_>,
    member: Option<&str>,
    arrival: &UnstarArrival,
) -> Taken {
    let coordinator = &state.heart_acquisition_coordinator;
    let taken = match who.bound {
        Some(bound) => {
            #[cfg(test)]
            HeartBook::pause(&coordinator.heart_book().seams.before_take_back).await;
            let taken = coordinator.take_back_songs(hearts.songs, hearts.in_holds, bound, arrival);
            #[cfg(test)]
            HeartBook::pause(&coordinator.heart_book().seams.after_take_back).await;
            for (provider, external_id) in hearts.songs {
                if !taken.skipped.contains(&key_of(provider, external_id)) {
                    coordinator.owner_leaves_if_gone(provider, external_id, bound, Some(arrival));
                }
            }
            taken
        }
        None => {
            if let Some(signed_in) = who.signed_in {
                for (provider, external_id) in hearts.in_holds {
                    coordinator.leave_holds(provider, external_id, signed_in);
                }
            }
            Taken::default()
        }
    };
    if let Some(signed_in) = who.signed_in {
        // Hearted albums with held tracks: the caller leaves each, and a held track nobody is left
        // in is deleted.
        for (provider, album_id) in hearts.album_holds {
            coordinator.leave_album_holds(provider, album_id, signed_in);
        }
        // Every un-hearted outside song and album leaves the Lidarr follow its heart is on, held or
        // not: a follow nobody's heart is on any more ends.
        for (provider, id) in hearts.followed {
            if who.bound.is_some() || taken.reached.contains(&key_of(provider, id)) {
                coordinator.finish_reached(provider, id, signed_in, arrival, || {
                    state.lidarr_hearts.unhearted(provider, id, signed_in)
                });
            } else {
                state.lidarr_hearts.unhearted(provider, id, signed_in);
            }
        }
    }
    if let Some(holder) = who.holder {
        for (provider, album_id) in hearts.albums {
            if state.star_on_arrival.release_album(provider, album_id, holder) {
                info!("{holder} took back the heart on {provider}:{album_id} before it arrived");
            }
        }
        for (provider, external_id) in hearts.held {
            let release = || {
                if state.star_on_arrival.release_song(provider, external_id, holder) {
                    info!("{holder} took back the heart on {provider}:{external_id} before it arrived");
                }
            };
            let row = key_of(provider, external_id);
            if who.bound.is_some() || taken.reached.contains(&row) {
                coordinator.finish_reached(provider, external_id, holder, arrival, release);
            } else {
                release();
            }
            if !taken.acted.contains(&row) {
                coordinator.hide_shared_row(provider, external_id, holder, arrival);
            }
        }
    }
    if let Some(user) = member {
        for id in hearts.saved {
            if state.family_saved.remove(user, id) {
                info!("FAMILY {user} unsaved {id}");
            }
        }
    }
    taken
}

/// The row a key names as the song a heart arrival is numbered for, so a call can be numbered
/// before it reads anything else. Empty for a key that is not `provider:id`.
pub fn key_songs(key: &str) -> Vec<(String, String)> {
    match key.trim().split_once(':') {
        Some((provider, id)) if !provider.trim().is_empty() && !id.is_empty() => {
            vec![(provider.trim().to_string(), id.to_string())]
        }
        _ => Vec::new(),
    }
}

/// `user`'s own family member name when Octo manages them, as the family store spells it.
fn member_of(state: &AppState, user: &str) -> Option<String> {
    if !state.family_write_gate.is_member(Some(user)) {
        return None;
    }
    state.family_store.member(user).map(|member| member.username)
}

/// The ids `member` saved that name this outside song or album, matched by provider and id.
fn saved_ids(state: &AppState, member: Option<&str>, provider: &str, id: &str, album: bool) -> Vec<String> {
    let Some(member) = member else {
        return Vec::new();
    };
    if album {
        return state
            .family_saved
            .albums(member)
            .into_iter()
            .map(|saved| saved.id)
            .filter(|saved| saved == id)
            .collect();
    }
    state
        .family_saved
        .list(member)
        .into_iter()
        .map(|saved| saved.id)
        .filter(|saved| match state.local_library.parse_song_id(saved) {
            (true, Some(known), Some(external_id)) => eq_ignore_case(&known, provider) && external_id == id,
            _ => false,
        })
        .collect()
}

/// Takes `user`'s heart on the row `key` back, as an un-heart of it would: the same core. Nothing
/// when the take-back has no heart of theirs to act on there. `arrival` is the number this request
/// got when it arrived (see [`key_songs`]), taken before anything was asked or looked up.
pub(crate) async fn remove_heart(
    state: &AppState,
    key: &str,
    user: &str,
    arrival: &UnstarArrival,
) -> RemoveOutcome {
    let coordinator = &state.heart_acquisition_coordinator;
    let user = user.trim();
    let Some(kind) = coordinator.removable_by(key, user) else {
        return RemoveOutcome::NothingToRemove;
    };
    let Some((provider, id)) = key.trim().split_once(':') else {
        return RemoveOutcome::NothingToRemove;
    };
    let provider = to_lower_invariant(provider.trim());
    let id = id.to_string();
    let album = kind == RemoveKind::Album;
    let member = member_of(state, user);
    let named = vec![(provider.clone(), id.clone())];
    let empty: &[(String, String)] = &[];
    let in_holds = if !album
        && !state
            .soulseek_holds
            .records_for(&track_base_key(&provider, &id))
            .is_empty()
    {
        named.clone()
    } else {
        Vec::new()
    };
    let held = if !album && state.star_on_arrival.holds_song(&provider, &id) {
        named.clone()
    } else {
        Vec::new()
    };
    let albums = if album && state.star_on_arrival.holds_album(&provider, &id) {
        named.clone()
    } else {
        Vec::new()
    };
    let followed = if state.lidarr_hearts.follows_heart(&provider, &id) {
        named.clone()
    } else {
        Vec::new()
    };
    let saved = saved_ids(state, member.as_deref(), &provider, &id, album);
    let hearts = Hearts {
        songs: if album { empty } else { &named },
        in_holds: &in_holds,
        held: &held,
        album_holds: if album { &named } else { empty },
        albums: &albums,
        followed: &followed,
        saved: &saved,
    };
    let who = TakeBackWho {
        bound: Some(user),
        signed_in: Some(user),
        holder: Some(user),
    };
    take_back_hearts(state, &who, &hearts, member.as_deref(), arrival).await;
    RemoveOutcome::Removed
}

/// What an admin Cancel came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The in-progress download was cancelled and removed from In progress.
    Cancelled,
    /// No in-progress download matches the key (missing or already finished).
    NotInProgress,
}

/// Cancels an in-progress acquisition by row key (`provider:id`) across the tracker, queue, holds,
/// Lidarr follows, and waiting favorites.
pub(crate) fn cancel_acquisition(state: &AppState, key: &str) -> CancelOutcome {
    let Some((provider, id)) = key.trim().split_once(':') else {
        return CancelOutcome::NotInProgress;
    };
    let provider = to_lower_invariant(provider.trim());
    let id = id.trim();
    if provider.is_empty() || id.is_empty() {
        return CancelOutcome::NotInProgress;
    }
    let normalized = key_of(&provider, id);
    let cancelled = state.acquisition_tracker.cancel_row(&normalized);
    let active_in_queue = state.track_acquisition_queue.has_active(&provider, id);
    if cancelled.is_none() && !active_in_queue {
        return CancelOutcome::NotInProgress;
    }
    let (is_album, owners, child_songs) = match cancelled {
        Some(row) => (
            row.kind == crate::services::common::acquisition_tracker::acquisition_kinds::ALBUM,
            row.owners,
            row.album_songs,
        ),
        None => (false, Vec::new(), Vec::new()),
    };
    state
        .heart_acquisition_coordinator
        .cancel_all_for_row(&provider, id, is_album, &owners, &child_songs);
    CancelOutcome::Cancelled
}
