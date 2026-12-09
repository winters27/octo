use octo_store::StoreError;
use rusqlite::{OptionalExtension, params};

use crate::services::own_library::kinds::PassKind;
use crate::services::own_library::meta;
use crate::services::own_library::root_change::PARKED_LIBRARIES;
use crate::services::own_library::service::service_kit::{MUSIC, ServiceKit, Setup};
use crate::services::own_library::test_kit::song;

const SAM: &str = "/members/sam";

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

async fn set_parked(kit: &ServiceKit, parked: Vec<i64>) {
    kit.store()
        .write(move |tx| {
            meta::set_json(tx, PARKED_LIBRARIES, &parked)
                .map_err(|error| StoreError::Refused(error.to_string()))
        })
        .await
        .expect("the parked list");
}

#[tokio::test]
async fn a_stopped_member_librarys_put_back_song_shows_once_the_library_starts() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/a.flac", &song("Main", "Album", "Artist", 1));
    kit.apply().await;
    kit.wholes(1).await;
    kit.store()
        .write(|tx| {
            tx.execute(
                "INSERT INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                 VALUES (2, 2, x'', 'member 2', ?1, 0)",
                params![SAM.as_bytes()],
            )?;
            Ok(())
        })
        .await
        .expect("the member library row");
    set_parked(&kit, vec![2]).await;
    kit.service.sync_secondary_libraries().await;
    assert!(
        kit.service.member_state(2).is_none(),
        "a parked member library does not run"
    );

    // What a Put back leaves in the member's folder while the library is stopped.
    kit.fs(SAM)
        .put("B/back.flac", &song("Put Back", "Tapes", "Sam", 1));
    kit.service.sync_secondary_libraries().await;
    assert!(
        kit.service.member_state(2).is_none(),
        "it stays stopped while parked"
    );
    assert_eq!(title_in(&kit, 2, "B/back.flac").await, None);
    assert_eq!(
        title_in(&kit, 1, "B/back.flac").await,
        None,
        "nothing lands in the main library"
    );

    set_parked(&kit, Vec::new()).await;
    kit.service.sync_secondary_libraries().await;
    kit.service
        .member_state(2)
        .expect("the member library runs once unparked")
        .wait_for(|state| {
            state
                .last_pass
                .as_ref()
                .is_some_and(|pass| pass.kind == PassKind::Whole)
        })
        .await;
    assert_eq!(
        title_in(&kit, 2, "B/back.flac").await.as_deref(),
        Some("Put Back")
    );
    assert_eq!(title_in(&kit, 1, "A/a.flac").await.as_deref(), Some("Main"));
    kit.stop().await;
}
