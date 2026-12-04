//! Octo's own library: the store's schema, the id rules over its rows, its meta values, and the
//! state and seams the scanner, ingest and the dashboard share.

pub mod clock;
pub mod error;
pub mod facts_sql;
pub mod id_authority;
pub mod kinds;
pub mod meta;
pub mod schema;
pub mod seam_types;
pub mod state;
