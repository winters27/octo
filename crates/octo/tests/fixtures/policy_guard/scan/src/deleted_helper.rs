//! Seeded hit: a call to a deleted helper.
fn f(a: &Settings) -> bool {
    upgrade_allowed(&a, None)
}
