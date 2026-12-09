use serde_json::{Value, json};

use super::bulk::BulkAction;
use super::catalog::ListAsk;
use super::errors::{ManageError, octo_code};
use super::rules::Rules;
use super::rules_sql::ListKind;
use super::selection::{ParamList, Selection, Viewer};
use super::smart::{SmartRead, SmartSave, matching_ids};
use super::test_fixture::{Fixture, START_MS, SongSpec};

const RECENT: &str = r#"{"matchMode":"all","rules":[{"field":"year","op":"gte","value":2015}]}"#;

fn rules(text: &str) -> Rules {
    Rules::parse(text).expect("rules")
}

fn texts(answer: &Value, key: &str) -> Vec<String> {
    answer["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item[key].as_str().unwrap_or_default().to_string())
        .collect()
}

fn ask(kind: ListKind, sort: Option<&str>, cursor: Option<String>, size: usize) -> ListAsk {
    ListAsk {
        kind,
        rules: None,
        sort: sort.map(str::to_string),
        cursor,
        size,
    }
}

fn save(id: Option<&str>, name: &str, public: bool, text: &str) -> SmartSave {
    SmartSave {
        id: id.map(str::to_string),
        name: Some(name.to_string()),
        comment: None,
        public: Some(public),
        rules: rules(text),
    }
}

fn id_of(answer: &Value) -> String {
    answer["id"].as_str().expect("an id").to_string()
}

#[tokio::test]
async fn the_list_pages_by_keyset_and_counts_on_the_first_page_only() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    for (id, title) in [
        ("s1", "Echo"),
        ("s2", "Alpha"),
        ("s3", "Delta"),
        ("s4", "Bravo"),
        ("s5", "Charlie"),
    ] {
        fixture.add_song(SongSpec::new(lib, id, title)).await;
    }
    let admin = Viewer::new("owner", true, Some(vec![lib]), false, false);
    let first = fixture
        .service
        .list(&admin, ask(ListKind::Song, None, None, 2))
        .await
        .expect("page 1");
    assert_eq!(texts(&first, "title"), ["Alpha", "Bravo"]);
    assert_eq!(first["total"], 5);
    assert_eq!(first["items"][0]["stamp"], "0-7-1000");
    assert_eq!(first["items"][0]["path"], "Album/s2.flac");
    let next = first["next"].as_str().expect("a next cursor").to_string();
    let second = fixture
        .service
        .list(&admin, ask(ListKind::Song, None, Some(next), 2))
        .await
        .expect("page 2");
    assert_eq!(texts(&second, "title"), ["Charlie", "Delta"]);
    assert!(
        second.get("total").is_none() && second.get("totalAtLeast").is_none(),
        "{second}"
    );
    let next = second["next"].as_str().expect("a next cursor").to_string();
    let third = fixture
        .service
        .list(&admin, ask(ListKind::Song, None, Some(next), 2))
        .await
        .expect("page 3");
    assert_eq!(texts(&third, "title"), ["Echo"]);
    assert!(third.get("next").is_none(), "{third}");
    let listener = Viewer::new("owner", false, Some(vec![lib]), false, false);
    let plain = fixture
        .service
        .list(&listener, ask(ListKind::Song, None, None, 2))
        .await
        .expect("plain");
    assert!(plain["items"][0].get("path").is_none(), "paths are for admins");
    let refused = fixture
        .service
        .list(&admin, ask(ListKind::Song, None, Some("not a cursor".into()), 2))
        .await
        .expect_err("a bad cursor");
    assert_eq!(
        refused.message,
        "That list position is no longer valid. Load the list again."
    );
    assert_eq!(refused.octo_code, octo_code::BAD_PARAM);
}

#[tokio::test]
async fn an_admin_sees_the_last_path_of_a_missing_song() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    fixture.add_song(SongSpec::new(lib, "gone1", "Gone")).await;
    fixture
        .exec("UPDATE song SET rel_path = NULL, missing_since = 1, missing_kind = 'gone' WHERE id = 'gone1'")
        .await;
    let admin = Viewer::new("owner", true, Some(vec![lib]), false, false);
    let missing = fixture
        .service
        .list(
            &admin,
            ListAsk {
                rules: Some(rules(
                    r#"{"rules": [{"field": "missing", "op": "is", "value": true}]}"#,
                )),
                ..ask(ListKind::Song, None, None, 10)
            },
        )
        .await
        .expect("the missing list");
    assert_eq!(texts(&missing, "title"), ["Gone"]);
    assert_eq!(missing["items"][0]["missing"], true);
    assert_eq!(
        missing["items"][0]["path"], "Album/gone1.flac",
        "the path it was last seen at"
    );
}

#[tokio::test]
async fn kids_get_only_clean_rows_in_the_list_and_the_preview() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    for (id, title, mark) in [
        ("s1", "Clean", "clean"),
        ("s2", "Rude", "explicit"),
        ("s3", "Plain", ""),
    ] {
        fixture
            .add_song(SongSpec {
                explicit: mark.to_string(),
                ..SongSpec::new(lib, id, title)
            })
            .await;
    }
    let adult = Viewer::new("owner", false, Some(vec![lib]), false, false);
    let kid = Viewer::new("owner", false, Some(vec![lib]), true, false);
    let strict = Viewer::new("owner", false, Some(vec![lib]), true, true);
    let all = fixture
        .service
        .list(&adult, ask(ListKind::Song, None, None, 10))
        .await
        .expect("adult");
    assert_eq!(texts(&all, "title"), ["Clean", "Plain", "Rude"]);
    let clean = fixture
        .service
        .list(&kid, ask(ListKind::Song, None, None, 10))
        .await
        .expect("kid");
    assert_eq!(texts(&clean, "title"), ["Clean", "Plain"]);
    assert_eq!(clean["total"], 2);
    let cleanest = fixture
        .service
        .list(&strict, ask(ListKind::Song, None, None, 10))
        .await
        .expect("strict");
    assert_eq!(texts(&cleanest, "title"), ["Clean"]);
    let preview = fixture
        .service
        .preview_smart(&kid, &rules(RECENT), 100)
        .await
        .expect("preview");
    assert_eq!(texts(&preview, "title"), ["Clean", "Plain"]);
    assert_eq!(preview["total"], 2);
}

#[tokio::test]
async fn family_scope_holds_in_the_list_and_in_smart_playlists() {
    let fixture = Fixture::start().await;
    let one = fixture.add_library("one").await;
    let two = fixture.add_library("two").await;
    fixture.add_song(SongSpec::new(one, "s1", "One")).await;
    fixture.add_song(SongSpec::new(two, "s2", "Two")).await;
    fixture.user("bob", false, &[two]).await;
    fixture.user("carol", false, &[one, two]).await;
    let bob = Viewer::new("bob", false, Some(vec![two]), false, false);
    let carol = Viewer::new("carol", false, Some(vec![one, two]), false, false);
    let owner = Viewer::new("owner", true, None, false, false);
    let listed = fixture
        .service
        .list(&bob, ask(ListKind::Song, None, None, 10))
        .await
        .expect("bob's list");
    assert_eq!(texts(&listed, "title"), ["Two"]);
    // The owner account sees library 1 only.
    let mine = fixture
        .service
        .save_smart(&owner, save(None, "Everything", true, RECENT))
        .await
        .expect("saved");
    assert_eq!(mine["songCount"], 1);
    let seen = fixture
        .service
        .get_smart(&bob, &id_of(&mine))
        .await
        .expect("bob reads it");
    assert_eq!(seen["songCount"], 0, "the owner's library is not bob's");
    let hers = fixture
        .service
        .save_smart(&carol, save(None, "Hers", true, RECENT))
        .await
        .expect("saved");
    assert_eq!(hers["songCount"], 2);
    let seen = fixture
        .service
        .get_smart(&bob, &id_of(&hers))
        .await
        .expect("bob reads it");
    assert_eq!(seen["songCount"], 1, "only the library both see");
}

#[tokio::test]
async fn the_same_rules_pick_the_same_songs_in_the_list_and_a_smart_playlist() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    fixture
        .add_song(SongSpec {
            year: 2016,
            ..SongSpec::new(lib, "s1", "Zed")
        })
        .await;
    fixture
        .add_song(SongSpec {
            year: 2020,
            ..SongSpec::new(lib, "s2", "Ace")
        })
        .await;
    fixture
        .add_song(SongSpec {
            year: 2010,
            ..SongSpec::new(lib, "s3", "Old")
        })
        .await;
    let owner = Viewer::new("owner", false, Some(vec![lib]), false, false);
    let listed = fixture
        .service
        .list(
            &owner,
            ListAsk {
                rules: Some(rules(RECENT)),
                ..ask(ListKind::Song, None, None, 100)
            },
        )
        .await
        .expect("the list");
    let listed = texts(&listed, "id");
    assert_eq!(listed, ["s2", "s1"]);
    let store = fixture.service.library().expect("open");
    let libs = [lib];
    let read = SmartRead {
        library: &store,
        user_data: &fixture.state.user_data,
        accounts: &fixture.state.accounts,
        owner: "owner",
        viewer_libs: Some(&libs[..]),
        clean_only: false,
        unrated_is_explicit: false,
        now_ms: START_MS,
    };
    let smart = matching_ids(&read, &rules(RECENT), None)
        .await
        .expect("the smart playlist");
    assert_eq!(smart, listed);
}

#[tokio::test]
async fn sort_keys_are_checked_per_kind() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    fixture
        .add_song(SongSpec {
            year: 2010,
            ..SongSpec::new(lib, "s1", "B")
        })
        .await;
    fixture
        .add_song(SongSpec {
            year: 2020,
            ..SongSpec::new(lib, "s2", "A")
        })
        .await;
    fixture
        .add_song(SongSpec {
            year: 2020,
            ..SongSpec::new(lib, "s3", "C")
        })
        .await;
    let owner = Viewer::new("owner", false, Some(vec![lib]), false, false);
    let refused = |kind, sort: &'static str| {
        let service = std::sync::Arc::clone(&fixture.service);
        let owner = owner.clone();
        async move {
            service
                .list(&owner, ask(kind, Some(sort), None, 10))
                .await
                .expect_err("a refused sort")
        }
    };
    let artists: ManageError = refused(ListKind::Artist, "year").await;
    assert_eq!(artists.code, 10);
    assert_eq!(artists.octo_code, octo_code::BAD_PARAM);
    assert_eq!(artists.message, "Artists can't be sorted by that.");
    let songs = refused(ListKind::Song, "albumrating").await;
    assert_eq!(songs.message, "Songs can't be sorted by that.");
    assert_eq!(
        songs.octo_code,
        octo_code::BAD_PARAM,
        "refused as a parameter, before the compiler"
    );
    assert_eq!(
        refused(ListKind::Album, "track").await.message,
        "Albums can't be sorted by that."
    );
    for (kind, sort) in [
        (ListKind::Album, "-albumrating,albumloved"),
        (ListKind::Artist, "artistrating,-artistloved"),
    ] {
        fixture
            .service
            .list(&owner, ask(kind, Some(sort), None, 10))
            .await
            .expect("albums sort by their own rating");
    }
    let sorted = fixture
        .service
        .list(&owner, ask(ListKind::Song, Some("-year,title"), None, 10))
        .await
        .expect("sorted");
    assert_eq!(texts(&sorted, "title"), ["A", "C", "B"]);
    // The rules' own sort, with no `sort` parameter, is held to the same keys.
    for (kind, text, said) in [
        (
            ListKind::Album,
            r#"{"rules": [], "sort": [{"field": "random"}]}"#,
            "Albums can't be sorted by that.",
        ),
        (
            ListKind::Album,
            r#"{"rules": [], "sort": [{"field": "lastplayed"}]}"#,
            "Albums can't be sorted by that.",
        ),
        (
            ListKind::Artist,
            r#"{"rules": [], "sort": [{"field": "playcount"}]}"#,
            "Artists can't be sorted by that.",
        ),
    ] {
        let refused = fixture
            .service
            .list(
                &owner,
                ListAsk {
                    rules: Some(rules(text)),
                    ..ask(kind, None, None, 10)
                },
            )
            .await
            .expect_err("a refused rules sort");
        assert_eq!(refused.message, said, "{text}");
        assert_eq!(refused.octo_code, octo_code::BAD_PARAM);
    }
    let rated = fixture
        .service
        .list(
            &owner,
            ListAsk {
                rules: Some(rules(
                    r#"{"rules": [], "sort": [{"field": "rating", "order": "desc"}]}"#,
                )),
                ..ask(ListKind::Album, None, None, 10)
            },
        )
        .await;
    assert!(
        rated.is_ok(),
        "an album list sorts by its own rating through the rules too"
    );
}

#[tokio::test]
async fn bulk_stars_and_adds_what_the_person_sees() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    fixture.add_song(SongSpec::new(lib, "s1", "One")).await;
    fixture.add_song(SongSpec::new(lib, "s2", "Two")).await;
    let ak = fixture.add_album(lib, "al1", "Record", "Band").await;
    for (id, title) in [("s3", "Second"), ("s4", "First")] {
        fixture
            .add_song(SongSpec {
                album_fk: Some(ak),
                album: "Record".to_string(),
                ..SongSpec::new(lib, id, title)
            })
            .await;
    }
    fixture
        .exec("UPDATE song SET track_number = 2 WHERE id = 's3'; UPDATE song SET track_number = 1 WHERE id = 's4';")
        .await;
    let owner = Viewer::new("owner", true, Some(vec![lib]), false, false);
    let user_data = &fixture.state.user_data;
    let pick = |pairs: &[(&str, &str)]| Selection::read(&ParamList::of(pairs)).expect("a selection");

    let starred = fixture
        .service
        .bulk(
            &owner,
            BulkAction::Star,
            pick(&[("kind", "song"), ("ids", "s1"), ("ids", "s2"), ("ids", "nope")]),
        )
        .await
        .expect("star");
    assert_eq!(starred["done"], 2);
    assert_eq!(
        starred["failed"],
        json!([{ "id": "nope", "message": "Song not found" }])
    );
    let marks = user_data.ann_cache("owner").await.expect("marks");
    assert!(marks.songs.get("s1").is_some_and(|mark| mark.starred));
    fixture
        .service
        .bulk(&owner, BulkAction::Unstar, pick(&[("ids", "s1")]))
        .await
        .expect("unstar");
    let marks = user_data.ann_cache("owner").await.expect("marks");
    assert!(!marks.songs.get("s1").is_some_and(|mark| mark.starred));
    assert!(marks.songs.get("s2").is_some_and(|mark| mark.starred));
    assert!(
        !marks.songs.contains_key("nope"),
        "an id no one sees is never starred"
    );

    let mine = user_data
        .create_manual_playlist("owner", "Mine", "", false, Vec::new())
        .await
        .expect("a playlist");
    let added = fixture
        .service
        .bulk(
            &owner,
            BulkAction::AddToPlaylist(mine.id.clone()),
            pick(&[("kind", "album"), ("ids", "al1")]),
        )
        .await
        .expect("added");
    assert_eq!(added["done"], 1);
    let entries = user_data
        .get_playlist(&mine.id)
        .await
        .expect("read")
        .expect("there")
        .song_ids;
    assert_eq!(entries, ["s4", "s3"]);

    let smart = fixture
        .service
        .save_smart(&owner, save(None, "Smart", false, RECENT))
        .await
        .expect("smart");
    let refused = fixture
        .service
        .bulk(
            &owner,
            BulkAction::AddToPlaylist(id_of(&smart)),
            pick(&[("ids", "s1")]),
        )
        .await
        .expect_err("a smart playlist takes no songs");
    assert_eq!((refused.code, refused.octo_code), (10, octo_code::SMART_PLAYLIST));
    let private = user_data
        .create_manual_playlist("bob", "Private", "", false, Vec::new())
        .await
        .expect("bob's");
    let refused = fixture
        .service
        .bulk(
            &owner,
            BulkAction::AddToPlaylist(private.id),
            pick(&[("ids", "s1")]),
        )
        .await
        .expect_err("another person's private playlist");
    assert_eq!(
        (refused.code, refused.message.as_str()),
        (70, "Playlist not found")
    );
    let shared = user_data
        .create_manual_playlist("bob", "Shared", "", true, Vec::new())
        .await
        .expect("bob's");
    let refused = fixture
        .service
        .bulk(
            &owner,
            BulkAction::AddToPlaylist(shared.id),
            pick(&[("ids", "s1")]),
        )
        .await
        .expect_err("another person's public playlist");
    assert_eq!((refused.code, refused.octo_code), (50, octo_code::NOT_OWNER));
    let refused = fixture
        .service
        .bulk(
            &owner,
            BulkAction::AddToPlaylist("pl-none".into()),
            pick(&[("ids", "s1")]),
        )
        .await
        .expect_err("no such playlist");
    assert_eq!(refused.code, 70);
}

#[tokio::test]
async fn a_kid_stars_albums_and_artists_that_have_a_clean_song() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    let clean_album = fixture.add_album(lib, "al-clean", "Mixed", "Band").await;
    let rude_album = fixture.add_album(lib, "al-rude", "Rude", "Band").await;
    for (id, album_fk, album, explicit) in [
        ("k1", clean_album, "Mixed", "clean"),
        ("k2", clean_album, "Mixed", "explicit"),
        ("k3", rude_album, "Rude", "explicit"),
    ] {
        fixture
            .add_song(SongSpec {
                album_fk: Some(album_fk),
                album: album.to_string(),
                explicit: explicit.to_string(),
                ..SongSpec::new(lib, id, id)
            })
            .await;
    }
    // The album rows carry no mark of their own: only their songs say what a kid may see.
    fixture
        .exec(
            "UPDATE album SET explicit_status = 'explicit' WHERE id = 'al-clean';
             INSERT INTO artist (id, name_key, name, created_utc, updated_utc) VALUES
                 ('ar-clean', 'clean act', 'Clean Act', 0, 0),
                 ('ar-rude', 'rude act', 'Rude Act', 0, 0),
                 ('ar-writer', 'writer', 'Writer', 0, 0);
             INSERT INTO song_artist (sk, rk, role, position)
                 SELECT s.sk, ar.rk, 'artist', 0 FROM song s, artist ar WHERE s.id = 'k1' AND ar.id = 'ar-clean';
             INSERT INTO song_artist (sk, rk, role, position)
                 SELECT s.sk, ar.rk, 'albumartist', 0 FROM song s, artist ar WHERE s.id = 'k3' AND ar.id = 'ar-rude';
             INSERT INTO song_artist (sk, rk, role, position)
                 SELECT s.sk, ar.rk, 'composer', 0 FROM song s, artist ar WHERE s.id = 'k1' AND ar.id = 'ar-writer';",
        )
        .await;
    let pick = |pairs: &[(&str, &str)]| Selection::read(&ParamList::of(pairs)).expect("a selection");
    for unrated_is_explicit in [false, true] {
        let kid = Viewer::new("owner", false, Some(vec![lib]), true, unrated_is_explicit);
        let albums = fixture
            .service
            .bulk(
                &kid,
                BulkAction::Star,
                pick(&[("kind", "album"), ("ids", "al-clean"), ("ids", "al-rude")]),
            )
            .await
            .expect("albums");
        assert_eq!(
            albums["done"], 1,
            "unrated_is_explicit {unrated_is_explicit}: {albums}"
        );
        assert_eq!(albums["failed"][0]["id"], "al-rude");
        let artists = fixture
            .service
            .bulk(
                &kid,
                BulkAction::Star,
                pick(&[
                    ("kind", "artist"),
                    ("ids", "ar-clean"),
                    ("ids", "ar-rude"),
                    ("ids", "ar-writer"),
                ]),
            )
            .await
            .expect("artists");
        assert_eq!(
            artists["done"], 1,
            "unrated_is_explicit {unrated_is_explicit}: {artists}"
        );
        let failed: Vec<&str> = artists["failed"]
            .as_array()
            .expect("failed")
            .iter()
            .filter_map(|row| row["id"].as_str())
            .collect();
        assert_eq!(
            failed,
            ["ar-rude", "ar-writer"],
            "a composer credit alone is not the artist's song"
        );
    }
    let marks = fixture.state.user_data.ann_cache("owner").await.expect("marks");
    assert!(marks.albums.get("al-clean").is_some_and(|mark| mark.starred));
    assert!(marks.artists.get("ar-clean").is_some_and(|mark| mark.starred));
    assert!(!marks.artists.contains_key("ar-rude"));
}

#[tokio::test]
async fn smart_playlists_save_read_preview_and_delete_for_the_owner_or_an_admin() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    fixture
        .add_song(SongSpec {
            year: 2016,
            ..SongSpec::new(lib, "s1", "New")
        })
        .await;
    fixture
        .add_song(SongSpec {
            year: 2020,
            ..SongSpec::new(lib, "s2", "Newer")
        })
        .await;
    fixture
        .add_song(SongSpec {
            year: 2000,
            ..SongSpec::new(lib, "s3", "Old")
        })
        .await;
    fixture.user("ann", false, &[lib]).await;
    fixture.user("bob", false, &[lib]).await;
    let ann = Viewer::new("ann", false, Some(vec![lib]), false, false);
    let bob = Viewer::new("bob", false, Some(vec![lib]), false, false);
    let admin = Viewer::new("owner", true, None, false, false);

    let saved = fixture
        .service
        .save_smart(&ann, save(None, "Recent", true, RECENT))
        .await
        .expect("saved");
    assert_eq!(saved["owner"], "ann");
    assert_eq!(saved["songCount"], 2);
    assert_eq!(saved["rules"]["matchMode"], "all");
    let id = id_of(&saved);
    assert_eq!(
        fixture.service.get_smart(&ann, &id).await.expect("read")["name"],
        "Recent"
    );

    let refused = fixture
        .service
        .save_smart(&bob, save(Some(&id), "Mine now", true, RECENT))
        .await
        .expect_err("not bob's");
    assert_eq!((refused.code, refused.octo_code), (50, octo_code::NOT_OWNER));
    let renamed = fixture
        .service
        .save_smart(&admin, save(Some(&id), "Renamed", true, RECENT))
        .await
        .expect("an admin may");
    assert_eq!(renamed["name"], "Renamed");
    assert_eq!(renamed["owner"], "ann");

    let missing = rules(r#"{"matchMode":"all","rules":[{"field":"missing","op":"is","value":true}]}"#);
    let refused = fixture
        .service
        .save_smart(
            &ann,
            SmartSave {
                rules: missing,
                ..save(None, "Gone", false, RECENT)
            },
        )
        .await
        .expect_err("missing songs are never saved");
    assert_eq!(
        refused.message,
        "Missing, trashed and unreadable songs can't be part of a saved playlist."
    );

    let preview = fixture
        .service
        .preview_smart(&ann, &rules(RECENT), 1)
        .await
        .expect("preview");
    assert_eq!(preview["total"], 2);
    assert_eq!(texts(&preview, "title"), ["New"]);

    let refused = fixture
        .service
        .delete_smart(&bob, &id)
        .await
        .expect_err("not bob's");
    assert_eq!(refused.code, 50);
    fixture.service.delete_smart(&ann, &id).await.expect("deleted");
    let gone = fixture.service.get_smart(&ann, &id).await.expect_err("gone");
    assert_eq!((gone.code, gone.message.as_str()), (70, "Playlist not found"));
}

#[tokio::test]
async fn a_smart_playlist_cannot_use_itself() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    fixture.add_song(SongSpec::new(lib, "s1", "One")).await;
    let owner = Viewer::new("owner", true, Some(vec![lib]), false, false);
    let saved = fixture
        .service
        .save_smart(&owner, save(None, "Loop", false, RECENT))
        .await
        .expect("saved");
    let id = id_of(&saved);
    let itself =
        format!(r#"{{"matchMode":"all","rules":[{{"field":"playlist","op":"inplaylist","value":"{id}"}}]}}"#);
    let refused = fixture
        .service
        .save_smart(&owner, save(Some(&id), "Loop", false, &itself))
        .await
        .expect_err("a loop");
    assert_eq!(refused.message, "A smart playlist can't use itself.");
    assert_eq!(refused.octo_code, octo_code::RULES_INVALID);
}
