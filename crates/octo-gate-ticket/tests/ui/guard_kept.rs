#![deny(unused_must_use, let_underscore_drop, clippy::let_underscore_must_use)]

use octo_gate_ticket::{Guarded, ViolationGuard};

fn make_guarded() -> Guarded<u32> {
    let (_log, guard) = ViolationGuard::pair();
    Guarded::new(1u32, guard)
}

fn main() {
    let guarded = make_guarded();
    assert_eq!(*guarded, 1);
}
