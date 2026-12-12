//! Seeded hit: a gate read split over three lines.
fn f(state: &AppState) -> bool {
    state.settings.current()
        .library_actions
        .dry_run
}
