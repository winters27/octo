use super::*;

fn store_in(dir: &tempfile::TempDir) -> (AlbumHeartStore, std::path::PathBuf) {
    let path = dir.path().join("album-hearts.json");
    (AlbumHeartStore::new(Some(path.clone())), path)
}

/// A number is never handed out twice, even after the record that had it ended and the store was
/// read again.
#[test]
fn a_number_is_never_reused_after_its_record_ended_or_a_restart() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (store, path) = store_in(&dir);
    let first = store.add(AlbumHeart::new("brandon", "soulseek", "album"));
    let second = store.add(AlbumHeart::new("brandon", "soulseek", "album"));
    assert_ne!(first, second);
    assert!(store.remove(second));
    assert!(!store.remove(second));

    let later = AlbumHeartStore::new(Some(path));
    let third = later.add(AlbumHeart::new("anna", "soulseek", "album"));
    assert!(third > second, "{third} after {second}");
}

/// A saved record comes back whole, a person's hearts are found whatever the case of their name,
/// and taking one person's heart back leaves the other's.
#[test]
fn saved_hearts_come_back_and_leave_by_person_and_album() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (store, path) = store_in(&dir);
    let mut mine = AlbumHeart::new("Brandon", "soulseek", "album");
    mine.star = false;
    mine.outage_since_utc = Some(Utc::now());
    store.add(mine);
    store.add(AlbumHeart::new("anna", "soulseek", "album"));

    let later = AlbumHeartStore::new(Some(path));
    let found = later.of_person_album("brandon", "soulseek", "album");
    assert_eq!(found.len(), 1);
    assert!(!found[0].star);
    assert!(found[0].outage_since_utc.is_some());
    assert_eq!(later.remove_person_album("BRANDON", "soulseek", "album"), 1);
    assert_eq!(later.records().len(), 1);
    assert_eq!(later.records()[0].user, "anna");
}

/// The first write is kept for good: it is what tells an old hold from a removed heart's.
#[test]
fn the_first_write_time_is_kept_when_every_record_has_ended() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (store, path) = store_in(&dir);
    assert!(store.first_written_utc().is_none());
    let number = store.add(AlbumHeart::new("brandon", "soulseek", "album"));
    store.remove(number);

    let later = AlbumHeartStore::new(Some(path));
    assert!(later.records().is_empty());
    assert!(later.first_written_utc().is_some());
}

/// A wait out of an outage keeps its first start until it ends.
#[test]
fn an_outage_wait_keeps_its_first_start_until_it_ends() {
    let store = AlbumHeartStore::new(None);
    let number = store.add(AlbumHeart::new("brandon", "soulseek", "album"));
    let first = Utc::now();
    store.set_outage(number, Some(first));
    store.set_outage(number, Some(first + chrono::TimeDelta::hours(1)));
    assert_eq!(
        store.get(number).and_then(|heart| heart.outage_since_utc),
        Some(first)
    );
    store.set_outage(number, None);
    assert_eq!(store.get(number).and_then(|heart| heart.outage_since_utc), None);
}

/// The album's routing comes back into an empty registry under its own id.
#[test]
fn a_saved_album_is_restored_into_an_empty_registry() {
    use octo_core::soulseek::RoutingKind;
    let mut heart = AlbumHeart::new("brandon", "soulseek", "album-id");
    heart.catalog = Some(SoulseekRouting {
        kind: RoutingKind::Album,
        album: Some("Help!".into()),
        ..Default::default()
    });
    let store = AlbumHeartStore::new(None);
    store.add(heart);
    let registry = ExternalIdRegistry::in_memory();

    store.restore_into(&registry);

    let found = registry.lookup("album-id").expect("restored").snapshot();
    assert_eq!(found.album.as_deref(), Some("Help!"));
}
