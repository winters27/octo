//! The lists a listener opened (an outside album, an artist's top songs, a held playlist, the
//! starred outside songs, a station they tuned in), each kind kept apart with a limit of its own,
//! so the next songs after a play are known for them too. In memory only.

use std::collections::HashMap;

use parking_lot::Mutex;

/// What kind of list a listener opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ListKind {
    Album,
    TopSongs,
    Held,
    Starred,
    /// A station, a chart or a song's similar songs as the listener got them.
    Station,
}

impl ListKind {
    /// How many lists of the kind a listener keeps; the oldest goes first.
    pub fn limit(self) -> usize {
        match self {
            ListKind::Album => 16,
            ListKind::TopSongs => 8,
            ListKind::Held => 16,
            ListKind::Starred => 2,
            ListKind::Station => 8,
        }
    }
}

/// Each listener's opened lists, newest first.
#[derive(Default)]
pub struct NextUpLists {
    lists: Mutex<HashMap<String, Vec<(ListKind, Vec<String>)>>>,
}

impl NextUpLists {
    /// How many listeners' lists are kept; one more forgets the one with the fewest lists.
    pub const MAX_LISTENERS: usize = 256;

    pub fn new() -> Self {
        Self::default()
    }

    /// `user` opened a list of `kind` holding `ids`, in their order. The same list opened again
    /// moves to the front.
    pub fn register(&self, user: &str, kind: ListKind, ids: Vec<String>) {
        let user = user.trim().to_lowercase();
        let ids: Vec<String> = ids.into_iter().filter(|id| !id.is_empty()).collect();
        if user.is_empty() || ids.is_empty() {
            return;
        }
        let mut lists = self.lists.lock();
        if !lists.contains_key(&user) && lists.len() >= Self::MAX_LISTENERS {
            if let Some(fewest) = lists
                .iter()
                .min_by_key(|(_, kept)| kept.len())
                .map(|(name, _)| name.clone())
            {
                lists.remove(&fewest);
            }
        }
        let kept = lists.entry(user).or_default();
        kept.retain(|(known_kind, known)| !(*known_kind == kind && *known == ids));
        kept.insert(0, (kind, ids));
        let mut of_kind = 0;
        kept.retain(|(known_kind, _)| {
            if *known_kind != kind {
                return true;
            }
            of_kind += 1;
            of_kind <= kind.limit()
        });
    }

    /// The newest list of `user`'s holding `id`.
    pub fn newest_holding(&self, user: &str, id: &str) -> Option<Vec<String>> {
        let user = user.trim().to_lowercase();
        self.lists
            .lock()
            .get(&user)?
            .iter()
            .find(|(_, ids)| ids.iter().any(|known| known == id))
            .map(|(_, ids)| ids.clone())
    }

    /// Every list of `user`'s, newest first.
    pub fn lists_of(&self, user: &str) -> Vec<Vec<String>> {
        let user = user.trim().to_lowercase();
        self.lists
            .lock()
            .get(&user)
            .map(|kept| kept.iter().map(|(_, ids)| ids.clone()).collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn each_kind_keeps_its_own_limit_and_the_newest_list_holding_a_song_wins() {
        let lists = NextUpLists::new();
        lists.register("Ann", ListKind::Album, ids(&["a1", "a2", "x"]));
        lists.register("ann", ListKind::TopSongs, ids(&["t1", "x", "t2"]));
        assert_eq!(lists.newest_holding("ANN", "x"), Some(ids(&["t1", "x", "t2"])));
        for i in 0..ListKind::Starred.limit() + 1 {
            lists.register("ann", ListKind::Starred, ids(&[&format!("s{i}")]));
        }
        // Starred kept its two newest; the album and the top songs are untouched.
        assert_eq!(lists.newest_holding("ann", "s0"), None);
        assert!(lists.newest_holding("ann", "s2").is_some());
        assert!(lists.newest_holding("ann", "a1").is_some());
        assert_eq!(lists.newest_holding("bob", "x"), None);
    }
}
