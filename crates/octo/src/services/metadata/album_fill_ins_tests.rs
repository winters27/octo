use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use octo_core::models::domain::Album;

use super::album_fill_ins::{AlbumFillIns, FOUND_FOR, FillIn, KEEP, MISSING_FOR};

fn album(title: &str) -> Album {
    Album {
        title: title.to_string(),
        ..Album::default()
    }
}

fn title(fill_in: &FillIn) -> Option<String> {
    match fill_in {
        FillIn::Ready(Some(album)) => Some(album.title.clone()),
        _ => None,
    }
}

#[tokio::test]
async fn a_found_album_is_looked_up_once_and_reused() {
    let fill_ins = AlbumFillIns::new();
    let looks = Arc::new(AtomicUsize::new(0));
    for _ in 0..3 {
        let looks = looks.clone();
        let got = fill_ins
            .get("id:al-1".into(), Duration::from_secs(1), move || async move {
                looks.fetch_add(1, Ordering::SeqCst);
                Some(album("GNX"))
            })
            .await;
        assert_eq!(title(&got).as_deref(), Some("GNX"));
    }
    assert_eq!(looks.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn no_match_is_remembered_so_an_offline_server_waits_once() {
    let fill_ins = AlbumFillIns::new();
    let looks = Arc::new(AtomicUsize::new(0));
    for _ in 0..3 {
        let looks = looks.clone();
        let got = fill_ins
            .get("id:al-2".into(), Duration::from_secs(1), move || async move {
                looks.fetch_add(1, Ordering::SeqCst);
                None
            })
            .await;
        assert!(matches!(got, FillIn::Ready(None)));
    }
    assert_eq!(looks.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_slow_lookup_answers_pending_then_lands_for_the_next_open() {
    let fill_ins = AlbumFillIns::new();
    let first = fill_ins
        .get("id:al-3".into(), Duration::from_millis(400), || async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Some(album("DAMN."))
        })
        .await;
    assert!(
        matches!(first, FillIn::Pending),
        "the page does not wait past the budget"
    );
    tokio::time::sleep(Duration::from_secs(5)).await;
    let second = fill_ins
        .get("id:al-3".into(), Duration::from_millis(400), || async {
            panic!("the finished lookup is reused, not run again")
        })
        .await;
    assert_eq!(title(&second).as_deref(), Some("DAMN."));
}

#[tokio::test(start_paused = true)]
async fn pages_opened_while_a_lookup_runs_answer_at_once_and_start_no_other() {
    let fill_ins = AlbumFillIns::new();
    let looks = Arc::new(AtomicUsize::new(0));
    let open = |fill_ins: AlbumFillIns, looks: Arc<AtomicUsize>| async move {
        fill_ins
            .get("id:al-4".into(), Duration::from_secs(2), move || async move {
                looks.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(300)).await;
                Some(album("Mr. Morale"))
            })
            .await
    };
    let started = tokio::time::Instant::now();
    let (a, b, c) = tokio::join!(
        open(fill_ins.clone(), looks.clone()),
        open(fill_ins.clone(), looks.clone()),
        open(fill_ins.clone(), looks.clone()),
    );
    assert_eq!(
        title(&a).as_deref(),
        Some("Mr. Morale"),
        "the page that started it waited for it"
    );
    assert!(matches!(b, FillIn::Pending) && matches!(c, FillIn::Pending));
    assert_eq!(looks.load(Ordering::SeqCst), 1);
    assert!(started.elapsed() < Duration::from_secs(1));
    let again = open(fill_ins.clone(), looks.clone()).await;
    assert_eq!(title(&again).as_deref(), Some("Mr. Morale"));
    assert_eq!(looks.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_lookup_that_panics_is_remembered_as_no_match() {
    let fill_ins = AlbumFillIns::new();
    let got = fill_ins
        .get("id:al-5".into(), Duration::from_secs(1), || async {
            panic!("catalog client broke")
        })
        .await;
    assert!(matches!(got, FillIn::Ready(None)));
    assert!(matches!(fill_ins.known("id:al-5", Instant::now()), Some(None)));
}

#[test]
fn found_albums_last_a_day_and_misses_half_an_hour() {
    let fill_ins = AlbumFillIns::new();
    let now = Instant::now();
    fill_ins.remember_at("id:found", Some(album("A")), now);
    fill_ins.remember_at("id:missing", None, now);
    let just_before = |d: Duration| now + d - Duration::from_secs(1);
    assert!(fill_ins.known("id:missing", just_before(MISSING_FOR)).is_some());
    assert!(fill_ins.known("id:missing", now + MISSING_FOR).is_none());
    assert!(fill_ins.known("id:found", just_before(FOUND_FOR)).is_some());
    assert!(fill_ins.known("id:found", now + FOUND_FOR).is_none());
}

#[test]
fn it_never_keeps_more_than_its_cap() {
    let fill_ins = AlbumFillIns::new();
    let now = Instant::now();
    for i in 0..(KEEP + 50) {
        fill_ins.remember_at(&format!("id:{i}"), None, now + Duration::from_millis(i as u64));
    }
    assert_eq!(fill_ins.len(), KEEP);
    assert!(fill_ins.known("id:0", now).is_none(), "the stalest went first");
    assert!(fill_ins.known(&format!("id:{}", KEEP + 49), now).is_some());
}

#[test]
fn albums_are_keyed_by_id_and_by_names_when_there_is_none() {
    assert_eq!(
        AlbumFillIns::key(Some("al-9"), "Kendrick Lamar", "GNX"),
        "id:al-9"
    );
    assert_eq!(
        AlbumFillIns::key(Some(""), "Kendrick Lamar", "GNX"),
        AlbumFillIns::key(None, "kendrick lamar", "gnx")
    );
}
