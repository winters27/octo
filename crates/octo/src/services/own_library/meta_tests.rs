use std::path::Path;

use super::*;
use crate::services::own_library::schema::test_db;

#[test]
fn values_upsert_and_counters_count_from_one() {
    let conn = test_db::conn();
    assert_eq!(get(&conn, keys::DERIVE_VERSION).expect("reads"), None);
    set(&conn, keys::DERIVE_VERSION, "1").expect("sets");
    set(&conn, keys::DERIVE_VERSION, "2").expect("sets again");
    assert_eq!(get_i64(&conn, keys::DERIVE_VERSION).expect("reads"), Some(2));
    assert_eq!(next_pass(&conn).expect("counts"), 1);
    assert_eq!(next_pass(&conn).expect("counts"), 2);
    assert_eq!(bump_proof_epoch(&conn, 1).expect("counts"), 1);
    assert_eq!(bump_proof_epoch(&conn, 2).expect("counts"), 1);
    assert_eq!(bump_proof_epoch(&conn, 1).expect("counts"), 2);
    assert_eq!(
        keys::extract_version(Container::WavPack),
        "extract_version:wavpack"
    );
    set(&conn, &keys::extract_version(Container::Mp4), "3").expect("sets");
    assert_eq!(extract_version(&conn, Container::Mp4).expect("reads"), Some(3));
}

#[test]
fn a_stored_value_that_does_not_read_names_its_key() {
    let conn = test_db::conn();
    set(&conn, &keys::held(1), "not json").expect("sets");
    let error = get_json::<HeldAbsences>(&conn, &keys::held(1)).expect_err("does not read");
    assert!(matches!(error, LibraryError::Stored { ref key, .. } if key == "held:1"));
    set(&conn, keys::PASS_COUNTER, "x").expect("sets");
    assert!(matches!(next_pass(&conn), Err(LibraryError::Stored { .. })));
}

#[test]
fn a_new_library_starts_with_the_none_flag_and_keeps_eight_witnesses() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    assert_eq!(witnesses(&conn, lib).expect("reads"), Some(WitnessSet::NoneFlag));
    let list: Vec<Witness> = (0..10)
        .map(|n| Witness {
            path: LibPath::from_bytes(vec![b'a', n, 0xfe]),
            size: i64::from(n),
            mtime_ns: 7,
        })
        .collect();
    set_witnesses(&conn, lib, &WitnessSet::List(list.clone())).expect("sets");
    assert_eq!(
        witnesses(&conn, lib).expect("reads"),
        Some(WitnessSet::List(list[..MAX_WITNESSES].to_vec()))
    );
    set_witnesses(&conn, lib, &WitnessSet::NoneFlag).expect("sets");
    assert_eq!(
        get(&conn, &keys::witnesses(lib)).expect("reads").as_deref(),
        Some(NONE_FLAG_TEXT)
    );
    let row = library(&conn, lib).expect("reads").expect("the row");
    assert_eq!(row.name, "Music");
    assert_eq!(row.root, Path::new("/music"));
    assert_eq!(row.navidrome_library_id, 1);
    assert!(row.navidrome_prefix.is_root());
    let held = HeldAbsences {
        count: 60,
        since_pass: 4,
    };
    set_json(&conn, &keys::held(lib), &held).expect("sets");
    assert_eq!(get_json(&conn, &keys::held(lib)).expect("reads"), Some(held));
}
