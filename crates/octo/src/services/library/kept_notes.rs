//! What a duplicate fix writes into the trash notes, so its undo lives beside the files it brings
//! back and lasts exactly as long as they do: plain fields the trash reads and writes, converted to
//! and from keep-marks' own types where keep-marks uses them.

use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::navidrome_playlist_api::SongMarks;

/// Who left marks: the admin Octo signs in as, written `"Admin"`, or a Family member by name,
/// written `{ "Member": "<name>" }`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NoteReader {
    Admin,
    Member(String),
}

/// A reader's marks on one song.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NoteMarks {
    #[serde(default)]
    pub starred: bool,
    #[serde(default)]
    pub rating: i32,
    #[serde(default)]
    pub plays: i64,
}

impl From<SongMarks> for NoteMarks {
    fn from(marks: SongMarks) -> Self {
        NoteMarks {
            starred: marks.starred,
            rating: marks.rating,
            plays: marks.plays,
        }
    }
}

impl From<NoteMarks> for SongMarks {
    fn from(marks: NoteMarks) -> Self {
        SongMarks {
            starred: marks.starred,
            rating: marks.rating,
            plays: marks.plays,
        }
    }
}

/// One reader's marks on a copy, or None when they could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NoteReaderMarks {
    pub reader: NoteReader,
    #[serde(default)]
    pub marks: Option<NoteMarks>,
}

/// A reader's rating on the kept copy that a carry raised: the rating it had, and the one set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NoteRating {
    pub reader: NoteReader,
    #[serde(default)]
    pub before: i32,
    #[serde(default)]
    pub set: i32,
}

/// A playlist place a carry moved onto the kept copy: the playlist, and the position in it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NotePlace {
    #[serde(default)]
    pub playlist_id: String,
    #[serde(default)]
    pub position: usize,
}

/// What a removal carried onto the copy that stays (or what a move's end of run carried), on the
/// removed copy's note. `done` is false while it is only the plan; `owner` names the keep-marks that
/// wrote it, empty when released.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct KeptCarry {
    #[serde(default)]
    pub into: String,
    #[serde(default)]
    pub ratings: Vec<NoteRating>,
    #[serde(default)]
    pub stars: Vec<NoteReader>,
    #[serde(default)]
    pub places: Vec<NotePlace>,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub owner: String,
}

impl KeptCarry {
    /// Whether anything is left to undo: a rating, a star or a playlist place.
    pub fn has_work(&self) -> bool {
        !(self.ratings.is_empty() && self.stars.is_empty() && self.places.is_empty())
    }
}

/// A move of the best sound onto the marked copy's place, on the best-sounding copy's note: where
/// the marked copy was and waits, both journal keys, the moved-in file's stamp, every reader's
/// marks on the best-sounding copy before it went, and whether the end of the run has run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct KeptMove {
    #[serde(default)]
    pub target_id: String,
    #[serde(default)]
    pub target_path: String,
    #[serde(default)]
    pub target_trash: String,
    #[serde(default)]
    pub target_key: String,
    #[serde(default)]
    pub audio_key: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub modified_seconds: i64,
    #[serde(default)]
    pub modified_nanos: u32,
    #[serde(default)]
    pub audio_marks: Vec<NoteReaderMarks>,
    #[serde(default)]
    pub finished: bool,
    #[serde(default)]
    pub owner: String,
    /// True only on a record made from an Applied journal row of a build that kept no notes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub from_applied_row: bool,
}

impl KeptMove {
    /// The moved-in file's size and modified time.
    pub fn stamp(&self) -> FileStamp {
        FileStamp {
            size: self.size,
            modified_seconds: self.modified_seconds,
            modified_nanos: self.modified_nanos,
        }
    }

    pub fn set_stamp(&mut self, stamp: FileStamp) {
        self.size = stamp.size;
        self.modified_seconds = stamp.modified_seconds;
        self.modified_nanos = stamp.modified_nanos;
    }
}

/// A move set this marked copy aside, on its note: the best-sounding copy's id and path, the staged
/// file's stamp read before the marked copy left, the moved-in file's stamp once it is in place,
/// and the best-sounding copy's trash path once that copy is in the trash.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct KeptAside {
    #[serde(default)]
    pub audio_id: String,
    #[serde(default)]
    pub audio_path: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub staged_size: u64,
    #[serde(default)]
    pub staged_modified_seconds: i64,
    #[serde(default)]
    pub staged_modified_nanos: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_seconds: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_nanos: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_trash: Option<String>,
}

impl KeptAside {
    /// The staged file's stamp, read before the marked copy left.
    pub fn staged(&self) -> FileStamp {
        FileStamp {
            size: self.staged_size,
            modified_seconds: self.staged_modified_seconds,
            modified_nanos: self.staged_modified_nanos,
        }
    }

    pub fn set_staged(&mut self, stamp: FileStamp) {
        self.staged_size = stamp.size;
        self.staged_modified_seconds = stamp.modified_seconds;
        self.staged_modified_nanos = stamp.modified_nanos;
    }

    /// The moved-in file's stamp after it was put in place and stamped, once written.
    pub fn post_stamp(&self) -> Option<FileStamp> {
        Some(FileStamp {
            size: self.size?,
            modified_seconds: self.modified_seconds?,
            modified_nanos: self.modified_nanos?,
        })
    }

    pub fn set_post_stamp(&mut self, stamp: FileStamp) {
        self.size = Some(stamp.size);
        self.modified_seconds = Some(stamp.modified_seconds);
        self.modified_nanos = Some(stamp.modified_nanos);
    }
}

/// The keep-marks part a move writes into its note in the same call that moves the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotePart {
    Aside(KeptAside),
    Move(KeptMove),
}

/// A file's size and modified time: whole seconds since 1970 (floored, so a time before it is
/// negative) and the nanoseconds past that second.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileStamp {
    pub size: u64,
    pub modified_seconds: i64,
    pub modified_nanos: u32,
}

impl FileStamp {
    /// The stamp of the file at `path`, following a link.
    pub fn of(path: &str) -> io::Result<FileStamp> {
        let meta = std::fs::metadata(path)?;
        Ok(FileStamp::from_time(meta.len(), meta.modified()?))
    }

    pub fn from_time(size: u64, modified: SystemTime) -> FileStamp {
        let (modified_seconds, modified_nanos) = match modified.duration_since(UNIX_EPOCH) {
            Ok(since) => (since.as_secs() as i64, since.subsec_nanos()),
            Err(before) => {
                let before = before.duration();
                let whole = before.as_secs() as i64;
                match before.subsec_nanos() {
                    0 => (-whole, 0),
                    nanos => (-whole - 1, 1_000_000_000 - nanos),
                }
            }
        };
        FileStamp {
            size,
            modified_seconds,
            modified_nanos,
        }
    }

    /// The modified time as a `SystemTime`.
    pub fn modified(&self) -> SystemTime {
        let nanos = Duration::from_nanos(u64::from(self.modified_nanos));
        if self.modified_seconds >= 0 {
            UNIX_EPOCH + Duration::from_secs(self.modified_seconds as u64) + nanos
        } else {
            UNIX_EPOCH - Duration::from_secs(self.modified_seconds.unsigned_abs()) + nanos
        }
    }

    /// The same size and the same whole second: a file Octo stamped and nobody touched since.
    pub fn same_as(&self, other: &FileStamp) -> bool {
        self.size == other.size && self.modified_seconds == other.modified_seconds
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_field_move(finished: bool, owner: &str, from_applied_row: bool) -> KeptMove {
        KeptMove {
            target_id: "marked".into(),
            target_path: "/music/A/B/Song.flac".into(),
            target_trash: "/music/.octo-trash/2026-11-27/A/B/Song.flac".into(),
            target_key: "BetterQuality|marked|keep-marks:1".into(),
            audio_key: "Delete|best|keep-marks:1".into(),
            user: "brandon".into(),
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            size: 4_096,
            modified_seconds: 1_764_201_600,
            modified_nanos: 123_456_789,
            audio_marks: vec![
                NoteReaderMarks {
                    reader: NoteReader::Admin,
                    marks: Some(NoteMarks {
                        starred: true,
                        rating: 4,
                        plays: 7,
                    }),
                },
                NoteReaderMarks {
                    reader: NoteReader::Member("ann".into()),
                    marks: None,
                },
            ],
            finished,
            owner: owner.into(),
            from_applied_row,
        }
    }

    fn every_field_aside(audio_trash: Option<&str>) -> KeptAside {
        let mut aside = KeptAside {
            audio_id: "best".into(),
            audio_path: "/music/A/B/Song (best).flac".into(),
            owner: "owner-1".into(),
            ..Default::default()
        };
        aside.set_staged(FileStamp {
            size: 4_096,
            modified_seconds: 1_764_201_000,
            modified_nanos: 5,
        });
        aside.set_post_stamp(FileStamp {
            size: 4_100,
            modified_seconds: 1_764_201_600,
            modified_nanos: 0,
        });
        aside.audio_trash = audio_trash.map(str::to_string);
        aside
    }

    fn every_field_carry(done: bool, owner: &str) -> KeptCarry {
        KeptCarry {
            into: "kept".into(),
            ratings: vec![
                NoteRating {
                    reader: NoteReader::Admin,
                    before: 0,
                    set: 5,
                },
                NoteRating {
                    reader: NoteReader::Member("ann".into()),
                    before: 2,
                    set: 3,
                },
            ],
            stars: vec![NoteReader::Admin, NoteReader::Member("ann".into())],
            places: vec![NotePlace {
                playlist_id: "pl-1".into(),
                position: 3,
            }],
            done,
            owner: owner.into(),
        }
    }

    fn round_trip<T: Serialize + for<'de> Deserialize<'de>>(value: &T) -> (String, T) {
        let text = octo_core::json::to_string(value);
        let back = serde_json::from_str(&text).expect("it reads back");
        (text, back)
    }

    #[test]
    fn every_part_round_trips_under_its_written_names() {
        for (finished, owner, from_applied_row) in [(false, "owner-1", true), (true, "", false)] {
            let kept = every_field_move(finished, owner, from_applied_row);
            let (text, back) = round_trip(&kept);
            assert_eq!(back, kept);
            assert!(
                text.starts_with(r#"{"TargetId":"marked","TargetPath":"#),
                "{text}"
            );
            assert!(
                text.contains(r#""AudioMarks":[{"Reader":"Admin","Marks":{"Starred":true,"Rating":4,"Plays":7}},{"Reader":{"Member":"ann"},"Marks":null}]"#),
                "{text}"
            );
            assert!(text.contains(r#""Size":4096,"ModifiedSeconds":1764201600,"ModifiedNanos":123456789"#));
            assert_eq!(
                text.contains(r#""FromAppliedRow":true"#),
                from_applied_row,
                "{text}"
            );
            assert!(!text.contains(r#""FromAppliedRow":false"#), "{text}");
        }

        for audio_trash in [Some("/music/.octo-trash/2026-11-27/A/B/Song (best).flac"), None] {
            let aside = every_field_aside(audio_trash);
            let (text, back) = round_trip(&aside);
            assert_eq!(back, aside);
            assert!(text.contains(r#""StagedSize":4096,"StagedModifiedSeconds":1764201000,"StagedModifiedNanos":5,"Size":4100,"ModifiedSeconds":1764201600,"ModifiedNanos":0"#), "{text}");
            assert_eq!(text.contains(r#""AudioTrash":"#), audio_trash.is_some(), "{text}");
            assert_eq!(back.staged().size, 4_096);
            assert_eq!(back.post_stamp().map(|stamp| stamp.size), Some(4_100));
        }

        for (done, owner) in [(false, "owner-1"), (true, "")] {
            let carry = every_field_carry(done, owner);
            let (text, back) = round_trip(&carry);
            assert_eq!(back, carry);
            assert!(text.contains(r#""Ratings":[{"Reader":"Admin","Before":0,"Set":5},{"Reader":{"Member":"ann"},"Before":2,"Set":3}]"#), "{text}");
            assert!(
                text.contains(r#""Places":[{"PlaylistId":"pl-1","Position":3}]"#),
                "{text}"
            );
            assert!(back.has_work());
        }
        assert!(!KeptCarry::default().has_work());
    }

    #[test]
    fn a_part_missing_fields_reads_with_defaults() {
        let aside: KeptAside = serde_json::from_str(r#"{"AudioId":"best"}"#).expect("it reads");
        assert_eq!(aside.audio_id, "best");
        assert_eq!(aside.post_stamp(), None);
        assert_eq!(aside.audio_trash, None);
        let kept: KeptMove = serde_json::from_str("{}").expect("it reads");
        assert!(!kept.finished && !kept.from_applied_row);
    }

    #[test]
    fn a_stamp_compares_size_and_whole_seconds() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("song.flac");
        std::fs::write(&path, b"abcd").expect("written");
        let path = path.to_string_lossy().into_owned();
        let stamp = FileStamp::of(&path).expect("a stamp");
        assert_eq!(stamp.size, 4);
        assert!(stamp.same_as(&FileStamp::of(&path).expect("a stamp")));

        // Another time in the same whole second is the same; two seconds later is not.
        let same_second = FileStamp {
            modified_nanos: u32::from(stamp.modified_nanos == 0),
            ..stamp
        };
        assert!(stamp.same_as(&same_second));
        let file = std::fs::File::options().write(true).open(&path).expect("open");
        file.set_modified(stamp.modified() + Duration::from_secs(2))
            .expect("set");
        drop(file);
        assert!(!stamp.same_as(&FileStamp::of(&path).expect("a stamp")));

        std::fs::write(&path, b"abcde").expect("written");
        let file = std::fs::File::options().write(true).open(&path).expect("open");
        file.set_modified(stamp.modified()).expect("set");
        drop(file);
        assert!(
            !stamp.same_as(&FileStamp::of(&path).expect("a stamp")),
            "the size changed"
        );
    }

    #[test]
    fn a_time_before_1970_round_trips() {
        for time in [
            UNIX_EPOCH - Duration::new(5, 250_000_000),
            UNIX_EPOCH - Duration::from_secs(5),
            UNIX_EPOCH + Duration::new(1_764_201_600, 999_999_999),
        ] {
            let stamp = FileStamp::from_time(1, time);
            assert_eq!(stamp.modified(), time);
            assert!(stamp.modified_nanos < 1_000_000_000);
        }
        assert_eq!(
            FileStamp::from_time(1, UNIX_EPOCH - Duration::new(5, 250_000_000)).modified_seconds,
            -6
        );
    }

    #[test]
    fn marks_convert_both_ways() {
        let marks = SongMarks {
            starred: true,
            rating: 3,
            plays: 9,
        };
        assert_eq!(SongMarks::from(NoteMarks::from(marks)), marks);
    }
}
