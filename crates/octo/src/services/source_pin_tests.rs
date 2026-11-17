//! What the services' code may never do again, read from the source: write a video's length as
//! the song's, read a mint length where a download's expectation belongs, or call the removed
//! length lookups.

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("readable") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn production_sources() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files
        .into_iter()
        .filter(|path| {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !name.ends_with("_tests.rs") && name != "source_pin_tests.rs" && !name.starts_with("test_")
        })
        .map(|path| {
            let text = std::fs::read_to_string(&path).expect("readable");
            // The production part only: an inline test module starts at `#[cfg(test)]\nmod tests`.
            let production = text
                .split("#[cfg(test)]\nmod tests")
                .next()
                .unwrap_or("")
                .to_string();
            (path.to_string_lossy().replace('\\', "/"), production)
        })
        .collect()
}

/// `text` without `apply_track_meta`'s body when `path` is the Soulseek metadata service: there a
/// search row's catalog answer writes the catalog's own length onto the `Song` it answers with
/// (the length `catalog_of` answers for it), never onto the routing, so it is neither a mint
/// length nor a video's.
fn without_the_catalog_row_write(path: &str, text: String) -> String {
    if !path.ends_with("services/soulseek/soulseek_metadata_service.rs") {
        return text;
    }
    let Some(start) = text.find("fn apply_track_meta(") else {
        return text;
    };
    let end = text[start..]
        .find("\n    }\n")
        .map_or(text.len(), |end| start + end);
    format!("{}{}", &text[..start], &text[end..])
}

#[test]
fn nothing_writes_a_videos_length_as_the_songs() {
    for (path, text) in production_sources() {
        assert!(
            !text.contains("LengthSource::Video"),
            "{path} writes or reads a Video shown length"
        );
        let text = without_the_catalog_row_write(&path, text);
        for written in [
            ".duration = Some(d)",
            "routing.lock().duration =",
            "r.duration = Some(d)",
        ] {
            assert!(!text.contains(written), "{path} writes a mint length: {written}");
        }
    }
}

#[test]
fn the_removed_length_paths_stay_removed() {
    for (path, text) in production_sources() {
        for gone in [
            "resolve_song_length",
            "with_expected_length",
            ".after_play(",
            "fn after_play(",
            "LOUDNESS_PICKUP_DELAY",
        ] {
            assert!(!text.contains(gone), "{path} still has {gone}");
        }
    }
}

#[test]
fn the_heart_song_never_reads_the_mint_length() {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/services/fingerprint/music_brainz_client.rs"),
    )
    .expect("readable");
    let start = text.find("pub fn heart_song(").expect("heart_song");
    let body = &text[start..start + text[start..].find("\n}\n").expect("its end")];
    assert!(!body.contains("routing.duration"), "{body}");
}

#[test]
fn a_mint_length_is_read_only_where_an_id_or_a_re_mint_needs_it() {
    // Files whose `routing.duration` / `route.duration` reads are the id's or a re-mint's; the
    // download path reads the checked snapshot, whose `duration` is the download's expectation.
    let allowed = [
        "services/soulseek/external_id_registry.rs",
        "services/soulseek/soulseek_metadata_service.rs",
        "services/soulseek/soulseek_download_service.rs",
        "services/soulseek/soulseek_gate.rs",
        "services/soulseek/spotiflac_download.rs",
        "services/last_fm/last_fm_radio_track_resolver.rs",
        "services/playlists/entries.rs",
        "controllers/subsonic/stations.rs",
        // A song scope names the id's own mint length, never a download's expectation.
        "services/soulseek/rejected_peer_registry.rs",
    ];
    for (path, text) in production_sources() {
        if allowed.iter().any(|allowed| path.ends_with(allowed)) {
            continue;
        }
        for read in [
            "routing.duration",
            "route.duration",
            "routing.snapshot().duration",
        ] {
            assert!(!text.contains(read), "{path} reads a mint length ({read})");
        }
    }
}

#[test]
fn the_download_path_reads_its_routing_only_through_the_checked_snapshot() {
    // The stream path and the pin's functions read the routing as it is; every download step
    // reads `checked_snapshot`, whose length is the download's expectation.
    let allowed: &[(&str, usize)] = &[
        ("checked_snapshot", 1),
        // The guard of a person's choice of the version, which reads no length.
        ("download_via_you_tube", 1),
        ("pick_video", 1),
        ("after_dead_pick", 1),
        ("answer_opened", 1),
        ("listed_album_ids", 1),
        ("get_direct_stream", 1),
        ("start_video", 1),
        ("song_video", 1),
    ];
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/services/soulseek/soulseek_download_service.rs"),
    )
    .expect("readable");
    let production = text.split("#[cfg(test)]\nmod tests").next().unwrap_or("");
    let mut current = String::new();
    let mut seen: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for line in production.lines() {
        let mut head = line.trim_start();
        for prefix in ["pub(crate) ", "pub(super) ", "pub ", "async "] {
            head = head.strip_prefix(prefix).unwrap_or(head);
        }
        if let Some(rest) = head.strip_prefix("fn ") {
            current = rest.split(['(', '<']).next().unwrap_or("").to_string();
        }
        let reads = line.matches("routing.snapshot()").count();
        if reads > 0 {
            *seen.entry(current.clone()).or_default() += reads;
        }
    }
    for (function, reads) in &seen {
        let most = allowed
            .iter()
            .find(|(name, _)| name == function)
            .map(|(_, most)| *most);
        assert!(
            most.is_some_and(|most| *reads <= most),
            "{function} reads `routing.snapshot()` {reads} times"
        );
    }
}
