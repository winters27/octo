//! Seeded hit: code under cfg(any(test, x)) is built whenever x is.
#[cfg(any(test, feature = "x"))]
fn k(c: &Config) -> bool { c.library_actions.enabled }
