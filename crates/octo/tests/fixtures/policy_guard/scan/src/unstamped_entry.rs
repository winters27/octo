//! Seeded hit: a journal entry whose rehearsal is not from a stamp.
fn f(base: LibraryActionEntry) -> LibraryActionEntry {
    LibraryActionEntry { dry_run: true, ..base }
}
