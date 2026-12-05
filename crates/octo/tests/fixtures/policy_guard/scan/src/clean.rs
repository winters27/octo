//! No hits: comments, strings, reading a token, and names that only start with a gate word.
// c.library_actions.dry_run and "LibraryActions:DryRun" in a comment.
fn notes() -> &'static str {
    "c.library_actions.dry_run"
}

fn admin_of(caller: &RunCaller) -> bool {
    match caller {
        RunCaller::Dashboard(admin) => !admin.user().is_empty(),
        _ => false,
    }
}

fn prefetch(settings: &Settings) -> bool {
    settings.prefetch.enabled
}

fn notices(a: &LibraryActionSettings) -> bool {
    !a.enabled_notice_kinds().is_empty() && a.review_enabled
}

fn review_key() -> &'static str {
    "LibraryActions:ReviewEnabled"
}
