//! Why a request could not be met, as a closed kind (PLAN §4.14e, §4.14f F1): every place that
//! fails a request picks one, the request keeps it as [`FailureFacts`], and each reader sees it
//! in their own language. A kind that wraps a reason from elsewhere (`other`, a fix, an import,
//! an upgrade or Mornye's check) keeps that reason's English for English readers.

use std::collections::BTreeMap;

use crate::i18n::words::Words;
use crate::key;

use super::facts::{FactKind, Facts};

/// A request's failure as kept on disk and shown.
pub type FailureFacts = Facts<FailureKind>;

/// Which folder a closed gate kept a request from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateTarget {
    Music,
    Pool,
}

impl GateTarget {
    fn code(self) -> &'static str {
        match self {
            GateTarget::Music => "music",
            GateTarget::Pool => "pool",
        }
    }
}

/// Every reason a request fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureKind {
    NotMember,
    NotInPool,
    GateClosed { target: GateTarget },
    GateCancelled,
    PoolIo,
    NoRealFlac,
    NotFound,
    AlbumNotFound,
    AlbumNoneFound,
    RateLimited,
    Blocked,
    Timeout,
    PlaylistEntryGone,
    FixNoSong,
    FixNoSpec,
    FixFailed(String),
    ImportFailed(String),
    ImportsOff,
    UpgradeNotAsked,
    UpgradeFailed(String),
    UpgradeTimeout,
    NotShown,
    MornyeCheck(String),
    Other(String),
}

impl FactKind for FailureKind {
    const TEXT: &'static str = "Failure";
    const KIND: &'static str = "FailureKind";
    const ARGS: &'static str = "FailureArgs";

    fn code(&self) -> &'static str {
        match self {
            FailureKind::NotMember => "not_member",
            FailureKind::NotInPool => "not_in_pool",
            FailureKind::GateClosed { .. } => "gate_closed",
            FailureKind::GateCancelled => "gate_cancelled",
            FailureKind::PoolIo => "pool_io",
            FailureKind::NoRealFlac => "no_real_flac",
            FailureKind::NotFound => "not_found",
            FailureKind::AlbumNotFound => "album_not_found",
            FailureKind::AlbumNoneFound => "album_none_found",
            FailureKind::RateLimited => "rate_limited",
            FailureKind::Blocked => "blocked",
            FailureKind::Timeout => "timeout",
            FailureKind::PlaylistEntryGone => "playlist_entry_gone",
            FailureKind::FixNoSong => "fix_no_song",
            FailureKind::FixNoSpec => "fix_no_spec",
            FailureKind::FixFailed(_) => "fix_failed",
            FailureKind::ImportFailed(_) => "import_failed",
            FailureKind::ImportsOff => "imports_off",
            FailureKind::UpgradeNotAsked => "upgrade_not_asked",
            FailureKind::UpgradeFailed(_) => "upgrade_failed",
            FailureKind::UpgradeTimeout => "upgrade_timeout",
            FailureKind::NotShown => "not_shown",
            FailureKind::MornyeCheck(_) => "mornye_check",
            FailureKind::Other(_) => "other",
        }
    }

    fn args(&self) -> BTreeMap<String, String> {
        match self {
            FailureKind::GateClosed { target } => {
                BTreeMap::from([("target".to_string(), target.code().to_string())])
            }
            _ => BTreeMap::new(),
        }
    }

    fn read(code: &str, args: &BTreeMap<String, String>, english: Option<&str>) -> Option<FailureKind> {
        let kept = || english.unwrap_or_default().to_string();
        Some(match code {
            "not_member" => FailureKind::NotMember,
            "not_in_pool" => FailureKind::NotInPool,
            "gate_closed" => FailureKind::GateClosed {
                target: match args.get("target").map(String::as_str) {
                    Some("music") => GateTarget::Music,
                    Some("pool") => GateTarget::Pool,
                    _ => return None,
                },
            },
            "gate_cancelled" => FailureKind::GateCancelled,
            "pool_io" => FailureKind::PoolIo,
            "no_real_flac" => FailureKind::NoRealFlac,
            "not_found" => FailureKind::NotFound,
            "album_not_found" => FailureKind::AlbumNotFound,
            "album_none_found" => FailureKind::AlbumNoneFound,
            "rate_limited" => FailureKind::RateLimited,
            "blocked" => FailureKind::Blocked,
            "timeout" => FailureKind::Timeout,
            "playlist_entry_gone" => FailureKind::PlaylistEntryGone,
            "fix_no_song" => FailureKind::FixNoSong,
            "fix_no_spec" => FailureKind::FixNoSpec,
            "fix_failed" => FailureKind::FixFailed(kept()),
            "import_failed" => FailureKind::ImportFailed(kept()),
            "imports_off" => FailureKind::ImportsOff,
            "upgrade_not_asked" => FailureKind::UpgradeNotAsked,
            "upgrade_failed" => FailureKind::UpgradeFailed(kept()),
            "upgrade_timeout" => FailureKind::UpgradeTimeout,
            "not_shown" => FailureKind::NotShown,
            "mornye_check" => FailureKind::MornyeCheck(kept()),
            "other" => FailureKind::Other(kept()),
            _ => return None,
        })
    }

    fn words(&self) -> Words {
        Words::new(match self {
            FailureKind::NotMember => key!("family.failure.not_member"),
            FailureKind::NotInPool => key!("family.failure.not_in_pool"),
            FailureKind::GateClosed {
                target: GateTarget::Music,
            } => key!("family.failure.gate_closed_music"),
            FailureKind::GateClosed {
                target: GateTarget::Pool,
            } => key!("family.failure.gate_closed_pool"),
            FailureKind::GateCancelled => key!("family.failure.gate_cancelled"),
            FailureKind::PoolIo => key!("family.failure.pool_io"),
            FailureKind::NoRealFlac => key!("family.failure.no_real_flac"),
            FailureKind::NotFound => key!("family.failure.not_found"),
            FailureKind::AlbumNotFound => key!("family.failure.album_not_found"),
            FailureKind::AlbumNoneFound => key!("family.failure.album_none_found"),
            FailureKind::RateLimited => key!("family.failure.rate_limited"),
            FailureKind::Blocked => key!("family.failure.blocked"),
            FailureKind::Timeout => key!("family.failure.timeout"),
            FailureKind::PlaylistEntryGone => key!("family.failure.playlist_entry_gone"),
            FailureKind::FixNoSong => key!("family.failure.fix_no_song"),
            FailureKind::FixNoSpec => key!("family.failure.fix_no_spec"),
            FailureKind::FixFailed(_) => key!("family.failure.fix_failed"),
            FailureKind::ImportFailed(_) => key!("family.failure.import_failed"),
            FailureKind::ImportsOff => key!("family.failure.imports_off"),
            FailureKind::UpgradeNotAsked => key!("family.failure.upgrade_not_asked"),
            FailureKind::UpgradeFailed(_) => key!("family.failure.upgrade_failed"),
            FailureKind::UpgradeTimeout => key!("family.failure.upgrade_timeout"),
            FailureKind::NotShown => key!("family.failure.not_shown"),
            FailureKind::MornyeCheck(_) => key!("family.failure.mornye_check"),
            FailureKind::Other(_) => key!("family.failure.other"),
        })
    }

    fn english(&self) -> String {
        match self {
            FailureKind::FixFailed(text)
            | FailureKind::ImportFailed(text)
            | FailureKind::UpgradeFailed(text)
            | FailureKind::MornyeCheck(text)
            | FailureKind::Other(text)
                if !text.trim().is_empty() =>
            {
                text.clone()
            }
            _ => self.words().render(crate::i18n::Lang::En),
        }
    }
}
