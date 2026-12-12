//! Pure-Rust AES-256-GCM (FIPS 197 + NIST SP 800-38D) for decrypting Navidrome's
//! `user.password` column without adding any external Cargo crate.
//!
//! Matches Navidrome's `utils.Encrypt` / `utils.Decrypt` and `persistence/user_repository.go`
//! exactly: the column holds `base64.StdEncoding(nonce12 || ciphertext || tag16)` with no prefix
//! and no additional data, and the 32-byte key is `SHA-256(key_string)`. The key string is
//! `consts.DefaultEncryptionKey` (`"just for obfuscation"`) unless `PasswordEncryptionKey`
//! (`ND_PASSWORDENCRYPTIONKEY`) is set, in which case Navidrome re-encrypts every password with
//! it once and records `hex(SHA-256(SHA-256(key_string)))` in the `property` table under
//! `PasswordsEncryptedKey`.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use sha2::{Digest, Sha256};

/// Navidrome's built-in default `PasswordEncryptionKey` (`consts.DefaultEncryptionKey`).
pub const DEFAULT_NAVIDROME_KEY: &str = "just for obfuscation";

/// The `property` row where Navidrome records which custom key its passwords are encrypted with.
pub const NAVIDROME_KEY_SUM_PROPERTY: &str = "PasswordsEncryptedKey";

/// AES forward S-box (FIPS 197 Figure 7).
const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76, 0xca,
    0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0, 0xb7, 0xfd,
    0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15, 0x04, 0xc7, 0x23,
    0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75, 0x09, 0x83, 0x2c, 0x1a,
    0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84, 0x53, 0xd1, 0x00, 0xed, 0x20,
    0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf, 0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d,
    0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8, 0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38,
    0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2, 0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17,
    0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73, 0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46,
    0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb, 0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3,
    0xac, 0x62, 0x91, 0x95, 0xe4, 0x79, 0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4,
    0xea, 0x65, 0x7a, 0xae, 0x08, 0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f,
    0x4b, 0xbd, 0x8b, 0x8a, 0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86,
    0xc1, 0x1d, 0x9e, 0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55,
    0x28, 0xdf, 0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb,
    0x16,
];

const RCON: [u8; 8] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80];

fn expand_key_256(key: &[u8; 32]) -> [[u8; 16]; 15] {
    let mut words = [[0u8; 4]; 60];
    for i in 0..8 {
        words[i].copy_from_slice(&key[i * 4..(i + 1) * 4]);
    }
    for i in 8..60 {
        let mut temp = words[i - 1];
        if i % 8 == 0 {
            temp = [
                SBOX[usize::from(temp[1])] ^ RCON[i / 8 - 1],
                SBOX[usize::from(temp[2])],
                SBOX[usize::from(temp[3])],
                SBOX[usize::from(temp[0])],
            ];
        } else if i % 8 == 4 {
            temp = [
                SBOX[usize::from(temp[0])],
                SBOX[usize::from(temp[1])],
                SBOX[usize::from(temp[2])],
                SBOX[usize::from(temp[3])],
            ];
        }
        for b in 0..4 {
            words[i][b] = words[i - 8][b] ^ temp[b];
        }
    }
    let mut round_keys = [[0u8; 16]; 15];
    for (r, rk) in round_keys.iter_mut().enumerate() {
        for c in 0..4 {
            rk[c * 4..(c + 1) * 4].copy_from_slice(&words[r * 4 + c]);
        }
    }
    round_keys
}

#[inline]
fn xtime(x: u8) -> u8 {
    (x << 1) ^ (((x >> 7) & 1) * 0x1b)
}

fn aes256_encrypt_block(round_keys: &[[u8; 16]; 15], input: &[u8; 16]) -> [u8; 16] {
    let mut s = *input;
    for i in 0..16 {
        s[i] ^= round_keys[0][i];
    }
    for round_key in &round_keys[1..14] {
        for b in &mut s {
            *b = SBOX[usize::from(*b)];
        }
        // ShiftRows
        s = [
            s[0], s[5], s[10], s[15], s[4], s[9], s[14], s[3], s[8], s[13], s[2], s[7], s[12], s[1], s[6],
            s[11],
        ];
        // MixColumns
        for c in 0..4 {
            let i = c * 4;
            let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
            let t = a0 ^ a1 ^ a2 ^ a3;
            s[i] = a0 ^ t ^ xtime(a0 ^ a1);
            s[i + 1] = a1 ^ t ^ xtime(a1 ^ a2);
            s[i + 2] = a2 ^ t ^ xtime(a2 ^ a3);
            s[i + 3] = a3 ^ t ^ xtime(a3 ^ a0);
        }
        for i in 0..16 {
            s[i] ^= round_key[i];
        }
    }
    // Final round (no MixColumns)
    for b in &mut s {
        *b = SBOX[usize::from(*b)];
    }
    s = [
        s[0], s[5], s[10], s[15], s[4], s[9], s[14], s[3], s[8], s[13], s[2], s[7], s[12], s[1], s[6], s[11],
    ];
    for i in 0..16 {
        s[i] ^= round_keys[14][i];
    }
    s
}

/// Multiplication in GF(2^128) with polynomial x^128 + x^7 + x^2 + x + 1 (NIST SP 800-38D §6.3).
fn gf_mul(x: u128, y: u128) -> u128 {
    let mut z = 0u128;
    let mut v = y;
    for i in 0..128 {
        if ((x >> (127 - i)) & 1) == 1 {
            z ^= v;
        }
        let lsb = v & 1;
        v >>= 1;
        if lsb == 1 {
            v ^= 0xe100_0000_0000_0000_0000_0000_0000_0000;
        }
    }
    z
}

fn ghash(h: u128, aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let mut y = 0u128;
    for chunk in aad.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        y = gf_mul(y ^ u128::from_be_bytes(block), h);
    }
    for chunk in ciphertext.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        y = gf_mul(y ^ u128::from_be_bytes(block), h);
    }
    let len_block = ((aad.len() as u128 * 8) << 64) | (ciphertext.len() as u128 * 8);
    y = gf_mul(y ^ len_block, h);
    y.to_be_bytes()
}

fn inc32(counter: &mut [u8; 16]) {
    let mut val = u32::from_be_bytes([counter[12], counter[13], counter[14], counter[15]]);
    val = val.wrapping_add(1);
    counter[12..16].copy_from_slice(&val.to_be_bytes());
}

fn constant_time_eq_16(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Encrypts `plaintext` with AES-256-GCM using a 12-byte nonce, returning `ciphertext || tag16`.
pub fn encrypt_aes256_gcm(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let rk = expand_key_256(key);
    let h = u128::from_be_bytes(aes256_encrypt_block(&rk, &[0u8; 16]));

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let s0 = aes256_encrypt_block(&rk, &j0);

    let mut ctr = j0;
    let mut out = Vec::with_capacity(plaintext.len() + 16);
    for chunk in plaintext.chunks(16) {
        inc32(&mut ctr);
        let ks = aes256_encrypt_block(&rk, &ctr);
        for (i, &b) in chunk.iter().enumerate() {
            out.push(b ^ ks[i]);
        }
    }
    let gh = ghash(h, aad, &out);
    let mut tag = [0u8; 16];
    for i in 0..16 {
        tag[i] = gh[i] ^ s0[i];
    }
    out.extend_from_slice(&tag);
    out
}

/// Decrypts `ciphertext_and_tag` (`ciphertext || tag16`) with AES-256-GCM using a 12-byte nonce.
pub fn decrypt_aes256_gcm(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext_and_tag: &[u8],
) -> Option<Vec<u8>> {
    if ciphertext_and_tag.len() < 16 {
        return None;
    }
    let split = ciphertext_and_tag.len() - 16;
    let ciphertext = &ciphertext_and_tag[..split];
    let given_tag: [u8; 16] = ciphertext_and_tag[split..].try_into().ok()?;

    let rk = expand_key_256(key);
    let h = u128::from_be_bytes(aes256_encrypt_block(&rk, &[0u8; 16]));

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let s0 = aes256_encrypt_block(&rk, &j0);

    let gh = ghash(h, aad, ciphertext);
    let mut expected_tag = [0u8; 16];
    for i in 0..16 {
        expected_tag[i] = gh[i] ^ s0[i];
    }
    if !constant_time_eq_16(&given_tag, &expected_tag) {
        return None;
    }

    let mut ctr = j0;
    let mut plaintext = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.chunks(16) {
        inc32(&mut ctr);
        let ks = aes256_encrypt_block(&rk, &ctr);
        for (i, &b) in chunk.iter().enumerate() {
            plaintext.push(b ^ ks[i]);
        }
    }
    Some(plaintext)
}

/// Derives Navidrome's 32-byte AES key (`SHA-256(key_str)`).
pub fn navidrome_key_bytes(key_str: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(key_str.as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

/// The value Navidrome stores under [`NAVIDROME_KEY_SUM_PROPERTY`] for `key_str`:
/// `hex(SHA-256(SHA-256(key_str)))`.
pub fn navidrome_key_sum(key_str: &str) -> String {
    hex::encode(Sha256::digest(navidrome_key_bytes(key_str)))
}

/// Encrypts a password exactly as Navidrome's `utils.Encrypt` stores it in `user.password`:
/// `base64(nonce12 || ct || tag16)`, used to build test fixtures.
pub fn encode_navidrome_password(password: &str, key_str: &str, nonce: &[u8; 12]) -> String {
    let key = navidrome_key_bytes(key_str);
    let ct_tag = encrypt_aes256_gcm(&key, nonce, &[], password.as_bytes());
    let mut combined = Vec::with_capacity(12 + ct_tag.len());
    combined.extend_from_slice(nonce);
    combined.extend_from_slice(&ct_tag);
    STANDARD.encode(combined)
}

/// Decrypts a Navidrome `user.password` value with `key_str`. Returns `None` when the value is
/// empty, is not Navidrome's ciphertext, or was encrypted with another key: a stored value is
/// never handed back as if it were the password.
pub fn decrypt_navidrome_password(raw: &str, key_str: &str) -> Option<String> {
    let encoded = raw.trim();
    if encoded.is_empty() {
        return None;
    }
    let combined = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded))
        .ok()?;
    if combined.len() < 12 + 16 {
        return None;
    }
    let nonce: [u8; 12] = combined[..12].try_into().ok()?;
    let key = navidrome_key_bytes(key_str);
    let plain = decrypt_aes256_gcm(&key, &nonce, &[], &combined[12..])?;
    String::from_utf8(plain).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// NIST SP 800-38D Test Case 14 (AES-256-GCM, 96-bit IV, 128-bit plaintext, empty AAD).
    #[test]
    fn nist_aes256_gcm_test_vector_matches_spec() {
        let key = [0u8; 32];
        let nonce = [0u8; 12];
        let pt = [0u8; 16];
        let out = encrypt_aes256_gcm(&key, &nonce, &[], &pt);
        assert_eq!(hex::encode(&out[..16]), "cea7403d4d606b6e074ec5d3baf39d18");
        assert_eq!(hex::encode(&out[16..]), "d0d1c8a799996bf0265b98b5d48ab919");
        let dec = decrypt_aes256_gcm(&key, &nonce, &[], &out).expect("decrypt");
        assert_eq!(dec, pt);
    }

    #[test]
    fn navidrome_password_round_trips_and_rejects_wrong_key() {
        let nonce = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let enc = encode_navidrome_password("MySecretPass!", "custom-key-2026", &nonce);
        assert!(!enc.starts_with("enc:"));
        assert_eq!(
            decrypt_navidrome_password(&enc, "custom-key-2026").as_deref(),
            Some("MySecretPass!")
        );
        assert!(decrypt_navidrome_password(&enc, DEFAULT_NAVIDROME_KEY).is_none());
    }

    #[test]
    fn stored_values_that_are_not_navidrome_ciphertext_are_never_returned_as_passwords() {
        for raw in [
            "",
            "   ",
            "legacy-plain",
            "enc:abcd",
            "c2hvcnQ=",
            "not base64 at all!",
        ] {
            assert_eq!(
                decrypt_navidrome_password(raw, DEFAULT_NAVIDROME_KEY),
                None,
                "{raw:?}"
            );
        }
    }

    /// Navidrome 0.65.0 (`deluan/navidrome:latest`, revision b2debbb3, image
    /// sha256:9e53a54a), run with default settings on 2026-12-11; users made through its own
    /// `/auth/createAdmin` and `/api/user`; values read from `navidrome.db` `user.password`.
    pub(crate) const GOLDEN_DEFAULT_KEY: [(&str, &str, &str); 3] = [
        (
            "golden",
            "golden-pass-1234",
            "2dFeZ/MjZ6Vk50LXhrTpyO4Qp62czKFu/3hqRo/iBW5ZOWjLLwb3QbbMS8Q=",
        ),
        (
            "shorty",
            "abc123",
            "rh/I4O03dml//S4SGGvk9nTFQIg2oQF3f18kygfscr6pYA==",
        ),
        (
            "unicode",
            "p\u{e4}ssw\u{f6}rd-\u{fc} 1",
            "e0uSowrX+zAW0qU1SSBfIDgSTsrab3rEZCLOrN/v0INDrM3fm58/K7nteg==",
        ),
    ];

    /// The same Navidrome 0.65.0 run with `ND_PASSWORDENCRYPTIONKEY=golden-custom-key-2026`.
    pub(crate) const GOLDEN_CUSTOM_KEY: &str = "golden-custom-key-2026";
    pub(crate) const GOLDEN_CUSTOM: [(&str, &str, &str); 3] = [
        (
            "golden",
            "golden-pass-1234",
            "9VMml6B2jWlNaCzt7IIZLk8EzAX3QksrWSOuRb2t7b0PtQ+kU5wnAt0xrMI=",
        ),
        (
            "shorty",
            "abc123",
            "TNwlVDlC156QbPscP2t6bVGdwK4c+rHHsBlkQdys+Rj5FQ==",
        ),
        (
            "unicode",
            "p\u{e4}ssw\u{f6}rd-\u{fc} 1",
            "rvOF52oVIPFKioFXLriOeN+A3zJixvyiv07hm5MIe/ZlzQ6GG4MLF2Z+qg==",
        ),
    ];
    /// `property.PasswordsEncryptedKey` from that custom-key run.
    pub(crate) const GOLDEN_CUSTOM_KEY_SUM: &str =
        "4efc334345564b534cffaf3d1b9f77ec1af753ff0f5c530d927e0a3ced78584b";

    #[test]
    fn golden_default_key_ciphertexts_from_a_real_navidrome_decrypt_to_their_passwords() {
        for (user, password, stored) in GOLDEN_DEFAULT_KEY {
            assert_eq!(
                decrypt_navidrome_password(stored, DEFAULT_NAVIDROME_KEY).as_deref(),
                Some(password),
                "{user}"
            );
            assert_eq!(
                decrypt_navidrome_password(stored, GOLDEN_CUSTOM_KEY),
                None,
                "{user}"
            );
        }
    }

    #[test]
    fn golden_custom_key_ciphertexts_decrypt_only_with_that_key_and_match_its_key_sum() {
        for (user, password, stored) in GOLDEN_CUSTOM {
            assert_eq!(
                decrypt_navidrome_password(stored, GOLDEN_CUSTOM_KEY).as_deref(),
                Some(password),
                "{user}"
            );
            assert_eq!(
                decrypt_navidrome_password(stored, DEFAULT_NAVIDROME_KEY),
                None,
                "{user}"
            );
        }
        assert_eq!(navidrome_key_sum(GOLDEN_CUSTOM_KEY), GOLDEN_CUSTOM_KEY_SUM);
        assert_ne!(navidrome_key_sum(DEFAULT_NAVIDROME_KEY), GOLDEN_CUSTOM_KEY_SUM);
    }
}
