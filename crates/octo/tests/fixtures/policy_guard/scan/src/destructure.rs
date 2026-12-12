//! Seeded hit: the gates destructured.
fn f(s: Gates) -> bool {
    let LibraryActionSettings { dry_run, .. } = s;
    dry_run
}
