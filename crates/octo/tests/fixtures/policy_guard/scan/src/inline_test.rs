//! No hits: the same reads inside a test module.
pub fn real() -> u32 {
    1
}

#[cfg(test)]
mod tests {
    fn read(c: &Config) -> bool {
        c.library_actions.dry_run
    }

    fn raw(config: &Config) -> Option<String> {
        config.raw("LibraryActions:DryRun")
    }
}
