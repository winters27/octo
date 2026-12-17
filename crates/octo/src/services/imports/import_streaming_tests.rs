use super::*;
use crate::services::imports::ImportStore;

fn snapshot() -> ImportList {
    ImportList {
        id: "file-road-trip".into(),
        owner: "alice".into(),
        name: "Road trip".into(),
        stream_without_downloading: true,
        tracks: vec![ImportTrack {
            title: "Angel".into(),
            artist: "Massive Attack".into(),
            seconds: Some(379),
            album: Some("Mezzanine".into()),
            isrc: Some("GBAAA9800320".into()),
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn streaming_identity_and_choice_survive_restart_and_explicit_reimport() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("imports.json");
    let list = snapshot();
    let id = playlist_id(&list);
    let store = ImportStore::new(Some(path.clone()));
    store.save(list.clone());
    drop(store);
    let store = ImportStore::new(Some(path));
    let routing = listed_routing(&list.tracks[0]);
    let row = preview_id(&list.tracks[0]);
    assert_eq!(
        row,
        ExternalIdRegistry::make_short_id(&preview_routing(&list.tracks[0]))
    );
    assert_eq!(row, ExternalIdRegistry::make_short_id(&routing));
    assert_eq!(routing.catalog_seconds, Some(379));
    assert_eq!(store.preview_routing(&row).unwrap(), routing);
    let mut reread = list.clone();
    reread.name = "Renamed".into();
    reread.stream_without_downloading = false;
    reread.tracks[0].library_id = Some("nd-angel".into());
    let saved = store.save(reread);
    assert!(saved.stream_without_downloading);
    assert_eq!(playlist_id(&saved), id);
    assert_eq!(id.len(), 22);
    let mut other = list.clone();
    other.owner = "bob".into();
    assert_ne!(playlist_id(&other), id);
    other.owner = "ALICE".into();
    assert_eq!(playlist_id(&other), id);
    assert!(!ImportList::default().stream_without_downloading);
}

#[test]
fn preview_ids_and_routing_survive_restart_without_network_or_downloads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("external-ids.json");
    let list = snapshot();
    let registry = ExternalIdRegistry::new(Some(path.clone()));
    let song = preview_song(&list.tracks[0]);
    let id = song.id;
    assert_eq!(id.len(), 22);
    assert_eq!(id, preview_id(&list.tracks[0]));
    assert_eq!(song.external_provider.as_deref(), Some("soulseek"));
    assert!(registry.lookup(&id).is_none(), "listing a row registers nothing");
    assert_eq!(registry.register(listed_routing(&list.tracks[0])), id);
    let routing = registry.lookup(&id).unwrap().snapshot();
    assert_eq!(routing.isrc, list.tracks[0].isrc);
    assert_eq!(routing.duration, Some(379));
    assert_eq!(routing.catalog_seconds, Some(379));
    registry.pin_video(&id, "video123456", false);
    registry.flush();
    drop(registry);
    let registry = ExternalIdRegistry::new(Some(path));
    assert!(registry.lookup(&id).is_some());
    assert_eq!(preview_song(&list.tracks[0]).id, id);
    assert_eq!(
        registry.lookup(&id).unwrap().snapshot().you_tube_id.as_deref(),
        Some("video123456")
    );
}

#[test]
fn row_counts_actual_imported_entries_including_duplicates_not_unread_source_tracks() {
    let mut list = snapshot();
    list.total = 999;
    list.tracks.push(list.tracks[0].clone());
    let fields = playlist_fields(&list, Lang::En);
    assert_eq!(fields["songCount"], 2);
    assert_eq!(fields["duration"], 758);
    assert_eq!(fields["public"], false);
    assert_eq!(fields["readonly"], true);
}

#[test]
fn a_quiet_lookup_answers_what_a_play_would_register_and_registers_nothing() {
    let mut list = snapshot();
    list.tracks.push(ImportTrack {
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        seconds: Some(330),
        video_id: Some("importVid01".into()),
        ..Default::default()
    });
    list.tracks.push(ImportTrack {
        title: "Roads".into(),
        artist: "Portishead".into(),
        seconds: Some(305),
        video_id: Some("importVid02".into()),
        ..Default::default()
    });
    let store = std::sync::Arc::new(ImportStore::default());
    store.save(list.clone());
    let registry = ExternalIdRegistry::in_memory();
    let hook = std::sync::Arc::clone(&store);
    registry.set_recovery(std::sync::Arc::new(move |id| hook.preview_routing(id)));
    let undone = preview_id(&list.tracks[1]);
    assert!(registry.lookup(&undone).is_some());
    registry
        .undo_stream_choice(
            &undone,
            crate::services::soulseek::StreamChoice {
                video: "octoPick001".into(),
                at: chrono::Utc::now(),
                ..Default::default()
            },
        )
        .expect("stored");
    assert!(registry.refuse_song_video("Portishead", "Roads", "importVid02"));
    for i in 0..=ExternalIdRegistry::MAX_ENTRIES {
        registry.register(SoulseekRouting {
            title: Some(format!("Unrelated {i}")),
            ..Default::default()
        });
    }
    for track in &list.tracks {
        let id = preview_id(track);
        assert!(
            registry.peek(&id).is_none(),
            "{} starts unregistered",
            track.title
        );
        let quiet = registry.lookup_quiet(&id).expect("the import knows the row");
        assert!(registry.knows(&id));
        assert!(
            registry.peek(&id).is_none(),
            "{}: a quiet lookup registers nothing",
            track.title
        );
        let played = registry.lookup(&id).expect("a play registers the row").snapshot();
        assert_eq!(quiet, played, "{}", track.title);
    }
    let undone_now = registry.lookup_quiet(&undone).expect("registered by the play");
    assert_eq!(undone_now.video_pick, SoulseekRouting::VIDEO_CHOSEN);
    assert_eq!(registry.song_video(&undone_now).as_deref(), Some("octoPick001"));
}

#[test]
fn a_rows_album_and_artist_are_the_ones_its_served_row_would_mint_and_the_import_hands_them_back() {
    let mut list = snapshot();
    list.tracks = [Some("Mezzanine"), None, Some("  ")]
        .into_iter()
        .map(|album| ImportTrack {
            title: "Teardrop".into(),
            artist: "Massive Attack".into(),
            album: album.map(Into::into),
            seconds: Some(330),
            ..Default::default()
        })
        .collect();
    let store = std::sync::Arc::new(ImportStore::default());
    store.save(list.clone());
    for track in &list.tracks {
        let registry = std::sync::Arc::new(ExternalIdRegistry::in_memory());
        let builder = crate::services::subsonic::new_subsonic_response_builder(
            std::sync::Arc::clone(&registry),
            &octo_core::settings::SubsonicSettings::default(),
        );
        let song = preview_song(track);
        let row = builder.convert_song_to_json(&song);
        assert_eq!(
            registry.count(),
            0,
            "{:?}: serving the row mints nothing",
            track.album
        );
        let minted = builder.convert_song_to_json(&Song {
            artist_id: None,
            album_id: None,
            ..song.clone()
        });
        assert_eq!(
            registry.count(),
            2,
            "{:?}: a row with no ids mints two",
            track.album
        );
        assert_eq!(row, minted, "{:?}", track.album);
        let album = song.album_id.expect("an album id");
        let artist = song.artist_id.expect("an artist id");
        assert_eq!(store.preview_routing(&album), Some(preview_album_routing(track)));
        assert_eq!(
            store.preview_routing(&artist),
            Some(preview_artist_routing(track))
        );
        let fresh = ExternalIdRegistry::in_memory();
        let hook = std::sync::Arc::clone(&store);
        fresh.set_recovery(std::sync::Arc::new(move |id| hook.preview_routing(id)));
        assert_eq!(
            fresh.lookup(&album).map(|routing| routing.snapshot().album),
            Some(preview_album_routing(track).album),
            "a getAlbum of the row's album finds it through the import"
        );
        assert!(fresh.lookup(&artist).is_some());
    }
}

/// Fails without the change: the playlist said its missing songs stream from YouTube and that a
/// heart keeps them, words the apps no longer use.
#[test]
fn the_playlist_says_in_plain_words_where_its_songs_play_from() {
    assert_eq!(
        playlist_fields(&snapshot(), Lang::En)["comment"],
        "Imported list. Songs not on this server play from the web."
    );
}

/// A Russian reader reads the description in Russian, with nothing else of the row changed.
/// Fails without: `import_streaming.rs`.
#[test]
fn the_playlist_description_is_in_the_readers_language() {
    let english = playlist_fields(&snapshot(), Lang::En);
    let russian = playlist_fields(&snapshot(), Lang::Ru);
    let comment = russian["comment"].as_str().expect("a comment").to_string();
    assert_ne!(Value::String(comment.clone()), english["comment"]);
    assert_eq!(
        octo_core::i18n::latin_left(&comment, &octo_core::i18n::brands()),
        None,
        "{comment}"
    );
    let without = |mut fields: Map<String, Value>| {
        fields.remove("comment");
        fields
    };
    assert_eq!(without(russian), without(english));
}
