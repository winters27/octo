//! The limits on album note lookups: two run at a time and at most [`MOST_WAITING`] albums
//! wait, so a client asking about a whole library at once cannot queue unbounded work.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use octo_core::settings::{AppSettings, SettingsStore};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

const GROUP: &str = "22222222-2222-4222-8222-222222222222";

fn sources(base: &str) -> Sources {
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    Sources {
        music_brainz: Arc::new(MusicBrainzClient::with_base_url(
            url::Url::parse(&format!("{base}/ws/2/")).expect("an address"),
        )),
        last_fm: Arc::new(LastFmService::with_base_url(settings, &format!("{base}/lastfm/"))),
        languages: vec!["en".to_string()],
    }
}

fn album(n: usize) -> AlbumFacts {
    AlbumFacts {
        id: format!("album-{n}"),
        name: format!("Album {n}"),
        artist: "Artist".to_string(),
        release_id: String::new(),
        release_group_id: GROUP.to_string(),
    }
}

#[tokio::test]
async fn past_the_waiting_limit_an_ask_starts_no_lookup_and_still_gets_its_kept_notes() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().expect("temp dir");
    let notes = AlbumNotes::new(dir.path());
    notes.use_wiki(WikiSummary::with_bases(
        &format!("{}/w/api.php", server.uri()),
        Some(&server.uri()),
    ));
    let sources = sources(&server.uri());
    let stale = Utc::now().timestamp_millis() - i64::try_from(millis(FOUND_AGE)).expect("fits") - 60_000;

    let albums: Vec<AlbumFacts> = (0..=MOST_WAITING).map(album).collect();
    for facts in &albums {
        let kept = Stored {
            asked: facts.asked(),
            notes: "Kept.".to_string(),
            last_fm_url: String::new(),
            complete: true,
        };
        let body = serde_json::to_string(&kept).expect("a body");
        assert!(notes.cache().put(KIND, &facts.id, &body, stale).await);
    }

    for facts in &albums {
        assert_eq!(notes.notes(facts, &sources).await.notes, "Kept.");
    }
    assert_eq!(
        notes.waiting(),
        MOST_WAITING,
        "2001 stale asks start 2000 lookups"
    );
    assert_eq!(
        notes.turns.available_permits(),
        0,
        "{LOOKUPS_AT_ONCE} run, the rest wait their turn"
    );

    notes.set_first_wait(Duration::from_secs(30));
    let unseen = album(MOST_WAITING + 1);
    let answered = tokio::time::timeout(Duration::from_secs(5), notes.notes(&unseen, &sources))
        .await
        .expect("a first ask past the limit answers at once");
    assert_eq!(answered, Notes::default());
    assert_eq!(notes.waiting(), MOST_WAITING);
}

#[tokio::test]
async fn an_album_already_waiting_joins_its_lookup_and_leaves_the_waiting_set_when_it_ends() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let notes = AlbumNotes::new(dir.path());
    notes.use_wiki(WikiSummary::with_bases(
        &format!("{}/w/api.php", server.uri()),
        Some(&server.uri()),
    ));
    let sources = sources(&server.uri());
    let facts = album(1);

    let first = notes.start(&facts, &sources, Asker::Reply).expect("started");
    let joined = notes.start(&facts, &sources, Asker::Reply).expect("joined");
    assert_eq!(notes.waiting(), 1);
    first.await;
    joined.await;
    notes.settled(&facts.id).await;
    assert_eq!(notes.waiting(), 0);
}
