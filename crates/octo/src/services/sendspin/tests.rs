use super::clock::{TimeFilter, best_of, measure};
use super::noise::{Candidates, HandshakeError, Keyed, Responder, generate_keypair, open, seal};
use super::wire::{
    MAX_PAYLOAD, Reassembly, Received, TYPE_FRAGMENT, TYPE_JSON, b64url, fragments, pairing_token, psk_id,
    sentinel_psk, source_chunk,
};
use super::{SendspinConfig, server_url};

#[test]
fn the_pairing_token_matches_the_specs_reference_vector() {
    let client_key: [u8; 32] = std::array::from_fn(|i| i as u8);
    let pairing_psk: [u8; 32] = std::array::from_fn(|i| 0xe0 + i as u8);
    assert_eq!(
        pairing_token(&client_key, &pairing_psk),
        "SP:0AAAQEAYEAUDAOCAJBIFQYDIOB4IBCEQTCQKRMFYYDENBWHA5DYP6BYPC4PSOLZXH5DU6V97M5XXO74HR6LZ7J5PW674PT6X37T6757Y"
    );
}

#[test]
fn the_sentinel_psk_and_its_id_are_the_published_constants() {
    assert_eq!(
        hex::encode(sentinel_psk()),
        "1b5e24dbc1aed95fc2a5a338a90c05df44bd10f5ec1f4cd66cbf86272767b9d3"
    );
    assert_eq!(
        psk_id(&sentinel_psk()),
        "GFsV9tLaSQm9HcFWpKsgYQOr7wFTvNUtkmFwuVz3zoo"
    );
}

#[test]
fn a_short_message_goes_whole_and_a_long_one_in_fragments_that_reassemble() {
    let short = fragments(TYPE_JSON, b"{}");
    assert_eq!(short, vec![vec![TYPE_JSON, b'{', b'}']]);

    let body: Vec<u8> = (0..(MAX_PAYLOAD * 2 + 10)).map(|i| (i % 251) as u8).collect();
    let pieces = fragments(TYPE_JSON, &body);
    assert_eq!(pieces.len(), 3);
    assert!(pieces.iter().all(|p| p.len() <= MAX_PAYLOAD + 1));
    assert_eq!(pieces[0][..3], [TYPE_FRAGMENT, 0b10, TYPE_JSON]);
    assert_eq!(pieces[1][1], 0);
    assert_eq!(pieces[2][1], 1);
    let mut reassembly = Reassembly::default();
    assert_eq!(reassembly.take(&pieces[0]), Ok(Received::Partial));
    assert_eq!(reassembly.take(&pieces[1]), Ok(Received::Partial));
    assert_eq!(
        reassembly.take(&pieces[2]),
        Ok(Received::Message(TYPE_JSON, body))
    );
}

#[test]
fn malformed_fragment_sequences_are_protocol_errors() {
    let mut idle = Reassembly::default();
    assert!(idle.take(&[]).is_err(), "empty plaintext");
    assert!(
        idle.take(&[TYPE_FRAGMENT, 0b01, 1, 2]).is_err(),
        "a fragment with none in flight"
    );
    assert!(idle.take(&[TYPE_FRAGMENT, 0b110, 0]).is_err(), "reserved flags");
    assert!(
        idle.take(&[TYPE_FRAGMENT, 0b10, TYPE_FRAGMENT]).is_err(),
        "fragment of fragment"
    );
    assert!(idle.take(&[TYPE_FRAGMENT]).is_err(), "no flags");
    assert!(idle.take(&[TYPE_FRAGMENT, 0b10]).is_err(), "no original type");

    let mut busy = Reassembly::default();
    assert_eq!(
        busy.take(&[TYPE_FRAGMENT, 0b10, TYPE_JSON, 1]),
        Ok(Received::Partial)
    );
    assert!(
        busy.take(&[TYPE_JSON, 1]).is_err(),
        "a whole message inside a fragmented one"
    );
    let mut twice = Reassembly::default();
    assert_eq!(
        twice.take(&[TYPE_FRAGMENT, 0b10, TYPE_JSON, 1]),
        Ok(Received::Partial)
    );
    assert!(
        twice.take(&[TYPE_FRAGMENT, 0b10, TYPE_JSON, 1]).is_err(),
        "a second first fragment"
    );
}

#[test]
fn a_source_chunk_is_type_12_and_a_big_endian_server_time() {
    let chunk = source_chunk(0x0102_0304_0506_0708, &[9, 9]);
    assert_eq!(chunk, vec![12, 1, 2, 3, 4, 5, 6, 7, 8, 9, 9]);
}

#[test]
fn measurement_and_max_error_follow_the_spec() {
    // Server 1000 µs ahead, 100 µs each way, 20 µs inside the server.
    let (measurement, max_error) = measure(0, 1100, 1120, 220);
    assert_eq!(measurement, 1000);
    assert_eq!(max_error, 100);
}

#[test]
fn the_time_filter_finds_a_steady_offset_and_maps_both_ways() {
    let mut filter = TimeFilter::default();
    let offset = 5_000_000i64;
    for step in 1..=200i64 {
        let t1 = step * 100_000;
        let jitter = (step % 7) * 10;
        let t2 = t1 + offset + 200 + jitter;
        let t3 = t2 + 30;
        let t4 = t3 - offset + 200 - jitter;
        let (measurement, max_error) = measure(t1, t2, t3, t4);
        filter.update(measurement, max_error, t4);
    }
    let local = 30_000_000;
    let server = filter.server_time(local);
    assert!((server - local - offset).abs() < 50, "offset {}", server - local);
    assert!((filter.client_time(server) - local).abs() <= 1);
}

#[test]
fn a_burst_feeds_its_lowest_positive_max_error() {
    assert_eq!(
        best_of(&[(1, 30, 10), (2, 0, 11), (3, 20, 12), (4, 25, 13)]),
        Some((3, 20, 12))
    );
    assert_eq!(best_of(&[(1, 0, 10)]), None);
}

/// The server's side of KKpsk2: the Noise initiator.
fn initiator(server_private: &[u8; 32], client_public: &[u8; 32], prologue: &[u8]) -> snow::HandshakeState {
    snow::Builder::new("Noise_KKpsk2_25519_ChaChaPoly_SHA256".parse().unwrap())
        .local_private_key(server_private)
        .unwrap()
        .remote_public_key(client_public)
        .unwrap()
        .prologue(prologue)
        .unwrap()
        .build_initiator()
        .unwrap()
}

/// Runs a handshake where the server names `psk` as `category` and keys its side with
/// `server_psk`; the client answers with its own candidates.
fn handshake(
    category: &str,
    named: &[u8; 32],
    server_psk: &[u8; 32],
    candidates: &Candidates<'_>,
) -> (
    Result<super::noise::Finished, HandshakeError>,
    Option<snow::TransportState>,
) {
    let (client_private, client_public) = generate_keypair().unwrap();
    let (server_private, server_public) = generate_keypair().unwrap();
    let prologue = b"client/init bytes then server/init bytes";
    let mut server = initiator(&server_private, &client_public, prologue);
    let first_payload = serde_json::json!({ "psk_id": psk_id(named), "psk_category": category }).to_string();
    let mut first = vec![0u8; 65535];
    let len = server
        .write_message(first_payload.as_bytes(), &mut first)
        .unwrap();
    first.truncate(len);
    let responder = Responder::new(&client_private, &server_public, prologue).unwrap();
    match responder.answer(&b64url(&first), candidates) {
        Ok((answer, finished)) => {
            server.set_psk(2, server_psk).unwrap();
            let mut payload = vec![0u8; 65535];
            let server_side = server.read_message(&answer, &mut payload).ok().map(|n| {
                assert_eq!(&payload[..n], b"{}");
                server.into_transport_mode().unwrap()
            });
            (Ok(finished), server_side)
        }
        Err(error) => (Err(error), None),
    }
}

#[test]
fn the_client_answers_with_the_psk_the_server_names() {
    let pairing = [7u8; 32];
    let long_term = [9u8; 32];
    let sentinel = sentinel_psk();
    let candidates = Candidates {
        long_term: Some(&long_term),
        pairing: &pairing,
        fallback: true,
    };
    for (category, psk, keyed) in [
        ("sn", sentinel, Keyed::Sentinel),
        ("pr", pairing, Keyed::Pairing),
        ("lt", long_term, Keyed::Paired),
    ] {
        let (finished, server) = handshake(category, &psk, &psk, &candidates);
        let mut finished = finished.expect("the handshake finishes");
        assert_eq!(finished.keyed, keyed, "{category}");
        assert!(!finished.fell_back);
        let mut server = server.expect("the server accepts the answer");
        let sealed = seal(&mut finished.transport, b"\x00hello").unwrap();
        let mut plain = vec![0u8; sealed.len()];
        let n = server.read_message(&sealed, &mut plain).unwrap();
        assert_eq!(&plain[..n], b"\x00hello");
        let mut back = vec![0u8; 64];
        let n = server.write_message(b"\x00back", &mut back).unwrap();
        assert_eq!(open(&mut finished.transport, &back[..n]).unwrap(), b"\x00back");
    }
}

#[test]
fn a_psk_the_client_lost_falls_back_to_the_sentinel_only_in_the_first_handshake() {
    let pairing = [7u8; 32];
    let forgotten = [3u8; 32];
    let first = Candidates {
        long_term: None,
        pairing: &pairing,
        fallback: true,
    };
    let (finished, server) = handshake("lt", &forgotten, &sentinel_psk(), &first);
    let finished = finished.expect("falls back");
    assert!(finished.fell_back);
    assert_eq!(finished.keyed, Keyed::Sentinel);
    assert!(
        server.is_some(),
        "the server verifies the answer under the Sentinel"
    );

    let again = Candidates {
        fallback: false,
        ..first
    };
    let (finished, _) = handshake("lt", &forgotten, &sentinel_psk(), &again);
    assert!(matches!(finished, Err(HandshakeError::UnknownPsk)));
}

#[test]
fn a_psk_held_under_another_category_is_a_miss() {
    let pairing = [7u8; 32];
    let candidates = Candidates {
        long_term: None,
        pairing: &pairing,
        fallback: false,
    };
    let (finished, _) = handshake("lt", &pairing, &pairing, &candidates);
    assert!(matches!(finished, Err(HandshakeError::UnknownPsk)));
}

#[test]
fn the_server_address_takes_a_host_a_port_or_a_whole_address() {
    assert_eq!(
        server_url("192.168.1.10").as_deref(),
        Some("ws://192.168.1.10:8927/sendspin")
    );
    assert_eq!(
        server_url("ma.local:9000").as_deref(),
        Some("ws://ma.local:9000/sendspin")
    );
    assert_eq!(
        server_url("ws://ma.local:8927").as_deref(),
        Some("ws://ma.local:8927/sendspin")
    );
    assert_eq!(
        server_url("ws://ma.local:8927/sendspin").as_deref(),
        Some("ws://ma.local:8927/sendspin")
    );
    assert_eq!(server_url("http://ma.local"), None);
    assert_eq!(server_url("ma local"), None);
}

#[test]
fn sendspin_is_off_without_a_server_and_on_with_one() {
    assert_eq!(SendspinConfig::from_lookup(|_| None), None);
    let config = SendspinConfig::from_lookup(|name| match name {
        "OCTO_SENDSPIN_SERVER" => Some("10.0.0.2".into()),
        "OCTO_SENDSPIN_UNPAIRED_ACCESS" => Some("false".into()),
        "OCTO_SENDSPIN_USERS" => Some(" Alice, bob ,".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(config.url, "ws://10.0.0.2:8927/sendspin");
    assert_eq!(config.name, "Octo");
    assert!(!config.unpaired_access);
    assert_eq!(config.users, vec!["alice", "bob"]);
}

/// A WAV of `seconds` of a steady 16-bit stereo tone at 48 kHz.
fn wav(seconds: f32, level: i16) -> Vec<u8> {
    let frames = (48_000.0 * seconds) as u32;
    let data_len = frames * 4;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&48_000u32.to_le_bytes());
    out.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for _ in 0..frames {
        out.extend_from_slice(&level.to_le_bytes());
        out.extend_from_slice(&level.to_le_bytes());
    }
    out
}

/// Songs "a" and "b" as WAVs of different levels; anything else is not found.
struct Wavs;

#[async_trait::async_trait]
impl super::fetch::AudioSource for Wavs {
    async fn open(&self, _username: &str, track_id: &str) -> anyhow::Result<super::fetch::Body> {
        use futures::StreamExt;
        let level = match track_id {
            "a" => 1000,
            "b" => 2000,
            _ => anyhow::bail!("not found"),
        };
        let bytes = bytes::Bytes::from(wav(0.3, level));
        Ok(futures::stream::iter([Ok(bytes)]).boxed())
    }

    async fn describe(&self, _username: &str, track_id: &str) -> Option<super::player::Track> {
        Some(super::player::Track {
            title: format!("Song {track_id}"),
            described: true,
            ..super::player::Track::bare(track_id)
        })
    }
}

fn first_sample(sound: &[u8]) -> i16 {
    i16::from_le_bytes([sound[0], sound[1]])
}

#[tokio::test]
async fn the_player_decodes_each_song_in_turn_and_stops_at_the_end() {
    use super::player::{Player, Track, test_hooks};
    use crate::services::connect::types::RepeatMode;
    if !crate::services::test_audio::tools_ready(&["ffmpeg"]) {
        return;
    }
    let player = Player::new(
        super::link::LinkHandle::new(),
        std::sync::Arc::new(Wavs),
        "ffmpeg".into(),
    );
    player.load(
        "alice",
        vec![Track::bare("a"), Track::bare("missing"), Track::bare("b")],
        0,
        0,
        true,
        false,
        RepeatMode::Off,
    );
    let mut levels = Vec::new();
    let mut indexes = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while player.is_playing() {
        assert!(std::time::Instant::now() < deadline, "the queue ends");
        let sound = test_hooks::take(&player, 960);
        let level = first_sample(&sound);
        if level != 0 && levels.last() != Some(&level) {
            levels.push(level);
            indexes.push(player.snapshot().index);
        }
        if level == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }
    // The song that cannot be found is skipped; full volume passes the sound unchanged.
    assert_eq!(levels, vec![1000, 2000]);
    assert_eq!(indexes, vec![Some(0), Some(2)]);
    let snapshot = player.snapshot();
    assert!(!snapshot.playing);
    assert!(snapshot.sounded);
}

#[tokio::test]
async fn volume_scales_the_sound_and_a_pause_sends_silence() {
    use super::player::{Player, Track, test_hooks};
    use crate::services::connect::types::RepeatMode;
    if !crate::services::test_audio::tools_ready(&["ffmpeg"]) {
        return;
    }
    let player = Player::new(
        super::link::LinkHandle::new(),
        std::sync::Arc::new(Wavs),
        "ffmpeg".into(),
    );
    player.set_volume(0.25, None);
    player.load(
        "alice",
        vec![Track::bare("b")],
        0,
        0,
        true,
        false,
        RepeatMode::Off,
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let level = loop {
        assert!(std::time::Instant::now() < deadline, "sound arrives");
        let sound = test_hooks::take(&player, 960);
        if first_sample(&sound) != 0 {
            break first_sample(&sound);
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    };
    // 0.25 ^ 1.5 = 0.125.
    assert_eq!(level, 250);
    player.pause();
    let paused = test_hooks::take(&player, 960);
    assert!(paused.iter().all(|b| *b == 0));
    assert_eq!(paused.len(), 960 * 4);
}

#[tokio::test]
async fn a_new_song_waits_for_the_input_before_it_plays() {
    use super::player::{Player, Track, test_hooks};
    use crate::services::connect::types::RepeatMode;
    if !crate::services::test_audio::tools_ready(&["ffmpeg"]) {
        return;
    }
    let player = Player::new(
        super::link::LinkHandle::new(),
        std::sync::Arc::new(Wavs),
        "ffmpeg".into(),
    );
    player.load(
        "alice",
        vec![Track::bare("a")],
        0,
        0,
        true,
        false,
        RepeatMode::Off,
    );
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    for _ in 0..20 {
        assert!(test_hooks::take_unheard(&player, 960).iter().all(|b| *b == 0));
    }
    let snapshot = player.snapshot();
    assert!(snapshot.playing, "still meant to play");
    assert!(!snapshot.sounded);
    assert_eq!(snapshot.position_ms, 0, "nothing was used up");
}

#[test]
fn the_input_has_one_device_id_per_client() {
    let a = super::device::device_id("client-a");
    assert_eq!(a, super::device::device_id("client-a"));
    assert_ne!(a, super::device::device_id("client-b"));
    assert!(a.starts_with("sendspin-"));
}

#[test]
fn the_identity_survives_a_restart_and_keeps_its_pairings() {
    let dir = std::env::temp_dir().join(format!("octo-sendspin-{}", uuid::Uuid::new_v4().simple()));
    let path = dir.join("sendspin.json");
    let first = super::identity::Identity::load_or_create(&path).unwrap();
    first.keep_record("server-1", &[4u8; 32], 10);
    let again = super::identity::Identity::load_or_create(&path).unwrap();
    assert_eq!(again.client_id(), first.client_id());
    assert_eq!(again.pairing_psk(), first.pairing_psk());
    assert_eq!(again.long_term("server-1"), Some([4u8; 32]));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(&first.pairing_token()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "only its owner reads it");
    }
    let _ = std::fs::remove_dir_all(dir);
}

mod live;
