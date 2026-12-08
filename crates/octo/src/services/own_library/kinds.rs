//! Values the store keeps as names, and the handle a caller keeps for a song row.

use octo_library::LibPath;
use rusqlite::{Connection, OptionalExtension};

/// An enum whose values are stored and shown by name.
macro_rules! named {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident = $text:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $($(#[$vmeta])* $variant,)+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant,)+];

            pub fn name(self) -> &'static str {
                match self {
                    $($name::$variant => $text,)+
                }
            }

            pub fn parse(text: &str) -> Option<$name> {
                match text {
                    $($text => Some($name::$variant),)+
                    _ => None,
                }
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.name())
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = <String as ::serde::Deserialize>::deserialize(deserializer)?;
                $name::parse(&text).ok_or_else(|| {
                    ::serde::de::Error::custom(format!("unknown {}: {text}", stringify!($name)))
                })
            }
        }

        impl ::rusqlite::types::ToSql for $name {
            fn to_sql(&self) -> ::rusqlite::Result<::rusqlite::types::ToSqlOutput<'_>> {
                Ok(self.name().into())
            }
        }

        impl ::rusqlite::types::FromSql for $name {
            fn column_result(
                value: ::rusqlite::types::ValueRef<'_>,
            ) -> ::rusqlite::types::FromSqlResult<Self> {
                let text = value.as_str()?;
                $name::parse(text).ok_or_else(|| {
                    ::rusqlite::types::FromSqlError::Other(
                        format!("unknown {}: {text}", stringify!($name)).into(),
                    )
                })
            }
        }
    };
}

pub(crate) use named;

named! {
    /// What a pass covers.
    PassKind {
        /// The whole root; the only kind that proves the mount and resets the proof set.
        Whole = "whole",
        /// The folders file events named.
        Watcher = "watcher",
        /// Rows queued to be read again.
        Reread = "reread",
    }
}

named! {
    /// Where a running pass is.
    PassPhase {
        Listing = "listing",
        Reading = "reading",
        Reconciling = "reconciling",
    }
}

named! {
    /// Why a row is outside the proof set.
    Taint {
        /// Inserted, revived or re-read by a pass not yet reconciled as proven.
        Seen = "seen",
        /// First seen by a whole pass that ended unproven.
        Unproven = "unproven",
    }
}

named! {
    /// Where a row's creation time came from.
    CreatedSource {
        /// The file's birth time.
        Birth = "birth",
        /// When a pass first saw the file.
        FirstSight = "first-sight",
        /// Navidrome's, taken in Navidrome mode.
        Adopted = "adopted",
        /// Navidrome's, imported from its database.
        Imported = "imported",
    }
}

named! {
    /// Where a song's id came from.
    IdOrigin {
        Minted = "minted",
        Adopted = "adopted",
        Imported = "imported",
    }
}

named! {
    /// A move Octo made that the library has not yet seen.
    MoveKind {
        Move = "move",
        Replace = "replace",
    }
}

named! {
    /// What Octo wrote at a path.
    WrittenKind {
        Placed = "placed",
    }
}

named! {
    /// How a change Octo saw compares with what Navidrome did.
    PairingOutcome {
        Same = "same",
        OctoKeptNavidromeLost = "octo-kept-navidrome-lost",
        OctoLostNavidromeKept = "octo-lost-navidrome-kept",
        BothNew = "both-new",
        OrderDiffers = "order-differs",
        NotComparable = "not-comparable",
    }
}

named! {
    /// How a stored read failure is retried.
    ReadErrorKind {
        Permanent = "permanent",
        Transient = "transient",
        /// A parse past its deadline, retried once before it is stored as permanent.
        Deadline = "deadline",
    }
}

named! {
    /// Why a song is missing: its file went from the music folder, or Octo moved it to the trash.
    /// A missing song with neither (`NULL`) went before the store recorded why.
    MissingKind {
        Gone = "gone",
        Trashed = "trashed",
    }
}

named! {
    /// The reports the store keeps, the last 50 of each.
    ReportKind {
        Parity = "parity",
        Continuity = "continuity",
        Adoption = "adoption",
        AlbumRule = "album-rule",
        Settings = "settings",
        Version = "version",
        Unreadable = "unreadable",
        RawCut = "raw-cut",
        OddNames = "odd-names",
        AliasSkipped = "alias-skipped",
        Held = "held",
    }
}

/// A song row as a caller read it; a write through it checks the row has not changed since.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SongRef {
    pub sk: i64,
    pub id: String,
    pub rel_path: Option<LibPath>,
    pub generation: i64,
}

impl SongRef {
    pub fn load(conn: &Connection, sk: i64) -> rusqlite::Result<Option<SongRef>> {
        conn.query_row(
            "SELECT sk, id, rel_path, generation FROM song WHERE sk = ?1",
            [sk],
            |row| {
                Ok(SongRef {
                    sk: row.get(0)?,
                    id: row.get(1)?,
                    rel_path: row.get::<_, Option<Vec<u8>>>(2)?.map(LibPath::from_bytes),
                    generation: row.get(3)?,
                })
            },
        )
        .optional()
    }

    /// Whether the row still holds the generation this handle read.
    pub fn is_current(&self, conn: &Connection) -> rusqlite::Result<bool> {
        let generation: Option<i64> = conn
            .query_row("SELECT generation FROM song WHERE sk = ?1", [self.sk], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(generation == Some(self.generation))
    }
}
