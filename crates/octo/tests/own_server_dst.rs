//! End-to-End Deterministic Simulation Torture (DST) Suite for Octo as its Own Subsonic Server.
//!
//! Normal `cargo test` / `cargo nextest run` executes a fast deterministic smoke sweep across all
//! 5 scenarios (4 seeds each, ~2-4s total).
//!
//! Deep 10,000+ seed EPYC torture sweeps run via the `#[ignore]` marathon entrypoint:
//! ```text
//! OCTO_DST_START=0 OCTO_DST_COUNT=10000 OCTO_DST_TMPDIR=/dev/shm/octo-dst \
//!   cargo nextest run --test own_server_dst own_server_dst_marathon -- --ignored --nocapture
//! ```
//! Single-seed instant reproduction:
//! ```text
//! OCTO_DST_SEED=4242 OCTO_DST_SCENARIO=backup \
//!   cargo nextest run --test own_server_dst own_server_dst_marathon -- --ignored --nocapture
//! ```

#[path = "own_server_dst/cluster.rs"]
mod cluster;
#[path = "own_server_dst/faults.rs"]
mod faults;
#[path = "own_server_dst/model.rs"]
mod model;
#[path = "own_server_dst/rng.rs"]
mod rng;
#[path = "own_server_dst/workloads.rs"]
mod workloads;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

#[tokio::test]
async fn dst_multi_db_crash_and_scope_linearizability() {
    for seed in 1..=4u64 {
        workloads::run_multi_db_crash_and_scope(seed, 45).await;
    }
}

#[tokio::test]
async fn dst_backup_corrupt_wipe_restore_equivalence() {
    for seed in 1..=4u64 {
        workloads::run_backup_corrupt_wipe_restore(seed).await;
    }
}

#[tokio::test]
async fn dst_navidrome_migration_crash_and_idempotency() {
    for seed in 1..=4u64 {
        workloads::run_navidrome_migration_crash_and_idempotency(seed).await;
    }
}

#[tokio::test]
async fn dst_concurrent_busy_storm_and_live_backup() {
    for seed in 1..=4u64 {
        workloads::run_concurrent_busy_storm_and_live_backup(seed).await;
    }
}

#[tokio::test]
async fn dst_auth_throttle_clock_and_revocation_isolation() {
    for seed in 1..=4u64 {
        workloads::run_auth_throttle_clock_and_revocation(seed).await;
    }
}

/// Deep multi-threaded EPYC marathon runner.
///
/// Environment variables:
/// - `OCTO_DST_SEED`: run a single exact seed (overrides `OCTO_DST_START` / `OCTO_DST_COUNT`).
/// - `OCTO_DST_START`: starting seed index (default `0`).
/// - `OCTO_DST_COUNT` or `OCTO_DST_SEEDS`: number of seeds to execute (default `256`).
/// - `OCTO_DST_STEPS`: steps per `multi` seed (default `40`).
/// - `OCTO_DST_SCENARIO`: `all` (default, rotates across all 5 scenarios per seed), or one of
///   `multi`, `backup`, `migration`, `storm`, `auth`.
/// - `OCTO_DST_WORKERS`: concurrent worker tasks (default `available_parallelism().clamp(1, 32)`).
/// - `OCTO_DST_TMPDIR`: optional base dir for SQLite temp dirs (e.g. `/dev/shm/octo-dst` for
///   tmpfs speed or an ext4 path for real fsync testing).
#[test]
#[ignore]
fn own_server_dst_marathon() {
    let scenario = std::env::var("OCTO_DST_SCENARIO")
        .unwrap_or_else(|_| "all".to_string())
        .to_ascii_lowercase();
    let steps: usize = std::env::var("OCTO_DST_STEPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);

    let (start_seed, count) = if let Ok(single) = std::env::var("OCTO_DST_SEED") {
        let s: u64 = single.parse().expect("OCTO_DST_SEED must be u64");
        (s, 1usize)
    } else {
        let start: u64 = std::env::var("OCTO_DST_START")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let cnt: usize = std::env::var("OCTO_DST_COUNT")
            .or_else(|_| std::env::var("OCTO_DST_SEEDS"))
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(256);
        (start, cnt)
    };

    let workers: usize = std::env::var("OCTO_DST_WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(1, 32)
        })
        .min(count.max(1));

    let started = Instant::now();
    let next_idx = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));

    println!(
        "[DST] Launching marathon: scenario={scenario} seeds={start_seed}..{} ({count} total) workers={workers} steps={steps}",
        start_seed + count as u64
    );

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let next_idx = Arc::clone(&next_idx);
            let completed = Arc::clone(&completed);
            let scenario = scenario.clone();
            handles.push(scope.spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build DST worker tokio runtime");
                loop {
                    let offset = next_idx.fetch_add(1, Ordering::Relaxed);
                    if offset >= count {
                        break;
                    }
                    let seed = start_seed + offset as u64;
                    rt.block_on(run_seed_for_scenario(&scenario, seed, steps));
                    let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                    if done.is_multiple_of(500) || done == count {
                        let secs = started.elapsed().as_secs_f64().max(0.001);
                        println!(
                            "[DST] progress: {done}/{count} seeds ({:.1} seeds/sec, {:.1}s elapsed)",
                            done as f64 / secs,
                            secs
                        );
                    }
                }
            }));
        }
        for h in handles {
            if let Err(panic) = h.join() {
                std::panic::resume_unwind(panic);
            }
        }
    });

    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    println!(
        "[DST] PASSED {count}/{count} seeds cleanly in {:.2}s ({:.1} seeds/sec)!",
        elapsed,
        count as f64 / elapsed
    );
}

async fn run_seed_for_scenario(scenario: &str, seed: u64, steps: usize) {
    match scenario {
        "multi" => workloads::run_multi_db_crash_and_scope(seed, steps).await,
        "backup" => workloads::run_backup_corrupt_wipe_restore(seed).await,
        "migration" => workloads::run_navidrome_migration_crash_and_idempotency(seed).await,
        "storm" => workloads::run_concurrent_busy_storm_and_live_backup(seed).await,
        "auth" => workloads::run_auth_throttle_clock_and_revocation(seed).await,
        _ => match seed % 5 {
            0 => workloads::run_multi_db_crash_and_scope(seed, steps).await,
            1 => workloads::run_backup_corrupt_wipe_restore(seed).await,
            2 => workloads::run_navidrome_migration_crash_and_idempotency(seed).await,
            3 => workloads::run_concurrent_busy_storm_and_live_backup(seed).await,
            _ => workloads::run_auth_throttle_clock_and_revocation(seed).await,
        },
    }
}
