use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use octo_core::settings::AppSettings;
use octo_gate_ticket::ViolationGuard;

use super::locks::LocksRef;
use super::test_kit::TestGate;
use crate::app::AppState;
use crate::services::common::base_download_service::PLACEMENT;

const POST_DROP_CHILD_ENV: &str = "OCTO_GATE_POST_DROP_ABORT_CHILD";

#[tokio::test]
async fn detached_task_violation_fails_guard_in_test_body() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");

    // Catch the panic raised when Guarded<TestGate> drops after a detached task records a
    // violation; std::panic::catch_unwind on drop verifies the failure surfaces in this test body.
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let tg = TestGate::new(music.path(), pool.path());
        let log = tg.violations.clone();
        let thread = std::thread::spawn(move || {
            log.record("detached task touched root without pass");
        });
        thread.join().expect("detached thread finished");
        drop(tg);
    }));

    let payload = panicked.expect_err("Guarded<TestGate> drop must panic on recorded violation");
    let msg = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        msg.contains("detached task touched root without pass"),
        "expected violation message in panic payload, got: {msg}"
    );
}

#[test]
fn post_drop_violation_aborts_child_process_with_thread_name() {
    if std::env::var_os(POST_DROP_CHILD_ENV).is_some() {
        let (log, guard) = ViolationGuard::pair();
        drop(guard);
        log.record("late detached task wrote after guard dropped");
        unreachable!("post-drop violation must abort the child process");
    }

    // Spawn the current test binary WITHOUT --nocapture so stdout/stderr capture is active,
    // proving the post-drop handler bypasses test capture by writing straight to raw stderr.
    let exe = std::env::current_exe().expect("current test binary");
    let output = Command::new(exe)
        .env(POST_DROP_CHILD_ENV, "1")
        .arg("--exact")
        .arg("services::gate::test_kit_tests::post_drop_violation_aborts_child_process_with_thread_name")
        .output()
        .expect("spawn child test binary");

    assert!(
        !output.status.success(),
        "child process must abort with non-zero exit status"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("late detached task wrote after guard dropped"),
        "raw stderr must contain the violation message, got: {stderr}"
    );
    assert!(
        stderr.contains("post_drop_violation_aborts_child_process_with_thread_name"),
        "raw stderr must contain the test thread name, got: {stderr}"
    );
}

#[tokio::test]
async fn app_state_wires_shared_gate_parts_to_write_gate_and_own_library() {
    let state = AppState::for_tests(AppSettings::default());
    let app_parts = state.gate_parts();

    // LibraryWriteGate exposes the same GateParts and shares the underlying RwLock.
    let lwg_parts = state
        .library_write_gate
        .gate_parts()
        .expect("LibraryWriteGate wired with GateParts");
    assert!(Arc::ptr_eq(&app_parts.gate, &lwg_parts.gate));

    // OwnLibraryService exposes the same GateParts via ServiceParts.gate.
    let own_parts = state.own_library.gate_parts();
    assert!(Arc::ptr_eq(&app_parts.gate, &own_parts.gate));

    // Holding LibraryWriteGate::begin_job blocks Locks::write via the shared Arc<RwLock<()>>.
    let job = state
        .library_write_gate
        .begin_job(crate::services::gate::test_kit::leaked_unlocked(), "TestJob")
        .await
        .expect("job acquired");
    let u = TestGate::mint_unlocked_with(app_parts.locks.clone());
    assert!(LocksRef::from_unlocked(&u).try_write_share().is_none());
    drop(job);
    assert!(LocksRef::from_unlocked(&u).try_write_share().is_some());

    // Holding PLACEMENT::placing through LocksRef blocks a second placement take.
    let u2 = TestGate::mint_unlocked_with(app_parts.locks.clone());
    let placing = PLACEMENT.placing(LocksRef::from_unlocked(&u2)).await;
    assert!(LocksRef::from_unlocked(&u).try_placement_lock().is_none());
    drop(placing);
    assert!(LocksRef::from_unlocked(&u).try_placement_lock().is_some());

    // Shutting down AppState's lifetime token stops the gate cleanly.
    state.lifetime.cancel();
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(app_parts.gate.app_token().is_cancelled());
}
