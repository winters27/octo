//! TagLib's ID3v1 tag: the 128 bytes at the end of a file, read with the default string handler
//! (Latin-1, white space stripped), and the ID3v1 genre list.

use super::bytes;
use super::property_map::PropertyMap;
use super::stream::{Res, Stream};
use super::tag::Tag;
use super::tagutils::ID3V1_ID;
use super::tstring::{Enc, TStr};

/// `ID3v1::genre` names by index.
const GENRES: [&str; 192] = [
    "Blues",
    "Classic Rock",
    "Country",
    "Dance",
    "Disco",
    "Funk",
    "Grunge",
    "Hip-Hop",
    "Jazz",
    "Metal",
    "New Age",
    "Oldies",
    "Other",
    "Pop",
    "R&B",
    "Rap",
    "Reggae",
    "Rock",
    "Techno",
    "Industrial",
    "Alternative",
    "Ska",
    "Death Metal",
    "Pranks",
    "Soundtrack",
    "Euro-Techno",
    "Ambient",
    "Trip-Hop",
    "Vocal",
    "Jazz-Funk",
    "Fusion",
    "Trance",
    "Classical",
    "Instrumental",
    "Acid",
    "House",
    "Game",
    "Sound Clip",
    "Gospel",
    "Noise",
    "Alternative Rock",
    "Bass",
    "Soul",
    "Punk",
    "Space",
    "Meditative",
    "Instrumental Pop",
    "Instrumental Rock",
    "Ethnic",
    "Gothic",
    "Darkwave",
    "Techno-Industrial",
    "Electronic",
    "Pop-Folk",
    "Eurodance",
    "Dream",
    "Southern Rock",
    "Comedy",
    "Cult",
    "Gangsta",
    "Top 40",
    "Christian Rap",
    "Pop/Funk",
    "Jungle",
    "Native American",
    "Cabaret",
    "New Wave",
    "Psychedelic",
    "Rave",
    "Showtunes",
    "Trailer",
    "Lo-Fi",
    "Tribal",
    "Acid Punk",
    "Acid Jazz",
    "Polka",
    "Retro",
    "Musical",
    "Rock & Roll",
    "Hard Rock",
    "Folk",
    "Folk Rock",
    "National Folk",
    "Swing",
    "Fast Fusion",
    "Bebop",
    "Latin",
    "Revival",
    "Celtic",
    "Bluegrass",
    "Avant-garde",
    "Gothic Rock",
    "Progressive Rock",
    "Psychedelic Rock",
    "Symphonic Rock",
    "Slow Rock",
    "Big Band",
    "Chorus",
    "Easy Listening",
    "Acoustic",
    "Humour",
    "Speech",
    "Chanson",
    "Opera",
    "Chamber Music",
    "Sonata",
    "Symphony",
    "Booty Bass",
    "Primus",
    "Porn Groove",
    "Satire",
    "Slow Jam",
    "Club",
    "Tango",
    "Samba",
    "Folklore",
    "Ballad",
    "Power Ballad",
    "Rhythmic Soul",
    "Freestyle",
    "Duet",
    "Punk Rock",
    "Drum Solo",
    "A Cappella",
    "Euro-House",
    "Dancehall",
    "Goa",
    "Drum & Bass",
    "Club-House",
    "Hardcore Techno",
    "Terror",
    "Indie",
    "Britpop",
    "Worldbeat",
    "Polsk Punk",
    "Beat",
    "Christian Gangsta Rap",
    "Heavy Metal",
    "Black Metal",
    "Crossover",
    "Contemporary Christian",
    "Christian Rock",
    "Merengue",
    "Salsa",
    "Thrash Metal",
    "Anime",
    "Jpop",
    "Synthpop",
    "Abstract",
    "Art Rock",
    "Baroque",
    "Bhangra",
    "Big Beat",
    "Breakbeat",
    "Chillout",
    "Downtempo",
    "Dub",
    "EBM",
    "Eclectic",
    "Electro",
    "Electroclash",
    "Emo",
    "Experimental",
    "Garage",
    "Global",
    "IDM",
    "Illbient",
    "Industro-Goth",
    "Jam Band",
    "Krautrock",
    "Leftfield",
    "Lounge",
    "Math Rock",
    "New Romantic",
    "Nu-Breakz",
    "Post-Punk",
    "Post-Rock",
    "Psytrance",
    "Shoegaze",
    "Space Rock",
    "Trop Rock",
    "World Music",
    "Neoclassical",
    "Audiobook",
    "Audio Theatre",
    "Neue Deutsche Welle",
    "Podcast",
    "Indie Rock",
    "G-Funk",
    "Dubstep",
    "Garage Rock",
    "Psybient",
];

/// `ID3v1::genre(index)`: the genre's name, or an empty string outside the list.
pub(crate) fn genre(index: i32) -> TStr {
    usize::try_from(index)
        .ok()
        .and_then(|i| GENRES.get(i))
        .map_or_else(TStr::new, |name| TStr::lit(name))
}

/// An ID3v1 tag as TagLib reads it.
#[derive(Clone, Debug)]
pub(crate) struct Id3v1Tag {
    title: TStr,
    artist: TStr,
    album: TStr,
    year: TStr,
    comment: TStr,
    track: u8,
    genre: u8,
}

/// `ID3v1::StringHandler::parse`: Latin-1 up to the first NUL, white space stripped.
fn parse_string(data: &[u8]) -> TStr {
    TStr::from_bytes(data, Enc::Latin1).strip_white_space()
}

impl Id3v1Tag {
    fn empty() -> Id3v1Tag {
        Id3v1Tag {
            title: TStr::new(),
            artist: TStr::new(),
            album: TStr::new(),
            year: TStr::new(),
            comment: TStr::new(),
            track: 0,
            genre: 255,
        }
    }

    /// `ID3v1::Tag(file, tagOffset)`: 128 bytes at `offset`, parsed when they start with `TAG`.
    pub(crate) fn read(s: &mut Stream<'_>, offset: i64) -> Res<Id3v1Tag> {
        let mut tag = Id3v1Tag::empty();
        s.seek_to(offset);
        let data = s.read_block(128)?;
        if data.len() == 128 && bytes::starts_with(&data, ID3V1_ID) {
            tag.parse(&data);
        }
        Ok(tag)
    }

    /// `ID3v1::Tag::parse`: the comment keeps its trailing spaces when byte 125 is no ID3v1.1
    /// track marker, since TagLib assigns those 30 bytes without the string handler.
    fn parse(&mut self, data: &[u8]) {
        let mut offset = 3;
        self.title = parse_string(bytes::mid(data, offset, 30));
        offset += 30;
        self.artist = parse_string(bytes::mid(data, offset, 30));
        offset += 30;
        self.album = parse_string(bytes::mid(data, offset, 30));
        offset += 30;
        self.year = parse_string(bytes::mid(data, offset, 4));
        offset += 4;
        if data[offset + 28] == 0 && data[offset + 29] != 0 {
            self.comment = parse_string(bytes::mid(data, offset, 28));
            self.track = data[offset + 29];
        } else {
            self.comment = TStr::from_bytes(bytes::mid(data, offset, 30), Enc::Latin1);
        }
        offset += 30;
        self.genre = data[offset];
    }
}

impl Tag for Id3v1Tag {
    fn title(&self) -> TStr {
        self.title.clone()
    }

    fn artist(&self) -> TStr {
        self.artist.clone()
    }

    fn album(&self) -> TStr {
        self.album.clone()
    }

    fn comment(&self) -> TStr {
        self.comment.clone()
    }

    /// The genre number's name; 255 and other numbers past the list give an empty string.
    fn genre(&self) -> TStr {
        genre(i32::from(self.genre))
    }

    /// `year.toInt()` as an unsigned number: "-5" is 4294967291.
    fn year(&self) -> u32 {
        self.year.to_int_value() as u32
    }

    fn track(&self) -> u32 {
        u32::from(self.track)
    }

    /// `Tag::properties`: the year and track written with `String::number(int)`, so a negative
    /// year reads back negative.
    fn properties(&self) -> PropertyMap {
        let mut map = PropertyMap::new();
        for (key, value) in [
            ("TITLE", self.title()),
            ("ARTIST", self.artist()),
            ("ALBUM", self.album()),
            ("COMMENT", self.comment()),
            ("GENRE", self.genre()),
        ] {
            if !value.is_empty() {
                map.append(key, value);
            }
        }
        if self.year() != 0 {
            map.append("DATE", TStr::number(i64::from(self.year() as i32)));
        }
        if self.track() != 0 {
            map.append("TRACKNUMBER", TStr::number(i64::from(self.track() as i32)));
        }
        map
    }
}
