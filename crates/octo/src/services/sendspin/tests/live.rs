//! The link against a small Sendspin server written here: the handshake, hello, activation,
//! clock sync, the input stream, and pairing with the pairing PSK and its re-handshake.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use super::super::identity::Identity;
use super::super::link::{LinkConfig, LinkHandle, now_us, run};
use super::super::noise::generate_keypair;
use super::super::wire::{b64url, envelope, from_b64url, psk_id, read_envelope, sentinel_psk};

type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

struct Server {
    socket: Socket,
    transport: snow::TransportState,
    hash: Vec<u8>,
    private: [u8; 32],
    client_public: [u8; 32],
    started: Instant,
}

fn server_us(started: Instant) -> i64 {
    // The server's clock runs far from the client's, so the offset is real.
    7_000_000_000 + started.elapsed().as_micros() as i64
}

impl Server {
    async fn accept(
        listener: &TcpListener,
        private: [u8; 32],
        public: [u8; 32],
        psk: [u8; 32],
        category: &str,
    ) -> Server {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let client_init = match socket.next().await.unwrap().unwrap() {
            Message::Text(text) => text.as_str().to_string(),
            other => panic!("expected client/init, got {other:?}"),
        };
        let (kind, payload) = read_envelope(client_init.as_bytes()).unwrap();
        assert_eq!(kind, "client/init");
        assert_eq!(payload["version"], 1);
        assert_eq!(payload["suite"], "25519_ChaChaPoly_SHA256");
        let client_public: [u8; 32] = from_b64url(payload["client_id"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let server_init = envelope(
            "server/init",
            json!({ "server_id": b64url(&public), "version": 1 }),
        );
        socket.send(Message::text(server_init.clone())).await.unwrap();
        let mut prologue = client_init.into_bytes();
        prologue.extend_from_slice(server_init.as_bytes());
        let (transport, hash) = initiate(
            &mut socket,
            &private,
            &client_public,
            &prologue,
            &psk,
            category,
            None,
        )
        .await;
        Server {
            socket,
            transport,
            hash,
            private,
            client_public,
            started: Instant::now(),
        }
    }

    async fn send(&mut self, kind: &str, payload: Value) {
        let mut plain = vec![0u8];
        plain.extend_from_slice(envelope(kind, payload).as_bytes());
        let mut sealed = vec![0u8; plain.len() + 16];
        let n = self.transport.write_message(&plain, &mut sealed).unwrap();
        self.socket
            .send(Message::binary(sealed[..n].to_vec()))
            .await
            .unwrap();
    }

    /// The next decrypted message: its binary type, and its envelope for JSON.
    async fn next(&mut self) -> (u8, Vec<u8>, Option<(String, Value)>) {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(10), self.socket.next())
                .await
                .expect("the client sends in time")
                .unwrap()
                .unwrap();
            if let Message::Binary(bytes) = message {
                let mut plain = vec![0u8; bytes.len()];
                let n = self.transport.read_message(&bytes, &mut plain).unwrap();
                plain.truncate(n);
                let kind = plain[0];
                let body = plain[1..].to_vec();
                let envelope = (kind == 0).then(|| read_envelope(&body).unwrap());
                return (kind, body, envelope);
            }
        }
    }

    /// The next JSON message, answering clock sync on the way.
    async fn next_json(&mut self) -> (String, Value) {
        loop {
            let (_, _, envelope) = self.next().await;
            let Some((kind, payload)) = envelope else { continue };
            if kind == "client/time" {
                self.answer_time(&payload).await;
                continue;
            }
            return (kind, payload);
        }
    }

    async fn answer_time(&mut self, payload: &Value) {
        let received = server_us(self.started);
        self.send(
            "server/time",
            json!({
                "client_transmitted": payload["client_transmitted"],
                "server_received": received,
                "server_transmitted": server_us(self.started),
            }),
        )
        .await;
    }

    async fn hello(&mut self) -> Value {
        self.send(
            "server/hello",
            json!({ "name": "Test server", "source@v1_support": { "supported_codecs": ["flac", "pcm"] } }),
        )
        .await;
        let (kind, hello) = self.next_json().await;
        assert_eq!(kind, "client/hello");
        hello
    }
}

async fn initiate(
    socket: &mut Socket,
    private: &[u8; 32],
    client_public: &[u8; 32],
    prologue: &[u8],
    psk: &[u8; 32],
    category: &str,
    // A re-handshake: messages travel encrypted under these keys.
    mut inside: Option<&mut snow::TransportState>,
) -> (snow::TransportState, Vec<u8>) {
    let mut state = snow::Builder::new("Noise_KKpsk2_25519_ChaChaPoly_SHA256".parse().unwrap())
        .local_private_key(private)
        .unwrap()
        .remote_public_key(client_public)
        .unwrap()
        .prologue(prologue)
        .unwrap()
        .psk(2, psk)
        .unwrap()
        .build_initiator()
        .unwrap();
    let payload = json!({ "psk_id": psk_id(psk), "psk_category": category }).to_string();
    let mut first = vec![0u8; 65535];
    let n = state.write_message(payload.as_bytes(), &mut first).unwrap();
    let message = envelope("noise/handshake", json!({ "data": b64url(&first[..n]) }));
    match inside.as_deref_mut() {
        Some(transport) => {
            let mut plain = vec![0u8];
            plain.extend_from_slice(message.as_bytes());
            let mut sealed = vec![0u8; plain.len() + 16];
            let n = transport.write_message(&plain, &mut sealed).unwrap();
            socket.send(Message::binary(sealed[..n].to_vec())).await.unwrap();
        }
        None => socket.send(Message::text(message)).await.unwrap(),
    }
    let answer = loop {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("the client answers the handshake")
            .unwrap()
            .unwrap();
        let text = match (message, inside.as_deref_mut()) {
            (Message::Text(text), None) => text.as_str().as_bytes().to_vec(),
            (Message::Binary(bytes), Some(transport)) => {
                let mut plain = vec![0u8; bytes.len()];
                let n = transport.read_message(&bytes, &mut plain).unwrap();
                plain[1..n].to_vec()
            }
            _ => continue,
        };
        let (kind, payload) = read_envelope(&text).unwrap();
        if kind == "noise/handshake" {
            break from_b64url(payload["data"].as_str().unwrap()).unwrap();
        }
    };
    let mut payload = vec![0u8; 65535];
    let n = state.read_message(&answer, &mut payload).unwrap();
    assert_eq!(&payload[..n], b"{}");
    let hash = state.get_handshake_hash().to_vec();
    (state.into_transport_mode().unwrap(), hash)
}

fn temp_identity() -> (Arc<Identity>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("octo-sendspin-{}", uuid::Uuid::new_v4().simple()));
    let path = dir.join("sendspin.json");
    (Arc::new(Identity::load_or_create(&path).unwrap()), dir)
}

fn config(port: u16, unpaired_access: bool) -> LinkConfig {
    LinkConfig {
        url: format!("ws://127.0.0.1:{port}/sendspin"),
        name: "Octo test".to_string(),
        unpaired_access,
        software_version: "test".to_string(),
    }
}

#[tokio::test]
async fn an_approved_unpaired_source_streams_when_the_server_starts_it() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (identity, dir) = temp_identity();
    let handle = LinkHandle::new();
    let link = tokio::spawn(run(config(port, true), Arc::clone(&identity), handle.clone()));
    let (private, public) = generate_keypair().unwrap();
    let mut server = Server::accept(&listener, private, public, sentinel_psk(), "sn").await;

    let hello = server.hello().await;
    assert_eq!(hello["name"], "Octo test");
    assert_eq!(hello["supported_roles"], json!(["source@v1"]));
    assert_eq!(hello["unpaired_access"]["enabled"], true);
    assert!(hello["supported_pair_methods"].get("pairing_psk").is_some());

    server
        .send(
            "server/activate",
            json!({ "activities": ["playback"], "active_roles": ["source@v1"] }),
        )
        .await;
    server
        .send(
            "group/update",
            json!({ "playback_state": "stopped", "group_id": b64url(&[5u8; 32]), "group_name": "Kitchen" }),
        )
        .await;
    handle.set_signal(true);

    // The first state comes once the clock is in sync, with the source object.
    let (kind, state) = server.next_json().await;
    assert_eq!(kind, "client/state");
    assert_eq!(state["available"], true);
    assert!(state["source"]["signal"].is_string());

    server
        .send("server/command", json!({ "source": { "command": "start" } }))
        .await;
    let (kind, start) = server.next_json().await;
    assert_eq!(kind, "client-stream/start");
    assert_eq!(
        start["source"],
        json!({ "codec": "pcm", "channels": 2, "sample_rate": 48000, "bit_depth": 16 })
    );

    // The player's side now reaches the server.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.streaming() {
        assert!(Instant::now() < deadline, "the link says it streams");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let feeder = {
        let handle = handle.clone();
        tokio::spawn(async move {
            loop {
                handle.send_audio(vec![1u8; 3840], now_us());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
    };
    let mut chunks = Vec::new();
    while chunks.len() < 5 {
        let (kind, body, envelope) = server.next().await;
        if let Some((kind, payload)) = envelope {
            if kind == "client/time" {
                server.answer_time(&payload).await;
            }
            continue;
        }
        assert_eq!(kind, 12);
        let at = i64::from_be_bytes(body[..8].try_into().unwrap());
        assert_eq!(body.len(), 8 + 3840);
        chunks.push(at);
    }
    let now = server_us(server.started);
    for at in &chunks {
        assert!(
            (now - at).abs() < 2_000_000,
            "chunk stamped in the server's time ({at} vs {now})"
        );
    }
    assert!(chunks.windows(2).all(|w| w[0] <= w[1]));

    // A stop ends the stream.
    server
        .send("server/command", json!({ "source": { "command": "stop" } }))
        .await;
    loop {
        let (kind, _, envelope) = server.next().await;
        if kind != 0 {
            continue;
        }
        let (kind, payload) = envelope.unwrap();
        if kind == "client/time" {
            server.answer_time(&payload).await;
            continue;
        }
        assert_eq!(kind, "client-stream/end");
        assert_eq!(payload["roles"], json!(["source"]));
        break;
    }
    feeder.abort();
    link.abort();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn without_unpaired_access_a_playback_activation_is_refused_as_pairing_required() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (identity, dir) = temp_identity();
    let handle = LinkHandle::new();
    let link = tokio::spawn(run(config(port, false), Arc::clone(&identity), handle.clone()));
    let (private, public) = generate_keypair().unwrap();
    let mut server = Server::accept(&listener, private, public, sentinel_psk(), "sn").await;
    let hello = server.hello().await;
    assert_eq!(hello["unpaired_access"]["enabled"], false);
    server
        .send(
            "server/activate",
            json!({ "activities": ["playback"], "active_roles": ["source@v1"] }),
        )
        .await;
    let (kind, goodbye) = server.next_json().await;
    assert_eq!(kind, "client/goodbye");
    assert_eq!(goodbye["reason"], "pairing_required");
    link.abort();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn pairing_with_the_pairing_psk_keeps_a_record_and_rekeys_in_band() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (identity, dir) = temp_identity();
    let handle = LinkHandle::new();
    let link = tokio::spawn(run(config(port, false), Arc::clone(&identity), handle.clone()));
    let (private, public) = generate_keypair().unwrap();
    let pairing_psk = *identity.pairing_psk();
    let mut server = Server::accept(&listener, private, public, pairing_psk, "pr").await;
    server.hello().await;
    server
        .send(
            "server/activate",
            json!({ "activities": ["pairing"], "active_roles": [], "pairing": { "method": "pairing_psk" } }),
        )
        .await;
    let (kind, init) = server.next_json().await;
    assert_eq!(kind, "client/pair-init");
    assert_eq!(init["pairing_index"], 1);
    let (kind, finalize) = server.next_json().await;
    assert_eq!(kind, "client/pair-finalize");
    let long_term: [u8; 32] = from_b64url(finalize["long_term_psk"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    server.send("server/pair-finalize", json!({})).await;

    // Re-handshake to the new long-term PSK, then playback as a paired session.
    let prologue = server.hash.clone();
    let (private, client_public) = (server.private, server.client_public);
    let (transport, hash) = initiate(
        &mut server.socket,
        &private,
        &client_public,
        &prologue,
        &long_term,
        "lt",
        Some(&mut server.transport),
    )
    .await;
    server.transport = transport;
    server.hash = hash;
    server
        .send(
            "server/activate",
            json!({ "activities": ["playback"], "active_roles": ["source@v1"] }),
        )
        .await;
    let (kind, _) = server.next_json().await;
    assert_eq!(kind, "client/state");
    assert_eq!(identity.long_term(&b64url(&public)), Some(long_term));
    assert!(handle.status().paired);
    link.abort();
    let _ = std::fs::remove_dir_all(dir);
}
