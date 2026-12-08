use std::sync::{Arc, Weak};

use octo_library::path::LibPath;
use rusqlite::{OptionalExtension, params};

use super::{LibraryDoors, OwnDoors, fs_stat};
use crate::services::gate::gated_fs::FileStat;
use crate::services::own_library::kinds::PassKind;
use crate::services::own_library::service::service_kit::{MUSIC, ServiceKit, Setup};
use crate::services::own_library::test_kit::song;

const ALEX: &str = "/members/alex";

fn rel(text: &str) -> LibPath {
    LibPath::from_text(text)
}

async fn title_in(kit: &ServiceKit, lib: i64, path: &str) -> Option<String> {
    let path = path.as_bytes().to_vec();
    kit.store()
        .read(move |conn| {
            conn.query_row(
                "SELECT title FROM song WHERE lib = ?1 AND rel_path = ?2",
                params![lib, path],
                |row| row.get::<_, String>(0),
            )
            .optional()
        })
        .await
        .expect("the title read")
}

#[tokio::test]
async fn a_member_librarys_path_is_committed_through_the_members_own_door() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/a.flac", &song("Main", "Album", "Artist", 1));
    kit.apply().await;
    kit.wholes(1).await;
    kit.fs(ALEX).put("B/m.flac", &song("Member", "Tapes", "Alex", 1));
    kit.store()
        .write(|tx| {
            tx.execute(
                "INSERT INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                 VALUES (2, 2, x'', 'member 2', ?1, 0)",
                params![ALEX.as_bytes()],
            )?;
            Ok(())
        })
        .await
        .expect("the member library row");
    kit.service.sync_secondary_libraries().await;
    kit.service
        .member_state(2)
        .expect("the member library runs")
        .wait_for(|state| {
            state
                .last_pass
                .as_ref()
                .is_some_and(|pass| pass.kind == PassKind::Whole)
        })
        .await;

    let strong = Arc::strong_count(&kit.service);
    let doors = OwnDoors::new(&kit.service);
    assert_eq!(
        Arc::strong_count(&kit.service),
        strong,
        "the doors keep no strong hold"
    );

    assert_eq!(
        doors.library_of(std::path::Path::new("/members/alex/B/m.flac")),
        Some((2, rel("B/m.flac")))
    );
    let before = kit.fs(ALEX).stat_of("B/m.flac");
    kit.fs(ALEX)
        .put("B/m.flac", &song("Retagged", "Tapes", "Alex", 1));
    doors
        .replaced(2, rel("B/m.flac"), before)
        .await
        .expect("member door");
    assert_eq!(title_in(&kit, 2, "B/m.flac").await.as_deref(), Some("Retagged"));
    assert_eq!(
        title_in(&kit, 1, "B/m.flac").await,
        None,
        "nothing landed in the main library"
    );
    assert_eq!(title_in(&kit, 1, "A/a.flac").await.as_deref(), Some("Main"));
    doors.folder_changed(2, rel("B")).await.expect("member folder");
    kit.stop().await;
}

#[tokio::test]
async fn doors_whose_service_is_gone_answer_that_no_library_holds_the_path() {
    let doors = OwnDoors { service: Weak::new() };
    let before = fs_stat(&FileStat::from_metadata(None));
    assert_eq!(doors.library_of(std::path::Path::new("/music/A/a.flac")), None);
    assert!(
        doors.skips(1, &rel("A/a.flac"), false),
        "no running library reads anything"
    );
    let err = doors
        .replaced(1, rel("A/a.flac"), before)
        .await
        .expect_err("no library");
    assert!(err.starts_with("no row"), "{err}");
    doors
        .folder_changed(1, rel("A"))
        .await
        .expect("nothing to re-read");
    doors.scoped_pass(1, [rel("A")].into());
    assert!(
        doors
            .links_of(std::path::Path::new("/music/A/a.flac"), 1, 2)
            .is_empty()
    );
}
