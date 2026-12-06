use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use chrono::Utc;
use octo_core::fingerprint::heart_gate::AcquisitionOrigin;
use parking_lot::Mutex;

use super::{
    GateParkedRecord, GateParkedStore, ParkedLeftoverRecord, ParkedRequestRecord, ParkedSettleRecord,
    RealStoreIo, RequestRecordKey, RequestWait, SettleOrigin, StoreIo, StoredAcquisitionTarget,
};
use crate::services::gate::Target;

fn sample_request(id: &str, person: &str, kept: u64) -> ParkedRequestRecord {
    ParkedRequestRecord {
        provider: "deezer".into(),
        external_id: id.into(),
        person: person.into(),
        origin: AcquisitionOrigin::Heart,
        target: StoredAcquisitionTarget::Shared,
        flac_only: false,
        targets: Some(vec![Target::MusicRoot]),
        kept_arrival: kept,
        held_since_utc: Utc::now(),
        lidarr_checked: false,
        wait: RequestWait::Request,
        picked_copy: None,
        gates: Vec::new(),
    }
}

struct RecordingIo {
    read_eio: AtomicBool,
    write_readonly: AtomicBool,
    kill_images: Mutex<Vec<String>>,
    writes: AtomicUsize,
}

impl Default for RecordingIo {
    fn default() -> Self {
        Self {
            read_eio: AtomicBool::new(false),
            write_readonly: AtomicBool::new(false),
            kill_images: Mutex::new(Vec::new()),
            writes: AtomicUsize::new(0),
        }
    }
}

impl StoreIo for RecordingIo {
    fn read_text(&self, path: &Path) -> io::Result<Option<String>> {
        if self.read_eio.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected EIO on read"));
        }
        RealStoreIo.read_text(path)
    }

    fn write_atomic(&self, path: &Path, contents: &str) -> io::Result<()> {
        if self.write_readonly.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "config folder is read-only",
            ));
        }
        RealStoreIo.write_atomic(path, contents)?;
        self.writes.fetch_add(1, Ordering::SeqCst);
        let snapshot = std::fs::read_to_string(path)?;
        self.kill_images.lock().push(snapshot);
        Ok(())
    }

    fn copy_aside(&self, from: &Path, to: &Path) -> io::Result<()> {
        RealStoreIo.copy_aside(from, to)
    }

    fn list_bad_copies(&self, path: &Path) -> Vec<String> {
        RealStoreIo.list_bad_copies(path)
    }
}

#[tokio::test]
async fn pending_loaded_records_survive_saves_until_reported_ended() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("gate-parked.json");

    let first = GateParkedStore::new(Some(path.clone()));
    first.upsert_request(sample_request("s1", "alice", 1));
    first.upsert_request(sample_request("s2", "bob", 2));
    first.upsert_request(sample_request("s3", "carol", 3));
    first.writes_done().await;

    // Restart: all three load as pending. Record 2 is still in flight while record 1 re-parks and
    // triggers a save.
    let second = GateParkedStore::new(Some(path.clone()));
    assert_eq!(second.pending_records().len(), 3);
    let mut reparked = sample_request("s1", "alice", 1);
    reparked.lidarr_checked = true;
    second.upsert_request(reparked);
    second.writes_done().await;

    // A restart right now still sees all three records, with s1 updated and s2/s3 preserved.
    let third = GateParkedStore::new(Some(path.clone()));
    assert_eq!(third.pending_records().len(), 3);
    assert!(third.has_request_record(&RequestRecordKey::new(
        "deezer",
        "s1",
        "alice",
        AcquisitionOrigin::Heart
    )));
    assert!(third.has_request_record(&RequestRecordKey::new(
        "deezer",
        "s2",
        "bob",
        AcquisitionOrigin::Heart
    )));
    assert!(third.has_request_record(&RequestRecordKey::new(
        "deezer",
        "s3",
        "carol",
        AcquisitionOrigin::Heart
    )));

    // Record 2 ends (for example, filed as Held): removed from the file and absent on next start.
    third.remove_request("deezer", "s2", "bob", AcquisitionOrigin::Heart);
    third.writes_done().await;

    let fourth = GateParkedStore::new(Some(path));
    assert_eq!(fourth.pending_records().len(), 2);
    assert!(!fourth.has_request_record(&RequestRecordKey::new(
        "deezer",
        "s2",
        "bob",
        AcquisitionOrigin::Heart
    )));
}

#[tokio::test]
async fn write_through_kill_images_six_hundred_parks_and_clean_drain() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("gate-parked.json");
    let io_seam = Arc::new(RecordingIo::default());
    let store = GateParkedStore::with_io(Some(path.clone()), Arc::clone(&io_seam) as Arc<dyn StoreIo>);

    for i in 1..=600u64 {
        let gen_id = store.upsert_request(sample_request(&format!("track-{i}"), "alice", i));
        store.flush_through(gen_id).await;
    }

    let write_count = io_seam.writes.load(Ordering::SeqCst);
    assert!((1..=600).contains(&write_count), "writes={write_count}");
    assert_eq!(store.write_count(), write_count as u64);

    // Every captured kill image parses cleanly, and the final kill image holds all 600 records.
    let images = io_seam.kill_images.lock().clone();
    assert_eq!(images.len(), write_count);
    for image in &images {
        let parsed: serde_json::Value = serde_json::from_str(image).expect("every kill image parses");
        assert!(parsed.get("records").and_then(|v| v.as_array()).is_some());
    }
    let last_dir = tempfile::tempdir().expect("kill temp");
    let last_path = last_dir.path().join("gate-parked.json");
    std::fs::write(&last_path, images.last().expect("last image")).expect("write kill image");
    let reloaded = GateParkedStore::new(Some(last_path));
    assert_eq!(reloaded.pending_records().len(), 600);

    // Clean drain performs zero additional writes.
    store.flush_now().await;
    assert_eq!(io_seam.writes.load(Ordering::SeqCst), write_count);
}

#[tokio::test]
async fn read_only_folder_parse_fail_bad_copy_persists_across_restarts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("gate-parked.json");
    let io_seam = Arc::new(RecordingIo::default());
    io_seam.write_readonly.store(true, Ordering::SeqCst);

    let store = GateParkedStore::with_io(Some(path.clone()), Arc::clone(&io_seam) as Arc<dyn StoreIo>);
    let gen_id = store.upsert_request(sample_request("ro-1", "alice", 1));
    store.flush_through(gen_id).await;

    let status = store.status();
    assert!(status.last_write_error.is_some());
    assert_eq!(
        status.request_count, 1,
        "park stands in memory even on write error"
    );

    // Next change after folder becomes writable succeeds and clears the card error.
    io_seam.write_readonly.store(false, Ordering::SeqCst);
    let gen_id2 = store.upsert_request(sample_request("ro-2", "bob", 2));
    store.flush_through(gen_id2).await;
    let recovered = store.status();
    assert!(recovered.last_write_error.is_none());
    assert_eq!(recovered.request_count, 2);

    // Corrupt file at start: copied aside as .bad-<ticks>, never deleted, still shown after a
    // second start.
    std::fs::write(&path, "{not-valid-json").expect("corrupt file");
    let after_corrupt = GateParkedStore::new(Some(path.clone()));
    let bad_first = after_corrupt.status().bad_copies;
    assert_eq!(bad_first.len(), 1);
    assert!(bad_first[0].contains("gate-parked.json.bad-"));
    assert!(PathBuf::from(&bad_first[0]).exists());

    // Write valid data over the main file and start again: the .bad copy remains and is reported.
    after_corrupt.upsert_request(sample_request("fresh", "alice", 3));
    after_corrupt.writes_done().await;
    let second_start = GateParkedStore::new(Some(path));
    let bad_second = second_start.status().bad_copies;
    assert_eq!(bad_second, bad_first);
    assert!(PathBuf::from(&bad_second[0]).exists());
    assert_eq!(second_start.pending_records().len(), 1);
}

#[tokio::test]
async fn io_error_memory_only_recovers_with_merge_late_reentry_and_tombstones() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("gate-parked.json");

    // Seed file with four records before the simulated read I/O error:
    // - "shared-key": present in file and updated in memory (in-memory must win)
    // - "file-only-kept": present only in file (must merge and trigger late re-entry)
    // - "file-only-unhearted": present only in file, unhearted during memory-only (must drop)
    // - "in-mem-unhearted": also added and unhearted during memory-only (must drop)
    let seed = GateParkedStore::new(Some(path.clone()));
    seed.upsert_request(sample_request("shared-key", "alice", 1));
    seed.upsert_request(sample_request("file-only-kept", "bob", 2));
    seed.upsert_request(sample_request("file-only-unhearted", "carol", 3));
    seed.upsert_request(sample_request("in-mem-unhearted", "dave", 4));
    seed.upsert_settle(ParkedSettleRecord {
        provider: "deezer".into(),
        external_id: "file-only-unhearted".into(),
        person: "carol".into(),
        pool_path: "/pool/carol.flac".into(),
        placed_path: "/music/song.flac".into(),
        size: 100,
        mtime_ns: 200,
        origin: SettleOrigin::Heart,
        targets: Some(vec![Target::MusicRoot, Target::Pool]),
    });
    seed.upsert_leftover(ParkedLeftoverRecord {
        id: "left-seed".into(),
        target: Target::MusicRoot,
        folders: vec!["/music/Artist/Album".into()],
    });
    seed.writes_done().await;
    let original_bytes = std::fs::read(&path).expect("original bytes");

    // Start with read returning EIO: not set aside, memory-only, 0 writes after 3 parks.
    let io_seam = Arc::new(RecordingIo::default());
    io_seam.read_eio.store(true, Ordering::SeqCst);
    let store = GateParkedStore::with_io(Some(path.clone()), Arc::clone(&io_seam) as Arc<dyn StoreIo>);
    assert!(store.status().memory_only);
    assert!(store.status().bad_copies.is_empty());

    let late_reentered: Arc<Mutex<Vec<GateParkedRecord>>> = Arc::default();
    let late_sink = Arc::clone(&late_reentered);
    store.set_late_load_handler(Arc::new(move |records| {
        late_sink.lock().extend(records);
    }));

    // Three parks while memory-only: zero disk writes and file bytes untouched.
    let mut mem_shared = sample_request("shared-key", "alice", 10);
    mem_shared.lidarr_checked = true;
    store.upsert_request(mem_shared);
    store.flush_now().await;
    store.upsert_request(sample_request("in-mem-unhearted", "dave", 11));
    store.flush_now().await;
    store.upsert_request(sample_request("mem-only-new", "eve", 12));
    store.flush_now().await;

    assert_eq!(io_seam.writes.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&path).expect("bytes unchanged"), original_bytes);

    // Unheart both the in-memory song (dave) and the file-only song (carol) while memory-only.
    store.take_back_person("deezer", "in-mem-unhearted", "dave");
    store.take_back_person("deezer", "file-only-unhearted", "carol");
    store.flush_now().await;
    assert_eq!(io_seam.writes.load(Ordering::SeqCst), 0);

    // Now the read succeeds: next park triggers merge, writes all surviving records, drops both
    // tombstoned songs (including carol's settle), keeps in-memory "shared-key", and forwards
    // merged file-only records for immediate re-entry.
    io_seam.read_eio.store(false, Ordering::SeqCst);
    let gen_id = store.upsert_request(sample_request("after-recovery", "frank", 13));
    store.flush_through(gen_id).await;

    assert!(!store.status().memory_only);
    assert_eq!(io_seam.writes.load(Ordering::SeqCst), 1);

    let merged = late_reentered.lock().clone();
    assert!(
        merged.iter().any(|r| matches!(
            r,
            GateParkedRecord::Request(req) if req.external_id == "file-only-kept"
        )),
        "file-only-kept must re-enter without restart"
    );
    assert!(
        merged.iter().any(|r| matches!(
            r,
            GateParkedRecord::Leftover(left) if left.id == "left-seed"
        )),
        "left-seed must merge"
    );
    assert!(
        !merged.iter().any(|r| matches!(
            r,
            GateParkedRecord::Request(req)
                if req.external_id == "file-only-unhearted"
                    || req.external_id == "in-mem-unhearted"
                    || req.external_id == "shared-key"
        )),
        "tombstoned and in-memory-shadowed keys must not re-enter: {merged:?}"
    );

    // Reload from disk and verify exact surviving records.
    let reloaded = GateParkedStore::new(Some(path));
    let recs = reloaded.pending_records();
    let shared = recs.iter().find_map(|r| match r {
        GateParkedRecord::Request(req) if req.external_id == "shared-key" => Some(req),
        _ => None,
    });
    assert!(
        shared.is_some_and(|r| r.lidarr_checked && r.kept_arrival == 10),
        "in-memory record must win over file's copy"
    );
    assert!(!recs.iter().any(|r| match r {
        GateParkedRecord::Request(req) => {
            req.external_id == "file-only-unhearted" || req.external_id == "in-mem-unhearted"
        }
        GateParkedRecord::Settle(s) => s.external_id == "file-only-unhearted",
        GateParkedRecord::Leftover(_) => false,
    }));
}
