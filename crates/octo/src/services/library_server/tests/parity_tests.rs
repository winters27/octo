//! What an app that knows Navidrome sees: lists, names, dates and covers as Navidrome gives them.

use super::*;

async fn write(harness: &OctoHarness, sql: &'static str) {
    harness
        .state
        .own_library
        .live_store()
        .expect("the library is open")
        .write(move |tx| {
            tx.execute_batch(sql)?;
            Ok(())
        })
        .await
        .expect(sql);
}

async fn ask(app: &App, auth: &str, call: &str, rest: &str) -> Value {
    let reply = get(app, &format!("/rest/{call}?{auth}&f=json{rest}")).await;
    assert_eq!(reply.status, StatusCode::OK, "{call}: {}", reply.text());
    assert_eq!(reply.envelope()["status"], "ok", "{call}: {}", reply.text());
    reply.envelope().clone()
}

fn names(list: &Value, field: &str) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .map(|row| row[field].as_str().unwrap_or_default().to_string())
        .collect()
}

async fn song_id(app: &App, title: &str) -> String {
    let found = ask(app, OWNER_AUTH, "search3", &format!("&query={title}")).await;
    found["searchResult3"]["song"][0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{title} is found"))
        .to_string()
}

#[tokio::test]
async fn lyrics_in_the_tags_are_served_as_lines_and_a_song_without_any_has_none() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let math = song_id(app, "Math").await;
    let jason = song_id(app, "Jason").await;
    write(
        &harness,
        r#"UPDATE song SET lyrics = '[{"lang":"eng","line":[{"start":1500,"value":"Adding it up"},{"start":3000,"value":"Again"}],"synced":true}]'
           WHERE title = 'Music Is Math';
           UPDATE song SET lyrics = '[]' WHERE title = 'Jason';"#,
    )
    .await;

    let by_id = ask(app, OWNER_AUTH, "getLyricsBySongId", &format!("&id={math}")).await;
    let lyrics = &by_id["lyricsList"]["structuredLyrics"][0];
    assert_eq!(lyrics["synced"], true, "{by_id}");
    assert_eq!(names(&lyrics["line"], "value"), ["Adding it up", "Again"]);
    assert_eq!(lyrics["line"][0]["start"], 1500);
    let plain = ask(
        app,
        OWNER_AUTH,
        "getLyrics",
        "&artist=Boards%20of%20Canada&title=Music%20Is%20Math",
    )
    .await;
    let text = plain["lyrics"]["value"].as_str().expect("lyrics");
    assert!(
        text.contains("Adding it up") && !text.contains("\"value\""),
        "{text}"
    );

    let none = ask(app, OWNER_AUTH, "getLyricsBySongId", &format!("&id={jason}")).await;
    assert!(
        none["lyricsList"]["structuredLyrics"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "{none}"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn the_artist_list_holds_album_artists_and_a_guest_is_found_by_search() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    write(
        &harness,
        "INSERT INTO artist (id, name_key, name, created_utc, updated_utc) VALUES ('guest', 'guest', 'Nikki Flores', 1, 1);
         INSERT INTO song_artist (sk, rk, role, position)
             SELECT s.sk, (SELECT rk FROM artist WHERE id = 'guest'), 'artist', 5 FROM song s WHERE s.title = 'Jason';",
    )
    .await;
    let list = ask(app, OWNER_AUTH, "getArtists", "").await;
    let listed: Vec<String> = list["artists"]["index"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|index| names(&index["artist"], "name"))
        .collect();
    assert_eq!(listed, ["Boards of Canada", "The Midnight"]);
    let sorted_by: Vec<String> = list["artists"]["index"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|index| names(&index["artist"], "sortName"))
        .collect();
    assert_eq!(sorted_by, ["boards of canada", "midnight"]);
    assert!(list["artists"]["lastModified"].as_i64().is_some_and(|at| at > 0));

    let found = ask(app, OWNER_AUTH, "search3", "&query=nikki").await;
    assert_eq!(names(&found["searchResult3"]["artist"], "name"), ["Nikki Flores"]);
    let page = ask(app, OWNER_AUTH, "getArtist", "&id=guest").await;
    assert_eq!(names(&page["artist"]["album"], "name"), ["Endless Summer"]);
    assert_eq!(page["artist"]["albumCount"], 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn a_playlist_says_who_cannot_change_it_and_a_smart_one_when_its_songs_changed() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let sunset = song_id(app, "Sunset").await;
    harness
        .state
        .user_data
        .create_manual_playlist("owner", "Mine", "", true, vec![sunset])
        .await
        .expect("a playlist");
    let made = send_json(
        app,
        Method::POST,
        "/api/admin/smart-playlists",
        &[("X-Octo-Admin", "1")],
        &json!({
            "name": "Smart", "comment": "", "public": true,
            "rules": { "matchMode": "all", "rules": [{ "field": "genre", "op": "is", "value": "Synthwave" }],
                       "sort": "title", "order": "asc", "limit": 50 }
        }),
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.text());

    let readonly = async |auth: &str| {
        let lists = ask(app, auth, "getPlaylists", "").await;
        let mut rows: Vec<(String, bool)> = lists["playlists"]["playlist"]
            .as_array()
            .expect("playlists")
            .iter()
            .map(|row| {
                (
                    row["name"].as_str().expect("a name").to_string(),
                    row["readonly"].as_bool().expect("readonly"),
                )
            })
            .collect();
        rows.sort();
        rows
    };
    let row = |name: &str, readonly: bool| (name.to_string(), readonly);
    assert_eq!(
        readonly(OWNER_AUTH).await,
        [row("Deep Cuts", true), row("Mine", false), row("Smart", true)],
        "Deep Cuts is a smart playlist every library starts with"
    );
    assert_eq!(
        readonly(LISTENER_AUTH).await,
        [row("Deep Cuts", true), row("Mine", true), row("Smart", true)]
    );

    let changed = async || {
        let lists = ask(app, OWNER_AUTH, "getPlaylists", "").await;
        lists["playlists"]["playlist"]
            .as_array()
            .expect("playlists")
            .iter()
            .find(|row| row["name"] == "Smart")
            .expect("the smart one")["changed"]
            .as_str()
            .expect("changed")
            .to_string()
    };
    let first = changed().await;
    write(
        &harness,
        "UPDATE smart_playlist_seen SET changed_utc = changed_utc - 5000",
    )
    .await;
    let kept = changed().await;
    assert!(kept <= first, "the same songs: {kept} after {first}");
    write(&harness, "UPDATE song SET genre = 'Other' WHERE title = 'Jason'").await;
    write(
        &harness,
        "DELETE FROM song_genre WHERE sk = (SELECT sk FROM song WHERE title = 'Jason')",
    )
    .await;
    let moved = changed().await;
    assert!(moved > kept, "a song left: {moved} after {kept}");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_playlist_kept_in_step_by_its_file_says_it_cannot_be_changed() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let list = harness
        .state
        .user_data
        .create_manual_playlist("owner", "From a file", "", true, Vec::new())
        .await
        .expect("a playlist");
    let readonly = async || {
        let shown = ask(app, OWNER_AUTH, "getPlaylist", &format!("&id={}", list.id)).await;
        shown["playlist"]["readonly"].as_bool()
    };
    assert_eq!(readonly().await, Some(false));
    let id = list.id.clone();
    harness
        .state
        .user_data
        .live_store()
        .expect("open")
        .write(move |tx| {
            tx.execute(
                "INSERT INTO playlist_file (path, playlist_id, updated_utc) VALUES ('1:From a file.m3u', ?1, '')",
                [id],
            )?;
            Ok(())
        })
        .await
        .expect("the file's row");
    assert_eq!(readonly().await, Some(true));
    harness.shutdown().await;
}

#[tokio::test]
async fn the_song_removed_is_the_one_at_the_place_the_person_saw() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let (sunset, jason, math) = (
        song_id(app, "Sunset").await,
        song_id(app, "Jason").await,
        song_id(app, "Math").await,
    );
    let list = harness
        .state
        .user_data
        .create_manual_playlist(
            "owner",
            "With a gap",
            "",
            false,
            vec!["gone-long-ago".to_string(), sunset.clone(), jason, math.clone()],
        )
        .await
        .expect("a playlist");
    let shown = ask(app, OWNER_AUTH, "getPlaylist", &format!("&id={}", list.id)).await;
    assert_eq!(
        names(&shown["playlist"]["entry"], "title"),
        ["Sunset", "Jason", "Music Is Math"]
    );
    ask(
        app,
        OWNER_AUTH,
        "updatePlaylist",
        &format!("&playlistId={}&songIndexToRemove=1", list.id),
    )
    .await;
    let left = ask(app, OWNER_AUTH, "getPlaylist", &format!("&id={}", list.id)).await;
    assert_eq!(
        names(&left["playlist"]["entry"], "title"),
        ["Sunset", "Music Is Math"]
    );
    let saved = harness
        .state
        .user_data
        .get_playlist(&list.id)
        .await
        .expect("reads")
        .expect("the playlist");
    assert_eq!(
        saved.song_ids,
        ["gone-long-ago".to_string(), sunset, math],
        "a song that is gone keeps its place for when it comes back"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn albums_show_the_year_they_first_came_out_and_are_found_under_it() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    write(
        &harness,
        "UPDATE album SET max_original_year = 1975, min_original_year = 1975, original_date = '1975-05-01'
         WHERE name = 'Geogaddi'",
    )
    .await;
    let years = async |from: i64, to: i64| {
        let list = ask(
            app,
            OWNER_AUTH,
            "getAlbumList2",
            &format!("&type=byYear&fromYear={from}&toYear={to}"),
        )
        .await;
        list["albumList2"]["album"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|album| {
                (
                    album["name"].as_str().unwrap_or_default().to_string(),
                    album["year"].as_i64().unwrap_or_default(),
                )
            })
            .collect::<Vec<_>>()
    };
    let old = ("Geogaddi".to_string(), 1975);
    let new = ("Endless Summer".to_string(), 2016);
    assert_eq!(years(1970, 1980).await, std::slice::from_ref(&old));
    assert_eq!(years(1970, 2020).await, [old.clone(), new.clone()]);
    assert_eq!(years(2020, 1970).await, [new, old]);
    assert!(
        years(2000, 2005).await.is_empty(),
        "the year of the reissue is not the album's"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn names_carry_their_subtitle_and_version_unless_the_library_turned_that_off() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    write(
        &harness,
        r#"UPDATE song SET tags = '{"subtitle":["Live"],"albumversion":["[Deluxe]"]}' WHERE title = 'Sunset';
           UPDATE album SET tags = '{"albumversion":["[Deluxe]"]}' WHERE name = 'Endless Summer';"#,
    )
    .await;
    let id = song_id(app, "Sunset").await;
    let song = ask(app, OWNER_AUTH, "getSong", &format!("&id={id}")).await;
    assert_eq!(song["song"]["title"], "Sunset (Live)");
    assert_eq!(song["song"]["album"], "Endless Summer [Deluxe]");
    let albums = ask(app, OWNER_AUTH, "getAlbumList2", "&type=alphabeticalByName").await;
    assert_eq!(
        names(&albums["albumList2"]["album"], "name"),
        ["Endless Summer [Deluxe]", "Geogaddi"]
    );
    write(
        &harness,
        r#"INSERT INTO meta (key, value) VALUES ('navidrome_rules', '{"append_subtitle":false,"append_album_version":false}')
           ON CONFLICT (key) DO UPDATE SET value = json_patch(value, excluded.value)"#,
    )
    .await;
    let song = ask(app, OWNER_AUTH, "getSong", &format!("&id={id}")).await;
    assert_eq!(song["song"]["title"], "Sunset");
    assert_eq!(song["song"]["album"], "Endless Summer");
    harness.shutdown().await;
}

#[tokio::test]
async fn compilations_come_after_the_artists_when_albums_go_by_artist() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    write(
        &harness,
        "UPDATE album SET compilation = 1 WHERE name = 'Geogaddi'",
    )
    .await;
    let list = ask(app, OWNER_AUTH, "getAlbumList2", "&type=alphabeticalByArtist").await;
    assert_eq!(
        names(&list["albumList2"]["album"], "artist"),
        ["The Midnight", "Boards of Canada"]
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn the_pages_of_a_random_list_never_repeat_an_album() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    write(
        &harness,
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 58)
         INSERT INTO album (id, lib, rule, name, created_utc, updated_utc)
         SELECT 'extra-' || i, 1, 'r', 'Extra ' || i, 1, 1 FROM n",
    )
    .await;
    let page = async |offset: usize| {
        let list = ask(
            app,
            OWNER_AUTH,
            "getAlbumList2",
            &format!("&type=random&size=20&offset={offset}"),
        )
        .await;
        names(&list["albumList2"]["album"], "id")
    };
    let first = page(0).await;
    let mut all = [first.clone(), page(20).await, page(40).await].concat();
    assert_eq!(all.len(), 60);
    all.sort();
    all.dedup();
    assert_eq!(all.len(), 60, "every album once");
    assert_ne!(page(0).await, first, "a new first page, a new order");
    harness.shutdown().await;
}

#[tokio::test]
async fn the_library_changed_when_a_song_left_it() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let at = async || {
        ask(app, OWNER_AUTH, "getIndexes", "").await["indexes"]["lastModified"]
            .as_i64()
            .expect("lastModified")
    };
    let before = at().await;
    assert!(before > 0);
    write(
        &harness,
        "UPDATE album SET missing_since = updated_utc + 60000 WHERE name = 'Geogaddi'",
    )
    .await;
    assert!(at().await > before);
    let same = ask(
        app,
        OWNER_AUTH,
        "getIndexes",
        &format!("&ifModifiedSince={before}"),
    )
    .await;
    assert!(
        same["indexes"]["index"]
            .as_array()
            .is_some_and(|list| !list.is_empty()),
        "an app that read before the song left reads again"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn folders_carry_a_cover_also_when_only_their_albums_have_one() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let indexes = ask(app, OWNER_AUTH, "getIndexes", "").await;
    let artists: Vec<(String, String)> = indexes["indexes"]["index"]
        .as_array()
        .expect("index")
        .iter()
        .flat_map(|index| index["artist"].as_array().cloned().unwrap_or_default())
        .map(|row| {
            (
                row["name"].as_str().unwrap_or_default().to_string(),
                row["id"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    for (name, id) in artists {
        let folder = ask(app, OWNER_AUTH, "getMusicDirectory", &format!("&id={id}")).await;
        let child = &folder["directory"]["child"][0];
        let cover = child["coverArt"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: {child}"));
        let picture = get(app, &format!("/rest/getCoverArt?{OWNER_AUTH}&id={cover}")).await;
        assert_eq!(
            picture.header("Content-Type"),
            Some("image/jpeg"),
            "{name}: {cover}"
        );
    }
    harness.shutdown().await;
}

#[test]
fn a_song_stays_in_now_playing_until_it_has_ended() {
    use crate::services::library_server::has_ended;
    use crate::services::user_data::NowPlayingSnapshot;
    let playing = |minutes_ago| NowPlayingSnapshot {
        song_id: "s".into(),
        username: "u".into(),
        player_id: "p".into(),
        player_name: "p".into(),
        minutes_ago,
    };
    assert!(!has_ended(210, &playing(0)));
    assert!(!has_ended(210, &playing(3)));
    assert!(has_ended(210, &playing(4)));
    assert!(!has_ended(0, &playing(14)), "an unknown length never ends");
}

#[test]
fn a_share_link_uses_the_public_address_when_one_is_set() {
    use crate::services::library_server::share_base_url;
    let mut headers = HeaderMap::new();
    headers.insert("host", "192.168.1.5:5274".parse().expect("a host"));
    assert_eq!(share_base_url("", &headers), "http://192.168.1.5:5274");
    assert_eq!(
        share_base_url("https://music.example.com/octo/", &headers),
        "https://music.example.com/octo"
    );
}

#[tokio::test]
async fn songs_keep_their_own_spelling_of_a_genre() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    write(
        &harness,
        r#"UPDATE song SET genre = 'synthwave', tags = '{"genre":["synthwave"]}' WHERE title = 'Jason'"#,
    )
    .await;
    for (title, genre) in [("Jason", "synthwave"), ("Sunset", "Synthwave")] {
        let id = song_id(app, title).await;
        let song = ask(app, OWNER_AUTH, "getSong", &format!("&id={id}")).await;
        assert_eq!(names(&song["song"]["genres"], "name"), [genre], "{title}");
    }
    let list = ask(app, OWNER_AUTH, "getGenres", "").await;
    assert_eq!(
        names(&list["genres"]["genre"], "value"),
        ["Electronic", "Synthwave"]
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_song_carries_its_bookmark_and_everyones_average_rating() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let sunset = song_id(app, "Sunset").await;
    let song = ask(app, OWNER_AUTH, "getSong", &format!("&id={sunset}")).await["song"].clone();
    assert!(song.get("averageRating").is_none() && song.get("bookmarkPosition").is_none());
    let (album, artist) = (
        song["albumId"].as_str().expect("an album").to_string(),
        song["artistId"].as_str().expect("an artist").to_string(),
    );
    for id in [&sunset, &album, &artist] {
        ask(app, OWNER_AUTH, "setRating", &format!("&id={id}&rating=5")).await;
        ask(app, LISTENER_AUTH, "setRating", &format!("&id={id}&rating=2")).await;
    }
    ask(
        app,
        OWNER_AUTH,
        "createBookmark",
        &format!("&id={sunset}&position=61000"),
    )
    .await;

    let song = ask(app, OWNER_AUTH, "getSong", &format!("&id={sunset}")).await;
    assert_eq!(song["song"]["averageRating"], 3.5);
    assert_eq!(song["song"]["bookmarkPosition"], 61000);
    let found = ask(app, LISTENER_AUTH, "search3", "&query=sunset").await;
    let row = &found["searchResult3"]["song"][0];
    assert_eq!(row["averageRating"], 3.5);
    assert!(row.get("bookmarkPosition").is_none(), "another person's bookmark");
    let detail = ask(app, OWNER_AUTH, "getAlbum", &format!("&id={album}")).await;
    assert_eq!(detail["album"]["averageRating"], 3.5);
    assert_eq!(detail["album"]["song"][0]["bookmarkPosition"], 61000);
    let page = ask(app, OWNER_AUTH, "getArtist", &format!("&id={artist}")).await;
    assert_eq!(page["artist"]["averageRating"], 3.5);
    let list = ask(app, OWNER_AUTH, "getArtists", "").await;
    assert!(
        list.to_string().contains(r#""averageRating":3.5"#),
        "the artist list too: {list}"
    );
    let marks = ask(app, OWNER_AUTH, "getBookmarks", "").await;
    assert_eq!(
        marks["bookmarks"]["bookmark"][0]["entry"]["bookmarkPosition"],
        61000
    );
    let xml = get(app, &format!("/rest/getSong?{OWNER_AUTH}&id={sunset}")).await;
    assert!(
        xml.text().contains(r#"averageRating="3.5""#) && xml.text().contains(r#"bookmarkPosition="61000""#),
        "{}",
        xml.text()
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn without_outside_sources_the_library_gives_top_songs_and_similar_songs() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let mut settings = (*harness.state.settings.current()).clone();
    settings.last_fm.enable_radio = false;
    harness.state.settings.set(settings);
    let (sunset, jason) = (song_id(app, "Sunset").await, song_id(app, "Jason").await);
    let top = async |auth: &str| {
        let list = ask(app, auth, "getTopSongs", "&artist=the%20midnight").await;
        names(&list["topSongs"]["song"], "title")
    };
    assert!(top(OWNER_AUTH).await.is_empty(), "nothing played yet");
    for _ in 0..2 {
        ask(
            app,
            OWNER_AUTH,
            "scrobble",
            &format!("&id={jason}&submission=true"),
        )
        .await;
    }
    ask(
        app,
        OWNER_AUTH,
        "scrobble",
        &format!("&id={sunset}&submission=true"),
    )
    .await;
    assert_eq!(top(OWNER_AUTH).await, ["Jason", "Sunset"]);
    assert!(
        top(LISTENER_AUTH).await.is_empty(),
        "another person's plays are not theirs"
    );

    for (call, key) in [
        ("getSimilarSongs", "similarSongs"),
        ("getSimilarSongs2", "similarSongs2"),
    ] {
        let list = ask(app, OWNER_AUTH, call, &format!("&id={sunset}&count=10")).await;
        assert_eq!(names(&list[key]["song"], "title"), ["Jason"], "{call}");
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn a_disc_shows_the_picture_named_after_it() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let math = song_id(app, "Math").await;
    let album = ask(app, OWNER_AUTH, "getSong", &format!("&id={math}")).await["song"]["albumId"]
        .as_str()
        .expect("an album")
        .to_string();
    let folder = harness
        .embedded_song_path
        .ancestors()
        .nth(3)
        .expect("the music folder")
        .join("Boards of Canada")
        .join("Geogaddi");
    let (cover, second) = (
        make_jpeg(300, 300, [40, 120, 210]),
        make_jpeg(300, 300, [10, 200, 30]),
    );
    std::fs::write(folder.join("disc2.jpg"), &second).expect("the second disc's picture");
    write(
        &harness,
        r#"UPDATE folder SET images = '["cover.jpg","disc2.jpg"]'
           WHERE fk = (SELECT folder_fk FROM song WHERE title = 'Music Is Math')"#,
    )
    .await;
    for (disc, picture) in [(1, &cover), (2, &second)] {
        let reply = get(
            app,
            &format!("/rest/getCoverArt?{OWNER_AUTH}&id=dc-{album}:{disc}_0"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert!(reply.body.as_ref() == picture.as_slice(), "disc {disc}");
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn an_artist_shows_an_album_of_their_own_before_one_they_only_sing_on() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    write(
        &harness,
        "INSERT INTO song_artist (sk, rk, role, position)
         SELECT s.sk, (SELECT rk FROM artist WHERE name = 'Boards of Canada'), 'artist', 5
         FROM song s WHERE s.title = 'Sunset'",
    )
    .await;
    let found = ask(app, OWNER_AUTH, "search3", "&query=boards").await;
    let id = found["searchResult3"]["artist"][0]["id"]
        .as_str()
        .expect("the artist");
    let picture = get(app, &format!("/rest/getCoverArt?{OWNER_AUTH}&id=ar-{id}")).await;
    assert!(
        picture.body.as_ref() == make_jpeg(300, 300, [40, 120, 210]).as_slice(),
        "Geogaddi's cover, not the one inside Endless Summer"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_share_lasts_a_year_without_downloads_when_the_app_does_not_say() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let sunset = song_id(app, "Sunset").await;
    let made = async |rest: &str| {
        let reply = ask(app, OWNER_AUTH, "createShare", &format!("&id={sunset}{rest}")).await;
        let id = reply["shares"]["share"][0]["id"].as_str().expect("a share");
        harness
            .state
            .user_data
            .get_share(id)
            .await
            .expect("reads")
            .expect("the share")
    };
    let plain = made("").await;
    let year = (chrono::Utc::now() + chrono::TimeDelta::days(365))
        .format("%Y-%m-%d")
        .to_string();
    assert!(
        plain
            .expires_utc
            .as_deref()
            .is_some_and(|at| at.starts_with(&year)),
        "{:?}",
        plain.expires_utc
    );
    assert!(!plain.downloadable);
    let chosen = made("&expires=0&downloadable=true").await;
    assert_eq!(chosen.expires_utc, None);
    assert!(chosen.downloadable);
    let never = ask(
        app,
        &OWNER_AUTH.replace("c=", "c=Octo&x="),
        "createShare",
        &format!("&id={sunset}"),
    )
    .await;
    assert!(
        never["shares"]["share"][0].get("expires").is_none(),
        "Octo's own apps name no end for Never: {never}"
    );
    harness.shutdown().await;
}

#[test]
fn a_name_is_filed_under_its_first_letter_after_an_article() {
    use crate::services::library_server::query::{IGNORED_ARTICLES, index_letter};
    assert_eq!(IGNORED_ARTICLES, "The El La Los Las Le Les Os As O A");
    for (name, letter) in [
        ("The Beatles", "B"),
        ("Os Mutantes", "M"),
        ("A Perfect Circle", "P"),
        ("Oasis", "O"),
        ("A", "A"),
        ("The", "T"),
    ] {
        assert_eq!(index_letter(name), letter, "{name}");
    }
}
