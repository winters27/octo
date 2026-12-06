//! Compile-fail and compile-pass proofs for `DriverKey` isolation.

#[test]
fn driver_key_ui_cases() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/spawn_without_key.rs");
    t.pass("tests/ui/start_with_key.rs");
}
