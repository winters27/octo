//! `musicFolderId` as Navidrome 0.65's `selectedMusicFolderIds` reads it, per call.

use super::folder_scope::{refusal_words, requested_folders, scope_for};
use super::query::LibraryScope;
use crate::services::accounts::{AuthUser, Principal, UserRoles};

fn person(libraries: &[i64]) -> Principal {
    Principal::User(AuthUser {
        id: "u1".into(),
        username: "sam".into(),
        display_name: String::new(),
        email: String::new(),
        is_admin: false,
        roles: UserRoles::default(),
        library_ids: libraries.to_vec(),
        api_key_id: None,
    })
}

fn params(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn repeated_folders_narrow_the_lists_and_an_unknown_one_is_refused() {
    let sam = person(&[3, 1]);
    assert_eq!(
        scope_for("getAlbumList2", &sam, &params(&[])),
        Ok(LibraryScope::Only(vec![1, 3]))
    );
    assert_eq!(
        scope_for(
            "getAlbumList2",
            &sam,
            &params(&[
                ("musicFolderId", "3"),
                ("musicFolderId", "1"),
                ("musicFolderId", "3")
            ])
        ),
        Ok(LibraryScope::Only(vec![1, 3]))
    );
    assert_eq!(
        scope_for("search3", &sam, &params(&[("musicFolderId", "3")])),
        Ok(LibraryScope::Only(vec![3]))
    );
    assert_eq!(
        scope_for("getStarred2", &sam, &params(&[("musicFolderId", "2")])),
        Err(2)
    );
    assert_eq!(refusal_words(2), "Library 2 not found or not accessible");
}

#[test]
fn indexes_fall_back_to_every_library_and_other_calls_ignore_the_folder() {
    let sam = person(&[1, 3]);
    let other = params(&[("musicFolderId", "2")]);
    assert_eq!(
        scope_for("getIndexes", &sam, &other),
        Ok(LibraryScope::Only(vec![1, 3]))
    );
    assert_eq!(
        scope_for("getArtists", &sam, &params(&[("musicFolderId", "3")])),
        Ok(LibraryScope::Only(vec![3]))
    );
    assert_eq!(
        scope_for("getMusicFolders", &sam, &params(&[("musicFolderId", "3")])),
        Ok(LibraryScope::Only(vec![1, 3]))
    );
    assert_eq!(
        scope_for("getSong", &sam, &other),
        Ok(LibraryScope::Only(vec![1, 3]))
    );
}

#[test]
fn octo_itself_reads_everything_or_what_it_names_and_junk_values_are_skipped() {
    assert_eq!(
        scope_for("getAlbumList", &Principal::System, &params(&[])),
        Ok(LibraryScope::All)
    );
    assert_eq!(
        scope_for(
            "getAlbumList",
            &Principal::System,
            &params(&[("musicFolderId", "4")])
        ),
        Ok(LibraryScope::Only(vec![4]))
    );
    assert_eq!(
        requested_folders(&params(&[("musicFolderId", "x"), ("musicFolderId", " 2 ")])),
        vec![2]
    );
}
