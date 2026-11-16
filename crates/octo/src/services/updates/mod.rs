//! Updates with I/O (`Services/Updates`): the GitHub release check, the handshake with the
//! host helper, and telling a native install from a Docker one. Release versions are
//! `octo_core::updates`.

pub mod native_install;
pub mod release_check;
pub mod update_host;

pub use native_install::{NativeInstall, NativeUpdate};
pub use release_check::{ReleaseCheck, ReleaseCheckState, ReleaseCheckView, ReleaseNote};
pub use update_host::{UpdateHelperInfo, UpdateHost, UpdateRequestError, UpdateRunStates, UpdateRunStatus};
