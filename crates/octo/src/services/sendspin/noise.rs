//! Sendspin's Noise layer (spec 7) as the client sees it: the client is always the Noise
//! responder of `KKpsk2`, picks the PSK the server's first message names, falls back to the
//! Sentinel PSK on a miss in the first handshake, and keeps the handshake hash for a later
//! re-handshake and for pairing.

use serde::Deserialize;

use super::wire::{from_b64url, psk_id, sentinel_psk};

/// The suite this client announces in `client/init`.
pub const SUITE: &str = "25519_ChaChaPoly_SHA256";
const PATTERN: &str = "Noise_KKpsk2_25519_ChaChaPoly_SHA256";
const NOISE_MAX: usize = 65535;

/// Which PSK keyed a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keyed {
    /// The long-term PSK of a pairing with this server.
    Paired,
    /// This client's pairing PSK.
    Pairing,
    /// The published Sentinel PSK: an unpaired session.
    Sentinel,
}

/// What the client may use as the PSK of one handshake.
pub struct Candidates<'a> {
    /// The long-term PSK paired with the server on this connection, if any.
    pub long_term: Option<&'a [u8; 32]>,
    pub pairing: &'a [u8; 32],
    /// A miss falls back to the Sentinel PSK (the first handshake only).
    pub fallback: bool,
}

#[derive(Deserialize)]
struct FirstPayload {
    psk_id: String,
    psk_category: String,
}

/// Why a handshake failed. Every failure closes the connection without another message.
#[derive(Debug, thiserror::Error)]
pub enum HandshakeError {
    #[error("the server's static key is not a Curve25519 key")]
    BadServerKey,
    #[error("the handshake message is not base64url")]
    BadEncoding,
    #[error("the handshake payload is malformed")]
    BadPayload,
    #[error("the server named a PSK this client does not hold")]
    UnknownPsk,
    #[error("noise: {0}")]
    Noise(#[from] snow::Error),
}

/// A handshake waiting for the server's first message.
pub struct Responder {
    state: snow::HandshakeState,
    fallback_allowed: bool,
}

/// A finished handshake: the transport, which PSK keyed it, whether a miss fell back to the
/// Sentinel, and the handshake hash.
pub struct Finished {
    pub transport: snow::TransportState,
    pub keyed: Keyed,
    pub fell_back: bool,
    pub hash: Vec<u8>,
}

impl Responder {
    /// A responder for the server `server_public`, binding `prologue` (the raw `client/init`
    /// then `server/init` bytes, or the previous handshake's hash on a re-handshake).
    pub fn new(
        private_key: &[u8; 32],
        server_public: &[u8; 32],
        prologue: &[u8],
    ) -> Result<Self, HandshakeError> {
        let params = PATTERN.parse().map_err(HandshakeError::Noise)?;
        let state = snow::Builder::new(params)
            .local_private_key(private_key)?
            .remote_public_key(server_public)?
            .prologue(prologue)?
            .build_responder()?;
        Ok(Responder {
            state,
            fallback_allowed: false,
        })
    }

    /// Reads the server's first message (base64url `data`), picks the PSK it names, and writes
    /// the answer: `{}` as its payload. Returns the answer's bytes and the finished session.
    pub fn answer(
        mut self,
        data: &str,
        candidates: &Candidates<'_>,
    ) -> Result<(Vec<u8>, Finished), HandshakeError> {
        self.fallback_allowed = candidates.fallback;
        let message = from_b64url(data).ok_or(HandshakeError::BadEncoding)?;
        let mut payload = vec![0u8; NOISE_MAX];
        let read = self.state.read_message(&message, &mut payload)?;
        let first: FirstPayload =
            serde_json::from_slice(&payload[..read]).map_err(|_| HandshakeError::BadPayload)?;
        let sentinel = sentinel_psk();
        let matched = match first.psk_category.as_str() {
            "lt" => candidates
                .long_term
                .filter(|psk| psk_id(psk) == first.psk_id)
                .map(|psk| (*psk, Keyed::Paired)),
            "pr" => {
                (psk_id(candidates.pairing) == first.psk_id).then_some((*candidates.pairing, Keyed::Pairing))
            }
            "sn" => (psk_id(&sentinel) == first.psk_id).then_some((sentinel, Keyed::Sentinel)),
            _ => return Err(HandshakeError::BadPayload),
        };
        let (psk, keyed, fell_back) = match matched {
            Some((psk, keyed)) => (psk, keyed, false),
            None if self.fallback_allowed => (sentinel, Keyed::Sentinel, true),
            None => return Err(HandshakeError::UnknownPsk),
        };
        self.state.set_psk(2, &psk)?;
        let mut out = vec![0u8; NOISE_MAX];
        let written = self.state.write_message(b"{}", &mut out)?;
        out.truncate(written);
        let hash = self.state.get_handshake_hash().to_vec();
        let transport = self.state.into_transport_mode()?;
        Ok((
            out,
            Finished {
                transport,
                keyed,
                fell_back,
                hash,
            },
        ))
    }
}

/// Seals one plaintext for the wire.
pub fn seal(transport: &mut snow::TransportState, plain: &[u8]) -> Result<Vec<u8>, snow::Error> {
    let mut out = vec![0u8; plain.len() + 16];
    let written = transport.write_message(plain, &mut out)?;
    out.truncate(written);
    Ok(out)
}

/// Opens one message from the wire.
pub fn open(transport: &mut snow::TransportState, sealed: &[u8]) -> Result<Vec<u8>, snow::Error> {
    let mut out = vec![0u8; sealed.len()];
    let read = transport.read_message(sealed, &mut out)?;
    out.truncate(read);
    Ok(out)
}

/// A new Curve25519 keypair from the system's CSPRNG: `(private, public)`.
pub fn generate_keypair() -> Result<([u8; 32], [u8; 32]), snow::Error> {
    let params = PATTERN.parse()?;
    let pair = snow::Builder::new(params).generate_keypair()?;
    let private: [u8; 32] = pair
        .private
        .as_slice()
        .try_into()
        .map_err(|_| snow::Error::Input)?;
    let public: [u8; 32] = pair
        .public
        .as_slice()
        .try_into()
        .map_err(|_| snow::Error::Input)?;
    Ok((private, public))
}
