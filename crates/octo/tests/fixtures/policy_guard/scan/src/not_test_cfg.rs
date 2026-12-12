//! Seeded hit: code under cfg(not(test)) is built in every release.
#[cfg(not(test))]
fn h(c: &Config) -> bool { c.library_actions.dry_run }
