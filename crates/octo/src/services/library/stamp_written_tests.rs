use std::io::Write;

use chrono::Utc;

use super::*;

/// 2026-11-27 06:22:31 UTC, with a fraction, as a file system shows a fresh write.
fn moment(seconds: u64, nanos: u32) -> SystemTime {
    UNIX_EPOCH + Duration::new(1_795_760_551 + seconds, nanos)
}

/// A clock fixed at `moment(seconds, nanos)`.
fn clock_at(seconds: u64, nanos: u32) -> Clock {
    Clock::fixed(chrono::DateTime::<Utc>::from(moment(seconds, nanos)))
}

fn file(dir: &Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).expect("written");
    path
}

fn shown(path: &Path) -> SystemTime {
    time_of(path).expect("a time")
}

#[test]
fn a_write_in_the_same_second_as_the_time_before_is_stamped_a_second_later() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = file(dir.path(), "a.flac", b"one");
    let before = moment(0, 400_000_000);
    let stamped = Stamper::new(clock_at(0, 900_000_000)).stamp(StampTarget::Path, &path, Some(before));
    let Stamped::At(stamp) = stamped else {
        panic!("stamped: {stamped:?}");
    };
    assert_eq!(shown(&path), moment(1, 0));
    assert_eq!(stamp.ticks(), ticks_of(moment(1, 0)));
    assert_eq!(stamp.size(), 3);
    assert!(stamp.is_for(&path.to_string_lossy()));
}

#[test]
fn rapid_writes_of_one_file_move_its_time_one_second_a_write() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = file(dir.path(), "a.flac", b"one");
    let stamper = Stamper::new(clock_at(5, 100));
    let mut before = Some(moment(5, 0));
    for write in 1..=3u64 {
        std::fs::write(&path, b"again").expect("written");
        stamper.stamp(StampTarget::Path, &path, before);
        assert_eq!(shown(&path), moment(5 + write, 0), "write {write}");
        before = time_of(&path);
    }
}

#[test]
fn a_stamp_is_now_when_the_time_before_is_older_and_a_new_file_has_no_time_before() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = file(dir.path(), "a.flac", b"one");
    let stamper = Stamper::new(clock_at(60, 700));
    stamper.stamp(StampTarget::Path, &path, Some(moment(10, 0)));
    assert_eq!(shown(&path), moment(60, 0));
    let fresh = file(dir.path(), "b.flac", b"two");
    stamper.stamp(StampTarget::Path, &fresh, None);
    assert_eq!(shown(&fresh), moment(60, 0));
}

#[test]
fn a_file_moved_over_another_is_stamped_after_the_replaced_files_time() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let target = file(dir.path(), "target.flac", b"old");
    // The replaced file was written within this very second.
    File::options()
        .write(true)
        .open(&target)
        .expect("opens")
        .set_modified(moment(30, 600_000_000))
        .expect("set");
    let replaced = time_of(&target);
    let staged = file(dir.path(), "staged.flac", b"new bytes");
    std::fs::rename(&staged, &target).expect("renamed");
    Stamper::new(clock_at(30, 900_000_000)).stamp(StampTarget::Path, &target, replaced);
    assert_eq!(shown(&target), moment(31, 0));
}

#[test]
fn the_writing_handle_carries_the_stamp() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("a.lrc");
    let mut handle = File::create(&path).expect("created");
    handle.write_all(b"[00:01.00] words").expect("written");
    let stamped = Stamper::new(clock_at(8, 5)).stamp(StampTarget::Handle(&handle), &path, None);
    drop(handle);
    assert!(matches!(stamped, Stamped::At(_)), "{stamped:?}");
    assert_eq!(shown(&path), moment(8, 0));
}

#[test]
fn a_failed_set_or_a_time_that_reads_back_as_another_is_unstamped_with_the_file_as_written() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = file(dir.path(), "a.flac", b"four");
    let failing =
        Stamper::new(clock_at(9, 0)).setting_with(Arc::new(|_: &File, _| Err(std::io::Error::other("busy"))));
    let stamped = failing.stamp(StampTarget::Path, &path, None);
    assert_eq!(
        stamped,
        Stamped::Unstamped {
            size: 4,
            ticks: ticks_of(shown(&path))
        }
    );
    assert_eq!(stamped.file_state(), (4, ticks_of(shown(&path))));
    assert!(stamped.stamp().is_none());

    // The set seems to work, but the file shows another time (a mount that rounds it its way).
    let other = Stamper::new(clock_at(9, 0)).setting_with(Arc::new(|file: &File, time: SystemTime| {
        file.set_modified(time + Duration::from_millis(250))
    }));
    let stamped = other.stamp(StampTarget::Path, &path, None);
    assert!(
        matches!(stamped, Stamped::Unstamped { size: 4, .. }),
        "{stamped:?}"
    );
}

#[test]
fn a_set_refused_for_permission_takes_the_written_time_only_when_it_is_a_later_second() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = file(dir.path(), "a.flac", b"four");
    File::options()
        .write(true)
        .open(&path)
        .expect("opens")
        .set_modified(moment(20, 300_000_000))
        .expect("set");
    let refused = Stamper::new(clock_at(20, 500_000_000)).setting_with(Arc::new(|_: &File, _| {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    }));
    // The write left the time at second 20; before it the file showed second 19: later, so kept.
    let stamped = refused.stamp(StampTarget::Path, &path, Some(moment(19, 900_000_000)));
    let Stamped::At(stamp) = stamped else {
        panic!("stamped: {stamped:?}");
    };
    assert_eq!(stamp.ticks(), ticks_of(moment(20, 300_000_000)));
}

/// A stamper whose exact set is refused for permission, its clock past `moment(25, 0)`.
fn refused_at_25() -> Stamper {
    Stamper::new(clock_at(25, 0)).setting_with(Arc::new(|_: &File, _| {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    }))
}

#[test]
fn a_refused_set_with_no_later_second_moves_the_time_on_by_writing_the_file_its_own_length() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = file(dir.path(), "a.flac", b"four");
    let set = |time| {
        File::options()
            .write(true)
            .open(&path)
            .expect("opens")
            .set_modified(time)
            .expect("set")
    };
    set(moment(20, 300_000_000));
    // Before the write the file showed the same second: Navidrome would not read it again.
    let stamped = refused_at_25().stamp(StampTarget::Path, &path, Some(moment(20, 100_000_000)));
    let Stamped::At(stamp) = stamped else {
        panic!("stamped: {stamped:?}");
    };
    assert!(shown(&path) >= moment(21, 0), "a later second than before");
    assert_eq!(stamp.ticks(), ticks_of(shown(&path)));
    assert_eq!(
        (stamp.size(), std::fs::read(&path).expect("read")),
        (4, b"four".to_vec())
    );

    // The write to move it on is refused too: no stamp.
    set(moment(20, 300_000_000));
    let failing = refused_at_25().bumping_with(Arc::new(|_: &Path| Err(std::io::Error::other("read only"))));
    let stamped = failing.stamp(StampTarget::Path, &path, Some(moment(20, 100_000_000)));
    assert!(
        matches!(stamped, Stamped::Unstamped { size: 4, .. }),
        "{stamped:?}"
    );
}

#[test]
fn a_time_the_mount_cut_to_the_second_is_the_same_second() {
    assert!(same_second_time(Some(moment(4, 570_150_111)), Some(moment(4, 0))));
    assert!(!same_second_time(Some(moment(4, 0)), Some(moment(5, 0))));
    assert!(same_second_time(None, None));
    assert!(!same_second_time(Some(moment(4, 0)), None));
}

#[test]
fn two_times_in_one_second_are_the_same_second() {
    let at = |seconds: u64, nanos: u32| ticks_of(moment(seconds, nanos));
    assert!(same_second(at(3, 0), at(3, 999_999_900)));
    assert!(!same_second(at(3, 999_999_900), at(4, 0)));
}

#[tokio::test]
async fn stamp_with_pass_sets_time_through_pass_and_refuses_stale_pass() {
    use crate::services::gate::{Target, TargetSet, TestGate};

    let dir = tempfile::tempdir().expect("temp dir");
    let music = dir.path().join("music");
    let pool = dir.path().join("pool");
    std::fs::create_dir_all(&music).expect("music");
    std::fs::create_dir_all(&pool).expect("pool");
    let song = music.join("track.flac");
    std::fs::write(&song, b"four").expect("write");

    let gate = TestGate::new(&music, &pool);
    let mut unlocked = gate.mint_unlocked();
    let pass = match gate
        .gate
        .point_one(
            &mut unlocked,
            TargetSet::music_root(),
            &crate::services::gate::GateCancel::none(),
        )
        .await
    {
        crate::services::gate::PointOneOutcome::Pass(p) => p.into_passes(),
        other => panic!("expected fresh pass, got {other:?}"),
    };

    let before = time_of_with_pass(&pass, &song).expect("time_of");
    assert!(before.is_some());

    let stamper = Stamper::new(Clock::fixed(chrono::DateTime::<chrono::Utc>::from(moment(
        1_700_000_025,
        0,
    ))));
    let stamped = stamper
        .stamp_with_pass(&pass, StampTarget::Path, &song, Some(moment(1_700_000_020, 0)))
        .expect("stamped");
    assert!(matches!(stamped, Stamped::At(_)), "{stamped:?}");
    assert_eq!(
        time_of_with_pass(&pass, &song).expect("reread"),
        Some(moment(1_700_000_025, 0))
    );

    gate.gate.bump_epoch_for_tests(Target::MusicRoot);
    let err = stamper
        .stamp_with_pass(&pass, StampTarget::Path, &song, None)
        .expect_err("stale pass refused");
    assert!(err.is_stale(), "{err:?}");
}

#[test]
fn a_stamper_in_octo_mode_leaves_the_time_the_write_left() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = file(dir.path(), "a.flac", b"one");
    let before = shown(&path);
    let stamped =
        Stamper::new(clock_at(40, 0))
            .in_octo_mode(true)
            .stamp(StampTarget::Path, &path, Some(moment(39, 0)));
    assert!(
        matches!(stamped, Stamped::Unstamped { size: 3, .. }),
        "{stamped:?}"
    );
    assert_eq!(shown(&path), before, "the time is as the write left it");
    let stamped = Stamper::new(clock_at(40, 0)).in_octo_mode(false).stamp(
        StampTarget::Path,
        &path,
        Some(moment(39, 0)),
    );
    assert!(matches!(stamped, Stamped::At(_)), "{stamped:?}");
}

#[tokio::test]
async fn stamp_with_pass_in_octo_mode_reads_the_file_through_the_pass_and_sets_nothing() {
    use crate::services::gate::{TargetSet, TestGate};

    let dir = tempfile::tempdir().expect("temp dir");
    let music = dir.path().join("music");
    let pool = dir.path().join("pool");
    std::fs::create_dir_all(&music).expect("music");
    std::fs::create_dir_all(&pool).expect("pool");
    let song = music.join("track.flac");
    std::fs::write(&song, b"four").expect("write");
    let gate = TestGate::new(&music, &pool);
    let mut unlocked = gate.mint_unlocked();
    let pass = match gate
        .gate
        .point_one(
            &mut unlocked,
            TargetSet::music_root(),
            &crate::services::gate::GateCancel::none(),
        )
        .await
    {
        crate::services::gate::PointOneOutcome::Pass(p) => p.into_passes(),
        other => panic!("expected fresh pass, got {other:?}"),
    };
    let before = time_of_with_pass(&pass, &song).expect("time_of");
    let stamped = Stamper::new(clock_at(1_700_000_025, 0))
        .in_octo_mode(true)
        .stamp_with_pass(&pass, StampTarget::Path, &song, Some(moment(1_700_000_020, 0)))
        .expect("read");
    assert!(
        matches!(stamped, Stamped::Unstamped { size: 4, .. }),
        "{stamped:?}"
    );
    assert_eq!(time_of_with_pass(&pass, &song).expect("reread"), before);
}
