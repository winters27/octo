use std::collections::BTreeMap;

use super::*;
use crate::rules::{LibraryRules, RULE_TABLES};

struct Case {
    name: &'static str,
    lib: i64,
    path: &'static str,
    title: &'static str,
    album_artist: &'static str,
    tags: &'static [(&'static str, &'static str)],
}

impl Case {
    fn tags(&self) -> BTreeMap<String, String> {
        self.tags
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }
}

fn case_named(name: &str) -> &'static Case {
    CASES
        .iter()
        .find(|case| case.name == name)
        .expect("a case of that name")
}

const CASES: &[Case] = &[
    Case {
        name: "plain",
        lib: 1,
        path: "Spike Artist/Spike Album/t1.mp3",
        title: "Song 1",
        album_artist: "Spike Artist",
        tags: &[
            ("album", "Spike Album"),
            ("albumartist", "Spike Artist"),
            ("artist", "Spike Artist"),
            ("discnumber", "1"),
            ("recordingdate", "2020"),
            ("title", "Song 1"),
            ("tracknumber", "1"),
        ],
    },
    Case {
        name: "mbz",
        lib: 1,
        path: "A/B/01 x.flac",
        title: "X",
        album_artist: "A",
        tags: &[
            ("album", "B"),
            ("albumartist", "A"),
            ("discnumber", "1"),
            ("musicbrainz_albumid", "7d9e1f2a-2222-4a4a-8b8b-1c1c1c1c1c1c"),
            ("musicbrainz_trackid", "0f6a2c8e-1111-4c1b-9f9e-2b8b2b2b2b2b"),
            ("title", "X"),
            ("tracknumber", "1"),
        ],
    },
    Case {
        name: "unicode-quotes",
        lib: 1,
        path: "Guns N’ Roses/Appetite/03.mp3",
        title: "Nightrain",
        album_artist: "Guns N’ Roses",
        tags: &[
            ("album", "Appetite “Deluxe” – Edition"),
            ("albumartist", "Guns N’ Roses"),
            ("discnumber", "1"),
            ("releasedate", "1987-07-21"),
            ("title", "Nightrain"),
            ("tracknumber", "3"),
        ],
    },
    Case {
        name: "case-and-special-lower",
        lib: 1,
        path: "İstanbul/ΣΟΦΟΣ/a.ogg",
        title: "ÄÖÜ",
        album_artist: "İSTANBUL ΣΟΦΟΣ",
        tags: &[
            ("album", "ΣΟΦΟΣ ǅ"),
            ("albumartist", "İSTANBUL ΣΟΦΟΣ"),
            ("discnumber", "2"),
            ("title", "ÄÖÜ"),
            ("tracknumber", "2"),
        ],
    },
    Case {
        name: "no-album-artist",
        lib: 1,
        path: "x/y.mp3",
        title: "y",
        album_artist: "[Unknown Artist]",
        tags: &[("album", "Solo"), ("artist", "Solo Artist")],
    },
    Case {
        name: "compilation",
        lib: 1,
        path: "VA/Hits/01.mp3",
        title: "Hit",
        album_artist: "Various Artists",
        tags: &[
            ("album", "Hits"),
            ("artist", "Someone"),
            ("compilation", "1"),
            ("originaldate", "1999"),
            ("recordingdate", "2004"),
            ("title", "Hit"),
            ("tracknumber", "1"),
        ],
    },
    Case {
        name: "library-two",
        lib: 2,
        path: "Spike Artist/Spike Album/t1.mp3",
        title: "Song 1",
        album_artist: "Spike Artist",
        tags: &[
            ("album", "Spike Album"),
            ("albumartist", "Spike Artist"),
            ("discnumber", "1"),
            ("releasedate", "2020-01-02"),
            ("title", "Song 1"),
            ("tracknumber", "1"),
        ],
    },
    Case {
        name: "root-file",
        lib: 1,
        path: "loose.mp3",
        title: "loose",
        album_artist: "[Unknown Artist]",
        tags: &[],
    },
    Case {
        name: "nested-prefix",
        lib: 3,
        path: "Octo/Artist/Album/1.flac",
        title: "One",
        album_artist: "Artist",
        tags: &[
            ("album", "Album"),
            ("albumartist", "Artist"),
            ("albumversion", "Remastered"),
            ("date", "2001"),
            ("discnumber", "1"),
            ("releasedate", "2001"),
            ("title", "One"),
            ("tracknumber", "1"),
        ],
    },
    Case {
        name: "empty-everything",
        lib: 1,
        path: "e/f.wav",
        title: "",
        album_artist: "",
        tags: &[],
    },
];

/// (case, spec, album spec, GroupAlbumReleases, release date, id), from Navidrome's own code.
const PIDS: &[(&str, &str, &str, bool, &str, &str)] = &[
    (
        "plain",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "",
        "2cG0HAikkNXry5DCArQOHG",
    ),
    (
        "plain",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "14IIS1vywWJx3HWNAsqebc",
    ),
    ("plain", "folder", "folder", false, "", "2Fb2x9mwy4lv6NTD2rWeCf"),
    (
        "plain",
        "albumartistid,album",
        "albumartistid,album",
        false,
        "",
        "2tvSozHn2VymFtIE1s3gs6",
    ),
    (
        "plain",
        "musicbrainz_albumid|folder",
        "musicbrainz_albumid|folder",
        false,
        "",
        "2Fb2x9mwy4lv6NTD2rWeCf",
    ),
    (
        "plain",
        "album_legacy",
        "album_legacy",
        false,
        "",
        "1N77U38mtuJZmNJBpEWRtH",
    ),
    (
        "plain",
        "album_legacy",
        "album_legacy",
        true,
        "",
        "1N77U38mtuJZmNJBpEWRtH",
    ),
    (
        "plain",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "",
        "5MxjaVSSIkPvG601ondGlF",
    ),
    (
        "plain",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "0p8DP1qUOzTrNunROBsTSC",
    ),
    (
        "plain",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "folder",
        false,
        "",
        "7rvsMvayC6h0UnQo6qpIxS",
    ),
    (
        "plain",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "",
        "34OhTmY6HPtPsazRtm1xgB",
    ),
    (
        "plain",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "34OhTmY6HPtPsazRtm1xgB",
    ),
    (
        "plain",
        "track_legacy",
        "folder",
        false,
        "",
        "34OhTmY6HPtPsazRtm1xgB",
    ),
    (
        "plain",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "",
        "7HhWO4NCU9mDyllo50zbs2",
    ),
    (
        "plain",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "7HhWO4NCU9mDyllo50zbs2",
    ),
    (
        "plain",
        "title|folder",
        "folder",
        false,
        "",
        "7HhWO4NCU9mDyllo50zbs2",
    ),
    (
        "plain",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "",
        "4luHsrF5fMUFmJEsxhFgDY",
    ),
    (
        "plain",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "4luHsrF5fMUFmJEsxhFgDY",
    ),
    (
        "plain",
        "musicbrainz_trackid|folder,title",
        "folder",
        false,
        "",
        "4luHsrF5fMUFmJEsxhFgDY",
    ),
    (
        "mbz",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "",
        "3wrbU6NFWNKPJ4vi4VO402",
    ),
    (
        "mbz",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "3wrbU6NFWNKPJ4vi4VO402",
    ),
    ("mbz", "folder", "folder", false, "", "2r6XWqos852zyGeKCQfORk"),
    (
        "mbz",
        "albumartistid,album",
        "albumartistid,album",
        false,
        "",
        "7CdE2H4kBgcIxEceVnkt1H",
    ),
    (
        "mbz",
        "musicbrainz_albumid|folder",
        "musicbrainz_albumid|folder",
        false,
        "",
        "3wrbU6NFWNKPJ4vi4VO402",
    ),
    (
        "mbz",
        "album_legacy",
        "album_legacy",
        false,
        "",
        "1jrnXyoE0aVXj90hqXrscZ",
    ),
    (
        "mbz",
        "album_legacy",
        "album_legacy",
        true,
        "",
        "1jrnXyoE0aVXj90hqXrscZ",
    ),
    (
        "mbz",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "7zKHZJbcMaPwKefi8mJdJA",
    ),
    (
        "mbz",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "4pej7bcP90LeExufv0ZMkW",
    ),
    (
        "mbz",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "50RBYkqvNY4VZEekr1FCxI",
    ),
    (
        "mbz",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "7zKHZJbcMaPwKefi8mJdJA",
    ),
    (
        "unicode-quotes",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "1987-07-21",
        "1Iz7RWwHo0ho9cSvqamZxZ",
    ),
    (
        "unicode-quotes",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "1987-07-21",
        "5kSioAeOff5aXGfgG72q4E",
    ),
    (
        "unicode-quotes",
        "folder",
        "folder",
        false,
        "1987-07-21",
        "3TL7raujjmyUOxVllLWq7e",
    ),
    (
        "unicode-quotes",
        "albumartistid,album",
        "albumartistid,album",
        false,
        "1987-07-21",
        "3y3ym0yq8ow1yMyF0iwXqg",
    ),
    (
        "unicode-quotes",
        "musicbrainz_albumid|folder",
        "musicbrainz_albumid|folder",
        false,
        "1987-07-21",
        "3TL7raujjmyUOxVllLWq7e",
    ),
    (
        "unicode-quotes",
        "album_legacy",
        "album_legacy",
        false,
        "1987-07-21",
        "2gAtfcNW6Jy960Tfryhoqn",
    ),
    (
        "unicode-quotes",
        "album_legacy",
        "album_legacy",
        true,
        "1987-07-21",
        "1e5qSkRjjRaz1wv1ZPNvED",
    ),
    (
        "unicode-quotes",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "1987-07-21",
        "6nrR0YdvSLUive6M6FS4Cq",
    ),
    (
        "unicode-quotes",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "1987-07-21",
        "2gA4zsx4GoRBOdAcrQFaTA",
    ),
    (
        "unicode-quotes",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "1987-07-21",
        "7a4dtNt0gm3t6lMgMDNPxv",
    ),
    (
        "unicode-quotes",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "1987-07-21",
        "2GZMeOAapUshgXRZfacUbj",
    ),
    (
        "case-and-special-lower",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "",
        "0h1r3mtPXjquXdHPvMwL34",
    ),
    (
        "case-and-special-lower",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "44XAgyDbXJ8udKPzqo2KQ4",
    ),
    (
        "case-and-special-lower",
        "folder",
        "folder",
        false,
        "",
        "49vfb4QGehPnukcQWv5WXB",
    ),
    (
        "case-and-special-lower",
        "albumartistid,album",
        "albumartistid,album",
        false,
        "",
        "0zMfQIr1hN1nqKdnjU3BJ7",
    ),
    (
        "case-and-special-lower",
        "musicbrainz_albumid|folder",
        "musicbrainz_albumid|folder",
        false,
        "",
        "49vfb4QGehPnukcQWv5WXB",
    ),
    (
        "case-and-special-lower",
        "album_legacy",
        "album_legacy",
        false,
        "",
        "4mx5iBcGcxIgWXffhI2kOE",
    ),
    (
        "case-and-special-lower",
        "album_legacy",
        "album_legacy",
        true,
        "",
        "4mx5iBcGcxIgWXffhI2kOE",
    ),
    (
        "case-and-special-lower",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "6KSL7ZvjAdZjbdqJ7N1Ekp",
    ),
    (
        "case-and-special-lower",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "1GsBWnykCVq9nQ6o8opOYZ",
    ),
    (
        "case-and-special-lower",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "4s4dezLITg5aKpij6IQkyb",
    ),
    (
        "case-and-special-lower",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "7DXgdq0pEIlaYl2DZaoDNQ",
    ),
    (
        "no-album-artist",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "",
        "0lZMoLzckaWYBzbKDarq9X",
    ),
    (
        "no-album-artist",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "6Y97WMe8JIhJOhtFQBKLPv",
    ),
    (
        "no-album-artist",
        "folder",
        "folder",
        false,
        "",
        "1SD3FmGv5K6bDXRozGxKAE",
    ),
    (
        "no-album-artist",
        "albumartistid,album",
        "albumartistid,album",
        false,
        "",
        "0KxWPu8hKLbI0OYZcnwUFj",
    ),
    (
        "no-album-artist",
        "musicbrainz_albumid|folder",
        "musicbrainz_albumid|folder",
        false,
        "",
        "1SD3FmGv5K6bDXRozGxKAE",
    ),
    (
        "no-album-artist",
        "album_legacy",
        "album_legacy",
        false,
        "",
        "7zQD4c4G0FtwHmBqe3suRl",
    ),
    (
        "no-album-artist",
        "album_legacy",
        "album_legacy",
        true,
        "",
        "7zQD4c4G0FtwHmBqe3suRl",
    ),
    (
        "no-album-artist",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "3BSPukus4fLGwaemiCtqiq",
    ),
    (
        "no-album-artist",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "04iRQjzsdLDnZFF6ex6lDR",
    ),
    (
        "no-album-artist",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "1fdhhGyfMRbreCqKT1LWSt",
    ),
    (
        "no-album-artist",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "5DUUgmeouwYQu5k6t1WjIu",
    ),
    (
        "compilation",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "2004",
        "469fhiRWGwBzX4YSMY5C5t",
    ),
    (
        "compilation",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2004",
        "2SCFIj5rABUmeEM7lMub9q",
    ),
    (
        "compilation",
        "folder",
        "folder",
        false,
        "2004",
        "3dvRUvrOiPhr3n74OOZUIb",
    ),
    (
        "compilation",
        "albumartistid,album",
        "albumartistid,album",
        false,
        "2004",
        "0aJzyCYX7PZGlTPedfOELy",
    ),
    (
        "compilation",
        "musicbrainz_albumid|folder",
        "musicbrainz_albumid|folder",
        false,
        "2004",
        "3dvRUvrOiPhr3n74OOZUIb",
    ),
    (
        "compilation",
        "album_legacy",
        "album_legacy",
        false,
        "2004",
        "4OFFoxQv8u2x3biMP4VMQI",
    ),
    (
        "compilation",
        "album_legacy",
        "album_legacy",
        true,
        "2004",
        "5FQ4Rg9h7NPhfDa0JTFVyg",
    ),
    (
        "compilation",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2004",
        "2AgDMDP9N3Chp4xBjw0ISj",
    ),
    (
        "compilation",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2004",
        "1WjlKMNfiFr9DFVoqOKOL2",
    ),
    (
        "compilation",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2004",
        "70YnvVRtGWiEt3B7UpjkaX",
    ),
    (
        "compilation",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2004",
        "4FHn6uNrlGy21CNxt0CIo7",
    ),
    (
        "library-two",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "2020-01-02",
        "2ghMrfB0JMvRHWk5d0Hpbu",
    ),
    (
        "library-two",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2020-01-02",
        "0lgyvXDEKZAs7QawhQp8IT",
    ),
    (
        "library-two",
        "folder",
        "folder",
        false,
        "2020-01-02",
        "0PiNFyDnwQaHxNwbLnfuzj",
    ),
    (
        "library-two",
        "albumartistid,album",
        "albumartistid,album",
        false,
        "2020-01-02",
        "3aFTuQKQDZt65nHcwsXKge",
    ),
    (
        "library-two",
        "musicbrainz_albumid|folder",
        "musicbrainz_albumid|folder",
        false,
        "2020-01-02",
        "0PiNFyDnwQaHxNwbLnfuzj",
    ),
    (
        "library-two",
        "album_legacy",
        "album_legacy",
        false,
        "2020-01-02",
        "4NY01lFGQtGRXezG59PAsS",
    ),
    (
        "library-two",
        "album_legacy",
        "album_legacy",
        true,
        "2020-01-02",
        "7dX9m2UAO6bQixWBF1fnIf",
    ),
    (
        "library-two",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "2020-01-02",
        "2hFI379VaewWpa90RhA20L",
    ),
    (
        "library-two",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2020-01-02",
        "5LEAAax0OQUJjF5W1208lZ",
    ),
    (
        "library-two",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "folder",
        false,
        "2020-01-02",
        "73uinINEwXHXSgQNkv91s7",
    ),
    (
        "library-two",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "2020-01-02",
        "6mTVz0sedCgBgi8G4pCBlU",
    ),
    (
        "library-two",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2020-01-02",
        "6mTVz0sedCgBgi8G4pCBlU",
    ),
    (
        "library-two",
        "track_legacy",
        "folder",
        false,
        "2020-01-02",
        "6mTVz0sedCgBgi8G4pCBlU",
    ),
    (
        "library-two",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "2020-01-02",
        "5UZd6wJqC5sTgUZNWgjfcx",
    ),
    (
        "library-two",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2020-01-02",
        "5UZd6wJqC5sTgUZNWgjfcx",
    ),
    (
        "library-two",
        "title|folder",
        "folder",
        false,
        "2020-01-02",
        "5UZd6wJqC5sTgUZNWgjfcx",
    ),
    (
        "library-two",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "2020-01-02",
        "16HV5646BUkeJFWtY7HZsb",
    ),
    (
        "library-two",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2020-01-02",
        "16HV5646BUkeJFWtY7HZsb",
    ),
    (
        "library-two",
        "musicbrainz_trackid|folder,title",
        "folder",
        false,
        "2020-01-02",
        "16HV5646BUkeJFWtY7HZsb",
    ),
    (
        "root-file",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "",
        "69IwB2p7tQDejD3lowUIFo",
    ),
    (
        "root-file",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "0jBSTGH5lq19cojtLm05ml",
    ),
    (
        "root-file",
        "folder",
        "folder",
        false,
        "",
        "4f1kMX1C5TqTeUXGo5JKQr",
    ),
    (
        "root-file",
        "albumartistid,album",
        "albumartistid,album",
        false,
        "",
        "0llj0ohG53G8IUCofxCa55",
    ),
    (
        "root-file",
        "musicbrainz_albumid|folder",
        "musicbrainz_albumid|folder",
        false,
        "",
        "4f1kMX1C5TqTeUXGo5JKQr",
    ),
    (
        "root-file",
        "album_legacy",
        "album_legacy",
        false,
        "",
        "6xBmxSAUFJSQuW7UvwCq8X",
    ),
    (
        "root-file",
        "album_legacy",
        "album_legacy",
        true,
        "",
        "6xBmxSAUFJSQuW7UvwCq8X",
    ),
    (
        "root-file",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "7EJPtDvhnawsIoHUlKwQaE",
    ),
    (
        "root-file",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "3sfMMTwqW4nHlJ8CK6sWnu",
    ),
    (
        "root-file",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "2pOnF1wptlpjXxvuAYfgpA",
    ),
    (
        "root-file",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "5Rbbz7EwOwNHUpFjAI4Dhu",
    ),
    (
        "nested-prefix",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "2001",
        "5eosyit5DNnwUeAHHePF9e",
    ),
    (
        "nested-prefix",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2001",
        "2LccyW0vgpBP3f4dtoyNuk",
    ),
    (
        "nested-prefix",
        "folder",
        "folder",
        false,
        "2001",
        "7reLva1yk2w96FgbgVn75C",
    ),
    (
        "nested-prefix",
        "albumartistid,album",
        "albumartistid,album",
        false,
        "2001",
        "6DRe0VGZtKaOsSl5yBeUKr",
    ),
    (
        "nested-prefix",
        "musicbrainz_albumid|folder",
        "musicbrainz_albumid|folder",
        false,
        "2001",
        "7reLva1yk2w96FgbgVn75C",
    ),
    (
        "nested-prefix",
        "album_legacy",
        "album_legacy",
        false,
        "2001",
        "5Rr8iAiCTmrfUjLjeJhXLl",
    ),
    (
        "nested-prefix",
        "album_legacy",
        "album_legacy",
        true,
        "2001",
        "5xoOHmm5GT5ifMjN6k7L81",
    ),
    (
        "nested-prefix",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2001",
        "19WQx3cOznplv91dl9efVQ",
    ),
    (
        "nested-prefix",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2001",
        "2quBcvSoCLBPLu449Y6Sn9",
    ),
    (
        "nested-prefix",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2001",
        "6sbTd4bqiVkp0IgnzJJr4p",
    ),
    (
        "nested-prefix",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "2001",
        "7bCsEo44hQkBnQnn1dIKIK",
    ),
    (
        "empty-everything",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        false,
        "",
        "51Kj69vceDbdLySYZGiHYt",
    ),
    (
        "empty-everything",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "6baHYHK10HB9OCUWhTkdn7",
    ),
    (
        "empty-everything",
        "folder",
        "folder",
        false,
        "",
        "0eTZl1az6fT3Tqx9nfL9Cz",
    ),
    (
        "empty-everything",
        "albumartistid,album",
        "albumartistid,album",
        false,
        "",
        "30slgmyUoTJoqLxVQIFnO3",
    ),
    (
        "empty-everything",
        "musicbrainz_albumid|folder",
        "musicbrainz_albumid|folder",
        false,
        "",
        "0eTZl1az6fT3Tqx9nfL9Cz",
    ),
    (
        "empty-everything",
        "album_legacy",
        "album_legacy",
        false,
        "",
        "6xBmxSAUFJSQuW7UvwCq8X",
    ),
    (
        "empty-everything",
        "album_legacy",
        "album_legacy",
        true,
        "",
        "6xBmxSAUFJSQuW7UvwCq8X",
    ),
    (
        "empty-everything",
        "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "3fL9mytuSpdZ9P2v30dsks",
    ),
    (
        "empty-everything",
        "track_legacy",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "3bDxPDHsFB7tPNCQHShzVy",
    ),
    (
        "empty-everything",
        "title|folder",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "0eTZl1az6fT3Tqx9nfL9Cz",
    ),
    (
        "empty-everything",
        "musicbrainz_trackid|folder,title",
        "musicbrainz_albumid|albumartistid,album,albumversion",
        false,
        "",
        "4OQmj5GgRbHH2GQSmMMCWb",
    ),
];

const FOLDERS: &[(i64, &str, &str)] = &[
    (1, "", "73jnvCiQ3rmpLZirIsn9Zs"),
    (1, ".", "73jnvCiQ3rmpLZirIsn9Zs"),
    (1, "A", "5RmYSng3kzEVL7NwBKPMmZ"),
    (1, "A/B", "4Dgq5aasU0VQmeoFSgyz9F"),
    (1, "A/B/", "4Dgq5aasU0VQmeoFSgyz9F"),
    (1, "./A//B", "4Dgq5aasU0VQmeoFSgyz9F"),
    (1, "A/./B/../C", "2kCikLy2RJSPrSGFBqfmg2"),
    (2, "Guns N’ Roses/Appetite", "3tsdgsMpWrZvAxykqv5PBY"),
    (3, "Octo/Artist", "3J1rMWxZXXQNa8DZgZ2hTG"),
    (1, "...And Justice for All", "1XZD6N4BukyThPD9ylRIcA"),
];

const ARTISTS: &[(&str, &str)] = &[
    ("Spike Artist", "0at4nB3LaHA8mkFy9TCkxT"),
    ("Guns N’ Roses", "2rkmRt7fqqdrOAOIiIlLXy"),
    ("İSTANBUL ΣΟΦΟΣ", "3FacwA3XR8KrN2WT4g7u03"),
    ("", "0Bh2lJzVhiznDX7SygAOyP"),
    ("[Unknown Artist]", "6QiT23Pg8GAJHZop58uMKH"),
    ("AC/DC", "6Jr12ZUrCphs0nyIXE6sSP"),
    ("Beyoncé", "3iyHg6jQfKnLyo8uIPPS4u"),
    ("  spaced  ", "3rKETK2u9G4onKTguApLMM"),
];

const HASHES: &[(&[&str], &str)] = &[
    (&[], "6sfSqfOwzkG7dz3i6Vldpk"),
    (&[""], "6l2eDCFmY72hS7z8186KZd"),
    (&["a"], "6Cg4HPfPQ9GHZD1jyShB7Q"),
    (&["a", "b"], "1T4wiSaqmhWz9C39sgglP2"),
    (&["1:."], "73jnvCiQ3rmpLZirIsn9Zs"),
    (&["1:A/B"], "4Dgq5aasU0VQmeoFSgyz9F"),
];

const ENCODES: &[([u8; 16], &str)] = &[
    (
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        "0000000000000000000000",
    ),
    (
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
        "0000000000000000000001",
    ),
    (
        [
            255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
        ],
        "7N42dgm5tFLK9N8MT7fHC7",
    ),
    (
        [
            1, 35, 69, 103, 137, 171, 205, 239, 254, 220, 186, 152, 118, 84, 50, 16,
        ],
        "0296TIIbB3uuMDJyq3YsU0",
    ),
];

fn pid_input<'a>(
    case: &'a Case,
    path: &'a LibPath,
    tags: &'a BTreeMap<String, String>,
    release_date: &'a str,
) -> PidInput<'a> {
    PidInput {
        library_id: case.lib,
        path,
        title: case.title,
        album_artist: case.album_artist,
        release_date,
        tags,
    }
}

#[test]
fn persistent_ids_match_navidrome() {
    assert_eq!(PIDS.len(), 126);
    for &(name, spec, album_spec, group, release_date, want) in PIDS {
        let case = case_named(name);
        let tags = case.tags();
        let path = LibPath::from_text(case.path);
        let input = pid_input(case, &path, &tags, release_date);
        assert_eq!(
            compute_pid(&input, spec, album_spec, true, group),
            want,
            "{name}: {spec} under {album_spec}, grouped {group}"
        );
    }
}

#[test]
fn default_rules_give_each_navidrome_versions_ids() {
    let mut checked = 0;
    for table in RULE_TABLES.iter() {
        let rules = LibraryRules::defaults(table);
        for case in CASES {
            let tags = case.tags();
            let path = LibPath::from_text(case.path);
            for &(name, spec, album_spec, group, release_date, want) in PIDS {
                if name != case.name || group || album_spec != table.album {
                    continue;
                }
                let input = pid_input(case, &path, &tags, release_date);
                if spec == table.album {
                    assert_eq!(album_id(&input, &rules), want, "{name} album {}", table.version);
                    checked += 1;
                } else if spec == table.track {
                    assert_eq!(track_pid(&input, &rules), want, "{name} track {}", table.version);
                    checked += 1;
                }
            }
        }
    }
    // Both album defaults for every case, the 0.65.0 track default for every case, and the
    // 0.64.2 track default for the two cases the oracle ran it on.
    assert_eq!(checked, 32);
}

#[test]
fn folder_artist_and_hash_ids_match_navidrome() {
    for &(lib, path, want) in FOLDERS {
        assert_eq!(folder_id(lib, &LibPath::from_text(path)), want, "{lib}:{path}");
    }
    assert_eq!(
        folder_id(1, &LibPath::from_text("/A/B")),
        folder_id(1, &LibPath::from_text("A/B"))
    );
    for &(name, want) in ARTISTS {
        assert_eq!(artist_id(name), want, "{name:?}");
    }
    for &(parts, want) in HASHES {
        let parts: Vec<&[u8]> = parts.iter().map(|part| part.as_bytes()).collect();
        assert_eq!(new_hash(&parts), want, "{parts:?}");
    }
    for &(bytes, want) in ENCODES {
        assert_eq!(encode(bytes), want);
        assert!(is_id_shape(want));
    }
    assert_eq!(tag_id("Genre", "Rock"), tag_id("genre", "rock"));
    assert!(!is_id_shape("~tmp-1"));
    assert!(!is_id_shape("000000000000000000000"));
}

#[test]
fn text_rules_follow_go() {
    assert_eq!(go_lower("İSTANBUL"), "istanbul");
    // Go lowers each letter alone, so a word-final sigma stays σ.
    assert_eq!(go_lower("ΣΟΦΟΣ ǅ"), "σοφοσ ǆ");
    assert_eq!(clear("Guns N’ Roses “x” – y′"), "Guns N' Roses \"x\" - y'");
    for (path, clean) in [
        ("", "."),
        ("a/../..", ".."),
        ("/../a", "/a"),
        ("a//b/./c/", "a/b/c"),
        ("../../x", "../../x"),
        ("/", "/"),
    ] {
        assert_eq!(go_clean(path.as_bytes()), clean.as_bytes(), "{path:?}");
    }
    for (path, dir) in [
        ("a/b/c.mp3", "a/b"),
        ("c.mp3", "."),
        ("/c.mp3", "/"),
        ("a//b/c", "a/b"),
    ] {
        assert_eq!(go_dir(path.as_bytes()), dir.as_bytes(), "{path:?}");
    }
    for yes in ["1", "t", "T", "TRUE", "true", "True"] {
        assert!(go_parse_bool(yes), "{yes}");
    }
    for no in ["", "0", "yes", "on", "TRue", " true"] {
        assert!(!go_parse_bool(no), "{no}");
    }
}

fn scripted(n: u8) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    bytes[15] = n;
    bytes
}

#[test]
fn a_mint_draws_again_past_taken_ids() {
    let taken: Vec<String> = [1, 2, 3].into_iter().map(|n| encode(scripted(n))).collect();
    let mut source = ScriptedIds::new([1, 2, 3, 4, 5].map(scripted));
    let mut asked = 0;
    let id = mint_id::<()>(&mut source, |id| {
        asked += 1;
        Ok(taken.iter().any(|held| held == id))
    })
    .expect("mints");
    assert_eq!(id, encode(scripted(4)));
    assert_eq!(asked, 4);
    assert_eq!(source.remaining(), 1);
}

#[test]
fn a_mint_stops_at_the_cap_and_passes_check_errors_on() {
    let mut source = ScriptedIds::new((0..=64u8).map(scripted));
    assert_eq!(
        mint_id::<()>(&mut source, |_| Ok(true)),
        Err(MintError::Exhausted(MAX_REROLLS))
    );
    assert_eq!(source.remaining(), 65 - MAX_REROLLS);
    let mut source = ScriptedIds::new([scripted(9)]);
    assert_eq!(
        mint_id(&mut source, |_| Err("disk")),
        Err(MintError::Check("disk"))
    );
}

#[test]
fn random_ids_have_the_id_shape() {
    let mut source = OsRandom;
    let first = mint_id::<()>(&mut source, |_| Ok(false)).expect("mints");
    let second = mint_id::<()>(&mut source, |_| Ok(false)).expect("mints");
    assert!(is_id_shape(&first));
    assert!(is_id_shape(&second));
    assert_ne!(first, second);
}
