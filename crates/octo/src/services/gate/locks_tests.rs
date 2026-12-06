use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use http_body_util::BodyExt;
use octo_core::settings::AppSettings;
use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock, Semaphore as TokioSemaphore};
use tower::ServiceExt;

use super::locks::{Locks, LocksRef, Unlocked};
use super::test_kit::TestGate;
use crate::app::AppState;

#[tokio::test]
async fn shared_locks_exclude_legacy_and_gated_callers() {
    let raw_sem = Arc::new(TokioSemaphore::new(1));
    let raw_rw = Arc::new(TokioRwLock::new(()));
    let raw_mutex = Arc::new(TokioMutex::new(()));

    let locks = Locks::sharing(Arc::clone(&raw_sem), Arc::clone(&raw_rw), Arc::clone(&raw_mutex));
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = tempfile::tempdir().expect("pool tempdir");
    let _test_gate = TestGate::new(dir.path(), pool.path());
    let unlocked = TestGate::mint_unlocked_with(locks);
    let lref = LocksRef::from_unlocked(&unlocked);

    // Gated download permit blocks raw semaphore.
    let permit = lref.download_permit().await.expect("permit");
    assert!(raw_sem.try_acquire().is_err());
    drop(permit);
    let raw_p = raw_sem.try_acquire().expect("raw permit");
    assert!(lref.try_download_permit().is_err());
    drop(raw_p);

    // Gated write share blocks raw exclusive write; raw exclusive write blocks gated share.
    let share = lref.write_share().await;
    assert!(raw_rw.try_write().is_err());
    drop(share);
    let raw_w = raw_rw.try_write().expect("raw write");
    assert!(lref.try_write_share().is_none());
    drop(raw_w);

    // Gated placement lock blocks raw placement mutex and vice versa.
    let placing = lref.placement_lock().await;
    assert!(raw_mutex.try_lock().is_err());
    drop(placing);
    let raw_m = raw_mutex.try_lock().expect("raw mutex");
    assert!(lref.try_placement_lock().is_none());
    drop(raw_m);
}

#[tokio::test]
async fn http_extractor_allows_one_unlocked_and_rejects_second() {
    let state = AppState::for_tests_guarded(AppSettings::default());

    async fn single_handler(unlocked: Unlocked) -> &'static str {
        let lref = LocksRef::from_unlocked(&unlocked);
        let _guard = lref.placement_lock().await;
        "ok"
    }

    async fn double_handler(_first: Unlocked, _second: Unlocked) -> &'static str {
        "never"
    }

    let router = Router::new()
        .route("/single", get(single_handler))
        .route("/double", get(double_handler))
        .with_state((*state).clone());

    let ok_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/single")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("single response");
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_body = ok_resp.into_body().collect().await.expect("body").to_bytes();
    assert_eq!(&ok_body[..], b"ok");

    // Extract twice on a fresh state without violation aborting the assertion test: check the 500
    // status and path name in the response, and verify the violation log recorded it.
    let bad_state = AppState::for_tests_guarded(AppSettings::default());
    let bad_router = Router::new()
        .route("/double-check", get(double_handler))
        .with_state((*bad_state).clone());
    let err_resp = bad_router
        .oneshot(
            Request::builder()
                .uri("/double-check")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("double response");
    assert_eq!(err_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let err_text =
        String::from_utf8_lossy(&err_resp.into_body().collect().await.expect("body").to_bytes()).into_owned();
    assert!(
        err_text.contains("/double-check"),
        "expected path in error body, got: {err_text}"
    );
    // Double extraction records a violation; verify the guard catches it on drop.
    let recorded = bad_state
        .placement_gate
        .violation_log()
        .expect("test violation log")
        .recorded();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].contains("/double-check"));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        drop(bad_state);
    }));
    assert!(
        caught.is_err(),
        "dropping Guarded with recorded violation must panic"
    );
}

#[tokio::test]
async fn pool_claims_and_naming_lock_borrow_capability_and_exclude_concurrent_callers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = tempfile::tempdir().expect("pool tempdir");
    let tg = TestGate::new(dir.path(), pool.path());
    let u1 = tg.mint_unlocked();
    let u2 = tg.mint_unlocked();
    let l1 = LocksRef::from_unlocked(&u1);
    let l2 = LocksRef::from_unlocked(&u2);

    let c1 = l1.pool_claim(&["b.flac", "a.flac", "a.flac"]).await;
    assert!(l2.try_pool_claim(&["a.flac"]).is_none());
    assert!(l2.try_pool_claim(&["b.flac"]).is_none());
    let c_other = l2.try_pool_claim(&["c.flac"]).expect("disjoint path free");
    drop(c1);
    let c2 = l2
        .try_pool_claim(&["a.flac", "b.flac"])
        .expect("freed after drop");
    drop(c2);
    drop(c_other);

    let n1 = l1.naming_lock().await;
    assert!(l2.try_naming_lock().is_none());
    drop(n1);
    let n2 = l2.naming_lock_owned().await;
    assert!(l1.try_naming_lock().is_none());
    drop(n2);
    assert!(l1.try_naming_lock().is_some());
}
