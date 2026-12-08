//! A library action's replacement with another name is recorded as a known replacement of the
//! original before it moves in, and settled by where it landed; one at the original's own path
//! records nothing.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::*;
use crate::services::own_library::service::KnownReplacements;
use crate::services::own_library::service::known_fake::{FakeKnown, Settle, Told};

struct Paths {
    _dir: tempfile::TempDir,
    original: String,
    flac: String,
    m4a: String,
}

fn paths() -> Paths {
    let dir = tempfile::tempdir().expect("temp dir");
    let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let (original, flac, m4a) = (
        at("Massive Attack - Teardrop.mp3"),
        at("Massive Attack - Teardrop.flac"),
        at("Massive Attack - Teardrop.m4a"),
    );
    std::fs::write(&original, [1, 2, 3]).expect("written");
    Paths {
        _dir: dir,
        original,
        flac,
        m4a,
    }
}

fn known(told: &Arc<Told>) -> Arc<dyn KnownReplacements> {
    Arc::new(FakeKnown::new(Arc::clone(told)))
}

#[tokio::test]
async fn a_replacement_with_another_name_is_recorded_before_it_moves_in_and_kept_when_it_lands() {
    let p = paths();
    let told = Arc::new(Told::default());
    let swap = KnownSwap::default();

    swap.begin(Some(&known(&told)), &p.original, Some(p.flac.clone()))
        .await;
    assert_eq!(
        told.begun(),
        vec![(vec![PathBuf::from(&p.original)], PathBuf::from(&p.flac))]
    );
    assert_eq!(told.there_at_begin(), vec![false]);
    assert!(told.settled().is_empty());

    swap.settle(Some(&p.flac)).await;
    assert_eq!(told.settled(), vec![(PathBuf::from(&p.flac), Settle::Landed)]);
    swap.settle(Some(&p.flac)).await;
    assert_eq!(told.settled().len(), 1, "settled once");
}

#[tokio::test]
async fn a_replacement_at_the_originals_own_path_records_nothing() {
    let p = paths();
    let told = Arc::new(Told::default());
    let swap = KnownSwap::default();

    swap.begin(Some(&known(&told)), &p.original, Some(p.original.clone()))
        .await;
    swap.begin(Some(&known(&told)), &p.original, None).await;
    swap.begin(None, &p.original, Some(p.flac.clone())).await;
    swap.settle(None).await;

    assert!(told.begun().is_empty());
    assert!(told.settled().is_empty());
}

#[tokio::test]
async fn a_replacement_that_did_not_land_at_its_target_is_settled_from_the_disk() {
    let p = paths();
    let told = Arc::new(Told::default());
    let swap = KnownSwap::default();

    swap.begin(Some(&known(&told)), &p.original, Some(p.flac.clone()))
        .await;
    swap.settle(None).await;
    swap.begin(Some(&known(&told)), &p.original, Some(p.flac.clone()))
        .await;
    swap.settle(Some(&p.m4a)).await;

    assert_eq!(
        told.settled(),
        vec![
            (PathBuf::from(&p.flac), Settle::Failed),
            (PathBuf::from(&p.flac), Settle::Failed),
        ]
    );
}

#[tokio::test]
async fn a_second_admission_settles_the_first_record_before_keeping_its_own() {
    let p = paths();
    let told = Arc::new(Told::default());
    let swap = KnownSwap::default();

    swap.begin(Some(&known(&told)), &p.original, Some(p.flac.clone()))
        .await;
    swap.begin(Some(&known(&told)), &p.original, Some(p.m4a.clone()))
        .await;
    assert_eq!(told.settled(), vec![(PathBuf::from(&p.flac), Settle::Failed)]);
    swap.settle(Some(&p.m4a)).await;
    assert_eq!(
        told.settled(),
        vec![
            (PathBuf::from(&p.flac), Settle::Failed),
            (PathBuf::from(&p.m4a), Settle::Landed),
        ]
    );
}

#[test]
fn the_extension_carries_its_dot() {
    assert_eq!(extension_of("/staging/x.flac"), ".flac");
    assert_eq!(extension_of("/staging/x.tar.m4a"), ".m4a");
    assert_eq!(extension_of("/staging/x"), "");
    assert!(
        Path::new(&extension_of("/s/y.ogg"))
            .to_string_lossy()
            .starts_with('.')
    );
}
