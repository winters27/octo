//! TagLib's `Tag` base class and `TagUnion`: the basic fields every tag answers, the property
//! map and picture count a tag type gives when it has none of its own, and the first-non-empty
//! rule a file with several tags follows.

use super::property_map::PropertyMap;
use super::tstring::TStr;

pub(crate) trait Tag {
    fn title(&self) -> TStr;
    fn artist(&self) -> TStr;
    fn album(&self) -> TStr;
    fn comment(&self) -> TStr;
    fn genre(&self) -> TStr;
    fn year(&self) -> u32;
    fn track(&self) -> u32;

    /// `Tag::isEmpty`.
    fn is_empty(&self) -> bool {
        self.title().is_empty()
            && self.artist().is_empty()
            && self.album().is_empty()
            && self.comment().is_empty()
            && self.genre().is_empty()
            && self.year() == 0
            && self.track() == 0
    }

    /// `Tag::properties`.
    fn properties(&self) -> PropertyMap {
        basic_properties(self)
    }

    /// `complexProperties("PICTURE").size()`.
    fn pictures(&self) -> usize {
        0
    }
}

/// `Tag::properties` of the base class, for tag types that call it.
pub(crate) fn basic_properties<T: Tag + ?Sized>(tag: &T) -> PropertyMap {
    let mut map = PropertyMap::new();
    let title = tag.title();
    if !title.is_empty() {
        map.append("TITLE", title);
    }
    let artist = tag.artist();
    if !artist.is_empty() {
        map.append("ARTIST", artist);
    }
    let album = tag.album();
    if !album.is_empty() {
        map.append("ALBUM", album);
    }
    let comment = tag.comment();
    if !comment.is_empty() {
        map.append("COMMENT", comment);
    }
    let genre = tag.genre();
    if !genre.is_empty() {
        map.append("GENRE", genre);
    }
    // `String::number(int)`: the unsigned year and track print as signed 32-bit numbers.
    if tag.year() != 0 {
        map.append("DATE", TStr::number(i64::from(tag.year().cast_signed())));
    }
    if tag.track() != 0 {
        map.append("TRACKNUMBER", TStr::number(i64::from(tag.track().cast_signed())));
    }
    map
}

/// `TagUnion::properties`: the first tag that is not empty.
pub(crate) fn union_properties(tags: &[Option<&dyn Tag>]) -> PropertyMap {
    tags.iter()
        .flatten()
        .find(|tag| !tag.is_empty())
        .map_or_else(PropertyMap::new, |tag| tag.properties())
}

/// `TagUnion::complexProperties("PICTURE")`: the first tag that has pictures.
pub(crate) fn union_pictures(tags: &[Option<&dyn Tag>]) -> usize {
    tags.iter()
        .flatten()
        .map(|tag| tag.pictures())
        .find(|count| *count > 0)
        .unwrap_or(0)
}
