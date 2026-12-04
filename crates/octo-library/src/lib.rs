//! Octo's own library, the part with no service state: paths as Navidrome keeps them, Navidrome's id
//! formulas and rule tables, the facts a song row holds, and the contracts of the file reader and the
//! derivation that the scanner calls.

pub mod derive;
pub mod extract;
pub mod facts;
pub mod ids;
pub mod lyrics;
pub mod matcher;
pub mod model;
pub mod path;
pub mod read;
pub mod rules;

pub use facts::{AlbumFacts, ArtistCredit, ArtistFacts, SongFacts};
pub use path::LibPath;
pub use rules::{LibraryRules, NavidromeSettings, NavidromeVersion};
