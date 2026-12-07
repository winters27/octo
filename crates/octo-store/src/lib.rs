//! Octo's library database: one SQLite file, one writer and a pool of readers, kept by one server at a time.
//!
//! - **Who may open it.** An open takes an open-file-description lock on `<db>.lock` and reads the mount table to
//!   learn what kind of folder the file is in. On any folder that is not a local disk, on any folder where the lock
//!   call fails, and on any folder where it took a stopped server's owner file over, it also keeps an owner file
//!   `<db>.owner` whose counter it raises every heartbeat. A server that finds an
//!   owner file watches the counter for two and a half heartbeats: a counter that moves belongs to a live server.
//! - **Writes.** One writer thread runs every write in one IMMEDIATE transaction. A batch gives each row its own
//!   savepoint, so a constraint error drops that row alone; any other error ends the batch with nothing of it
//!   committed and marks the store "write failed" until a write commits.
//! - **Reads.** Reads run on blocking threads, on a pool of `query_only` connections, or on the writer when the
//!   folder allows only one connection.
//! - **Generations.** Wherever an owner file keeps the store, a server that takes the store over from a stopped
//!   one copies the file to a new generation (`library.<n>.db`, named in `library.gen`) before it writes, so a commit
//!   the stopped server still had under way lands in a file no server reads again. [`Store::path`] names the live
//!   file.
//! - **States.** [`Store::state`] watches the store and [`Store::status`] describes it.

mod class;
mod conn;
mod fts;
mod generation;
mod holder;
mod host;
mod keeper;
mod lease;
mod pool;
mod store;
mod ticker;
mod writer;

pub use class::{FsClass, Mount, classify, mount_of, parse_mountinfo};
pub use conn::{Migration, Schema, snapshot_file};
pub use fts::{fts5_external, fts5_rebuild};
pub use generation::resolve_live_generation_path;
pub use holder::Holder;
pub use host::{FileStamp, Identity, LockHandle, LockTry, RealHost, StoreHost};
pub use rusqlite;
pub use store::{
    LockKind, OpenOptions, Store, StoreError, StoreState, StoreStatus, StoreTimes, WriteOptions,
};
pub use ticker::{ManualTicker, RealTicker, Ticker, Waited};
pub use writer::{BatchOutcome, RowError, RowFailure, WriteCtx};

#[cfg(test)]
mod class_tests;
#[cfg(test)]
mod gen_tests;
#[cfg(test)]
mod lock_tests;
#[cfg(test)]
mod test_host;
#[cfg(test)]
mod write_tests;
