use std::sync::Arc;
use std::time::{Duration, SystemTime};

use octo_core::models::download::DownloadHistoryEntry;
use octo_media::cover::cover_image;
use octo_media::tags::{TagFile, TagPicture};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::test_support::flac;

fn sample_cover() -> Vec<u8> {
    std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/rust-migration/fixtures/covers/sample-cover.jpg"
    ))
    .expect("the sample cover")
}

/// The sample cover shrunk to `side`, a picture told apart from the sample by its size.
fn cover_at(side: u32) -> Vec<u8> {
    cover_image::fit_within(&sample_cover(), side)
}

fn side_of(picture: &[u8]) -> u32 {
    let (width, height) = cover_image::measure(picture).expect("a picture");
    width.max(height)
}

fn song(dir: &std::path::Path, name: &str, cover: Option<&[u8]>) -> String {
    let path = dir.join(name).to_string_lossy().into_owned();
    std::fs::write(&path, flac()).expect("written");
    if let Some(cover) = cover {
        let mut file = TagFile::open(&path).expect("opens");
        file.set_pictures(&[TagPicture::front_cover(cover.to_vec(), "image/jpeg")]);
        file.save_fixture().expect("saved");
    }
    path
}

fn entry(path: &str, cover: Option<String>) -> DownloadHistoryEntry {
    DownloadHistoryEntry {
        artist: "Zephyr Echo".into(),
        title: "Glass".into(),
        path: path.into(),
        cover_art_url: cover,
        downloaded_at: "2021-06-03T12:00:00.0000000Z".into(),
        ..Default::default()
    }
}

fn covers(budget: Duration) -> FetchedCovers {
    FetchedCovers::with_client(reqwest::Client::new(), budget)
}

/// A server of its own (never a pooled one), so the count of asks is this test's alone.
async fn serving(route: &str, picture: Vec<u8>, times: u64) -> MockServer {
    let server = MockServer::builder().start().await;
    Mock::given(method("GET"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(picture))
        .expect(times)
        .mount(&server)
        .await;
    server
}

#[test]
fn a_page_asks_small_unless_it_asks_for_more_than_200_px() {
    assert_eq!(side_for(None), SMALL_SIDE);
    assert_eq!(side_for(Some("")), SMALL_SIDE);
    assert_eq!(side_for(Some("96")), SMALL_SIDE);
    assert_eq!(side_for(Some("264")), LARGE_SIDE);
    assert_eq!(side_for(Some("lots")), SMALL_SIDE);
}

#[test]
fn the_cover_address_names_the_entry_by_when_it_was_written() {
    assert_eq!(
        entry_cover_path("2026-10-30T01:30:00.9766532Z"),
        "/api/admin/downloads/cover?at=2026-10-30T01%3A30%3A00.9766532Z"
    );
}

/// The song's own picture, made small, and the saved address never asked.
#[tokio::test]
async fn a_song_file_answers_with_its_own_picture() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = song(dir.path(), "song.flac", Some(&sample_cover()));
    let server = serving("/catalog.jpg", sample_cover(), 0).await;

    let picture = covers(FetchedCovers::FILE_BUDGET)
        .entry_cover(
            &entry(&path, Some(format!("{}/catalog.jpg", server.uri()))),
            SMALL_SIDE,
        )
        .await
        .expect("a cover");
    assert_eq!(side_of(&picture), SMALL_SIDE);
    server.verify().await;
}

/// A file with no picture of its own shows its folder's cover, named in any case.
#[tokio::test]
async fn a_file_without_a_picture_shows_its_folders_cover() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = song(dir.path(), "song.flac", None);
    std::fs::write(dir.path().join("notes.txt"), b"not a picture").expect("written");
    std::fs::write(dir.path().join("Folder.JPG"), cover_at(120)).expect("written");

    let picture = covers(FetchedCovers::FILE_BUDGET)
        .entry_cover(&entry(&path, None), SMALL_SIDE)
        .await
        .expect("a cover");
    assert_eq!(side_of(&picture), 120);
    assert_eq!(side_of(&song_picture(&path).expect("a picture")), 120);
}

/// A song whose file is gone is drawn from the saved address, fetched once and then kept; a
/// folder cover beside a gone file says nothing about the song.
#[tokio::test]
async fn a_gone_file_shows_the_saved_cover_fetched_once() {
    let dir = tempfile::tempdir().expect("a folder");
    std::fs::write(dir.path().join("cover.jpg"), cover_at(90)).expect("written");
    let gone = dir.path().join("gone.flac").to_string_lossy().into_owned();
    let server = serving("/catalog.jpg", sample_cover(), 1).await;
    let covers = covers(FetchedCovers::FILE_BUDGET);
    let gone_song = entry(&gone, Some(format!("{}/catalog.jpg", server.uri())));

    for _ in 0..2 {
        let picture = covers.entry_cover(&gone_song, LARGE_SIDE).await.expect("a cover");
        // The sample is 300 px, under the large side, so it comes back whole.
        assert_eq!(side_of(&picture), 300);
    }
    server.verify().await;
    assert!(
        covers
            .entry_cover(&entry(&gone, None), SMALL_SIDE)
            .await
            .is_none()
    );
}

/// A file slower than the budget gives way to the saved address this time, and its own
/// picture answers the next ask.
#[tokio::test]
async fn a_slow_file_gives_way_to_the_saved_cover_and_answers_next_time() {
    let server = serving("/catalog.jpg", sample_cover(), 1).await;
    let covers = covers(Duration::from_millis(50)).reading_songs_with(|_| {
        std::thread::sleep(Duration::from_millis(300));
        Some(cover_at(100))
    });
    let slow = entry("/music/slow.flac", Some(format!("{}/catalog.jpg", server.uri())));

    let first = covers.entry_cover(&slow, SMALL_SIDE).await.expect("a cover");
    assert_eq!(side_of(&first), SMALL_SIDE, "the saved cover, made small");

    let mut next = None;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let picture = covers.entry_cover(&slow, SMALL_SIDE).await.expect("a cover");
        if side_of(&picture) == 100 {
            next = Some(picture);
            break;
        }
    }
    assert!(next.is_some(), "the file's own picture answers once it is read");
    server.verify().await;
}

/// A file whose picture changes is read again; the same file is not.
#[tokio::test]
async fn a_changed_file_is_read_again() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = song(dir.path(), "song.flac", Some(&cover_at(100)));
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    let covers = covers(FetchedCovers::FILE_BUDGET).reading_songs_with(move |path| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        song_picture(path)
    });

    let before = covers
        .entry_cover(&entry(&path, None), SMALL_SIDE)
        .await
        .expect("a cover");
    assert_eq!(side_of(&before), 100);
    covers
        .entry_cover(&entry(&path, None), SMALL_SIDE)
        .await
        .expect("a cover");
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);

    let mut file = TagFile::open(&path).expect("opens");
    file.set_pictures(&[TagPicture::front_cover(cover_at(80), "image/jpeg")]);
    file.save_fixture().expect("saved");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .expect("opens")
        .set_modified(SystemTime::now() + Duration::from_secs(5))
        .expect("a later time");

    let after = covers
        .entry_cover(&entry(&path, None), SMALL_SIDE)
        .await
        .expect("a cover");
    assert_eq!(side_of(&after), 80);
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// An address that is not http, does not answer with a success, or answers with no picture
/// gives no cover.
#[tokio::test]
async fn an_address_without_a_picture_gives_no_cover() {
    let server = MockServer::start().await;
    Mock::given(path("/page.html"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>no cover</html>"))
        .mount(&server)
        .await;
    Mock::given(path("/gone.jpg"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let covers = covers(FetchedCovers::FILE_BUDGET);
    for url in [
        "ftp://example.test/cover.jpg".to_string(),
        "not an address".to_string(),
        format!("{}/page.html", server.uri()),
        format!("{}/gone.jpg", server.uri()),
    ] {
        assert!(covers.outside_cover(&url, SMALL_SIDE).await.is_none(), "{url}");
    }
}

/// A host that does not answer in time is asked again next time, never remembered as having no
/// cover.
#[tokio::test]
async fn an_address_that_does_not_answer_is_asked_again() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/cover.jpg"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(sample_cover())
                .set_delay(Duration::from_secs(1)),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path("/cover.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(sample_cover()))
        .with_priority(2)
        .mount(&server)
        .await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(200))
        .build()
        .expect("a client");
    let covers = FetchedCovers::with_client(client, FetchedCovers::FILE_BUDGET);
    let url = format!("{}/cover.jpg", server.uri());

    assert!(covers.outside_cover(&url, SMALL_SIDE).await.is_none());
    assert!(covers.outside_cover(&url, SMALL_SIDE).await.is_some());
}

#[tokio::test]
async fn stalled_disk_reads_do_not_starve_outside_cover_http_fetches() {
    let server = serving("/http.jpg", sample_cover(), 1).await;
    let gate = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let gate_reader = Arc::clone(&gate);
    let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let entered_reader = Arc::clone(&entered);

    let covers = Arc::new(covers(Duration::from_millis(40)).reading_songs_with(move |_| {
        entered_reader.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut open = gate_reader.0.lock();
        while !*open {
            gate_reader.1.wait(&mut open);
        }
        None
    }));

    // Occupy all 4 file_reads permits with stalled disk reads.
    let mut tasks = Vec::new();
    for i in 0..FetchedCovers::FILE_READS_AT_ONCE {
        let c = Arc::clone(&covers);
        tasks.push(tokio::spawn(async move {
            c.file_cover(&format!("/stalled/file-{i}.flac"), SMALL_SIDE).await
        }));
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while entered.load(std::sync::atomic::Ordering::SeqCst) < FetchedCovers::FILE_READS_AT_ONCE {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("all 4 file_reads permits acquired");

    // outside_cover must still succeed promptly using its separate http_reads semaphore.
    let pic = tokio::time::timeout(
        Duration::from_secs(2),
        covers.outside_cover(&format!("{}/http.jpg", server.uri()), SMALL_SIDE),
    )
    .await
    .expect("outside_cover not starved by stalled disk reads")
    .expect("a cover");
    assert_eq!(side_of(&pic), SMALL_SIDE);
    server.verify().await;

    *gate.0.lock() = true;
    gate.1.notify_all();
    for task in tasks {
        let _ = task.await;
    }
}

#[tokio::test]
async fn concurrent_timed_out_requests_dedupe_into_single_reader_and_populate_kept() {
    let dir = tempfile::tempdir().expect("a folder");
    let shared_slow = dir.path().join("shared-slow.flac").to_string_lossy().into_owned();
    let server = serving("/fallback.jpg", sample_cover(), 1).await;
    let gate = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let gate_reader = Arc::clone(&gate);
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reads_probe = Arc::clone(&reads);
    let (begins, begun) = std::sync::mpsc::channel();
    let file_cover = cover_at(100);

    let covers = Arc::new(covers(Duration::from_millis(40)).reading_songs_with(move |_| {
        reads_probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = begins.send(());
        let mut open = gate_reader.0.lock();
        while !*open {
            gate_reader.1.wait(&mut open);
        }
        Some(file_cover.clone())
    }));

    let url = format!("{}/fallback.jpg", server.uri());
    // Pre-warm the fallback outside cover so concurrent timeouts hit kept rather than racing HTTP.
    let warm = covers
        .outside_cover(&url, SMALL_SIDE)
        .await
        .expect("warm fallback cover");
    assert_eq!(side_of(&warm), SMALL_SIDE);
    let mut joins = Vec::new();
    for i in 0..20 {
        let c = Arc::clone(&covers);
        let mut e = entry(&shared_slow, Some(url.clone()));
        e.downloaded_at = format!("2021-06-03T12:00:{i:02}.0000000Z");
        joins.push(tokio::spawn(async move { c.entry_cover(&e, SMALL_SIDE).await }));
    }
    for j in joins {
        let pic = j.await.expect("join").expect("fallback cover");
        assert_eq!(side_of(&pic), SMALL_SIDE);
    }
    tokio::task::spawn_blocking(move || begun.recv())
        .await
        .expect("join")
        .expect("the file read began");
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Release the single reader and wait for in_flight_files to drain and kept to populate.
    *gate.0.lock() = true;
    gate.1.notify_all();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let drained = covers.in_flight_files.lock().is_empty();
            let populated = covers
                .kept
                .lock()
                .covers
                .keys()
                .filter(|k| k.starts_with("entry\n"))
                .count()
                == 20;
            if drained && populated {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("reader finished and populated kept");

    // All 20 entry keys were populated in kept by the single reader with the 100 px file cover.
    for i in 0..20 {
        let mut e = entry(&shared_slow, Some(url.clone()));
        e.downloaded_at = format!("2021-06-03T12:00:{i:02}.0000000Z");
        let pic = covers.entry_cover(&e, SMALL_SIDE).await.expect("cached cover");
        assert_eq!(side_of(&pic), 100);
    }
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    server.verify().await;
}

#[tokio::test]
async fn pending_file_reads_are_capped_and_saturated_callers_fall_back_without_caching_none() {
    let server = serving("/sat.jpg", sample_cover(), 1).await;
    let gate = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let gate_reader = Arc::clone(&gate);

    let covers = Arc::new(covers(Duration::from_millis(30)).reading_songs_with(move |_| {
        let mut open = gate_reader.0.lock();
        while !*open {
            gate_reader.1.wait(&mut open);
        }
        Some(cover_at(96))
    }));

    let url = format!("{}/sat.jpg", server.uri());
    // Fill MAX_PENDING_FILE_READS distinct stalled entries.
    for i in 0..(FetchedCovers::MAX_PENDING_FILE_READS + 10) {
        let e = entry(&format!("/stalled/distinct-{i}.flac"), Some(url.clone()));
        let pic = covers.entry_cover(&e, SMALL_SIDE).await.expect("fallback");
        assert_eq!(side_of(&pic), SMALL_SIDE);
    }
    assert_eq!(
        covers.in_flight_files.lock().len(),
        FetchedCovers::MAX_PENDING_FILE_READS
    );

    // A saturated file_cover call must return None immediately and NOT cache None in kept.
    let overflow_path = "/stalled/overflow.flac";
    assert!(covers.file_cover(overflow_path, SMALL_SIDE).await.is_none());
    assert!(
        !covers
            .kept
            .lock()
            .covers
            .keys()
            .any(|k| k.contains(overflow_path))
    );

    *gate.0.lock() = true;
    gate.1.notify_all();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !covers.in_flight_files.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("in_flight_files drained");

    // Now that slots are free, overflow_path reads cleanly from disk (proving None wasn't cached).
    let pic = covers
        .file_cover(overflow_path, SMALL_SIDE)
        .await
        .expect("read after drain");
    assert_eq!(side_of(&pic), 96);
    server.verify().await;
}
