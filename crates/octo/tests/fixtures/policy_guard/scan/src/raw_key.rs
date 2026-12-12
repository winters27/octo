//! Seeded hit: a gate key read raw.
fn f(config: &Config) -> Option<String> {
    config.raw("LibraryActions:DryRun")
}
