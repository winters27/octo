//! No hits: the same read under cfg(all(test, unix)).
#[cfg(all(test, unix))]
mod unix_tests {
    fn read(c: &Config) -> bool {
        c.library_actions.enabled
    }
}
