use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;
use octo_core::fingerprint::heart_gate::AcquisitionOrigin;
use parking_lot::Mutex;

use super::*;

#[derive(Default)]
struct MemoryIo {
    files: Mutex<HashMap<PathBuf, String>>,
    fail_read: AtomicBool,
}

impl MemoryIo {
    fn set_file(&self, path: &Path, content: &str) {
        self.files.lock().insert(path.to_path_buf(), content.to_string());
    }

    fn read_saved(&self, path: &Path) -> Option<String> {
        self.files.lock().get(path).cloned()
    }
}

impl StoreIo for MemoryIo {
    fn read_text(&self, path: &Path) -> io::Result<Option<String>> {
        if self.fail_read.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(5));
        }
        Ok(self.files.lock().get(path).cloned())
    }

    fn write_atomic(&self, path: &Path, contents: &str) -> io::Result<()> {
        self.files.lock().insert(path.to_path_buf(), contents.to_string());
        Ok(())
    }

    fn copy_aside(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut files = self.files.lock();
        let data = files
            .get(from)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))?;
        files.insert(to.to_path_buf(), data);
        Ok(())
    }

    fn list_bad_copies(&self, path: &Path) -> Vec<String> {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Vec::new();
        };
        let prefix = format!("{name}.bad-");
        let mut found: Vec<String> = self
            .files
            .lock()
            .keys()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
            .filter(|n| n.starts_with(&prefix))
            .map(str::to_string)
            .collect();
        found.sort();
        found
    }
}

fn sample_walk(id: &str, trigger: &str, person: &str, remaining: &[&str]) -> AlbumWalkRecord {
    AlbumWalkRecord {
        id: id.to_string(),
        provider: "test".to_string(),
        album_id: "alb-1".to_string(),
        trigger_song: trigger.to_string(),
        person: person.to_string(),
        origin: Some(AcquisitionOrigin::Heart),
        source_override: None,
        started_utc: Utc::now(),
        remaining: remaining.iter().map(|s| (*s).to_string()).collect(),
    }
}

#[tokio::test]
async fn write_through_shrink_remove_and_never_recreate_after_take_back() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("album-walks.json");
    let store = Arc::new(AlbumWalks::new(Some(path.clone())));

    let rec = sample_walk("w1", "t1", "alice", &["t2", "t3", "t4"]);
    store.upsert(rec);
    store.writes_done().await;

    assert!(store.track_ended("w1", "t2"));
    store.writes_done().await;

    let reloaded = AlbumWalks::new(Some(path.clone()));
    let loaded = reloaded.take_loaded_for_resume();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].remaining, vec!["t3", "t4"]);

    // Taking back the trigger heart removes the record; a track finishing afterward writes nothing back.
    let removed = store.remove_for_trigger("test", "t1", "Alice");
    assert_eq!(removed, vec!["w1"]);
    store.writes_done().await;

    assert!(!store.track_ended("w1", "t3"));
    store.writes_done().await;

    let reloaded_after = AlbumWalks::new(Some(path));
    assert!(reloaded_after.take_loaded_for_resume().is_empty());
}

#[tokio::test]
async fn corrupt_file_copies_aside_as_bad_and_reports_bad_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("album-walks.json");
    std::fs::write(&path, "{ not valid json").expect("written");

    let store = AlbumWalks::new(Some(path.clone()));
    assert!(store.take_loaded_for_resume().is_empty());
    match store.status() {
        AlbumWalksStatus::BadFile { copies } => {
            assert_eq!(copies.len(), 1);
            assert!(
                std::path::Path::new(&copies[0])
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("album-walks.json.bad-"))
            );
        }
        other => panic!("expected BadFile, got {other:?}"),
    }
}

#[tokio::test]
async fn io_error_stays_memory_only_merges_late_and_honors_tombstones() {
    let io = Arc::new(MemoryIo::default());
    let path = PathBuf::from("/cfg/album-walks.json");
    let disk_json = serde_json::to_string(&WalksFile {
        version: STORE_VERSION,
        walks: vec![
            sample_walk("w-old-keep", "t1", "alice", &["t2", "t3"]),
            sample_walk("w-old-gone", "t9", "bob", &["t10"]),
        ],
    })
    .expect("json");
    io.set_file(&path, &disk_json);
    io.fail_read.store(true, Ordering::SeqCst);

    let store = Arc::new(AlbumWalks::with_io(Some(path.clone()), io.clone()));
    assert!(matches!(store.status(), AlbumWalksStatus::ReadError { .. }));

    // While memory-only, mutations do not overwrite the unreadable file on disk.
    store.remove_for_trigger("test", "t9", "bob");
    store.upsert(sample_walk("w-new", "t5", "carol", &["t6"]));
    store.writes_done().await;
    assert_eq!(
        io.read_saved(&path).as_deref(),
        Some(disk_json.as_str()),
        "unreadable file must stay untouched while memory-only"
    );

    let late = Arc::new(Mutex::new(Vec::<AlbumWalkRecord>::new()));
    let late_sink = Arc::clone(&late);
    store.set_late_load_handler(Arc::new(move |records| {
        late_sink.lock().extend(records);
    }));

    // Once the file becomes readable, the next mutation merges late records minus tombstones.
    io.fail_read.store(false, Ordering::SeqCst);
    store.upsert(sample_walk("w-new-2", "t7", "dave", &["t8"]));
    store.writes_done().await;

    assert_eq!(store.status(), AlbumWalksStatus::Ok);
    let resumed: Vec<String> = late.lock().iter().map(|r| r.id.clone()).collect();
    assert_eq!(resumed, vec!["w-old-keep"]);

    let ids: HashSet<String> = store.snapshot().into_iter().map(|r| r.id).collect();
    assert!(ids.contains("w-old-keep"));
    assert!(ids.contains("w-new"));
    assert!(ids.contains("w-new-2"));
    assert!(!ids.contains("w-old-gone"), "tombstone drops removed walk");
}
