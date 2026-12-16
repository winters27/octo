//! Which imported lists are a person's likes rather than a playlist they made, told by the name
//! the service itself gives them.

use octo_core::common::song_identity::SongIdentity;

/// What Spotify, YouTube Music, Deezer, Last.fm, SoundCloud and Yandex Music, and the tools that
/// export them, call a person's likes, in English and in Russian, as [`SongIdentity::key`] reads
/// it.
const LIKES: &[&str] = &[
    "liked",
    "likedsongs",
    "likedtracks",
    "likedmusic",
    "mylikedsongs",
    "yourlikedsongs",
    "lovedsongs",
    "lovedtracks",
    "mylikes",
    "likes",
    "мненравится",
    "любимыетреки",
    "избранное",
];

/// Whether a list of this name is someone's likes. A browser's "(1)" after a file saved twice is
/// not part of the name, and a playlist that only mentions liking something is a playlist.
pub fn is_likes_list(name: &str) -> bool {
    let name = name.trim();
    let name = name
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once('('))
        .filter(|(_, copy)| !copy.is_empty() && copy.bytes().all(|b| b.is_ascii_digit()))
        .map_or(name, |(name, _)| name);
    LIKES.contains(&SongIdentity::key(name).as_str())
}

#[cfg(test)]
mod tests {
    use super::{LIKES, SongIdentity, is_likes_list};

    #[test]
    fn yandex_music_likes_in_russian_are_likes() {
        for name in [
            "Мне нравится",
            "МНЕ НРАВИТСЯ",
            "Любимые треки",
            "Избранное (2)",
            " избранное ",
        ] {
            assert!(is_likes_list(name), "{name}");
        }
        for name in [
            "Мне нравится рок",
            "Любимые треки из Spotify",
            "Избранное 2024",
            "Нравится",
        ] {
            assert!(!is_likes_list(name), "{name}");
        }
    }

    #[test]
    fn every_likes_name_is_written_as_its_key() {
        for name in LIKES {
            assert_eq!(SongIdentity::key(name), *name);
        }
    }

    #[test]
    fn only_a_services_own_likes_are_likes() {
        for name in [
            "Liked Songs",
            "Liked_Songs",
            "liked songs (1)",
            " Loved Tracks ",
            "Liked Music",
            "liked",
        ] {
            assert!(is_likes_list(name), "{name}");
        }
        for name in [
            "Songs Mum liked",
            "Most liked 2024",
            "Liked by the band",
            "Favorites for the gym",
            "Road trip",
            "(1)",
            "",
        ] {
            assert!(!is_likes_list(name), "{name}");
        }
    }
}
