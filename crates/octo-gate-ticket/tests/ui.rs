//! Compile-fail and compile-pass proofs for tickets, guard loans, `Guarded`, `Beside`, and
//! `!Send` quiet holds.

#[test]
fn gate_ticket_ui_cases() {
    let t = trybuild::TestCases::new();

    // Ticket and park proofs
    t.compile_fail("tests/ui/park_without_ticket.rs");
    t.compile_fail("tests/ui/ticket_outside_gate.rs");
    t.pass("tests/ui/park_with_ticket.rs");

    // Guard loan and child capability proofs
    t.compile_fail("tests/ui/check_under_guard.rs");
    t.compile_fail("tests/ui/check_under_slot_param.rs");
    t.compile_fail("tests/ui/child_borrows_locks.rs");
    t.compile_fail("tests/ui/child_checks.rs");
    t.compile_fail("tests/ui/mint_outside_gate.rs");
    t.compile_fail("tests/ui/await_root_under_guard.rs");
    t.pass("tests/ui/nested_guards.rs");
    t.pass("tests/ui/check_under_emptied_slot.rs");

    // Test violation guard proofs
    t.compile_fail("tests/ui/guard_discarded.rs");
    t.pass("tests/ui/guard_kept.rs");

    // Beside borrow proofs
    t.compile_fail("tests/ui/beside_then_guard.rs");
    t.compile_fail("tests/ui/guard_then_beside.rs");
    t.pass("tests/ui/beside_ok.rs");

    // Quiet hold thread-affinity proof
    t.compile_fail("tests/ui/quiet_hold_send.rs");
}
