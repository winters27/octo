use indexmap::IndexMap;

use super::*;
use crate::services::library::library_tag_edits::{self as tag_edits, TagEditEntry, tag_edit_kinds};
use crate::services::test_support::mp3;

/// An MP3 with a title, an artist and an album.
fn song(dir: &Path, name: &str, album: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, mp3()).expect("written");
    let mut file = octo_media::tags::TagFile::open(&path).expect("opens");
    file.set_title(Some(name));
    file.set_performers(&["Queen".to_string()]);
    file.set_album(Some(album));
    file.save_fixture().expect("saved");
    path.to_string_lossy().into_owned()
}

/// Joins `target` onto `lead` as the edit service does and records the entry it would.
fn joined(journal: &TagEditJournal, id: &str, lead: &str, target: &str) -> TagEditEntry {
    let result = tag_edits::join_album(
        &octo_media::tags::FixtureCommitter,
        Path::new(target),
        Path::new(lead),
        None,
        None,
        true,
    );
    assert!(result.changed, "{result:?}");
    let (lead_size, lead_write_ticks) = stamp_of(lead)
        .map(|stamp| (stamp.size, stamp.write_ticks))
        .expect("the lead");
    let after = stamp_of(target).expect("the target");
    let entry = TagEditEntry {
        id: id.into(),
        navidrome_id: format!("target-{id}"),
        path: target.into(),
        kind: tag_edit_kinds::JOIN_ALBUM.into(),
        before: IndexMap::new(),
        after: IndexMap::new(),
        size_after: after.size,
        write_ticks_after: after.write_ticks,
        at_utc: Utc::now(),
        lead_id: Some("lead".into()),
        lead_path: Some(lead.into()),
        lead_size,
        lead_write_ticks,
        ..TagEditEntry::default()
    };
    journal.record(entry.clone(), false);
    entry
}

#[test]
fn a_join_holds_while_both_files_carry_the_stamps_the_join_left_and_the_album_tags_it_wrote() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let lead = song(dir.path(), "lead.mp3", "Jazz");
    let target = song(dir.path(), "target.mp3", "Jazz (Disc 2)");
    let journal = Arc::new(TagEditJournal::new(None));
    let entry = joined(&journal, "j1", &lead, &target);
    let joins = JournalJoins::new(Arc::clone(&journal));

    let records = joins.joins();

    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.entry_id, "j1");
    assert_eq!(record.lead_id, "lead");
    assert_eq!(record.target_id, "target-j1");
    assert_eq!(record.lead_stamp.size, entry.lead_size);
    assert_eq!(record.target_stamp.write_ticks, entry.write_ticks_after);
    assert!(record.holds);
}

#[test]
fn a_join_stops_holding_when_either_file_was_written_since() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let lead = song(dir.path(), "lead.mp3", "Jazz");
    let target = song(dir.path(), "target.mp3", "Jazz (Disc 2)");
    let journal = Arc::new(TagEditJournal::new(None));
    joined(&journal, "j1", &lead, &target);
    let joins = JournalJoins::new(Arc::clone(&journal));
    assert!(joins.joins()[0].holds);

    // The song's album was set to something else by hand.
    let mut file = octo_media::tags::TagFile::open(&target).expect("opens");
    file.set_album(Some("Somewhere else"));
    file.save_fixture().expect("saved");
    std::fs::File::options()
        .write(true)
        .open(&target)
        .expect("open")
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2))
        .expect("mtime");

    assert!(!joins.joins()[0].holds);
}

#[test]
fn a_join_whose_album_tags_no_longer_agree_does_not_hold_even_with_the_same_stamps() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let lead = song(dir.path(), "lead.mp3", "Jazz");
    let target = song(dir.path(), "target.mp3", "Jazz (Disc 2)");
    let journal = Arc::new(TagEditJournal::new(None));
    let mut entry = joined(&journal, "j1", &lead, &target);
    // The journal's stamps are the files', but the two albums differ: this entry was never a join of them.
    let other = song(dir.path(), "other.mp3", "Another album");
    let stamp = stamp_of(&other).expect("the other");
    entry.id = "j2".into();
    entry.path = other.clone();
    entry.size_after = stamp.size;
    entry.write_ticks_after = stamp.write_ticks;
    journal.record(entry, false);
    let joins = JournalJoins::new(Arc::clone(&journal));

    let by_id: std::collections::HashMap<String, bool> = joins
        .joins()
        .into_iter()
        .map(|record| (record.entry_id, record.holds))
        .collect();

    assert!(by_id["j1"]);
    assert!(!by_id["j2"]);
}

#[test]
fn undone_joins_and_entries_with_no_lead_and_old_ones_are_left_out() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let lead = song(dir.path(), "lead.mp3", "Jazz");
    let target = song(dir.path(), "target.mp3", "Jazz (Disc 2)");
    let journal = Arc::new(TagEditJournal::new(None));
    let kept = joined(&journal, "j1", &lead, &target);
    journal.record(
        TagEditEntry {
            id: "no-lead".into(),
            kind: tag_edit_kinds::JOIN_ALBUM.into(),
            ..TagEditEntry::default()
        },
        false,
    );
    journal.record(
        TagEditEntry {
            id: "undone".into(),
            ..kept.clone()
        },
        false,
    );
    journal.mark_undone("undone", false);
    journal.record(
        TagEditEntry {
            id: "old".into(),
            at_utc: Utc::now() - TimeDelta::days(31),
            ..kept
        },
        false,
    );

    let ids: Vec<String> = JournalJoins::new(journal)
        .joins()
        .into_iter()
        .map(|record| record.entry_id)
        .collect();

    assert_eq!(ids, ["j1"]);
}

#[test]
fn recent_writes_are_not_memoized_until_older_than_one_second() {
    use std::time::{Duration, SystemTime};

    let dir = tempfile::tempdir().expect("a temp dir");
    let lead = song(dir.path(), "lead.mp3", "Jazz");
    let target = song(dir.path(), "target.mp3", "Jazz (Disc 2)");
    let journal = Arc::new(TagEditJournal::new(None));
    joined(&journal, "j1", &lead, &target);
    let joins = JournalJoins::new(Arc::clone(&journal));

    // Fresh files written within the last second must not enter the memo cache so an in-place
    // padded tag rewrite within the same coarse filesystem mtime tick is never masked.
    assert!(joins.joins()[0].holds);
    assert!(joins.equal.lock().is_empty());

    // Backdating both files past one second allows memoization to populate.
    let older = SystemTime::now() - Duration::from_secs(5);
    for path in [&lead, &target] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open")
            .set_modified(older)
            .expect("backdate");
    }
    let lead_stamp = stamp_of(&lead).expect("lead stamp");
    let target_stamp = stamp_of(&target).expect("target stamp");
    let mut entry = journal.recent_joins(10).into_iter().next().expect("entry");
    entry.id = "j2".into();
    entry.lead_size = lead_stamp.size;
    entry.lead_write_ticks = lead_stamp.write_ticks;
    entry.size_after = target_stamp.size;
    entry.write_ticks_after = target_stamp.write_ticks;
    journal.record(entry, false);

    let records = joins.joins();
    let j2 = records.iter().find(|r| r.entry_id == "j2").expect("j2");
    assert!(j2.holds);
    assert_eq!(joins.equal.lock().len(), 1);
}

#[test]
fn join_evidence_requires_both_stamps_to_match_and_both_files_past_one_second_to_memoize() {
    use std::time::{Duration, SystemTime};

    let dir = tempfile::tempdir().expect("a temp dir");
    let lead = song(dir.path(), "lead.mp3", "Jazz");
    let target = song(dir.path(), "target.mp3", "Jazz (Disc 2)");

    // Backdate only lead past 1s before recording the join while keeping target fresh: memoization
    // must still wait until both files are older than one second.
    let older = SystemTime::now() - Duration::from_secs(5);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&lead)
        .expect("open")
        .set_modified(older)
        .expect("backdate");

    let journal = Arc::new(TagEditJournal::new(None));
    joined(&journal, "j-one-old", &lead, &target);
    let joins = JournalJoins::new(Arc::clone(&journal));
    assert!(joins.joins()[0].holds);
    assert!(
        joins.equal.lock().is_empty(),
        "memoization must require both files to be older than 1s"
    );

    // Changing only target's mtime (while lead is unchanged and tags still match) must invalidate
    // the join record because both stamps are required to match.
    let shifted = SystemTime::now() - Duration::from_secs(30);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&target)
        .expect("open")
        .set_modified(shifted)
        .expect("shift mtime");
    assert!(
        !joins.joins()[0].holds,
        "modifying only target stamp must invalidate holds even when lead still matches"
    );
}
