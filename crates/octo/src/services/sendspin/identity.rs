//! What this Sendspin client keeps across restarts (`<config>/sendspin.json`, readable by its
//! owner only): its Curve25519 identity, its pairing PSK, the long-term PSK of each server it
//! paired with, and the names a server gave it.

use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::noise::generate_keypair;
use super::wire::{b64url, key_from_b64url, pairing_token};

/// The pairing records kept; pairing past this evicts the one used longest ago.
pub const RECORDS_MAX: usize = 8;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Stored {
    private_key: String,
    public_key: String,
    pairing_psk: String,
    /// The pairing token an operator enters into the server, kept here to be copied.
    #[serde(default)]
    pairing_token: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    input_name: Option<String>,
    #[serde(default)]
    records: Vec<StoredRecord>,
    #[serde(default)]
    last_playback_server: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredRecord {
    server_id: String,
    psk: String,
    #[serde(default)]
    used_at_ms: i64,
}

/// The client's identity and its pairings, saved on every change.
pub struct Identity {
    path: Option<PathBuf>,
    private_key: [u8; 32],
    public_key: [u8; 32],
    pairing_psk: [u8; 32],
    state: Mutex<Stored>,
}

impl Identity {
    /// The identity kept at `path`, made and saved there the first time.
    pub fn load_or_create(path: &Path) -> anyhow::Result<Identity> {
        if let Some(text) = crate::services::state_file::read_text(path)? {
            let mut stored: Stored = serde_json::from_str(&text)?;
            let private_key = key_from_b64url(&stored.private_key)
                .ok_or_else(|| anyhow::anyhow!("sendspin.json: the private key is unreadable"))?;
            let public_key = key_from_b64url(&stored.public_key)
                .ok_or_else(|| anyhow::anyhow!("sendspin.json: the public key is unreadable"))?;
            let pairing_psk = key_from_b64url(&stored.pairing_psk)
                .ok_or_else(|| anyhow::anyhow!("sendspin.json: the pairing PSK is unreadable"))?;
            let token = pairing_token(&public_key, &pairing_psk);
            let refresh = stored.pairing_token != token;
            stored.pairing_token = token;
            let identity = Identity {
                path: Some(path.to_path_buf()),
                private_key,
                public_key,
                pairing_psk,
                state: Mutex::new(stored),
            };
            if refresh {
                identity.save()?;
            }
            return Ok(identity);
        }
        let identity = Identity::fresh(Some(path.to_path_buf()))?;
        identity.save()?;
        Ok(identity)
    }

    /// A new identity, kept at `path` when one is given.
    pub fn fresh(path: Option<PathBuf>) -> anyhow::Result<Identity> {
        let (private_key, public_key) =
            generate_keypair().map_err(|e| anyhow::anyhow!("making a Sendspin key: {e}"))?;
        let pairing_psk: [u8; 32] = rand::random();
        let stored = Stored {
            private_key: b64url(&private_key),
            public_key: b64url(&public_key),
            pairing_psk: b64url(&pairing_psk),
            pairing_token: pairing_token(&public_key, &pairing_psk),
            ..Stored::default()
        };
        Ok(Identity {
            path,
            private_key,
            public_key,
            pairing_psk,
            state: Mutex::new(stored),
        })
    }

    fn save(&self) -> anyhow::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let text = serde_json::to_string_pretty(&*self.state.lock())?;
        crate::services::state_file::save_private(path, &text)?;
        Ok(())
    }

    fn save_logged(&self) {
        if let Err(error) = self.save() {
            tracing::warn!("Sendspin: could not save sendspin.json: {error}");
        }
    }

    pub fn private_key(&self) -> &[u8; 32] {
        &self.private_key
    }

    /// The `client_id`: the public key in base64url.
    pub fn client_id(&self) -> String {
        b64url(&self.public_key)
    }

    pub fn pairing_psk(&self) -> &[u8; 32] {
        &self.pairing_psk
    }

    /// The pairing token an operator enters into the server to pair with this client.
    pub fn pairing_token(&self) -> String {
        pairing_token(&self.public_key, &self.pairing_psk)
    }

    /// The name a server gave this client, if one did.
    pub fn given_name(&self) -> Option<String> {
        self.state.lock().name.clone()
    }

    pub fn set_name(&self, name: &str) {
        self.state.lock().name = Some(name.to_string());
        self.save_logged();
    }

    /// The input's name a server gave it: `None` when never named, `Some("")` when removed.
    pub fn input_name(&self) -> Option<String> {
        self.state.lock().input_name.clone()
    }

    pub fn set_input_name(&self, name: &str) {
        self.state.lock().input_name = Some(name.to_string());
        self.save_logged();
    }

    /// The long-term PSK paired with `server_id`, if any.
    pub fn long_term(&self, server_id: &str) -> Option<[u8; 32]> {
        self.state
            .lock()
            .records
            .iter()
            .find(|r| r.server_id == server_id)
            .and_then(|r| key_from_b64url(&r.psk))
    }

    pub fn has_record(&self, server_id: &str) -> bool {
        self.long_term(server_id).is_some()
    }

    /// Keeps a new pairing with `server_id`, replacing any earlier one with it.
    pub fn keep_record(&self, server_id: &str, psk: &[u8; 32], now_ms: i64) {
        {
            let mut state = self.state.lock();
            state.records.retain(|r| r.server_id != server_id);
            while state.records.len() >= RECORDS_MAX {
                let oldest = state
                    .records
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, r)| r.used_at_ms)
                    .map(|(i, _)| i);
                match oldest {
                    Some(i) => {
                        state.records.remove(i);
                    }
                    None => break,
                }
            }
            state.records.push(StoredRecord {
                server_id: server_id.to_string(),
                psk: b64url(psk),
                used_at_ms: now_ms,
            });
        }
        self.save_logged();
    }

    /// Notes that the pairing with `server_id` keyed a session now.
    pub fn touch_record(&self, server_id: &str, now_ms: i64) {
        let touched = {
            let mut state = self.state.lock();
            match state.records.iter_mut().find(|r| r.server_id == server_id) {
                Some(record) => {
                    record.used_at_ms = now_ms;
                    true
                }
                None => false,
            }
        };
        if touched {
            self.save_logged();
        }
    }

    pub fn drop_record(&self, server_id: &str) {
        self.state.lock().records.retain(|r| r.server_id != server_id);
        self.save_logged();
    }

    pub fn set_last_playback_server(&self, server_id: &str) {
        let changed = {
            let mut state = self.state.lock();
            let changed = state.last_playback_server.as_deref() != Some(server_id);
            state.last_playback_server = Some(server_id.to_string());
            changed
        };
        if changed {
            self.save_logged();
        }
    }
}
