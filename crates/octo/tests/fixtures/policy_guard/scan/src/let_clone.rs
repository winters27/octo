//! Seeded hit: a gate method on a name bound to a clone of the gates.
fn f(c: &Config, u: &str) -> bool {
    let a = c.library_actions.clone();
    a.is_allowed(Some(u))
}
