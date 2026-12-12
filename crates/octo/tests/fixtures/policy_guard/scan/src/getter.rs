//! Seeded hit: a getter that hands the gates out.
impl Holder {
    fn gates(&self) -> &LibraryActionSettings { &self.c.library_actions }
}
