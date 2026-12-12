//! The seeded crate root: it declares a test-only child by path.
#[cfg(test)]
#[path = "t.rs"]
mod t;
