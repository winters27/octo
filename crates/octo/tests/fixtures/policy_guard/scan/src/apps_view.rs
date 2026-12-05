//! Seeded hit: the apps' view built or matched outside its two files.
fn f(view: &LibraryActionsView) -> bool {
    matches!(view, LibraryActionsView { enabled: true, .. })
}
