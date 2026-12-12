//! Seeded hit: a queued job's caller rebuilt outside its two files.
fn f(job: &UpgradeJob) -> RunCaller {
    queued_job_caller(&job)
}
