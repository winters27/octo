//! Seeded hit: the gates matched as a pattern.
fn f(s: &Gates) -> bool {
    matches!(s, LibraryActionSettings { enabled: true, .. })
}
