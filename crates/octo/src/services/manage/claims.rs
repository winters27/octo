//! Per-file claims. One worker writes one file at a time, so a claim is only ever held by a write
//! whose door commit still waits in the open batch: a second write of that file commits the batch
//! first. The key is the file the write opens: a pool item's pool path, a song's absolute path.

use std::collections::HashMap;
use std::path::Path;

use parking_lot::Mutex;

use crate::services::gate::gated_fs::Target;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ClaimKey {
    pub target: Target,
    pub rel: Vec<u8>,
}

impl ClaimKey {
    pub fn of(target: Target, abs: &Path) -> ClaimKey {
        ClaimKey {
            target,
            rel: abs.as_os_str().as_encoded_bytes().to_vec(),
        }
    }
}

#[derive(Default)]
pub struct Claims {
    held: Mutex<HashMap<ClaimKey, i64>>,
}

impl Claims {
    /// The `edit_file` item whose write holds `key`.
    pub fn holder(&self, key: &ClaimKey) -> Option<i64> {
        self.held.lock().get(key).copied()
    }

    /// Item `pk` holds `key` until [`Claims::release`]. False when another item holds it.
    pub fn take(&self, key: ClaimKey, pk: i64) -> bool {
        let mut held = self.held.lock();
        match held.get(&key) {
            Some(holder) if *holder != pk => false,
            _ => {
                held.insert(key, pk);
                true
            }
        }
    }

    /// Frees every key the items `pks` hold.
    pub fn release(&self, pks: &[i64]) {
        self.held.lock().retain(|_, holder| !pks.contains(holder));
    }

    pub fn is_empty(&self) -> bool {
        self.held.lock().is_empty()
    }
}
