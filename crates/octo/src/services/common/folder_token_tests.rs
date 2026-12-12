use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize};

fn quick() -> ProofTimes {
    ProofTimes {
        check_within: Duration::from_secs(5),
        retry_every: Duration::from_millis(10),
    }
}

/// `<dir>/.octo-incoming/held`, made.
fn held_root(dir: &Path) -> PathBuf {
    let root = dir.join(INCOMING_FOLDER_NAME).join(HELD_FOLDER_NAME);
    std::fs::create_dir_all(&root).expect("the held root");
    root
}

/// A uniquely named held file path in a hold folder under `root` (the folder made, the file not written).
fn held_path(root: &Path, name: &str) -> String {
    let folder = root.join("Track_test_1");
    std::fs::create_dir_all(&folder).expect("a hold folder");
    folder.join(unique_name(name)).to_string_lossy().into_owned()
}

/// A uniquely named held file under `root`, written.
fn held_file(root: &Path, name: &str) -> String {
    let path = held_path(root, name);
    std::fs::write(&path, b"sound").expect("a held file");
    path
}

fn mark(root: &Path, token: &str) {
    place_marker_now(&root.join(MARKER_NAME), &marker_text("test", token)).expect("a marker");
}

fn states(judged: Vec<Judged>) -> Vec<FileState> {
    judged.into_iter().map(|judged| judged.state).collect()
}

/// Waits until `done` answers true, looking every millisecond, failing after five seconds.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..5000 {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("timed out waiting until {what}");
}

#[test]
fn token_in_takes_only_a_well_formed_token() {
    let token = new_token();
    assert_eq!(token_in(&marker_text("head", &token)), Some(token.clone()));
    assert_eq!(token_in("Octo keeps held files here."), None);
    assert_eq!(token_in("token: short"), None);
    assert_eq!(token_in(&format!("token: {}", token.to_uppercase())), None);
}

#[test]
fn hold_root_of_finds_the_hold_root_else_the_parent() {
    let incoming = Path::new("music").join(INCOMING_FOLDER_NAME);
    let held = incoming.join(HELD_FOLDER_NAME);
    assert_eq!(
        hold_root_of(&held.join("Track_x").join("a.flac")),
        Some(held.clone())
    );
    let lidarr = incoming.join(LIDARR_HOLD_FOLDER_NAME);
    assert_eq!(hold_root_of(&lidarr.join("Album").join("a.flac")), Some(lidarr));
    assert_eq!(
        hold_root_of(&Path::new("tmp").join("a.flac")),
        Some(PathBuf::from("tmp"))
    );
}

#[test]
fn unique_names_are_told_from_plain_ones() {
    assert!(is_unique_path(&format!("held/x/{}", unique_name("Song.flac"))));
    assert!(!is_unique_path("held/x/Song.flac"));
    assert!(!is_unique_path(&format!("held/x/{}", new_token())));
    assert!(!is_unique_path(&format!(
        "held/x/{}-Song.flac",
        new_token().to_uppercase()
    )));
}

#[test]
fn a_first_file_mints_the_marker_and_is_stamped_with_it() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let path = held_file(&root, "a.flac");
    let judged = FolderProof::new(quick()).judge(&[(path, None)]);
    let MarkerRead::Token(token) = read_marker_now(&root) else {
        panic!("no marker minted");
    };
    assert_eq!(
        judged,
        vec![Judged {
            state: FileState::Present,
            stamped: Some(token)
        }]
    );
}

#[test]
fn a_stamped_file_is_present_or_gone_only_under_its_own_token() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let token = new_token();
    mark(&root, &token);
    let here = held_file(&root, "here.flac");
    let gone = held_path(&root, "gone.flac");
    let files = vec![(here, Some(token.clone())), (gone, Some(token))];
    let proof = FolderProof::new(quick());
    assert_eq!(
        states(proof.judge(&files)),
        vec![FileState::Present, FileState::Gone]
    );
    mark(&root, &new_token());
    assert_eq!(
        states(proof.judge(&files)),
        vec![FileState::CannotTell, FileState::CannotTell]
    );
}

#[test]
fn a_missing_root_cannot_be_told_and_is_not_made() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = dir.path().join(INCOMING_FOLDER_NAME).join(HELD_FOLDER_NAME);
    let path = root
        .join("Track_test_1")
        .join(unique_name("a.flac"))
        .to_string_lossy()
        .into_owned();
    let judged = FolderProof::new(quick()).judge(&[(path.clone(), Some(new_token())), (path, None)]);
    assert_eq!(judged, vec![Judged::CANNOT_TELL, Judged::CANNOT_TELL]);
    assert!(!root.exists());
}

/// T9.
#[test]
fn a_marker_that_changes_between_the_two_reads_stamps_nothing() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    mark(&root, &new_token());
    let path = held_file(&root, "a.flac");
    let judged = judge_root_now(
        &root,
        &MarkerRead::Token(new_token()),
        &[(path, None)],
        Duration::from_secs(5),
    );
    assert_eq!(judged, vec![Judged::CANNOT_TELL]);
}

/// Concurrent mint on a fresh folder: `first` read `Absent`, a sibling settled the marker before
/// `second`, so re-checking under the settled token stamps the file cleanly instead of parking.
#[test]
fn a_marker_minted_between_the_two_reads_rechecks_and_stamps() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let token = new_token();
    mark(&root, &token);
    let path = held_file(&root, "a.flac");
    let judged = judge_root_now(
        &root,
        &MarkerRead::Absent,
        &[(path, None)],
        Duration::from_secs(5),
    );
    assert_eq!(
        judged,
        vec![Judged {
            state: FileState::Present,
            stamped: Some(token),
        }]
    );
}

/// T23, the healed half.
#[test]
fn a_lost_marker_is_written_back_with_the_token_its_unique_files_carry() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let token = new_token();
    let here = held_file(&root, "here.flac");
    let gone = held_path(&root, "gone.flac");
    let owner = new_owner();
    register(
        owner,
        [(here.as_str(), token.as_str()), (gone.as_str(), token.as_str())],
    );
    let judged = FolderProof::new(quick()).judge(&[(here, Some(token.clone())), (gone, Some(token.clone()))]);
    assert_eq!(read_marker_now(&root), MarkerRead::Token(token));
    assert_eq!(states(judged), vec![FileState::Present, FileState::Gone]);
    register(owner, std::iter::empty::<(&str, &str)>());
}

/// T23, the half with nothing there.
#[test]
fn a_lost_marker_with_no_held_file_there_writes_nothing() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let token = new_token();
    let first = held_path(&root, "one.flac");
    let second = held_path(&root, "two.flac");
    let owner = new_owner();
    register(
        owner,
        [
            (first.as_str(), token.as_str()),
            (second.as_str(), token.as_str()),
        ],
    );
    let judged = FolderProof::new(quick()).judge(&[(first, Some(token.clone())), (second, Some(token))]);
    assert_eq!(judged, vec![Judged::CANNOT_TELL, Judged::CANNOT_TELL]);
    assert_eq!(read_marker_now(&root), MarkerRead::Absent);
    register(owner, std::iter::empty::<(&str, &str)>());
}

/// T33.
#[test]
fn a_plain_named_file_never_heals_or_mints_a_lost_marker() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let token = new_token();
    let folder = root.join("lidarr-follow-1");
    std::fs::create_dir_all(&folder).expect("a copy folder");
    let plain = folder.join("Song.flac").to_string_lossy().into_owned();
    std::fs::write(&plain, b"sound").expect("a plain held copy");
    let owner = new_owner();
    register(owner, [(plain.as_str(), token.as_str())]);
    let proof = FolderProof::new(quick());
    assert_eq!(
        proof.judge(&[(plain.clone(), Some(token))]),
        vec![Judged::CANNOT_TELL]
    );
    assert_eq!(proof.judge(&[(plain, None)]), vec![Judged::CANNOT_TELL]);
    assert_eq!(read_marker_now(&root), MarkerRead::Absent);
    register(owner, std::iter::empty::<(&str, &str)>());
}

/// T30.
#[test]
fn a_new_hold_after_a_lost_marker_heals_it_for_the_stamped_records() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let token = new_token();
    let old = held_file(&root, "old.flac");
    let owner = new_owner();
    register(owner, [(old.as_str(), token.as_str())]);
    let new = held_file(&root, "new.flac");
    let proof = FolderProof::new(quick());
    assert_eq!(
        proof.judge(&[(new, None)]),
        vec![Judged {
            state: FileState::Present,
            stamped: Some(token.clone())
        }]
    );
    assert_eq!(
        states(proof.judge(&[(old, Some(token))])),
        vec![FileState::Present]
    );
    register(owner, std::iter::empty::<(&str, &str)>());
}

/// T31.
#[test]
fn a_mint_in_a_bare_folder_never_speaks_for_a_share_file() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let share_token = new_token();
    let chain = held_path(&root, "chain.flac");
    let owner = new_owner();
    register(owner, [(chain.as_str(), share_token.as_str())]);
    let landed = held_file(&root, "landed.flac");
    let proof = FolderProof::new(quick());
    let judged = proof.judge(&[(landed, None)]);
    let MarkerRead::Token(bare) = read_marker_now(&root) else {
        panic!("the landed file minted nothing");
    };
    assert_ne!(bare, share_token);
    assert_eq!(judged[0].stamped, Some(bare));
    assert_eq!(proof.judge_known(&[chain]), vec![FileState::CannotTell]);
    register(owner, std::iter::empty::<(&str, &str)>());
}

/// T35, the judgment half.
#[test]
fn a_path_judged_with_no_record_is_stamped_and_later_told_gone() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    mark(&root, &new_token());
    let path = held_file(&root, "kept.flac");
    let proof = FolderProof::new(quick());
    assert_eq!(
        proof.judge_known(std::slice::from_ref(&path)),
        vec![FileState::Present]
    );
    assert!(registered_token(&path).is_some());
    std::fs::remove_file(&path).expect("removed");
    assert_eq!(proof.judge_known(&[path]), vec![FileState::Gone]);
}

#[test]
fn a_sweep_is_licensed_only_by_its_own_store() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let token = new_token();
    let path = held_file(&root, "a.flac");
    let owner = new_owner();
    register(owner, [(path.as_str(), token.as_str())]);
    assert!(owner_knows(owner, &root, &token));
    assert!(!owner_knows(new_owner(), &root, &token));
    add_seen(vec![(path, token.clone())]);
    assert!(!owner_knows(SEEN_OWNER, &root, &token));
    register(owner, std::iter::empty::<(&str, &str)>());
    assert!(!owner_knows(owner, &root, &token));
}

/// T8: a hung read costs its own root only, and a second ask past the limit starts nothing.
#[test]
fn a_hung_marker_read_holds_up_only_its_own_root() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let hung_root = held_root(&dir.path().join("hung"));
    let well_root = held_root(&dir.path().join("well"));
    let hung_file = held_file(&hung_root, "a.flac");
    let well_file = held_file(&well_root, "b.flac");
    let proof = FolderProof::new(ProofTimes {
        check_within: Duration::from_millis(200),
        retry_every: Duration::from_millis(10),
    });
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let reads = Arc::new(AtomicUsize::new(0));
    let (hung, counted) = (hung_root.clone(), reads.clone());
    *proof.before_read.lock() = Some(Arc::new(move |root: &Path| {
        if root == hung {
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = held.lock().recv();
        }
    }));
    assert_eq!(
        proof.judge(&[(hung_file.clone(), None)]),
        vec![Judged::CANNOT_TELL]
    );
    assert_eq!(proof.judge(&[(hung_file, None)]), vec![Judged::CANNOT_TELL]);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    // The hung root's read is still out; the healthy root gets the usual budget, so a loaded machine cannot fail it.
    proof.set_times(quick());
    let well = proof.judge(&[(well_file, None)]);
    assert_eq!(well[0].state, FileState::Present);
    assert!(matches!(read_marker_now(&well_root), MarkerRead::Token(_)));
    assert_eq!(read_marker_now(&hung_root), MarkerRead::Absent);
    let _ = release.send(());
}

/// T8: healthy asks for one root share one read.
#[test]
fn asks_for_one_root_share_one_marker_read() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let token = new_token();
    mark(&root, &token);
    let path = held_file(&root, "a.flac");
    let proof = FolderProof::new(quick());
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    *proof.before_read.lock() = Some(Arc::new(move |_: &Path| {
        counted.fetch_add(1, Ordering::SeqCst);
        let _ = held.lock().recv();
    }));
    let asks: Vec<_> = (0..2)
        .map(|_| {
            let (proof, path, token) = (proof.clone(), path.clone(), token.clone());
            std::thread::spawn(move || proof.judge(&[(path, Some(token))]))
        })
        .collect();
    wait_until("the second ask joined the first read", || {
        proof.joins.load(Ordering::SeqCst) == 1
    });
    let _ = release.send(());
    for ask in asks {
        assert_eq!(states(ask.join().expect("an ask")), vec![FileState::Present]);
    }
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

/// T19.
#[tokio::test]
async fn an_unstamped_waiter_wakes_only_on_its_file_seen_present() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let path = held_path(&root, "a.flac");
    let proof = FolderProof::new(quick());
    let woke = Arc::new(AtomicBool::new(false));
    let flag = woke.clone();
    proof.park(
        "Track:test:1",
        vec![(path.clone(), None)],
        Arc::new(move || {
            flag.store(true, Ordering::SeqCst);
            true
        }),
    );
    mark(&root, &new_token());
    for _ in 0..3 {
        proof.round().await;
    }
    assert!(!woke.load(Ordering::SeqCst));
    assert_eq!(proof.parked(), vec!["Track:test:1".to_string()]);
    std::fs::write(&path, b"sound").expect("the file back");
    proof.round().await;
    assert!(woke.load(Ordering::SeqCst));
    assert!(proof.parked().is_empty());
}

#[tokio::test]
async fn wait_told_answers_once_a_hidden_file_can_be_told() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let token = new_token();
    mark(&root, &token);
    let path = held_file(&root, "a.flac");
    let owner = new_owner();
    register(owner, [(path.as_str(), token.as_str())]);
    mark(&root, &new_token());
    let proof = FolderProof::new(quick());
    assert_eq!(
        proof.judge_known_async(vec![path.clone()]).await,
        vec![FileState::CannotTell]
    );
    let waiting = tokio::spawn({
        let (proof, path) = (proof.clone(), path.clone());
        async move {
            proof
                .wait_told_unlocked(crate::services::gate::test_kit::leaked_unlocked(), vec![path])
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while proof.parked().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the wait parked");
    mark(&root, &token);
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("told in time")
        .expect("the wait");
    register(owner, std::iter::empty::<(&str, &str)>());
}

#[tokio::test]
async fn wait_told_unlocked_answers_once_a_hidden_file_can_be_told() {
    let dir = tempfile::tempdir().expect("temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let root = dir.path().join(".octo-incoming/held");
    std::fs::create_dir_all(&root).expect("make hold root");
    let owner = new_owner();
    let token = new_token();
    let path = root.join("track_1/01.flac").to_string_lossy().into_owned();
    std::fs::create_dir_all(Path::new(&path).parent().expect("parent")).expect("parent");
    std::fs::write(&path, b"audio").expect("write");
    register(owner, [(path.as_str(), token.as_str())]);
    mark(&root, &new_token());

    let tg = crate::services::gate::test_kit::TestGate::new(dir.path(), pool.path());
    let mut unlocked = tg.mint_unlocked();
    let proof = FolderProof::new(quick());
    let (proof_bg, path_bg) = (proof.clone(), path.clone());
    let waiting = tokio::spawn(async move {
        proof_bg.wait_told_unlocked(&mut unlocked, vec![path_bg]).await;
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while proof.parked().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("wait parked");

    mark(&root, &token);
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("told in time")
        .expect("join");
    register(owner, std::iter::empty::<(&str, &str)>());
}

#[test]
fn hung_judge_root_spawns_only_one_thread_past_limit_and_recovers_after_finish() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let token = new_token();
    mark(&root, &token);
    let path = held_file(&root, "hung.flac");

    let proof = FolderProof::new(ProofTimes {
        check_within: Duration::from_millis(80),
        retry_every: Duration::from_millis(10),
    });
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_probe = calls.clone();
    *proof.before_judge.lock() = Some(Arc::new(move |_| {
        if calls_probe.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = release_rx.lock().recv();
        }
    }));

    // First call times out while its helper thread is still blocked.
    assert_eq!(
        proof.judge(&[(path.clone(), Some(token.clone()))]),
        vec![Judged::CANNOT_TELL]
    );
    // Repeated calls past the limit must not spawn more helper threads.
    for _ in 0..5 {
        assert_eq!(
            proof.judge(&[(path.clone(), Some(token.clone()))]),
            vec![Judged::CANNOT_TELL]
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Unblock the hung thread and wait until its guard removes its entry.
    let _ = release_tx.send(());
    wait_until("hung judge cleared", || proof.judges.lock().is_empty());

    // Healthy concurrent calls succeed without clobbering each other.
    proof.set_times(quick());
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let (proof, path, token) = (proof.clone(), path.clone(), token.clone());
            std::thread::spawn(move || proof.judge(&[(path, Some(token))]))
        })
        .collect();
    for h in handles {
        assert_eq!(states(h.join().expect("join")), vec![FileState::Present]);
    }
    assert!(proof.judges.lock().is_empty());
}

#[tokio::test]
#[allow(
    clippy::disallowed_methods,
    reason = "test harness hold points; no gate guard held"
)]
async fn dropping_folder_proof_cancels_sleeping_wait_loop_immediately() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let path = held_path(&root, "waiting.flac");
    let proof = FolderProof::new(ProofTimes {
        check_within: Duration::from_secs(5),
        retry_every: Duration::from_secs(60),
    });
    let mut done = proof.loop_done.subscribe();
    proof.park("Track:test:drop", vec![(path, None)], Arc::new(|| true));
    assert_eq!(proof.parked(), vec!["Track:test:drop".to_string()]);
    assert!(!*done.borrow());

    drop(proof);

    tokio::time::timeout(Duration::from_millis(500), done.wait_for(|&exited| exited))
        .await
        .expect("wait_loop exited promptly on drop")
        .expect("watch channel open");
}

#[tokio::test]
async fn cancelling_wait_told_unparks_waiter_and_empty_park_clears_existing() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let token = new_token();
    mark(&root, &token);
    let path = held_file(&root, "stuck.flac");
    let owner = new_owner();
    register(owner, [(path.as_str(), token.as_str())]);
    // Swap marker so judge_known returns CannotTell.
    mark(&root, &new_token());

    let proof = FolderProof::new(ProofTimes {
        check_within: Duration::from_secs(5),
        retry_every: Duration::from_secs(60),
    });

    // Park a waiter and then clear it with empty files.
    proof.park("manual", vec![(path.clone(), None)], Arc::new(|| true));
    assert_eq!(proof.parked(), vec!["manual".to_string()]);
    proof.park("manual", Vec::new(), Arc::new(|| true));
    assert!(proof.parked().is_empty());

    // Start wait_told and cancel it while parked.
    let task = tokio::spawn({
        let (proof, path) = (proof.clone(), path.clone());
        async move {
            proof
                .wait_told_unlocked(crate::services::gate::test_kit::leaked_unlocked(), vec![path])
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while proof.parked().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("wait_told parked");

    task.abort();
    let _ = task.await;
    assert!(proof.parked().is_empty());

    register(owner, std::iter::empty::<(&str, &str)>());
}

#[test]
fn path_registry_bounds_seen_owner_and_cleans_restamped_buckets() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    let mut reg = PathRegistry::default();
    let token_a = new_token();
    let token_b = new_token();

    // Insert 3,000 seen paths exceeding MAX_SEEN_PATHS (2,048).
    let mut batch = Vec::with_capacity(3_000);
    for i in 0..3_000 {
        let p = root.join("Track_test_1").join(format!("file-{i}.flac"));
        batch.push((p.to_string_lossy().into_owned(), token_a.clone()));
    }
    reg.add_seen(batch, MAX_SEEN_PATHS);
    assert_eq!(reg.seen_order.len(), MAX_SEEN_PATHS);
    let total_paths: usize = reg
        .by_owner
        .get(&SEEN_OWNER)
        .map(|roots| {
            roots
                .values()
                .flat_map(|tokens| tokens.values())
                .map(HashSet::len)
                .sum()
        })
        .unwrap_or(0);
    assert_eq!(total_paths, MAX_SEEN_PATHS);
    // Oldest evicted, newest retained.
    let oldest = root
        .join("Track_test_1")
        .join("file-0.flac")
        .to_string_lossy()
        .into_owned();
    let newest = root
        .join("Track_test_1")
        .join("file-2999.flac")
        .to_string_lossy()
        .into_owned();
    assert_eq!(reg.registered_token(&oldest), None);
    assert_eq!(reg.registered_token(&newest), Some(token_a.clone()));
    assert!(!reg.owner_knows(SEEN_OWNER, &root, &token_a));

    // Re-stamping a path under a new token removes it from the old token bucket and cleans empty buckets.
    let mut small = PathRegistry::default();
    small.add_seen(vec![(newest.clone(), token_a.clone())], MAX_SEEN_PATHS);
    assert_eq!(small.registered_token(&newest), Some(token_a.clone()));
    small.add_seen(vec![(newest.clone(), token_b.clone())], MAX_SEEN_PATHS);
    assert_eq!(small.registered_token(&newest), Some(token_b.clone()));
    let tokens_under_root = small
        .by_owner
        .get(&SEEN_OWNER)
        .and_then(|r| r.get(&root))
        .expect("root present");
    assert!(!tokens_under_root.contains_key(&token_a));
    assert!(tokens_under_root.contains_key(&token_b));

    // Store owner >= 1 takes precedence over SEEN_OWNER.
    small.register(1, [(newest.as_str(), token_a.as_str())]);
    assert_eq!(small.registered_token(&newest), Some(token_a));
}

#[test]
fn gone_seen_file_remains_judgeable_as_gone_on_repeat_check() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(dir.path());
    mark(&root, &new_token());
    let path = held_file(&root, "repeat_gone.flac");
    let proof = FolderProof::new(quick());
    assert_eq!(
        proof.judge_known(std::slice::from_ref(&path)),
        vec![FileState::Present]
    );
    std::fs::remove_file(&path).expect("removed");
    // Must stay Gone across repeated judge_known checks (wait_told -> re-check loop).
    assert_eq!(
        proof.judge_known(std::slice::from_ref(&path)),
        vec![FileState::Gone]
    );
    assert_eq!(
        proof.judge_known(std::slice::from_ref(&path)),
        vec![FileState::Gone]
    );
}
