//! Navidrome's native API through the whole pipeline in Octo mode, replaying the calls Feishin's
//! "Navidrome" server type makes: sign-in, browsing, playlists, the queue and shares, plus the
//! mode split and the path and port guards.

use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use octo_media::tags::TagFile;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with, build_with_port};
use crate::http::static_files::StaticAssets;
use crate::middleware::admin_port_split::LocalPort;
use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::manage::item_pictures::PictureOf;

const OWNER: (&str, &str) = ("owner", "OwnerPass123!");
const LISTENER: (&str, &str) = ("listener", "ListenerPass123!");

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
    frames: usize,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    fn total(&self) -> Option<usize> {
        self.header("x-total-count").and_then(|v| v.parse().ok())
    }

    fn list(&self) -> &Vec<Value> {
        self.body
            .as_array()
            .unwrap_or_else(|| panic!("a list: {}", self.body))
    }

    fn titles(&self) -> Vec<String> {
        self.list()
            .iter()
            .map(|song| song["title"].as_str().unwrap_or("").to_string())
            .collect()
    }
}

async fn send_to(app: &App, request: Request) -> Answer {
    let response = app.clone().oneshot(request).await.expect("infallible app");
    let status = response.status();
    let headers = response.headers().clone();
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    let mut frames = 0;
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.expect("body").into_data() {
            frames += 1;
            bytes.extend_from_slice(&data);
        }
    }
    Answer {
        status,
        headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        frames,
    }
}

async fn call(app: &App, method: Method, uri: &str, token: Option<&str>, body: Option<Value>) -> Answer {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header("x-nd-authorization", format!("Bearer {token}"));
    }
    let request = match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => builder.body(Body::empty()),
    };
    send_to(app, request.expect("request")).await
}

async fn sign_in(app: &App, who: (&str, &str)) -> Answer {
    call(
        app,
        Method::POST,
        "/auth/login",
        None,
        Some(json!({ "username": who.0, "password": who.1 })),
    )
    .await
}

async fn token_of(app: &App, who: (&str, &str)) -> String {
    let answer = sign_in(app, who).await;
    assert_eq!(answer.status, StatusCode::OK, "sign-in: {}", answer.body);
    answer.body["token"].as_str().expect("token").to_string()
}

fn write_song(path: &Path, title: &str, artist: &str, album: &str, track: u32, year: u32, genre: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("album dir");
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(path, bytes).expect("write mp3");
    let mut file = TagFile::open(path).expect("open tags");
    file.set_title(Some(title));
    file.set_performers(&[artist.to_string()]);
    file.set_album_artists(&[artist.to_string()]);
    file.set_album(Some(album));
    file.set_track(track);
    file.set_disc(1);
    file.set_year(year);
    file.set_genres(&[genre.to_string()]);
    file.save_fixture().expect("save tags");
}

struct Harness {
    _temp: TempDir,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    stop: CancellationToken,
    runner: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl Harness {
    async fn start() -> Harness {
        let temp = tempfile::tempdir().expect("temp dir");
        let config_dir = temp.path().join("config");
        let music = temp.path().join("music");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        let first = music.join("Alpha Band").join("First Light");
        write_song(
            &first.join("01 Opening.mp3"),
            "Opening",
            "Alpha Band",
            "First Light",
            1,
            2019,
            "Rock",
        );
        write_song(
            &first.join("02 Second Wind.mp3"),
            "Second Wind",
            "Alpha Band",
            "First Light",
            2,
            2019,
            "Rock",
        );
        let second = music.join("Beta Singer").join("Night Drive");
        write_song(
            &second.join("01 Neon.mp3"),
            "Neon",
            "Beta Singer",
            "Night Drive",
            1,
            2021,
            "Synthwave",
        );

        let settings = AppSettings {
            server: ServerSettings {
                mode: ServerMode::Octo,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                url: Some(String::new()),
                auto_detect_download_path: false,
                enable_search_discovery: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let overrides = TestServices {
            config_dir: Some(config_dir),
            deezer_base_url: Some("http://127.0.0.1:1".to_string()),
            last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
            raw_settings: vec![(
                "Library:DownloadPath".to_string(),
                music.to_string_lossy().into_owned(),
            )],
            ..Default::default()
        };
        let state = AppState::for_tests_with(settings, overrides);
        state
            .accounts
            .bootstrap_owner(OWNER.0, OWNER.1, Some("The Owner"), Some("owner@octo.local"))
            .await
            .expect("owner");
        state
            .accounts
            .create_user(CreateUserInput {
                username: LISTENER.0.to_string(),
                password: LISTENER.1.to_string(),
                display_name: "Listener".to_string(),
                email: "listener@octo.local".to_string(),
                is_admin: false,
                roles: UserRoles::default(),
                library_ids: vec![1],
            })
            .await
            .expect("listener");
        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        tokio::time::timeout(
            Duration::from_secs(20),
            state
                .own_library
                .state()
                .wait_for(|s| s.counts.present >= 3 && s.pass.is_none()),
        )
        .await
        .expect("the first scan finishes");
        let app = build_with((*state).clone(), app_routes(&StaticAssets::default()));
        Harness {
            _temp: temp,
            state,
            app,
            stop,
            runner: Some(runner),
        }
    }

    async fn shutdown(mut self) {
        self.stop.cancel();
        if let Some(runner) = self.runner.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
        }
        self.state
            .own_library
            .close_after_drain(std::future::ready(()), Duration::from_secs(5))
            .await;
        self.state.accounts.close().await;
        self.state.user_data.close().await;
    }
}

#[tokio::test]
async fn sign_in_answers_as_navidrome_and_its_subsonic_token_works() {
    let harness = Harness::start().await;
    let app = &harness.app;

    let answer = sign_in(app, OWNER).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let body = &answer.body;
    assert_eq!(body["username"], "owner");
    assert_eq!(body["name"], "The Owner");
    assert_eq!(body["isAdmin"], true);
    assert!(body["id"].as_str().is_some_and(|id| !id.is_empty()));
    assert!(
        body["token"]
            .as_str()
            .is_some_and(|token| token.split('.').count() == 3)
    );
    let salt = body["subsonicSalt"].as_str().expect("salt");
    let subsonic = body["subsonicToken"].as_str().expect("subsonic token");
    assert_eq!(answer.header("content-type"), Some("application/json"));

    let ping = call(
        app,
        Method::GET,
        &format!("/rest/ping?u=owner&s={salt}&t={subsonic}&v=1.16.1&c=Feishin&f=json"),
        None,
        None,
    )
    .await;
    assert_eq!(ping.body["subsonic-response"]["status"], "ok", "{}", ping.body);

    let wrong = sign_in(app, ("owner", "not-it")).await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert_eq!(wrong.body["error"], "Invalid username or password");
    let nobody = sign_in(app, ("nobody", "whatever")).await;
    assert_eq!(nobody.status, StatusCode::UNAUTHORIZED);

    let not_json = send_to(
        app,
        Request::builder()
            .method(Method::POST)
            .uri("/auth/login")
            .body(Body::from("username=owner"))
            .expect("request"),
    )
    .await;
    assert_eq!(not_json.status, StatusCode::UNPROCESSABLE_ENTITY);

    let read = call(app, Method::GET, "/auth/login", None, None).await;
    assert_eq!(read.status, StatusCode::METHOD_NOT_ALLOWED);

    harness.shutdown().await;
}

#[tokio::test]
async fn wrong_sign_ins_are_throttled_like_every_octo_sign_in() {
    let harness = Harness::start().await;
    let app = &harness.app;
    let mut refused = None;
    for attempt in 0..40 {
        let answer = sign_in(app, ("listener", "wrong-password")).await;
        if answer.status == StatusCode::TOO_MANY_REQUESTS {
            refused = Some((attempt, answer));
            break;
        }
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    }
    let (attempt, answer) = refused.expect("throttled before 40 tries");
    assert!(attempt >= 5, "throttled too early, at try {attempt}");
    assert!(answer.header("retry-after").is_some());
    let right = sign_in(app, LISTENER).await;
    assert_eq!(
        right.status,
        StatusCode::TOO_MANY_REQUESTS,
        "the account stays held for the window"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_whole_list_holds_every_row_and_a_window_holds_at_most_the_cap() {
    let harness = Harness::start().await;
    let app = &harness.app;
    let token = token_of(app, LISTENER).await;

    for uri in [
        "/api/song",
        "/api/song?_start=0&_end=-1",
        "/api/song?_start=0&_end=0",
        "/api/album?_start=0&_end=-1&_sort=max_year&_order=DESC",
        "/api/artist?_start=0&_sort=name",
    ] {
        let all = call(app, Method::GET, uri, Some(&token), None).await;
        assert_eq!(all.status, StatusCode::OK, "{uri}: {}", all.body);
        assert_eq!(
            all.list().len(),
            all.total().expect("a count"),
            "{uri} holds every row"
        );
    }
    let rest = call(app, Method::GET, "/api/song?_start=1&_end=-1", Some(&token), None).await;
    assert_eq!(rest.list().len(), 2, "every row from _start on");
    assert_eq!(rest.total(), Some(3));

    let store = harness.state.own_library.live_store().expect("library store");
    let pair = |start: &str, end: &str| {
        vec![
            ("_start".to_string(), start.to_string()),
            ("_end".to_string(), end.to_string()),
        ]
    };
    let window = super::Page::capped(&pair("0", "10"), 2);
    let (first, total) = super::catalog::present_song_page(&store, window).await;
    assert_eq!(first.len(), 2, "a window holds only the cap");
    assert_eq!(total, 3, "the count is still the whole list");
    let next = super::Page::capped(&pair("2", "12"), 2);
    let (last, total) = super::catalog::present_song_page(&store, next).await;
    assert_eq!(last.len(), 1, "paging on from _start reaches the end");
    assert_eq!(total, 3);
    assert!(!first.contains(&last[0]));
    let whole = super::Page::capped(&pair("0", "-1"), 2);
    let (every, _) = super::catalog::present_song_page(&store, whole).await;
    assert_eq!(every.len(), 3, "a whole list is never cut to the cap");

    harness.shutdown().await;
}

#[tokio::test]
async fn a_playlist_past_the_cap_arrives_whole_as_feishin_reads_it() {
    const PLACES: usize = 5_001;
    const FEISHIN_PAGE: usize = 500;
    let harness = Harness::start().await;
    let app = &harness.app;
    let token = token_of(app, LISTENER).await;
    let songs = call(
        app,
        Method::GET,
        "/api/song?_sort=title&_order=ASC",
        Some(&token),
        None,
    )
    .await;
    let ids: Vec<String> = songs
        .list()
        .iter()
        .map(|song| song["id"].as_str().expect("id").to_string())
        .collect();
    let made = call(
        app,
        Method::POST,
        "/api/playlist",
        Some(&token),
        Some(json!({ "name": "Every Song, Many Times" })),
    )
    .await;
    let playlist = made.body["id"].as_str().expect("playlist id").to_string();
    let many: Vec<&str> = (0..PLACES).map(|i| ids[i % ids.len()].as_str()).collect();
    let added = call(
        app,
        Method::POST,
        &format!("/api/playlist/{playlist}/tracks"),
        Some(&token),
        Some(json!({ "ids": many })),
    )
    .await;
    assert_eq!(added.body["added"], PLACES, "{}", added.body);
    let detail = call(
        app,
        Method::GET,
        &format!("/api/playlist/{playlist}"),
        Some(&token),
        None,
    )
    .await;
    let saved = detail.body["songCount"]
        .as_u64()
        .and_then(|count| usize::try_from(count).ok())
        .expect("song count");
    assert_eq!(saved, PLACES, "the playlist saved every track");
    assert!(
        saved > super::MAX_PAGE,
        "the saved playlist is past the window cap, {saved} tracks"
    );

    let whole = call(
        app,
        Method::GET,
        &format!("/api/playlist/{playlist}/tracks?_end=-1&_order=ASC&_sort=id&_start=0&missing=false"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(whole.total(), Some(PLACES));
    let rows = whole.list();
    assert_eq!(rows.len(), PLACES, "every track arrives, none cut at the cap");
    for (at, row) in rows.iter().enumerate() {
        assert_eq!(row["id"], (at + 1).to_string(), "the places run in order");
        assert_eq!(row["mediaFileId"], ids[at % ids.len()].as_str());
        assert_eq!(row["playlistId"], playlist.as_str());
    }
    assert!(
        whole.frames >= PLACES.div_ceil(super::CHUNK),
        "written as it is read, {} frames",
        whole.frames
    );

    let mut paged = Vec::new();
    loop {
        let start = paged.len();
        let page = call(
            app,
            Method::GET,
            &format!(
                "/api/playlist/{playlist}/tracks?_end={}&_order=ASC&_sort=id&_start={start}",
                start + FEISHIN_PAGE
            ),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(page.total(), Some(PLACES));
        let got = page.list().len();
        paged.extend(page.list().iter().map(|row| row["id"].clone()));
        if got < FEISHIN_PAGE {
            break;
        }
    }
    assert_eq!(paged.len(), PLACES, "paging by windows reaches the end");
    assert_eq!(paged.last(), Some(&json!(PLACES.to_string())));

    let oversized = call(
        app,
        Method::GET,
        &format!("/api/playlist/{playlist}/tracks?_start=0&_end=9000&_sort=id"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        oversized.list().len(),
        super::MAX_PAGE,
        "a window holds at most the cap"
    );
    assert_eq!(oversized.total(), Some(PLACES), "and still counts the whole list");

    harness.shutdown().await;
}

#[tokio::test]
async fn native_calls_need_a_token_and_every_answer_renews_it() {
    let harness = Harness::start().await;
    let app = &harness.app;

    let anonymous = call(app, Method::GET, "/api/song", None, None).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    assert_eq!(anonymous.body["error"], "Not authenticated");
    let forged = call(app, Method::GET, "/api/song", Some("a.b.c"), None).await;
    assert_eq!(forged.status, StatusCode::UNAUTHORIZED);
    let subsonic_only = call(app, Method::GET, "/api/song?u=owner&p=OwnerPass123!", None, None).await;
    assert_eq!(subsonic_only.status, StatusCode::UNAUTHORIZED);

    let token = token_of(app, LISTENER).await;
    let songs = call(app, Method::GET, "/api/song?_start=0&_end=50", Some(&token), None).await;
    assert_eq!(songs.status, StatusCode::OK, "{}", songs.body);
    assert_eq!(songs.total(), Some(3));
    let renewed = songs
        .header("x-nd-authorization")
        .expect("renewed token")
        .to_string();
    assert!(!renewed.starts_with("Bearer"), "Navidrome sends the bare token");
    let again = call(app, Method::GET, "/api/album", Some(&renewed), None).await;
    assert_eq!(again.status, StatusCode::OK);

    let by_query = call(app, Method::GET, &format!("/api/artist?jwt={token}"), None, None).await;
    assert_eq!(by_query.status, StatusCode::OK);

    let keepalive = call(app, Method::GET, "/api/keepalive/keepalive", Some(&token), None).await;
    assert_eq!(keepalive.body["response"], "ok");
    let unknown = call(app, Method::GET, "/api/nothing-here", Some(&token), None).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);

    harness.shutdown().await;
}

#[tokio::test]
async fn songs_filter_sort_and_page_as_feishin_asks() {
    let harness = Harness::start().await;
    let app = &harness.app;
    let token = token_of(app, LISTENER).await;
    let get = |uri: String| {
        let token = token.clone();
        async move { call(app, Method::GET, &uri, Some(&token), None).await }
    };

    let by_title = get("/api/song?_start=0&_end=100&_sort=title&_order=ASC&missing=false".into()).await;
    assert_eq!(by_title.titles(), vec!["Neon", "Opening", "Second Wind"]);
    let reversed = get("/api/song?_start=0&_end=100&_sort=title&_order=DESC".into()).await;
    assert_eq!(reversed.titles(), vec!["Second Wind", "Opening", "Neon"]);
    let page = get("/api/song?_start=1&_end=2&_sort=title&_order=ASC".into()).await;
    assert_eq!(page.titles(), vec!["Opening"]);
    assert_eq!(page.total(), Some(3), "the count is of the whole list");

    let search = get("/api/song?title=second%20wind&_start=0&_end=10".into()).await;
    assert_eq!(search.titles(), vec!["Second Wind"]);

    let song = &by_title.list()[1];
    for key in [
        "albumId",
        "artistId",
        "albumArtistId",
        "libraryName",
        "createdAt",
        "updatedAt",
        "path",
    ] {
        assert!(
            song[key].as_str().is_some_and(|v| !v.is_empty()),
            "{key} in {song}"
        );
    }
    assert_eq!(song["trackNumber"], 1);
    assert_eq!(song["year"], 2019);
    assert_eq!(song["genres"][0]["name"], "Rock");
    assert_eq!(song["participants"]["artist"][0]["name"], "Alpha Band");
    let album_id = song["albumId"].as_str().expect("album id").to_string();
    let artist_id = song["albumArtistId"].as_str().expect("artist id").to_string();

    let tracklist = get(format!(
        "/api/song?_start=0&_end=0&_sort=album&_order=ASC&album_id={album_id}&missing=false"
    ))
    .await;
    assert_eq!(tracklist.titles(), vec!["Opening", "Second Wind"]);
    let by_artist = get(format!("/api/song?artists_id={artist_id}&_sort=title")).await;
    assert_eq!(by_artist.total(), Some(2));

    let genres = get("/api/tag?tag_name=genre&_start=0&_end=25&_sort=tagValue&_order=ASC".into()).await;
    assert_eq!(genres.total(), Some(2));
    let rock = genres
        .list()
        .iter()
        .find(|tag| tag["tagValue"] == "Rock")
        .expect("rock tag")
        .clone();
    assert_eq!(rock["tagName"], "genre");
    assert_eq!(rock["songCount"], 2);
    assert_eq!(rock["albumCount"], 1);
    let in_genre = get(format!("/api/song?genre_id={}", rock["id"].as_str().expect("id"))).await;
    assert_eq!(in_genre.total(), Some(2));

    let one = get(format!("/api/song/{}", song["id"].as_str().expect("song id"))).await;
    assert_eq!(one.body["title"], "Opening");
    let missing = get("/api/song/no-such-song".into()).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);

    harness.shutdown().await;
}

#[tokio::test]
async fn albums_and_artists_browse_with_counts_and_stars() {
    let harness = Harness::start().await;
    let app = &harness.app;
    let token = token_of(app, LISTENER).await;
    let get = |uri: String| {
        let token = token.clone();
        async move { call(app, Method::GET, &uri, Some(&token), None).await }
    };

    let albums = get("/api/album?_start=0&_end=50&_sort=name&_order=ASC&missing=false".into()).await;
    assert_eq!(albums.total(), Some(2));
    let first = &albums.list()[0];
    assert_eq!(first["name"], "First Light");
    assert_eq!(first["albumArtist"], "Alpha Band");
    assert_eq!(first["songCount"], 2);
    assert_eq!(first["maxYear"], 2019);
    assert_eq!(first["genres"][0]["name"], "Rock");
    let album_id = first["id"].as_str().expect("album id").to_string();
    let detail = get(format!("/api/album/{album_id}")).await;
    assert_eq!(detail.body["name"], "First Light");
    let newest = get("/api/album?_sort=max_year&_order=DESC".into()).await;
    assert_eq!(newest.list()[0]["name"], "Night Drive");
    let searched = get("/api/album?name=night".into()).await;
    assert_eq!(searched.total(), Some(1));

    let artists =
        get("/api/artist?_start=0&_end=50&_sort=name&_order=ASC&role=albumartist&missing=false".into()).await;
    assert_eq!(artists.total(), Some(2));
    let alpha = &artists.list()[0];
    assert_eq!(alpha["name"], "Alpha Band");
    assert_eq!(alpha["albumCount"], 1);
    assert_eq!(alpha["songCount"], 2);
    let alpha_id = alpha["id"].as_str().expect("artist id").to_string();
    let by_songs = get("/api/artist?_sort=songCount&_order=DESC".into()).await;
    assert_eq!(by_songs.list()[0]["name"], "Alpha Band");
    let artist_detail = get(format!("/api/artist/{alpha_id}")).await;
    assert_eq!(artist_detail.body["albumCount"], 1);
    let artist_albums = get(format!("/api/album?artist_id={alpha_id}")).await;
    assert_eq!(artist_albums.total(), Some(1));

    let star = call(
        app,
        Method::GET,
        &format!("/rest/star?albumId={album_id}&u=listener&p=ListenerPass123!&v=1.16.1&c=Feishin&f=json"),
        None,
        None,
    )
    .await;
    assert_eq!(star.body["subsonic-response"]["status"], "ok");
    let starred = get("/api/album?starred=true&_sort=starred_at&_order=DESC".into()).await;
    assert_eq!(starred.total(), Some(1));
    assert_eq!(starred.list()[0]["starred"], true);
    assert!(starred.list()[0]["starredAt"].as_str().is_some());
    let not_starred = get("/api/album?starred=false".into()).await;
    assert_eq!(not_starred.total(), Some(1));
    assert_eq!(not_starred.list()[0]["name"], "Night Drive");

    harness.shutdown().await;
}

#[tokio::test]
async fn playlists_are_made_filled_reordered_and_emptied_natively() {
    let harness = Harness::start().await;
    let app = &harness.app;
    let token = token_of(app, LISTENER).await;
    let songs = call(
        app,
        Method::GET,
        "/api/song?_sort=title&_order=ASC",
        Some(&token),
        None,
    )
    .await;
    let ids: Vec<String> = songs
        .list()
        .iter()
        .map(|song| song["id"].as_str().expect("id").to_string())
        .collect();

    let made = call(
        app,
        Method::POST,
        "/api/playlist",
        Some(&token),
        Some(json!({ "name": "Road Trip", "comment": "for the car", "public": false, "rules": null })),
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    let playlist = made.body["id"].as_str().expect("playlist id").to_string();

    let added = call(
        app,
        Method::POST,
        &format!("/api/playlist/{playlist}/tracks"),
        Some(&token),
        Some(json!({ "ids": ids })),
    )
    .await;
    assert_eq!(added.body["added"], 3, "{}", added.body);

    let tracks_uri =
        format!("/api/playlist/{playlist}/tracks?_start=0&_end=-1&_order=ASC&_sort=id&missing=false");
    let tracks = call(app, Method::GET, &tracks_uri, Some(&token), None).await;
    assert_eq!(tracks.total(), Some(3));
    assert_eq!(tracks.titles(), vec!["Neon", "Opening", "Second Wind"]);
    assert_eq!(tracks.list()[0]["id"], "1");
    assert_eq!(tracks.list()[0]["mediaFileId"], ids[0].as_str());
    assert_eq!(tracks.list()[0]["playlistId"], playlist.as_str());

    let moved = call(
        app,
        Method::PUT,
        &format!("/api/playlist/{playlist}/tracks/1"),
        Some(&token),
        Some(json!({ "insert_before": "3" })),
    )
    .await;
    assert_eq!(moved.body["id"], "1", "{}", moved.body);
    let tracks = call(app, Method::GET, &tracks_uri, Some(&token), None).await;
    assert_eq!(tracks.titles(), vec!["Opening", "Second Wind", "Neon"]);

    let removed = call(
        app,
        Method::DELETE,
        &format!("/api/playlist/{playlist}/tracks?id=2"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(removed.body["id"], "2", "{}", removed.body);
    let tracks = call(app, Method::GET, &tracks_uri, Some(&token), None).await;
    assert_eq!(tracks.titles(), vec!["Opening", "Neon"]);
    let gone = call(
        app,
        Method::DELETE,
        &format!("/api/playlist/{playlist}/tracks?id=9"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);

    let renamed = call(
        app,
        Method::PUT,
        &format!("/api/playlist/{playlist}"),
        Some(&token),
        Some(json!({ "name": "Long Drive", "comment": "", "public": true })),
    )
    .await;
    assert_eq!(renamed.body["name"], "Long Drive", "{}", renamed.body);
    assert_eq!(renamed.body["public"], true);
    assert_eq!(renamed.body["songCount"], 2);
    assert_eq!(renamed.body["ownerName"], "listener");

    let listed = call(
        app,
        Method::GET,
        "/api/playlist?_start=0&_end=10&_sort=name&_order=ASC",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(listed.total(), Some(1));
    assert_eq!(listed.list()[0]["songCount"], 2);

    let subsonic = call(
        app,
        Method::GET,
        &format!("/rest/getPlaylist?id={playlist}&u=listener&p=ListenerPass123!&v=1.16.1&c=t&f=json"),
        None,
        None,
    )
    .await;
    assert_eq!(
        subsonic.body["subsonic-response"]["playlist"]["songCount"], 2,
        "the same playlist"
    );

    let owner = token_of(app, OWNER).await;
    let owner_sees = call(app, Method::GET, &tracks_uri, Some(&owner), None).await;
    assert_eq!(owner_sees.total(), Some(2), "a public playlist reads for others");
    let smart = call(
        app,
        Method::POST,
        "/api/playlist",
        Some(&token),
        Some(json!({ "name": "Loved", "rules": { "all": [{ "is": { "loved": true } }] } })),
    )
    .await;
    assert_eq!(smart.status, StatusCode::BAD_REQUEST);

    let owners = call(
        app,
        Method::POST,
        "/api/playlist",
        Some(&owner),
        Some(json!({ "name": "Owner's" })),
    )
    .await;
    let foreign = owners.body["id"].as_str().expect("owner playlist").to_string();
    let unseen = call(
        app,
        Method::GET,
        &format!("/api/playlist/{foreign}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        unseen.status,
        StatusCode::NOT_FOUND,
        "a private playlist of someone else stays unseen"
    );
    let refused = call(
        app,
        Method::DELETE,
        &format!("/api/playlist/{foreign}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let still_there = call(
        app,
        Method::GET,
        &format!("/api/playlist/{foreign}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(still_there.status, StatusCode::OK);

    let deleted = call(
        app,
        Method::DELETE,
        &format!("/api/playlist/{playlist}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK);
    let after = call(
        app,
        Method::GET,
        &format!("/api/playlist/{playlist}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(after.status, StatusCode::NOT_FOUND);

    harness.shutdown().await;
}

#[tokio::test]
async fn the_queue_is_saved_and_read_natively_and_matches_subsonic() {
    let harness = Harness::start().await;
    let app = &harness.app;
    let token = token_of(app, LISTENER).await;
    let empty = call(app, Method::GET, "/api/queue", Some(&token), None).await;
    assert_eq!(empty.status, StatusCode::OK);
    assert!(empty.body.get("items").is_none());

    let songs = call(app, Method::GET, "/api/song?_sort=title", Some(&token), None).await;
    let ids: Vec<String> = songs
        .list()
        .iter()
        .map(|song| song["id"].as_str().expect("id").to_string())
        .collect();
    let saved = call(
        app,
        Method::POST,
        "/api/queue",
        Some(&token),
        Some(json!({ "ids": ids, "current": 1, "position": 42000 })),
    )
    .await;
    assert_eq!(saved.status, StatusCode::NO_CONTENT);
    let queue = call(app, Method::GET, "/api/queue", Some(&token), None).await;
    assert_eq!(queue.body["current"], 1);
    assert_eq!(queue.body["position"], 42000);
    assert_eq!(queue.body["items"].as_array().map(Vec::len), Some(3));
    assert_eq!(queue.body["items"][1]["title"], "Opening");

    let moved = call(
        app,
        Method::PUT,
        "/api/queue",
        Some(&token),
        Some(json!({ "current": 2 })),
    )
    .await;
    assert_eq!(moved.status, StatusCode::NO_CONTENT);
    let subsonic = call(
        app,
        Method::GET,
        "/rest/getPlayQueue?u=listener&p=ListenerPass123!&v=1.16.1&c=t&f=json",
        None,
        None,
    )
    .await;
    let play_queue = &subsonic.body["subsonic-response"]["playQueue"];
    assert_eq!(play_queue["current"], ids[2].as_str(), "{}", subsonic.body);
    assert_eq!(play_queue["position"], 42000);

    let out_of_bounds = call(
        app,
        Method::POST,
        "/api/queue",
        Some(&token),
        Some(json!({ "ids": [ids[0]], "current": 4 })),
    )
    .await;
    assert_eq!(out_of_bounds.status, StatusCode::BAD_REQUEST);

    harness.shutdown().await;
}

#[tokio::test]
async fn people_radios_and_shares_follow_roles() {
    let harness = Harness::start().await;
    let app = &harness.app;
    let listener = token_of(app, LISTENER).await;
    let owner = token_of(app, OWNER).await;

    let own = call(app, Method::GET, "/api/user", Some(&listener), None).await;
    assert_eq!(own.total(), Some(1));
    assert_eq!(own.list()[0]["userName"], "listener");
    let everyone = call(
        app,
        Method::GET,
        "/api/user?_sort=name&_order=ASC",
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(everyone.total(), Some(2));
    let write = call(
        app,
        Method::POST,
        "/api/user",
        Some(&owner),
        Some(json!({ "userName": "x" })),
    )
    .await;
    assert_eq!(write.status, StatusCode::METHOD_NOT_ALLOWED);

    let station = json!({ "name": "Jazz FM", "streamUrl": "http://radio.example/jazz", "homePageUrl": "" });
    let refused = call(
        app,
        Method::POST,
        "/api/radio",
        Some(&listener),
        Some(station.clone()),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let made = call(app, Method::POST, "/api/radio", Some(&owner), Some(station)).await;
    let station_id = made.body["id"].as_str().expect("station id").to_string();
    let changed = call(
        app,
        Method::PUT,
        &format!("/api/radio/{station_id}"),
        Some(&owner),
        Some(json!({ "name": "Jazz 24", "streamUrl": "http://radio.example/24", "homePageUrl": "http://radio.example" })),
    )
    .await;
    assert_eq!(changed.body["name"], "Jazz 24", "{}", changed.body);
    let stations = call(
        app,
        Method::GET,
        "/api/radio?_start=0&_end=-1&_order=ASC&_sort=name",
        Some(&listener),
        None,
    )
    .await;
    assert_eq!(stations.total(), Some(1));
    assert_eq!(stations.list()[0]["homePageUrl"], "http://radio.example");
    assert_eq!(stations.list()[0]["imageAbsent"], true);
    let mut jpeg = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(40, 30)
        .write_to(&mut jpeg, image::ImageFormat::Jpeg)
        .expect("jpeg");
    PictureOf::Station
        .store(
            &harness.state.user_data.store().data_dir(),
            &station_id,
            &jpeg.into_inner(),
        )
        .expect("picture");
    let pictured = call(
        app,
        Method::GET,
        &format!("/api/radio/{station_id}"),
        Some(&listener),
        None,
    )
    .await;
    assert_eq!(pictured.body["uploadedImage"], format!("{station_id}.jpg"));
    assert_eq!(pictured.body["imageWidth"], 40);
    assert_eq!(pictured.body["imageHeight"], 30);
    assert!(pictured.body["imageHash"].is_string() && pictured.body["imageAbsent"].is_null());
    let removed = call(
        app,
        Method::DELETE,
        &format!("/api/radio/{station_id}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(removed.status, StatusCode::OK);

    let albums = call(app, Method::GET, "/api/album?_sort=name", Some(&listener), None).await;
    let album_id = albums.list()[0]["id"].as_str().expect("album").to_string();
    let shared = call(
        app,
        Method::POST,
        "/api/share",
        Some(&listener),
        Some(json!({
            "description": "listen to this",
            "downloadable": false,
            "resourceIds": album_id,
            "resourceType": "album",
        })),
    )
    .await;
    assert_eq!(shared.status, StatusCode::OK, "{}", shared.body);
    let share_id = shared.body["id"].as_str().expect("share id").to_string();
    let shares = call(app, Method::GET, "/api/share", Some(&listener), None).await;
    assert_eq!(shares.total(), Some(1));
    assert_eq!(shares.list()[0]["id"], share_id.as_str());
    assert_eq!(shares.list()[0]["description"], "listen to this");

    harness.shutdown().await;
}

#[tokio::test]
async fn path_and_port_guards_still_hold_for_native_paths() {
    let harness = Harness::start().await;
    let token = token_of(&harness.app, LISTENER).await;

    let walked = call(&harness.app, Method::GET, "/api/../api/song", Some(&token), None).await;
    assert_eq!(walked.status, StatusCode::BAD_REQUEST);
    let doubled = call(&harness.app, Method::GET, "//api//song", Some(&token), None).await;
    assert_eq!(doubled.status, StatusCode::OK);
    assert_eq!(doubled.total(), Some(3));

    let admin_port = 4534;
    let split = build_with_port(
        (*harness.state).clone(),
        app_routes(&StaticAssets::default()),
        admin_port,
    );
    let on_port = |port: u16, uri: &str| {
        let mut request = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header("x-nd-authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .expect("request");
        request.extensions_mut().insert(LocalPort(port));
        request
    };
    let main = send_to(&split, on_port(4533, "/api/song")).await;
    assert_eq!(main.status, StatusCode::OK);
    let dashboard_port = send_to(&split, on_port(admin_port, "/api/song")).await;
    assert_eq!(dashboard_port.status, StatusCode::NOT_FOUND);
    let login_on_dashboard = send_to(&split, on_port(admin_port, "/auth/login")).await;
    assert_eq!(login_on_dashboard.status, StatusCode::NOT_FOUND);

    harness.shutdown().await;
}

#[tokio::test]
async fn navidrome_mode_leaves_native_paths_to_navidrome() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let navidrome = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/song"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-total-count", "7")
                .set_body_raw("[]", "application/json"),
        )
        .expect(1)
        .mount(&navidrome)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .respond_with(
            ResponseTemplate::new(401).set_body_raw(r#"{"error":"from navidrome"}"#, "application/json"),
        )
        .expect(1)
        .mount(&navidrome)
        .await;
    let state = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(navidrome.uri()),
            ..Default::default()
        },
        ..Default::default()
    });
    let app = build_with((*state).clone(), app_routes(&StaticAssets::default()));

    let songs = call(
        &app,
        Method::GET,
        "/api/song?_start=0&_end=10",
        Some("navidrome-token"),
        None,
    )
    .await;
    assert_eq!(songs.total(), Some(7), "answered by Navidrome");
    let login = sign_in(&app, OWNER).await;
    assert_eq!(login.body["error"], "from navidrome");
    navidrome.verify().await;
}
