//! Where each playlist of a move goes, and which of its songs the one already here lacks.

use std::collections::{HashMap, HashSet};

use crate::services::user_data::PlaylistRecord;

pub(super) enum PlaylistPlace {
    Into(PlaylistRecord),
    New(String),
}

/// A playlist that was here before the move takes in at most one of the source's, so two of the
/// same name stay two, and a second run finds both again.
pub(super) struct PlaylistNames {
    held: Vec<PlaylistRecord>,
    taken: HashSet<String>,
    source: &'static str,
}

impl PlaylistNames {
    pub fn new(visible: Vec<PlaylistRecord>, owner: &str, source: &'static str) -> Self {
        let taken = visible.iter().map(|list| list.name.to_lowercase()).collect();
        let held = visible
            .into_iter()
            .filter(|list| list.owner.eq_ignore_ascii_case(owner) && !list.is_smart())
            .collect();
        Self { held, taken, source }
    }

    pub fn place(&mut self, name: &str, merge: bool) -> PlaylistPlace {
        let name = name.trim();
        let source = self.source;
        let tries = [name.to_string(), format!("{name} ({source})")]
            .into_iter()
            .chain((2..1000).map(|n| format!("{name} ({source} {n})")));
        for candidate in tries {
            let lower = candidate.to_lowercase();
            if merge
                && let Some(at) = self
                    .held
                    .iter()
                    .position(|list| list.name.to_lowercase() == lower)
            {
                return PlaylistPlace::Into(self.held.remove(at));
            }
            if self.taken.insert(lower) {
                return PlaylistPlace::New(candidate);
            }
        }
        PlaylistPlace::New(format!("{name} ({})", uuid::Uuid::new_v4().simple()))
    }
}

/// The songs of `wanted` that `held` lacks, in order. A song wanted twice is added until it is
/// there twice, and the same move again adds nothing.
pub(super) fn songs_to_add(held: &[String], wanted: Vec<String>) -> Vec<String> {
    let mut here: HashMap<&str, usize> = HashMap::new();
    for id in held {
        *here.entry(id.as_str()).or_default() += 1;
    }
    wanted
        .into_iter()
        .filter(|id| match here.get_mut(id.as_str()) {
            Some(left) if *left > 0 => {
                *left -= 1;
                false
            }
            _ => true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(id: &str, owner: &str, name: &str) -> PlaylistRecord {
        PlaylistRecord {
            id: id.to_string(),
            owner: owner.to_string(),
            name: name.to_string(),
            comment: String::new(),
            public: true,
            rules_json: None,
            created_utc: String::new(),
            updated_utc: String::new(),
            song_ids: Vec::new(),
        }
    }

    fn landed(place: PlaylistPlace) -> String {
        match place {
            PlaylistPlace::Into(held) => format!("into {}", held.id),
            PlaylistPlace::New(name) => format!("new {name}"),
        }
    }

    #[test]
    fn same_named_playlists_stay_apart_and_a_second_run_finds_each_again() {
        let mut first = PlaylistNames::new(Vec::new(), "anna", "Plex");
        assert_eq!(landed(first.place("Mix", true)), "new Mix");
        assert_eq!(landed(first.place("mix", true)), "new mix (Plex)");
        assert_eq!(landed(first.place("Mix", true)), "new Mix (Plex 2)");

        let here = vec![
            list("a", "anna", "Mix"),
            list("b", "anna", "mix (Plex)"),
            list("c", "anna", "Mix (Plex 2)"),
            list("d", "ben", "Roadtrip"),
        ];
        let mut again = PlaylistNames::new(here, "anna", "Plex");
        assert_eq!(landed(again.place("Mix", true)), "into a");
        assert_eq!(landed(again.place("mix", true)), "into b");
        assert_eq!(landed(again.place("Mix", true)), "into c");
        assert_eq!(landed(again.place("Roadtrip", true)), "new Roadtrip (Plex)");
    }

    #[test]
    fn a_song_listed_twice_is_kept_twice_and_never_piles_up() {
        let ids = |raw: &str| raw.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        assert_eq!(songs_to_add(&ids("a b"), ids("a c a b")), ids("c a"));
        assert!(songs_to_add(&ids("a b c a"), ids("a c a b")).is_empty());
    }
}
