//! What the Octo Music Graph says about an artist beyond the songs like theirs: which genres fit
//! them, and which of a genre's artists belong to it most. The graph lists a genre's artists by
//! how much they are played, so a famous name leads genres it barely touches; here an artist
//! counts for a genre by how many of the artists it links to are in the genre too, and an artist
//! listed under many genres counts less for each.

use std::collections::HashMap;

/// The genre lists are read into memory only up to this many entries: about sixteen times what
/// the shipped graph has.
pub(super) const MOST_GENRE_ENTRIES: u64 = 1_000_000;

/// An artist's share of links inside a genre below which the genre is not one of theirs.
const FEWEST_LINKS_SHARE: f64 = 0.1;

/// What a genre counts for an artist the graph does not list under it, against one it does.
const UNLISTED_SHARE: f64 = 0.6;

/// Keeps an artist with no links into the genre behind the others instead of at nothing.
const FIT_FLOOR: f64 = 0.05;

/// Names the graph keeps beside its genres that say what a release is, not what it sounds like.
const NOT_MUSIC: &[&str] = &[
    "audiobook",
    "ballad",
    "break-in",
    "comedy",
    "concert film",
    "contemporary",
    "dialogue",
    "dj battle tool",
    "early",
    "education",
    "educational",
    "field recording",
    "folk, world, & country",
    "health-fitness",
    "holiday",
    "incidental music",
    "instrumental",
    "interview",
    "keyboard",
    "modern",
    "monolog",
    "movie effects",
    "music video",
    "musical",
    "non-music",
    "novelty",
    "parody",
    "poetry",
    "political",
    "promotional",
    "public broadcast",
    "public service announcement",
    "radioplay",
    "special effects",
    "speech",
    "spoken word",
    "sport",
    "story",
    "technical",
    "theme",
    "vocal",
];

/// Whether a name the graph keeps as a genre says what the music sounds like.
pub(super) fn is_music_genre(name: &str) -> bool {
    !NOT_MUSIC.contains(&name.to_lowercase().as_str())
}

/// Which genres each artist is listed under, by the graph's own ids.
#[derive(Debug, Default)]
pub(super) struct ArtistGenres {
    by_artist: HashMap<u32, Vec<u32>>,
}

impl ArtistGenres {
    pub(super) fn add(&mut self, artist: u32, genre: u32) {
        let genres = self.by_artist.entry(artist).or_default();
        if genres.last() != Some(&genre) {
            genres.push(genre);
        }
    }

    fn of(&self, artist: u32) -> &[u32] {
        self.by_artist.get(&artist).map_or(&[], Vec::as_slice)
    }

    /// How much an artist with these links belongs to `genre`.
    pub(super) fn fit(&self, artist: u32, links: &[(u32, u16)], genre: u32) -> f64 {
        let total: f64 = links.iter().map(|(_, weight)| f64::from(*weight)).sum();
        let inside: f64 = links
            .iter()
            .filter(|(neighbor, _)| self.of(*neighbor).contains(&genre))
            .map(|(_, weight)| f64::from(*weight))
            .sum();
        let share = if total > 0.0 { inside / total } else { 0.0 };
        (share + FIT_FLOOR) / (self.of(artist).len() as f64 + 3.0).powf(0.75)
    }

    /// The genres that fit an artist with these links, best first, each with its score.
    pub(super) fn genres_of(&self, artist: u32, links: &[(u32, u16)]) -> Vec<(u32, f64)> {
        let total: f64 = links.iter().map(|(_, weight)| f64::from(*weight)).sum();
        if total <= 0.0 {
            return Vec::new();
        }
        let own = self.of(artist);
        let mut inside: HashMap<u32, f64> = HashMap::new();
        for (neighbor, weight) in links {
            for genre in self.of(*neighbor) {
                *inside.entry(*genre).or_default() += f64::from(*weight);
            }
        }
        let mut genres: Vec<(u32, f64)> = inside
            .into_iter()
            .map(|(genre, weight)| {
                let listed = if own.contains(&genre) { 1.0 } else { UNLISTED_SHARE };
                (genre, listed * weight / total)
            })
            .filter(|(_, share)| *share >= FEWEST_LINKS_SHARE)
            .collect();
        genres.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        genres
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_artist_whose_links_are_in_the_genre_outranks_a_famous_name_whose_links_are_not() {
        let mut genres = ArtistGenres::default();
        for artist in [1, 2, 3, 9] {
            genres.add(artist, 0);
        }
        for genre in 1..20 {
            genres.add(9, genre);
        }
        let insider = genres.fit(1, &[(2, 60_000), (3, 60_000)], 0);
        let famous = genres.fit(9, &[(50, 60_000), (51, 60_000)], 0);
        assert!(insider > famous * 5.0, "{insider} against {famous}");
    }

    #[test]
    fn an_artists_genres_come_from_the_artists_it_links_to_and_its_own_lead() {
        let mut genres = ArtistGenres::default();
        genres.add(1, 7);
        for neighbor in [2, 3] {
            genres.add(neighbor, 7);
            genres.add(neighbor, 8);
        }
        let found = genres.genres_of(1, &[(2, 50_000), (3, 50_000)]);
        assert_eq!(found.iter().map(|(genre, _)| *genre).collect::<Vec<_>>(), [7, 8]);
        assert!(genres.genres_of(1, &[]).is_empty());
        assert!(genres.genres_of(1, &[(40, 65_535)]).is_empty());
    }

    #[test]
    fn names_for_kinds_of_release_are_no_genres() {
        assert!(!is_music_genre("Non-Music"));
        assert!(!is_music_genre("Public Broadcast"));
        assert!(is_music_genre("Trip Hop"));
    }
}
