//! The order each app pages a random list in: a new one when it asks for the first page, kept for
//! the pages after it, so no album comes twice and none is left out.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};

use parking_lot::Mutex;

/// Orders kept; past it all are forgotten and the next page starts a new one.
const MOST: usize = 10_000;

#[derive(Default)]
pub(super) struct Shuffles {
    seeds: Mutex<HashMap<(String, String), u64>>,
}

impl Shuffles {
    /// The seed of `user`'s random list in the app `client`, a new one on its first page.
    pub(super) fn seed(&self, user: Option<&str>, client: &str, first_page: bool) -> u64 {
        let key = (user.unwrap_or_default().to_string(), client.to_string());
        let mut seeds = self.seeds.lock();
        match seeds.get(&key) {
            Some(seed) if !first_page => *seed,
            _ => {
                if seeds.len() >= MOST {
                    seeds.clear();
                }
                let seed = RandomState::new().hash_one(&key);
                seeds.insert(key, seed);
                seed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pages_after_the_first_keep_its_order_for_each_app() {
        let shuffles = Shuffles::default();
        let first = shuffles.seed(Some("ann"), "app", true);
        assert_eq!(shuffles.seed(Some("ann"), "app", false), first);
        let other = shuffles.seed(Some("ann"), "other", false);
        assert_eq!(shuffles.seed(Some("ann"), "app", false), first);
        assert_ne!(other, first);
        assert_ne!(shuffles.seed(Some("ann"), "app", true), first, "a new first page");
    }
}
