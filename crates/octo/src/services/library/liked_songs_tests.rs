use std::sync::atomic::AtomicUsize;

use super::*;

fn row(id: &str, title: &str, artist: &str, seconds: i32, words: &str, isrc: &str) -> Node {
    let text = serde_json::json!({
        "id": id, "title": title, "artist": artist, "duration": seconds, "explicitStatus": words,
        "isrc": [isrc], "starred": "2024-03-01T10:00:00Z",
    })
    .to_string();
    Node::parse(&text).expect("a row")
}

fn listed(title: &str, artist: &str, seconds: f64) -> Listed {
    Listed {
        title: title.into(),
        artist: artist.into(),
        seconds: Some(seconds),
        ..Listed::default()
    }
}

#[test]
fn a_song_found_online_is_liked_only_when_it_is_the_recording_they_like() {
    let index = LikedIndex::new(&[
        row("nd-angel", "Angel", "Massive Attack", 379, "", "GBAAA9800320"),
        row("nd-halo", "Halo", "Beyonce", 261, "explicit", ""),
    ]);
    let found = |song: &Listed| index.same_recording(song).map(|liked| liked.id.as_str());
    assert_eq!(found(&listed("Angel", "Massive Attack", 381.0)), Some("nd-angel"));
    assert_eq!(found(&listed("Angel (Live)", "Massive Attack", 379.0)), None);
    assert_eq!(
        found(&listed("Angel", "Massive Attack", 290.0)),
        None,
        "another cut"
    );
    assert_eq!(found(&listed("Angel", "Robbie Williams", 379.0)), None);
    let clean = Listed {
        words: CLEAN.into(),
        ..listed("Halo", "Beyonce", 261.0)
    };
    assert_eq!(found(&clean), None, "the clean edit is another recording");
    assert_eq!(found(&listed("Halo", "Beyonce", 261.0)), Some("nd-halo"));
    let coded = Listed {
        isrcs: vec!["GB-AAA-98-00320".into()],
        ..listed("Angel (Remastered)", "Massive Attack", 379.0)
    };
    assert_eq!(found(&coded), Some("nd-angel"));
    assert_eq!(
        index.by_id("nd-halo").map(|liked| liked.starred.as_str()),
        Some("2024-03-01T10:00:00Z")
    );
}

#[test]
fn a_song_without_a_heart_is_not_in_the_index() {
    let rated =
        Node::parse(r#"{"id":"a","title":"Angel","artist":"Massive Attack","duration":379}"#).expect("a row");
    assert!(LikedIndex::new(&[rated]).is_empty());
}

type Rows = BoxFuture<'static, Option<Arc<Vec<Node>>>>;

fn reads(count: &Arc<AtomicUsize>, id: &'static str) -> impl FnOnce() -> Rows {
    let count = Arc::clone(count);
    move || {
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            Some(Arc::new(vec![row(id, "Angel", "Massive Attack", 379, "", "")]))
        })
    }
}

#[tokio::test(start_paused = true)]
async fn many_rows_and_many_searches_share_one_read_of_the_likes() {
    let likes = Arc::new(LikedSongs::default());
    let count = Arc::new(AtomicUsize::new(0));
    let (kept, first) = likes.look("Amy", reads(&count, "a"));
    let (_, second) = likes.look("amy ", reads(&count, "a"));
    assert!(kept.is_none());
    assert!(first.expect("a read").await.is_some());
    assert!(second.expect("the same read").await.is_some());
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let (kept, reading) = likes.look("amy", reads(&count, "b"));
    assert!(kept.is_some_and(|index| index.by_id("a").is_some()));
    assert!(reading.is_none());

    tokio::time::advance(FRESH_FOR + Duration::from_secs(1)).await;
    let (kept, reading) = likes.look("amy", reads(&count, "b"));
    assert!(
        kept.is_some_and(|index| index.by_id("a").is_some()),
        "the old ones answer meanwhile"
    );
    assert!(
        reading
            .expect("a new read")
            .await
            .is_some_and(|index| index.by_id("b").is_some())
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_heart_given_while_the_likes_are_read_is_not_missed() {
    let likes = Arc::new(LikedSongs::default());
    let count = Arc::new(AtomicUsize::new(0));
    let (_, under_way) = likes.look("amy", reads(&count, "old"));
    likes.forget("AMY");
    under_way.expect("a read").await;
    let (kept, reading) = likes.look("amy", reads(&count, "new"));
    assert!(kept.is_none(), "what was read before the heart is not kept");
    assert!(
        reading
            .expect("a new read")
            .await
            .is_some_and(|index| index.by_id("new").is_some())
    );
}

#[tokio::test]
async fn a_failed_read_keeps_nothing_and_is_tried_again() {
    let likes = Arc::new(LikedSongs::default());
    let (_, failed) = likes.look("amy", || Box::pin(async { None }));
    assert!(failed.expect("a read").await.is_none());
    let count = Arc::new(AtomicUsize::new(0));
    let (_, again) = likes.look("amy", reads(&count, "a"));
    assert!(again.expect("another read").await.is_some());
}

#[tokio::test]
async fn only_the_listeners_who_asked_lately_are_kept() {
    let likes = Arc::new(LikedSongs::default());
    let count = Arc::new(AtomicUsize::new(0));
    for n in 0..LISTENERS_KEPT + 5 {
        let (_, reading) = likes.look(&format!("p{n}"), reads(&count, "a"));
        reading.expect("a read").await;
    }
    assert_eq!(likes.listeners.lock().len(), LISTENERS_KEPT);
}
