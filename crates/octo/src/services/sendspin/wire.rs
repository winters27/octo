//! Sendspin's wire pieces that need no connection: the binary message types, fragmentation,
//! the base64 forms the messages carry, PSK ids, pairing tokens and the JSON envelope.

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Binary type 0: a JSON message body.
pub const TYPE_JSON: u8 = 0;
/// Binary type 1: one fragment of a longer message.
pub const TYPE_FRAGMENT: u8 = 1;
/// Binary type 12: a source audio chunk.
pub const TYPE_SOURCE_AUDIO: u8 = 12;

/// The most application bytes one Noise transport message carries after its type byte.
pub const MAX_PAYLOAD: usize = 65535 - 16 - 1;
/// The largest reassembled message this client accepts: nothing it receives comes near it.
pub const REASSEMBLY_MAX: usize = 1 << 20;

/// The Sentinel PSK: `SHA-256("sendspin-sentinel-psk-v1")`.
pub fn sentinel_psk() -> [u8; 32] {
    Sha256::digest(b"sendspin-sentinel-psk-v1").into()
}

/// `base64url(SHA-256("sendspin-psk-id-v1" || psk))`.
pub fn psk_id(psk: &[u8; 32]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"sendspin-psk-id-v1");
    hasher.update(psk);
    b64url(&hasher.finalize())
}

pub fn b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn from_b64url(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text.as_bytes()).ok()
}

/// A 32-byte value from its 43-character base64url form.
pub fn key_from_b64url(text: &str) -> Option<[u8; 32]> {
    if text.len() != 43 {
        return None;
    }
    from_b64url(text)?.try_into().ok()
}

pub fn b64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// The pairing token (version `0`) that carries the pairing PSK with the client's identity:
/// `"SP:0"` and the base32 of `client public key || pairing PSK`, unpadded, `2` written `9`.
pub fn pairing_token(client_public: &[u8; 32], pairing_psk: &[u8; 32]) -> String {
    let mut payload = Vec::with_capacity(64);
    payload.extend_from_slice(client_public);
    payload.extend_from_slice(pairing_psk);
    format!("SP:0{}", base32(&payload).replace('2', "9"))
}

/// RFC 4648 base32 (`A-Z`, `2-7`) without padding.
fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(ALPHABET[((buffer >> bits) & 31) as usize]));
        }
    }
    if bits > 0 {
        out.push(char::from(ALPHABET[((buffer << (5 - bits)) & 31) as usize]));
    }
    out
}

/// A JSON message as its envelope's text.
pub fn envelope(kind: &str, payload: Value) -> String {
    json!({ "type": kind, "payload": payload }).to_string()
}

/// A JSON envelope read back: its type and payload object. `None` for anything else, which the
/// spec treats as a protocol error inside a binary message.
pub fn read_envelope(text: &[u8]) -> Option<(String, Value)> {
    let value: Value = serde_json::from_slice(text).ok()?;
    let kind = value.get("type")?.as_str()?.to_string();
    let payload = value.get("payload")?;
    payload.is_object().then(|| (kind, payload.clone()))
}

/// The plaintexts one application message is sent as: itself when it fits, else fragments.
pub fn fragments(kind: u8, body: &[u8]) -> Vec<Vec<u8>> {
    if body.len() <= MAX_PAYLOAD {
        let mut whole = Vec::with_capacity(body.len() + 1);
        whole.push(kind);
        whole.extend_from_slice(body);
        return vec![whole];
    }
    let mut out = Vec::new();
    // The first fragment spends one more byte on the original type.
    let first_room = MAX_PAYLOAD - 2;
    let rest_room = MAX_PAYLOAD - 1;
    let (first, mut rest) = body.split_at(first_room);
    let mut head = vec![TYPE_FRAGMENT, 0b10, kind];
    head.extend_from_slice(first);
    out.push(head);
    while !rest.is_empty() {
        let take = rest.len().min(rest_room);
        let (piece, after) = rest.split_at(take);
        let last = after.is_empty();
        let mut part = vec![TYPE_FRAGMENT, u8::from(last)];
        part.extend_from_slice(piece);
        out.push(part);
        rest = after;
    }
    out
}

/// Reassembles fragmented messages as they arrive.
#[derive(Debug, Default)]
pub struct Reassembly {
    in_flight: Option<(u8, Vec<u8>)>,
}

/// A received plaintext's meaning.
#[derive(Debug, PartialEq, Eq)]
pub enum Received {
    /// A whole message: its type and body.
    Message(u8, Vec<u8>),
    /// A fragment of one still arriving.
    Partial,
}

impl Reassembly {
    /// Takes one decrypted plaintext. `Err` is a protocol error: the connection closes.
    pub fn take(&mut self, plain: &[u8]) -> Result<Received, &'static str> {
        let Some((&kind, body)) = plain.split_first() else {
            return Err("empty message");
        };
        if kind != TYPE_FRAGMENT {
            if self.in_flight.is_some() {
                return Err("a message arrived inside a fragmented one");
            }
            return Ok(Received::Message(kind, body.to_vec()));
        }
        let Some((&flags, data)) = body.split_first() else {
            return Err("a fragment without flags");
        };
        if flags & !0b11 != 0 {
            return Err("reserved fragment flags");
        }
        let first = flags & 0b10 != 0;
        let last = flags & 0b01 != 0;
        if first {
            if self.in_flight.is_some() {
                return Err("a first fragment inside a fragmented message");
            }
            let Some((&orig, data)) = data.split_first() else {
                return Err("a first fragment without its type");
            };
            if orig == TYPE_FRAGMENT {
                return Err("a fragment of a fragment");
            }
            self.in_flight = Some((orig, data.to_vec()));
        } else {
            let Some((_, buffer)) = self.in_flight.as_mut() else {
                return Err("a fragment with none in flight");
            };
            buffer.extend_from_slice(data);
        }
        if self
            .in_flight
            .as_ref()
            .is_some_and(|(_, b)| b.len() > REASSEMBLY_MAX)
        {
            return Err("a fragmented message too long");
        }
        if last {
            let Some((orig, buffer)) = self.in_flight.take() else {
                return Err("a fragment with none in flight");
            };
            return Ok(Received::Message(orig, buffer));
        }
        Ok(Received::Partial)
    }
}

/// A source audio chunk: type 12, the capture time in server microseconds, the audio.
pub fn source_chunk(server_us: i64, audio: &[u8]) -> Vec<u8> {
    let mut chunk = Vec::with_capacity(audio.len() + 9);
    chunk.push(TYPE_SOURCE_AUDIO);
    chunk.extend_from_slice(&server_us.to_be_bytes());
    chunk.extend_from_slice(audio);
    chunk
}

/// Whether `text` is at most `max` bytes of UTF-8, as names and labels must be.
pub fn cut_to(text: &str, max: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}
