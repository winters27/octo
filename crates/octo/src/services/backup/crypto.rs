//! Encrypted backup envelope: pure-Rust RFC 7914 scrypt key derivation plus
//! ChaCha20-Poly1305 AEAD authenticating the full 64-byte header as associated data.
//!
//! Binary envelope layout (64-byte header followed by ChaCha20-Poly1305 ciphertext + 16-byte tag):
//! - bytes 0..8:   magic `b"OCTOBKP\0"`
//! - bytes 8..10:  format version (`u16` big-endian, currently `1`)
//! - byte  10:     KDF identifier (`1` = RFC 7914 scrypt)
//! - byte  11:     `log_n` (`u8`, `1..=20`, where `N = 2^log_n`)
//! - bytes 12..16: `r` (`u32` big-endian, `1..=32`)
//! - bytes 16..20: `p` (`u32` big-endian, `1..=16`)
//! - bytes 20..52: random 32-byte salt
//! - bytes 52..64: random 12-byte AEAD nonce

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use sha2::{Digest, Sha256};

use super::error::BackupError;

/// Eight-byte file signature identifying an encrypted Octo backup.
pub const MAGIC: &[u8; 8] = b"OCTOBKP\0";
/// Current encrypted backup envelope version.
pub const FORMAT_VERSION: u16 = 1;
/// KDF identifier for RFC 7914 scrypt.
pub const KDF_SCRYPT: u8 = 1;
/// Fixed header size in bytes.
pub const HEADER_LEN: usize = 64;
/// Minimum ciphertext length: 64-byte header plus 16-byte Poly1305 authentication tag.
pub const MIN_ENVELOPE_LEN: usize = HEADER_LEN + 16;

/// Upper bound on scrypt working memory accepted when unlocking an untrusted backup file (256 MiB).
pub const MAX_SCRYPT_RAM_BYTES: u64 = 256 * 1024 * 1024;
pub const MIN_LOG_N: u8 = 1;
pub const MAX_LOG_N: u8 = 20;
pub const MIN_R: u32 = 1;
pub const MAX_R: u32 = 32;
pub const MIN_P: u32 = 1;
pub const MAX_P: u32 = 16;

/// Minimum passphrase length in Unicode scalar values.
pub const MIN_PASSPHRASE_CHARS: usize = 8;
/// Maximum passphrase length in UTF-8 bytes.
pub const MAX_PASSPHRASE_BYTES: usize = 1024;

/// Scrypt work factors (`N = 2^log_n`, `r`, `p`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScryptParams {
    pub log_n: u8,
    pub r: u32,
    pub p: u32,
}

impl ScryptParams {
    /// Production KDF parameters: N = 32768 (2^15), r = 8, p = 1 (~32 MiB RAM).
    pub const PRODUCTION: Self = Self {
        log_n: 15,
        r: 8,
        p: 1,
    };

    /// Fast KDF parameters for unit and HTTP tests: N = 1024 (2^10), r = 8, p = 1 (~1 MiB RAM).
    #[cfg(test)]
    pub const FAST_TEST: Self = Self {
        log_n: 10,
        r: 8,
        p: 1,
    };

    /// Checks that all parameters are within RFC 7914 and memory-safety bounds before allocating.
    pub fn validate(&self) -> Result<(), BackupError> {
        if !(MIN_LOG_N..=MAX_LOG_N).contains(&self.log_n) {
            return Err(BackupError::CorruptHeader(format!(
                "scrypt log_n {} is outside the allowed range {}..={}",
                self.log_n, MIN_LOG_N, MAX_LOG_N
            )));
        }
        if !(MIN_R..=MAX_R).contains(&self.r) {
            return Err(BackupError::CorruptHeader(format!(
                "scrypt r {} is outside the allowed range {}..={}",
                self.r, MIN_R, MAX_R
            )));
        }
        if !(MIN_P..=MAX_P).contains(&self.p) {
            return Err(BackupError::CorruptHeader(format!(
                "scrypt p {} is outside the allowed range {}..={}",
                self.p, MIN_P, MAX_P
            )));
        }
        let n = 1u64 << u32::from(self.log_n);
        let romix_bytes = 128u64
            .checked_mul(u64::from(self.r))
            .and_then(|v| v.checked_mul(n))
            .ok_or_else(|| BackupError::CorruptHeader("scrypt memory limit overflow".to_string()))?;
        if romix_bytes > MAX_SCRYPT_RAM_BYTES {
            return Err(BackupError::CorruptHeader(format!(
                "scrypt parameters require {} MiB of memory, exceeding the {} MiB limit",
                romix_bytes / (1024 * 1024),
                MAX_SCRYPT_RAM_BYTES / (1024 * 1024)
            )));
        }
        let total_work_bytes = romix_bytes
            .checked_mul(u64::from(self.p))
            .ok_or_else(|| BackupError::CorruptHeader("scrypt total work overflow".to_string()))?;
        if total_work_bytes > MAX_SCRYPT_RAM_BYTES {
            return Err(BackupError::CorruptHeader(format!(
                "scrypt total work ({} MiB across p={}) exceeds the {} MiB limit",
                total_work_bytes / (1024 * 1024),
                self.p,
                MAX_SCRYPT_RAM_BYTES / (1024 * 1024)
            )));
        }
        let b_bytes = 128u64
            .checked_mul(u64::from(self.r))
            .and_then(|v| v.checked_mul(u64::from(self.p)))
            .ok_or_else(|| BackupError::CorruptHeader("scrypt buffer size overflow".to_string()))?;
        if b_bytes > MAX_SCRYPT_RAM_BYTES || usize::try_from(romix_bytes).is_err() {
            return Err(BackupError::CorruptHeader(
                "scrypt parameters exceed the allowed memory limit".to_string(),
            ));
        }
        Ok(())
    }
}

/// Parsed, validated 64-byte encrypted backup envelope header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupHeader {
    pub version: u16,
    pub kdf_id: u8,
    pub params: ScryptParams,
    pub salt: [u8; 32],
    pub nonce: [u8; 12],
}

impl BackupHeader {
    /// Serializes the header into its canonical 64-byte binary representation.
    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0..8].copy_from_slice(MAGIC);
        out[8..10].copy_from_slice(&self.version.to_be_bytes());
        out[10] = self.kdf_id;
        out[11] = self.params.log_n;
        out[12..16].copy_from_slice(&self.params.r.to_be_bytes());
        out[16..20].copy_from_slice(&self.params.p.to_be_bytes());
        out[20..52].copy_from_slice(&self.salt);
        out[52..64].copy_from_slice(&self.nonce);
        out
    }
}

/// Validates passphrase length before encryption or decryption.
pub fn validate_passphrase(passphrase: &str) -> Result<(), BackupError> {
    if passphrase.chars().count() < MIN_PASSPHRASE_CHARS {
        return Err(BackupError::InvalidPassphrase(format!(
            "Passphrase must be at least {MIN_PASSPHRASE_CHARS} characters long."
        )));
    }
    if passphrase.len() > MAX_PASSPHRASE_BYTES {
        return Err(BackupError::InvalidPassphrase(format!(
            "Passphrase must be at most {MAX_PASSPHRASE_BYTES} bytes long."
        )));
    }
    Ok(())
}

/// Parses and validates the 64-byte header without running the KDF.
///
/// Distinguishes foreign files (`NotBackup`), newer envelope versions (`UnsupportedVersion`),
/// and malformed or resource-abusive KDF headers (`CorruptHeader`).
pub fn inspect_header(bytes: &[u8]) -> Result<BackupHeader, BackupError> {
    if bytes.len() < MAGIC.len() || &bytes[0..8] != MAGIC {
        return Err(BackupError::NotBackup);
    }
    if bytes.len() < MIN_ENVELOPE_LEN {
        return Err(BackupError::CorruptHeader(
            "file is truncated before the end of the encrypted header".to_string(),
        ));
    }
    let version = u16::from_be_bytes([bytes[8], bytes[9]]);
    if version != FORMAT_VERSION {
        return Err(BackupError::UnsupportedVersion(version));
    }
    let kdf_id = bytes[10];
    if kdf_id != KDF_SCRYPT {
        return Err(BackupError::CorruptHeader(format!(
            "unknown KDF identifier {kdf_id}"
        )));
    }
    let params = ScryptParams {
        log_n: bytes[11],
        r: u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
        p: u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
    };
    params.validate()?;

    let mut salt = [0u8; 32];
    salt.copy_from_slice(&bytes[20..52]);
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&bytes[52..64]);

    Ok(BackupHeader {
        version,
        kdf_id,
        params,
        salt,
        nonce,
    })
}

/// Encrypts `plaintext` into an authenticated Octo backup envelope using `passphrase` and `params`.
pub fn encrypt(plaintext: &[u8], passphrase: &str, params: ScryptParams) -> Result<Vec<u8>, BackupError> {
    validate_passphrase(passphrase)?;
    params.validate()?;

    let salt = rand::random::<[u8; 32]>();
    let nonce_bytes = rand::random::<[u8; 12]>();
    let header = BackupHeader {
        version: FORMAT_VERSION,
        kdf_id: KDF_SCRYPT,
        params,
        salt,
        nonce: nonce_bytes,
    };
    let header_bytes = header.to_bytes();

    let mut key = [0u8; 32];
    scrypt(passphrase.as_bytes(), &salt, params, &mut key)?;

    let cipher = ChaCha20Poly1305::new_from_slice(&key)
        .map_err(|_| BackupError::CorruptHeader("failed to initialize cipher".to_string()))?;
    clear_bytes(&mut key);

    let nonce = Nonce::try_from(nonce_bytes.as_slice())
        .map_err(|_| BackupError::CorruptHeader("invalid nonce length".to_string()))?;
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad: &header_bytes,
            },
        )
        .map_err(|_| BackupError::Io("encryption failed".to_string()))?;

    let mut out = Vec::with_capacity(HEADER_LEN + ciphertext.len());
    out.extend_from_slice(&header_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Validates header bounds, derives the key with scrypt, authenticates the header and ciphertext,
/// and returns the decrypted plaintext.
pub fn decrypt(ciphertext: &[u8], passphrase: &str) -> Result<Vec<u8>, BackupError> {
    let header = inspect_header(ciphertext)?;
    if passphrase.is_empty() || passphrase.len() > MAX_PASSPHRASE_BYTES {
        return Err(BackupError::WrongPassphraseOrCorrupt);
    }

    let mut key = [0u8; 32];
    scrypt(passphrase.as_bytes(), &header.salt, header.params, &mut key)?;

    let cipher = ChaCha20Poly1305::new_from_slice(&key)
        .map_err(|_| BackupError::CorruptHeader("failed to initialize cipher".to_string()))?;
    clear_bytes(&mut key);

    let nonce = Nonce::try_from(header.nonce.as_slice())
        .map_err(|_| BackupError::CorruptHeader("invalid nonce length".to_string()))?;
    cipher
        .decrypt(
            &nonce,
            Payload {
                msg: &ciphertext[HEADER_LEN..],
                aad: &ciphertext[..HEADER_LEN],
            },
        )
        .map_err(|_| BackupError::WrongPassphraseOrCorrupt)
}

/// Pure-Rust RFC 7914 scrypt key derivation function backed by HMAC-SHA256.
pub fn scrypt(password: &[u8], salt: &[u8], params: ScryptParams, out: &mut [u8]) -> Result<(), BackupError> {
    params.validate()?;
    if out.is_empty() {
        return Ok(());
    }
    let r = params.r as usize;
    let p = params.p as usize;
    let n = 1usize << params.log_n;
    let block_len = 128 * r;

    let mut b = vec![0u8; p * block_len];
    pbkdf2_hmac_sha256_c1(password, salt, &mut b);
    for chunk in b.chunks_exact_mut(block_len) {
        scrypt_romix(chunk, n, r);
    }
    pbkdf2_hmac_sha256_c1(password, &b, out);
    clear_bytes(&mut b);
    Ok(())
}

fn clear_bytes(buf: &mut [u8]) {
    buf.fill(0);
    let _ = std::hint::black_box(buf);
}

#[cfg(test)]
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        k_block[..32].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for ((ip, op), &kb) in ipad.iter_mut().zip(opad.iter_mut()).zip(&k_block) {
        *ip ^= kb;
        *op ^= kb;
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer.finalize());
    out
}

/// PBKDF2-HMAC-SHA256 specialized for iteration count `c = 1` as required by RFC 7914.
fn pbkdf2_hmac_sha256_c1(password: &[u8], salt: &[u8], out: &mut [u8]) {
    let mut key_block = [0u8; 64];
    if password.len() > 64 {
        let digest = Sha256::digest(password);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..password.len()].copy_from_slice(password);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for ((ip, op), &kb) in ipad.iter_mut().zip(opad.iter_mut()).zip(&key_block) {
        *ip ^= kb;
        *op ^= kb;
    }

    let mut base_inner = Sha256::new();
    base_inner.update(ipad);
    base_inner.update(salt);

    let mut base_outer = Sha256::new();
    base_outer.update(opad);

    for (block_idx, chunk) in out.chunks_mut(32).enumerate() {
        let counter = (block_idx as u32 + 1).to_be_bytes();
        let mut inner = base_inner.clone();
        inner.update(counter);
        let inner_hash = inner.finalize();

        let mut outer = base_outer.clone();
        outer.update(inner_hash);
        let u1 = outer.finalize();
        chunk.copy_from_slice(&u1[..chunk.len()]);
    }
}

#[inline]
fn salsa20_8_core(b: &mut [u32; 16]) {
    let mut x = *b;
    for _ in 0..4 {
        // Column round
        x[4] ^= x[0].wrapping_add(x[12]).rotate_left(7);
        x[8] ^= x[4].wrapping_add(x[0]).rotate_left(9);
        x[12] ^= x[8].wrapping_add(x[4]).rotate_left(13);
        x[0] ^= x[12].wrapping_add(x[8]).rotate_left(18);

        x[9] ^= x[5].wrapping_add(x[1]).rotate_left(7);
        x[13] ^= x[9].wrapping_add(x[5]).rotate_left(9);
        x[1] ^= x[13].wrapping_add(x[9]).rotate_left(13);
        x[5] ^= x[1].wrapping_add(x[13]).rotate_left(18);

        x[14] ^= x[10].wrapping_add(x[6]).rotate_left(7);
        x[2] ^= x[14].wrapping_add(x[10]).rotate_left(9);
        x[6] ^= x[2].wrapping_add(x[14]).rotate_left(13);
        x[10] ^= x[6].wrapping_add(x[2]).rotate_left(18);

        x[3] ^= x[15].wrapping_add(x[11]).rotate_left(7);
        x[7] ^= x[3].wrapping_add(x[15]).rotate_left(9);
        x[11] ^= x[7].wrapping_add(x[3]).rotate_left(13);
        x[15] ^= x[11].wrapping_add(x[7]).rotate_left(18);

        // Row round
        x[1] ^= x[0].wrapping_add(x[3]).rotate_left(7);
        x[2] ^= x[1].wrapping_add(x[0]).rotate_left(9);
        x[3] ^= x[2].wrapping_add(x[1]).rotate_left(13);
        x[0] ^= x[3].wrapping_add(x[2]).rotate_left(18);

        x[6] ^= x[5].wrapping_add(x[4]).rotate_left(7);
        x[7] ^= x[6].wrapping_add(x[5]).rotate_left(9);
        x[4] ^= x[7].wrapping_add(x[6]).rotate_left(13);
        x[5] ^= x[4].wrapping_add(x[7]).rotate_left(18);

        x[11] ^= x[10].wrapping_add(x[9]).rotate_left(7);
        x[8] ^= x[11].wrapping_add(x[10]).rotate_left(9);
        x[9] ^= x[8].wrapping_add(x[11]).rotate_left(13);
        x[10] ^= x[9].wrapping_add(x[8]).rotate_left(18);

        x[12] ^= x[15].wrapping_add(x[14]).rotate_left(7);
        x[13] ^= x[12].wrapping_add(x[15]).rotate_left(9);
        x[14] ^= x[13].wrapping_add(x[12]).rotate_left(13);
        x[15] ^= x[14].wrapping_add(x[13]).rotate_left(18);
    }
    for (dst, &src) in b.iter_mut().zip(&x) {
        *dst = dst.wrapping_add(src);
    }
}

fn scrypt_block_mix(b: &[u32], out: &mut [u32], r: usize) {
    let mut x = [0u32; 16];
    let last_offset = (2 * r - 1) * 16;
    x.copy_from_slice(&b[last_offset..last_offset + 16]);

    for i in 0..(2 * r) {
        let block = &b[i * 16..(i + 1) * 16];
        for (dst, &src) in x.iter_mut().zip(block) {
            *dst ^= src;
        }
        salsa20_8_core(&mut x);
        let dest_block = if i.is_multiple_of(2) { i / 2 } else { r + (i / 2) };
        out[dest_block * 16..(dest_block + 1) * 16].copy_from_slice(&x);
    }
}

fn scrypt_romix(b_bytes: &mut [u8], n: usize, r: usize) {
    let words_per_block = 32 * r;
    let mut x = vec![0u32; words_per_block];
    for (word, bytes) in x.iter_mut().zip(b_bytes.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*bytes);
    }

    let mut v = vec![0u32; n * words_per_block];
    let mut y = vec![0u32; words_per_block];

    for i in 0..n {
        v[i * words_per_block..(i + 1) * words_per_block].copy_from_slice(&x);
        scrypt_block_mix(&x, &mut y, r);
        std::mem::swap(&mut x, &mut y);
    }

    let mask = (n - 1) as u64;
    let last_block_start = (2 * r - 1) * 16;
    for _ in 0..n {
        let j_low = u64::from(x[last_block_start]) | (u64::from(x[last_block_start + 1]) << 32);
        let j = (j_low & mask) as usize;
        let vj = &v[j * words_per_block..(j + 1) * words_per_block];
        for (dst, &src) in x.iter_mut().zip(vj) {
            *dst ^= src;
        }
        scrypt_block_mix(&x, &mut y, r);
        std::mem::swap(&mut x, &mut y);
    }

    for (word, bytes) in x.iter().zip(b_bytes.as_chunks_mut::<4>().0) {
        *bytes = word.to_le_bytes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc_4231_vector_1() {
        let key = [0x0bu8; 20];
        let mac = hmac_sha256(&key, b"Hi There");
        assert_eq!(
            hex::encode(mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn scrypt_matches_rfc_7914_section_12_test_vectors() {
        // Vector 1: P="", S="", N=16, r=1, p=1, dkLen=64
        let mut out1 = [0u8; 64];
        scrypt(b"", b"", ScryptParams { log_n: 4, r: 1, p: 1 }, &mut out1).expect("vector 1");
        assert_eq!(
            hex::encode(out1),
            "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442\
             fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906"
        );

        // Vector 2: P="password", S="NaCl", N=1024, r=8, p=16, dkLen=64
        let mut out2 = [0u8; 64];
        scrypt(
            b"password",
            b"NaCl",
            ScryptParams {
                log_n: 10,
                r: 8,
                p: 16,
            },
            &mut out2,
        )
        .expect("vector 2");
        assert_eq!(
            hex::encode(out2),
            "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b373162\
             2eaf30d92e22a3886ff109279d9830dac727afb94a83ee6d8360cbdfa2cc0640"
        );

        // Vector 3: P="pleaseletmein", S="SodiumChloride", N=16384, r=8, p=1, dkLen=64
        let mut out3 = [0u8; 64];
        scrypt(
            b"pleaseletmein",
            b"SodiumChloride",
            ScryptParams {
                log_n: 14,
                r: 8,
                p: 1,
            },
            &mut out3,
        )
        .expect("vector 3");
        assert_eq!(
            hex::encode(out3),
            "7023bdcb3afd7348461c06cd81fd38ebfda8fbba904f8e3ea9b543f6545da1f2\
             d5432955613f0fcf62d49705242a9af9e61e85dc0d651e40dfcf017b45575887"
        );
    }

    #[test]
    fn round_trip_with_production_params_and_no_plaintext_leak() {
        let secret_payload = b"super-secret-api-key-9988776655 and family.key material";
        let passphrase = "correct horse battery staple";
        let encrypted = encrypt(secret_payload, passphrase, ScryptParams::PRODUCTION).expect("encrypts");

        assert!(encrypted.starts_with(MAGIC));
        assert!(encrypted.len() == HEADER_LEN + secret_payload.len() + 16);
        assert!(
            !encrypted
                .windows(b"super-secret".len())
                .any(|w| w == b"super-secret"),
            "ciphertext must not leak plaintext substrings"
        );

        let header = inspect_header(&encrypted).expect("valid header");
        assert_eq!(header.version, FORMAT_VERSION);
        assert_eq!(header.kdf_id, KDF_SCRYPT);
        assert_eq!(header.params, ScryptParams::PRODUCTION);

        let decrypted = decrypt(&encrypted, passphrase).expect("decrypts");
        assert_eq!(decrypted, secret_payload);
    }

    #[test]
    fn tampering_with_header_or_body_or_wrong_passphrase_fails_cleanly() {
        let encrypted = encrypt(
            b"sensitive backup payload",
            "my-passphrase-1",
            ScryptParams::FAST_TEST,
        )
        .expect("encrypts");

        // Wrong passphrase fails cleanly.
        assert!(matches!(
            decrypt(&encrypted, "wrong-passphrase-2"),
            Err(BackupError::WrongPassphraseOrCorrupt)
        ));

        // Flip a bit in the salt (authenticated as AAD).
        let mut flipped_header = encrypted.clone();
        flipped_header[25] ^= 0x01;
        assert!(matches!(
            decrypt(&flipped_header, "my-passphrase-1"),
            Err(BackupError::WrongPassphraseOrCorrupt)
        ));

        // Flip a bit in the ciphertext body.
        let mut flipped_body = encrypted.clone();
        let body_idx = HEADER_LEN + 3;
        flipped_body[body_idx] ^= 0x80;
        assert!(matches!(
            decrypt(&flipped_body, "my-passphrase-1"),
            Err(BackupError::WrongPassphraseOrCorrupt)
        ));

        // Flip a bit in the authentication tag.
        let mut flipped_tag = encrypted;
        let last = flipped_tag.len() - 1;
        flipped_tag[last] ^= 0x01;
        assert!(matches!(
            decrypt(&flipped_tag, "my-passphrase-1"),
            Err(BackupError::WrongPassphraseOrCorrupt)
        ));
    }

    #[test]
    fn foreign_unsupported_and_ram_bomb_headers_are_rejected_immediately() {
        // Plain text / foreign file.
        assert!(matches!(
            inspect_header(b"not an octo backup at all"),
            Err(BackupError::NotBackup)
        ));
        assert!(matches!(
            decrypt(b"PK\x03\x04some zip file", "passphrase123"),
            Err(BackupError::NotBackup)
        ));

        // Unsupported newer format version.
        let mut future_header = BackupHeader {
            version: 99,
            kdf_id: KDF_SCRYPT,
            params: ScryptParams::FAST_TEST,
            salt: [1u8; 32],
            nonce: [2u8; 12],
        }
        .to_bytes()
        .to_vec();
        future_header.extend_from_slice(&[0u8; 32]);
        assert!(matches!(
            inspect_header(&future_header),
            Err(BackupError::UnsupportedVersion(99))
        ));

        // Oversized RAM-bomb KDF header (N = 2^20, r = 8 => 1 GiB RAM > 256 MiB cap).
        let mut ram_bomb = BackupHeader {
            version: FORMAT_VERSION,
            kdf_id: KDF_SCRYPT,
            params: ScryptParams {
                log_n: 20,
                r: 8,
                p: 1,
            },
            salt: [3u8; 32],
            nonce: [4u8; 12],
        }
        .to_bytes()
        .to_vec();
        ram_bomb.extend_from_slice(&[0u8; 32]);
        assert!(matches!(
            inspect_header(&ram_bomb),
            Err(BackupError::CorruptHeader(_))
        ));
        assert!(matches!(
            decrypt(&ram_bomb, "passphrase123"),
            Err(BackupError::CorruptHeader(_))
        ));

        // Passphrase validation bounds.
        assert!(matches!(
            validate_passphrase("short"),
            Err(BackupError::InvalidPassphrase(_))
        ));
        assert!(validate_passphrase("12345678").is_ok());
        assert!(matches!(
            validate_passphrase(&"a".repeat(MAX_PASSPHRASE_BYTES + 1)),
            Err(BackupError::InvalidPassphrase(_))
        ));
    }
}
