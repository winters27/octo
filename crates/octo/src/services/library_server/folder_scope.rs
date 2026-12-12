//! Which libraries one Subsonic request reads, as Navidrome 0.65 decides it
//! (`server/subsonic/helpers.go` `selectedMusicFolderIds`, `persistence/user_repository.go`):
//!
//! - An admin has every library, whatever their stored grants say.
//! - `musicFolderId` may repeat. The album lists, `getStarred`, `getRandomSongs`,
//!   `getSongsByGenre` and `search2`/`search3` answer error 70 for an id the caller cannot see;
//!   `getIndexes` and `getArtists` then read every library the caller has; every other call reads
//!   the caller's libraries and ignores `musicFolderId`, `getMusicFolders` included.

use octo_store::Store;

use super::query::LibraryScope;
use crate::services::accounts::Principal;
use crate::services::own_library::libraries;

/// Calls whose `musicFolderId` narrows what they read and refuses a library the caller lacks.
const CHECKED: &[&str] = &[
    "getalbumlist",
    "getalbumlist2",
    "getstarred",
    "getstarred2",
    "getrandomsongs",
    "getsongsbygenre",
    "search2",
    "search3",
];

/// Calls whose `musicFolderId` narrows what they read when it names the caller's library.
const LENIENT: &[&str] = &["getindexes", "getartists"];

/// `principal` with every library in `store` when it is an admin, as Navidrome gives admins every
/// library without relying on their grants.
pub async fn with_admin_libraries(principal: Principal, store: Option<Store>) -> Principal {
    let Principal::User(mut user) = principal else {
        return principal;
    };
    if user.is_admin
        && let Some(store) = store
        && let Ok(all) = libraries::ids(&store).await
    {
        user.library_ids = all;
    }
    Principal::User(user)
}

/// Every `musicFolderId` value that is a number, in the order sent.
pub fn requested_folders(params: &[(String, String)]) -> Vec<i64> {
    params
        .iter()
        .filter(|(key, _)| key == "musicFolderId")
        .filter_map(|(_, value)| value.trim().parse::<i64>().ok())
        .collect()
}

/// The libraries `action` reads for `principal`; `Err(id)` names a requested library the caller
/// cannot see on a call that refuses it.
pub fn scope_for(
    action: &str,
    principal: &Principal,
    params: &[(String, String)],
) -> Result<LibraryScope, i64> {
    let action = action.to_ascii_lowercase();
    let checked = CHECKED.contains(&action.as_str());
    let narrows = checked || LENIENT.contains(&action.as_str());
    let requested = if narrows {
        requested_folders(params)
    } else {
        Vec::new()
    };
    let user = match principal {
        Principal::System if requested.is_empty() => return Ok(LibraryScope::All),
        Principal::System => return Ok(LibraryScope::Only(sorted(requested))),
        Principal::User(user) => user,
    };
    let own = sorted(user.library_ids.iter().copied().filter(|id| *id > 0).collect());
    if requested.is_empty() {
        return Ok(LibraryScope::Only(own));
    }
    match requested.iter().find(|id| !own.contains(id)) {
        Some(id) if checked => Err(*id),
        Some(_) => Ok(LibraryScope::Only(own)),
        None => Ok(LibraryScope::Only(sorted(requested))),
    }
}

/// What an `Err` from [`scope_for`] answers, as Navidrome words it.
pub fn refusal_words(id: i64) -> String {
    format!("Library {id} not found or not accessible")
}

fn sorted(mut ids: Vec<i64>) -> Vec<i64> {
    ids.sort_unstable();
    ids.dedup();
    ids
}
