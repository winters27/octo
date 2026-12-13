//! `accounts.key` and the secrets sealed with it.
//!
//! The key file is 64 random bytes: the first 32 seal user passwords with ChaCha20-Poly1305
//! (so Subsonic's MD5 token+salt auth works in-process without storing plaintext passwords in
//! `accounts.db`), and the second 32 sign HS256 JWTs for native/web authentication.

use std::io;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chacha20poly1305::aead::{Aead, Generate, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use octo_core::family::codes::constant_time_eq;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;

use crate::services::family::web_session::hmac_sha256;

/// Prefix on every sealed password value stored in `accounts.db`.
pub const SEALED_PREFIX: &str = "sealed:";

/// Key file name inside `<config_dir>`.
pub const KEY_FILE: &str = "accounts.key";

/// Issuer recorded on JWTs signed by `AccountVault`.
pub const JWT_ISSUER: &str = "octo";

const NONCE_LEN: usize = 12;
const JWT_HEADER: &str = r#"{"alg":"HS256","typ":"JWT"}"#;

/// Claims carried inside an Octo account JWT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JwtClaims {
    pub iss: String,
    /// Username.
    pub sub: String,
    /// User's stable public ID (`user.id`).
    pub uid: String,
    /// Whether the user was an admin when the token was issued (always re-checked against DB).
    pub adm: bool,
    /// User's `password_epoch` when issued; changing password or disabling immediately invalidates.
    pub pe: i64,
    /// Issued at, in Unix seconds.
    pub iat: i64,
    /// Expires at, in Unix seconds.
    pub exp: i64,
}

struct Keys {
    seal: ChaCha20Poly1305,
    jwt: [u8; 32],
}

/// Seals and unseals account passwords and signs/verifies HS256 JWTs under `accounts.key`.
pub struct AccountVault {
    path: Option<PathBuf>,
    keys: RwLock<Option<Keys>>,
}

impl AccountVault {
    /// Opens `<config_dir>/accounts.key` if present. Never creates or overwrites the file.
    pub fn open(config_dir: &Path) -> Self {
        let path = crate::services::config_folder::at(config_dir, KEY_FILE);
        let keys = match std::fs::read(&path) {
            Ok(bytes) => match keys_from(&bytes) {
                Some(keys) => Some(keys),
                None => {
                    warn!(
                        "ACCOUNTS {} is not a valid key file ({} bytes, expected 64); nothing sealed opens",
                        path.display(),
                        bytes.len()
                    );
                    None
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                warn!("ACCOUNTS {} could not be read: {e}", path.display());
                None
            }
        };
        AccountVault {
            path: Some(path),
            keys: RwLock::new(keys),
        }
    }

    /// In-memory vault with a fresh random key, for tests.
    pub fn in_memory() -> Self {
        AccountVault {
            path: None,
            keys: RwLock::new(keys_from(&new_key_bytes())),
        }
    }

    /// In-memory vault with no key loaded, for tests.
    #[cfg(test)]
    pub fn without_key() -> Self {
        AccountVault {
            path: None,
            keys: RwLock::new(None),
        }
    }

    /// Path to `accounts.key` on disk, if backed by a config directory.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Whether a valid 64-byte key is currently loaded.
    pub fn has_key(&self) -> bool {
        self.keys.read().is_some()
    }

    /// Creates `accounts.key` with `0600` permissions when no key file exists yet.
    ///
    /// Returns `Ok(true)` if a valid key is loaded afterwards, or `Ok(false)` if a file already
    /// exists on disk that could not be loaded (never overwrites an existing or corrupt key file).
    pub fn create_key_if_missing(&self) -> io::Result<bool> {
        let mut keys = self.keys.write();
        if keys.is_some() {
            return Ok(true);
        }
        let bytes = new_key_bytes();
        if let Some(path) = &self.path {
            if path.exists() {
                // Never replace an existing key file that failed to load; someone may still need it.
                return Ok(false);
            }
            write_private(path, &bytes)?;
        }
        *keys = keys_from(&bytes);
        Ok(keys.is_some())
    }

    /// Seals `plain` into `"sealed:" + base64(12B nonce || ciphertext)`, or `None` without a key.
    pub fn seal(&self, plain: &str) -> Option<String> {
        let keys = self.keys.read();
        let keys = keys.as_ref()?;
        let nonce = Nonce::generate();
        let sealed = keys.seal.encrypt(&nonce, plain.as_bytes()).ok()?;
        let mut bytes = Vec::with_capacity(NONCE_LEN + sealed.len());
        bytes.extend_from_slice(nonce.as_slice());
        bytes.extend_from_slice(&sealed);
        Some(format!("{SEALED_PREFIX}{}", STANDARD.encode(bytes)))
    }

    /// Unseals a value produced by [`Self::seal`], or `None` without a key or on tamper/format error.
    pub fn open_sealed(&self, sealed: &str) -> Option<String> {
        let keys = self.keys.read();
        let keys = keys.as_ref()?;
        let bytes = STANDARD.decode(sealed.strip_prefix(SEALED_PREFIX)?).ok()?;
        if bytes.len() < NONCE_LEN {
            return None;
        }
        let (nonce, ciphertext) = bytes.split_at(NONCE_LEN);
        let nonce = Nonce::try_from(nonce).ok()?;
        let plain = keys.seal.decrypt(&nonce, ciphertext).ok()?;
        String::from_utf8(plain).ok()
    }

    /// A key for `label`, derived from the second half of `accounts.key`: the same on every
    /// start while the key file stays; None until the key exists.
    pub fn derived_key(&self, label: &str) -> Option<[u8; 32]> {
        let keys = self.keys.read();
        let keys = keys.as_ref()?;
        Some(hmac_sha256(&keys.jwt, label.as_bytes()))
    }

    /// Signs `claims` as an HS256 JWT under the second half of `accounts.key`.
    pub fn sign_jwt(&self, claims: &JwtClaims) -> Option<String> {
        let keys = self.keys.read();
        let keys = keys.as_ref()?;
        let header = URL_SAFE_NO_PAD.encode(JWT_HEADER);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).ok()?);
        let signing = format!("{header}.{payload}");
        let signature = URL_SAFE_NO_PAD.encode(hmac_sha256(&keys.jwt, signing.as_bytes()));
        Some(format!("{signing}.{signature}"))
    }

    /// Verifies an HS256 JWT signed by this vault and checks that `exp > now`.
    pub fn verify_jwt(&self, token: &str, now: i64) -> Option<JwtClaims> {
        let keys = self.keys.read();
        let keys = keys.as_ref()?;
        let (signing, signature) = token.trim().rsplit_once('.')?;
        let (header, payload) = signing.split_once('.')?;
        let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
        if !constant_time_eq(&signature, &hmac_sha256(&keys.jwt, signing.as_bytes())) {
            return None;
        }
        let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).ok()?).ok()?;
        if header.get("alg").and_then(Value::as_str) != Some("HS256") {
            return None;
        }
        let claims: JwtClaims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
        if claims.iss != JWT_ISSUER || claims.exp <= now {
            return None;
        }
        Some(claims)
    }
}

/// 64 fresh random bytes from the operating system CSPRNG.
fn new_key_bytes() -> [u8; 64] {
    let mut bytes = [0u8; 64];
    bytes[..32].copy_from_slice(Key::generate().as_slice());
    bytes[32..].copy_from_slice(Key::generate().as_slice());
    bytes
}

fn keys_from(bytes: &[u8]) -> Option<Keys> {
    if bytes.len() != 64 {
        return None;
    }
    let seal = ChaCha20Poly1305::new_from_slice(&bytes[..32]).ok()?;
    let mut jwt = [0u8; 32];
    jwt.copy_from_slice(&bytes[32..]);
    Some(Keys { seal, jwt })
}

/// Writes `<path>.tmp` readable by its owner only, syncs it, and renames it over `path`.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let temp = crate::services::state_file::temp_path(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use std::io::Write;
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&temp, path)
}
