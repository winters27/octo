//! The lookup against the real clients and one mock server, which answers as the catalog and the
//! music database answered for these very songs.

use std::sync::atomic::{AtomicUsize, Ordering};

use octo_core::settings::{AppSettings, SettingsStore};
use serde_json::{Value, json};
use url::Url;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::services::metadata::deezer_rate_limit_handler::DeezerRateLimitHandler;
use crate::services::metadata::deezer_rate_limiter::DeezerRateLimiter;

/// One song, as the catalog lists it and as the music database writes it.
#[derive(Clone, Copy)]
pub(crate) struct Listed {
    pub isrc: &'static str,
    /// The catalog's title, artist and album.
    pub title: &'static str,
    pub artist: &'static str,
    pub album: &'static str,
    /// The catalog's own page of it in `language`: title and album.
    pub at_home: Option<(&'static str, &'static str, &'static str)>,
    /// The music database's title, artist, sort name, country and alias; none when it has none.
    pub database: Option<(
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    )>,
    /// The album's title there, and the name one of its releases has.
    pub database_album: (&'static str, &'static str),
    pub seconds: i32,
}

pub(crate) const RICE_FIELD: Listed = Listed {
    isrc: "TWK970800801",
    title: "Rice Field",
    artist: "Jay Chou",
    album: "Capricorn",
    at_home: None,
    database: Some(("稻香", "周杰倫", "Chou, Jay", "TW", "Jay Chou")),
    database_album: ("魔杰座", "Capricorn"),
    seconds: 223,
};

pub(crate) const GIVE_ME_TIME: Listed = Listed {
    isrc: "TWK970800802",
    title: "Give Me the Time of a Song",
    database: Some(("給我一首歌的時間", "周杰倫", "Chou, Jay", "TW", "Jay Chou")),
    seconds: 253,
    ..RICE_FIELD
};

const PARTY_ANIMAL: Listed = Listed {
    isrc: "",
    title: "派對動物",
    artist: "Mayday",
    album: "自傳",
    at_home: None,
    database: Some(("派對動物", "五月天", "Mayday", "TW", "Mayday")),
    database_album: ("自傳", "History of Tomorrow"),
    seconds: 249,
};

const GURENGE: Listed = Listed {
    isrc: "JPE301900230",
    title: "Gurenge",
    artist: "LiSA",
    album: "Gurenge",
    at_home: Some(("ja", "紅蓮華", "紅蓮華")),
    database: Some(("紅蓮華", "LiSA", "LiSA", "JP", "Lisa")),
    database_album: ("紅蓮華", "紅蓮華"),
    seconds: 238,
};

const LEMON: Listed = Listed {
    isrc: "JPU901800157",
    title: "Lemon",
    artist: "Kenshi Yonezu",
    album: "Lemon",
    at_home: Some(("ja", "Lemon", "Lemon")),
    database: Some(("Lemon", "米津玄師", "Yonezu, Kenshi", "JP", "Kenshi Yonezu")),
    database_album: ("Lemon", "Lemon"),
    seconds: 255,
};

const SPRING_DAY: Listed = Listed {
    isrc: "KRA381700107",
    title: "Spring Day",
    artist: "BTS",
    album: "You Never Walk Alone",
    at_home: None,
    database: Some(("봄날", "BTS", "BTS", "KR", "방탄소년단")),
    database_album: ("You Never Walk Alone", "You Never Walk Alone"),
    seconds: 274,
};

const THROUGH_THE_NIGHT: Listed = Listed {
    isrc: "KRA381700868",
    title: "Through the Night",
    artist: "IU",
    album: "Palette",
    at_home: Some(("ko", "밤편지", "팔레트")),
    database: Some(("밤편지", "아이유", "IU", "KR", "IU")),
    database_album: ("팔레트", "Palette"),
    seconds: 253,
};

const GRUPPA_KROVI: Listed = Listed {
    isrc: "RUA218800001",
    title: "Gruppa krovi",
    artist: "Kino",
    album: "Gruppa krovi",
    at_home: None,
    database: Some(("Группа крови", "Кино", "Kino", "SU", "Kino")),
    database_album: ("Группа крови", "Gruppa krovi"),
    seconds: 285,
};

const TAMALLY_MAAK: Listed = Listed {
    isrc: "EGA010000001",
    title: "Tamally Maak",
    artist: "Amr Diab",
    album: "Tamally Maak",
    at_home: Some(("ar", "تملى معاك", "تملى معاك")),
    database: Some(("تملي معاك", "عمرو دياب", "Diab, Amr", "EG", "Amr Diab")),
    database_album: ("تملي معاك", "Tamally Maak"),
    seconds: 268,
};

const TUM_HI_HO: Listed = Listed {
    isrc: "INS181300001",
    title: "Tum Hi Ho",
    artist: "Arijit Singh",
    album: "Aashiqui 2",
    at_home: Some(("hi", "Tum Hi Ho", "Aashiqui 2")),
    database: Some(("Tum Hi Ho", "Arijit Singh", "Singh, Arijit", "IN", "अरिजीत सिंह")),
    database_album: ("Aashiqui 2", "Aashiqui 2"),
    seconds: 262,
};

const KAL_HO_NAA_HO: Listed = Listed {
    isrc: "INS180300001",
    title: "Kal Ho Naa Ho",
    artist: "Sonu Nigam",
    album: "Kal Ho Naa Ho",
    at_home: Some(("hi", "कल हो ना हो", "कल हो ना हो")),
    database: Some(("कल हो ना हो", "सोनू निगम", "Nigam, Sonu", "IN", "Sonu Nigam")),
    database_album: ("कल हो ना हो", "Kal Ho Naa Ho"),
    seconds: 321,
};

pub(crate) const BLANK_SPACE: Listed = Listed {
    isrc: "USCJY1431309",
    title: "Blank Space",
    artist: "Taylor Swift",
    album: "1989",
    at_home: Some(("ja", "ブランク・スペース", "1989～デラックス・エディション")),
    database: Some((
        "Blank Space",
        "Taylor Swift",
        "Swift, Taylor",
        "US",
        "テイラー・スウィフト",
    )),
    database_album: ("1989", "1989"),
    seconds: 231,
};

/// The catalog and the music database, for the songs they are given.
#[derive(Clone, Default)]
pub(crate) struct World {
    pub(crate) songs: Vec<Listed>,
    /// The codes the music database is too busy to answer about.
    pub busy: Vec<&'static str>,
    pub asked: Arc<AtomicUsize>,
}

impl World {
    pub fn of(songs: &[Listed]) -> World {
        World {
            songs: songs.to_vec(),
            ..Default::default()
        }
    }

    pub async fn serve(&self) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(any()).respond_with(self.clone()).mount(&server).await;
        server
    }

    fn id_of(at: usize) -> String {
        format!("00000000-0000-4000-8000-{:012}", at + 1)
    }

    fn page(song: &Listed, at: usize, language: &str) -> Value {
        let (title, album) = match song.at_home {
            Some((home, title, album)) if language.starts_with(home) => (title, album),
            _ => (song.title, song.album),
        };
        json!({
            "id": at + 1, "title": title, "duration": song.seconds, "isrc": song.isrc,
            "artist": {"id": at + 501, "name": song.artist},
            "album": {"id": at + 901, "title": album},
        })
    }

    fn recording(song: &Listed, at: usize) -> Option<Value> {
        let (title, artist, sort, country, alias) = song.database?;
        let (group, release) = song.database_album;
        let credit = json!([{"name": artist, "artist": {
            "id": Self::id_of(at + 100), "name": artist, "sort-name": sort, "country": country,
            "aliases": [{"name": alias, "sort-name": alias}],
        }}]);
        Some(json!({
            "id": Self::id_of(at), "title": title, "length": song.seconds * 1000,
            "artist-credit": credit,
            "releases": [
                {"id": Self::id_of(at + 200), "title": group, "status": "Official",
                 "release-group": {"id": group, "title": group}},
                {"id": Self::id_of(at + 300), "title": release, "status": "Official",
                 "release-group": {"id": group, "title": group}},
            ],
        }))
    }

    fn answer(&self, request: &Request) -> Option<Value> {
        let path = request.url.path();
        let language = request
            .headers
            .get("accept-language")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("en")
            .to_string();
        let songs = || self.songs.iter().enumerate();
        if let Some(code) = path.strip_prefix("/track/isrc:") {
            let (at, song) = songs().find(|(_, song)| song.isrc == code)?;
            return Some(Self::page(song, at, &language));
        }
        if let Some(id) = path.strip_prefix("/track/") {
            let (at, song) = songs().find(|(at, _)| (at + 1).to_string() == id)?;
            return Some(Self::page(song, at, &language));
        }
        if let Some(code) = path.strip_prefix("/ws/2/isrc/") {
            let recordings: Vec<Value> = songs()
                .filter(|(_, song)| song.isrc == code)
                .filter_map(|(at, song)| Self::recording(song, at))
                .collect();
            return (!recordings.is_empty()).then(|| json!({"isrc": code, "recordings": recordings}));
        }
        if let Some(id) = path.strip_prefix("/ws/2/recording/").filter(|id| !id.is_empty()) {
            let (at, song) = songs().find(|(at, _)| Self::id_of(*at) == id)?;
            return Self::recording(song, at);
        }
        if path == "/ws/2/recording" || path == "/ws/2/recording/" {
            let query = request
                .url
                .query_pairs()
                .find(|(name, _)| name == "query")
                .map(|(_, query)| query.into_owned())?;
            let recordings: Vec<Value> = songs()
                .filter(|(_, song)| song.database.is_some_and(|(title, ..)| query.contains(title)))
                .filter_map(|(at, song)| Self::recording(song, at))
                .collect();
            return Some(json!({"recordings": recordings}));
        }
        None
    }
}

impl Respond for World {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let path = request.url.path();
        if self.busy.iter().any(|code| path.ends_with(code)) {
            return ResponseTemplate::new(503);
        }
        match self.answer(request) {
            Some(answer) => ResponseTemplate::new(200).set_body_json(answer),
            None if path.starts_with("/ws/2/") => ResponseTemplate::new(404),
            None => ResponseTemplate::new(200).set_body_json(
                json!({"error": {"type": "DataException", "message": "no data", "code": 800}}),
            ),
        }
    }
}

pub(crate) fn clients(server: &MockServer) -> (Arc<DeezerMetadataService>, Arc<MusicBrainzClient>) {
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    let deezer = DeezerMetadataService::with_base_url(
        Arc::new(DeezerRateLimitHandler::new(Arc::new(DeezerRateLimiter::new()))),
        settings,
        server.uri(),
    );
    let music_brainz =
        MusicBrainzClient::with_base_url(Url::parse(&format!("{}/ws/2/", server.uri())).expect("an address"))
            .with_pace(
                Duration::from_millis(1),
                Duration::from_secs(5),
                Duration::from_millis(1),
            );
    (Arc::new(deezer), Arc::new(music_brainz))
}

fn ask(song: &Listed) -> NamesAsk {
    NamesAsk {
        title: song.title.into(),
        artist: song.artist.into(),
        album: song.album.into(),
        isrc: Some(song.isrc.to_string()).filter(|isrc| !isrc.is_empty()),
        seconds: Some(song.seconds),
        ..Default::default()
    }
}

async fn found(world: &World, ask: NamesAsk) -> LookedUp {
    let server = world.serve().await;
    let (deezer, music_brainz) = clients(&server);
    OwnNamesLookup::new(deezer, music_brainz).look_up(ask).await
}

#[tokio::test]
async fn songs_from_everywhere_are_named_as_their_artists_write_them() {
    let cases = [
        (RICE_FIELD, Some("稻香"), Some("魔杰座"), Some("周杰倫")),
        (PARTY_ANIMAL, None, None, Some("五月天")),
        (GURENGE, Some("紅蓮華"), Some("紅蓮華"), None),
        (LEMON, None, None, Some("米津玄師")),
        (SPRING_DAY, Some("봄날"), None, None),
        (THROUGH_THE_NIGHT, Some("밤편지"), Some("팔레트"), Some("아이유")),
        (
            GRUPPA_KROVI,
            Some("Группа крови"),
            Some("Группа крови"),
            Some("Кино"),
        ),
        (
            TAMALLY_MAAK,
            Some("تملى معاك"),
            Some("تملى معاك"),
            Some("عمرو دياب"),
        ),
        (TUM_HI_HO, None, None, None),
        (
            KAL_HO_NAA_HO,
            Some("कल हो ना हो"),
            Some("कल हो ना हो"),
            Some("सोनू निगम"),
        ),
        (BLANK_SPACE, None, None, None),
    ];
    let world = World::of(&cases.map(|(song, ..)| song));
    for (song, title, album, artist) in cases {
        let LookedUp::Answered(names) = found(&world, ask(&song)).await else {
            panic!("no answer for {}", song.title);
        };
        assert_eq!(names.title.as_deref(), title, "{}", song.title);
        assert_eq!(names.album.as_deref(), album, "{}", song.album);
        assert_eq!(
            names.artists.iter().find_map(KnownArtist::own_name),
            artist,
            "{}",
            song.artist
        );
    }
}

#[tokio::test]
async fn a_namesake_is_never_taken_for_the_artist() {
    let other_band = NamesAsk {
        artist: "Nightwish".into(),
        ..ask(&PARTY_ANIMAL)
    };
    assert_eq!(
        found(&World::of(&[PARTY_ANIMAL]), other_band).await,
        LookedUp::Answered(OwnNames::default())
    );
    let another_length = NamesAsk {
        seconds: Some(180),
        ..ask(&PARTY_ANIMAL)
    };
    assert_eq!(
        found(&World::of(&[PARTY_ANIMAL]), another_length).await,
        LookedUp::Answered(OwnNames::default())
    );
    let wrong_code = NamesAsk {
        artist: "JJ Lin".into(),
        ..ask(&RICE_FIELD)
    };
    assert_eq!(
        found(&World::of(&[RICE_FIELD]), wrong_code).await,
        LookedUp::Answered(OwnNames::default())
    );
}

#[tokio::test]
async fn a_song_nobody_could_be_asked_about_has_no_answer_and_is_asked_again() {
    let busy = World {
        busy: vec![RICE_FIELD.isrc],
        ..World::of(&[RICE_FIELD])
    };
    let server = busy.serve().await;
    let (deezer, music_brainz) = clients(&server);
    let lookup = OwnNamesLookup::new(deezer, music_brainz);
    assert_eq!(lookup.look_up(ask(&RICE_FIELD)).await, LookedUp::NoAnswer);
    let before = busy.asked.load(Ordering::SeqCst);
    assert_eq!(lookup.look_up(ask(&RICE_FIELD)).await, LookedUp::NoAnswer);
    assert!(busy.asked.load(Ordering::SeqCst) > before);
}

#[tokio::test]
async fn an_answer_is_kept_and_shared() {
    let world = World::of(&[RICE_FIELD]);
    let server = world.serve().await;
    let (deezer, music_brainz) = clients(&server);
    let lookup = OwnNamesLookup::new(deezer, music_brainz);
    let (one, two) = tokio::join!(lookup.look_up(ask(&RICE_FIELD)), lookup.look_up(ask(&RICE_FIELD)));
    assert_eq!(one, two);
    let after_both = world.asked.load(Ordering::SeqCst);
    assert_eq!(lookup.look_up(ask(&RICE_FIELD)).await, one);
    assert_eq!(world.asked.load(Ordering::SeqCst), after_both);
}

#[tokio::test]
async fn recording_by_title_skips_a_leading_recording_without_an_artist_id() {
    let server = MockServer::start().await;
    let mayday = World::recording(&PARTY_ANIMAL, 0).expect("recording");
    let blank_credit = json!({
        "id": World::id_of(99),
        "title": PARTY_ANIMAL.title,
        "length": PARTY_ANIMAL.seconds * 1000,
        "artist-credit": [],
    });
    let recording_json = mayday.clone();
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let path = request.url.path();
            if path == "/ws/2/recording" || path == "/ws/2/recording/" {
                ResponseTemplate::new(200)
                    .set_body_json(json!({"recordings": [blank_credit, recording_json]}))
            } else if path.strip_prefix("/ws/2/recording/") == Some(World::id_of(0).as_str()) {
                ResponseTemplate::new(200).set_body_json(mayday.clone())
            } else {
                ResponseTemplate::new(404)
            }
        })
        .mount(&server)
        .await;
    let (deezer, music_brainz) = clients(&server);
    let LookedUp::Answered(names) = OwnNamesLookup::new(deezer, music_brainz)
        .look_up(ask(&PARTY_ANIMAL))
        .await
    else {
        panic!("expected an answer");
    };
    assert_eq!(
        names.artists.iter().find_map(KnownArtist::own_name),
        Some("五月天")
    );
}

#[tokio::test]
async fn normalized_asks_share_the_kept_own_names_answer() {
    let world = World::of(&[RICE_FIELD]);
    let server = world.serve().await;
    let (deezer, music_brainz) = clients(&server);
    let lookup = OwnNamesLookup::new(deezer, music_brainz);

    let first = ask(&RICE_FIELD);
    let mut second = first.clone();
    second.title = format!("  {}  ", second.title);
    second.isrc = second.isrc.map(|code| format!(" {} ", code.to_lowercase()));

    let a = lookup.look_up(first).await;
    let asked_after_first = world.asked.load(Ordering::SeqCst);
    let b = lookup.look_up(second).await;
    assert_eq!(a, b);
    assert_eq!(world.asked.load(Ordering::SeqCst), asked_after_first);
}
