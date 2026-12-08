use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use parking_lot::Mutex;
use tempfile::tempdir;

use super::gated_fs::{
    self, CopyKind, FileOps, GatePass, MusicEvent, MusicReports, PassSet, RealFileOps, RootDir, Roots,
    Target, WriteHooks,
};

#[derive(Default)]
pub(super) struct Recorder(pub Mutex<Vec<MusicEvent>>);

impl MusicReports for Recorder {
    fn report(&self, event: MusicEvent) {
        self.0.lock().push(event);
    }
}

pub(super) fn passes_with(music: &std::path::Path, pool: &std::path::Path, sink: Arc<Recorder>) -> PassSet {
    let roots = Roots::new(music, Some(pool));
    let ops: Arc<dyn FileOps> = Arc::new(RealFileOps);
    let pass = |target, root: &std::path::Path| {
        let epoch = Arc::new(AtomicU64::new(1));
        let dir = Arc::new(RootDir::open(root).expect("root"));
        GatePass::new(target, root.to_path_buf(), dir, epoch, 1)
            .with_roots(roots.clone())
            .with_file_ops(Arc::clone(&ops))
    };
    PassSet::new(
        [pass(Target::MusicRoot, music), pass(Target::Pool, pool)],
        roots.clone(),
    )
    .with_write_hooks(Some(Arc::new(WriteHooks { sink, tags: None })))
}

/// [`passes_with`] with the music root's pass only, as `on_music_passes` hands out.
pub(super) fn music_only_passes(
    music: &std::path::Path,
    pool: &std::path::Path,
    sink: Arc<Recorder>,
) -> PassSet {
    let roots = Roots::new(music, Some(pool));
    let dir = Arc::new(RootDir::open(music).expect("root"));
    let pass = GatePass::new(
        Target::MusicRoot,
        music.to_path_buf(),
        dir,
        Arc::new(AtomicU64::new(1)),
        1,
    )
    .with_roots(roots.clone())
    .with_file_ops(Arc::new(RealFileOps));
    PassSet::new([pass], roots).with_write_hooks(Some(Arc::new(WriteHooks { sink, tags: None })))
}

#[test]
fn guard_reports_its_final_stat_on_close() {
    let tmp = tempdir().expect("tmp");
    let (music, pool) = (tmp.path().join("music"), tmp.path().join("pool"));
    std::fs::create_dir_all(&music).expect("music");
    std::fs::create_dir_all(&pool).expect("pool");
    let sink = Arc::new(Recorder::default());
    let passes = passes_with(&music, &pool, Arc::clone(&sink));
    let path = music.join("a.flac");
    {
        let (mut file, _made) = gated_fs::create(&passes, &path).expect("create");
        std::io::Write::write_all(&mut file, b"12345").expect("write");
    }
    let events = sink.0.lock().clone();
    assert_eq!(events.len(), 1, "{events:?}");
    match &events[0] {
        MusicEvent::Wrote { path: p, stat } => {
            assert_eq!(p, &path);
            assert_eq!(stat.size, 5, "the stat is taken at close, after the write");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn every_mutation_reports_on_success_only() {
    let tmp = tempdir().expect("tmp");
    let (music, pool) = (tmp.path().join("music"), tmp.path().join("pool"));
    std::fs::create_dir_all(music.join("d")).expect("music");
    std::fs::create_dir_all(&pool).expect("pool");
    let sink = Arc::new(Recorder::default());
    let passes = passes_with(&music, &pool, Arc::clone(&sink));
    gated_fs::write(&passes, music.join("d/a.mp3"), b"x").expect("write");
    gated_fs::rename(&passes, music.join("d/a.mp3"), music.join("d/b.mp3")).expect("rename");
    gated_fs::copy(&passes, music.join("d/b.mp3"), music.join("d/c.mp3")).expect("copy");
    gated_fs::hard_link(&passes, music.join("d/c.mp3"), music.join("d/e.mp3")).expect("link");
    gated_fs::set_modified(&passes, music.join("d/e.mp3"), std::time::SystemTime::now()).expect("touch");
    gated_fs::write_atomic(&passes, music.join("d/f.mp3"), b"y").expect("atomic");
    gated_fs::remove_file(&passes, music.join("d/e.mp3")).expect("remove");
    assert!(gated_fs::remove_file(&passes, music.join("d/none.mp3")).is_err());
    let kinds: Vec<&'static str> = sink
        .0
        .lock()
        .iter()
        .map(|e| match e {
            MusicEvent::Wrote { .. } => "wrote",
            MusicEvent::Created { .. } => "created",
            MusicEvent::Moved { .. } => "moved",
            MusicEvent::Linked { .. } => "linked",
            MusicEvent::Removed { .. } => "removed",
            MusicEvent::Touched { .. } => "touched",
        })
        .collect();
    assert_eq!(
        kinds,
        ["wrote", "moved", "wrote", "linked", "touched", "wrote", "removed"]
    );
}

#[test]
fn temp_copy_kinds_and_only_staged_names_are_save_targets() {
    let tmp = tempdir().expect("tmp");
    let (music, pool) = (tmp.path().join("music"), tmp.path().join("pool"));
    std::fs::create_dir_all(&music).expect("music");
    std::fs::create_dir_all(&pool).expect("pool");
    let passes = passes_with(&music, &pool, Arc::new(Recorder::default()));
    let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(music.join("a.flac"), &bytes).expect("seed");
    let (copy, kind) =
        gated_fs::copy_for_edit(&passes, music.join("a.flac"), music.join(".octo-edit-r-1")).expect("copy");
    assert!(matches!(kind, CopyKind::Reflink | CopyKind::Streamed));
    drop(copy);
    assert_eq!(std::fs::read(music.join(".octo-edit-r-1")).expect("read"), bytes);
    assert!(gated_fs::copy_for_edit(&passes, music.join("a.flac"), music.join("plain.flac")).is_err());
    assert!(
        !music.join("plain.flac").exists(),
        "a refused copy leaves nothing"
    );
    assert!(gated_fs::open_staged(&passes, music.join("a.flac")).is_err());
}
