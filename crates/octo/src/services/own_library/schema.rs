//! The library store's schema. A migration's text never changes once released; a later version
//! adds its own migration.

use std::sync::LazyLock;

use octo_store::{Migration, Schema};

pub const SCHEMA_VERSION: u32 = 7;
pub const MIN_READER_VERSION: u32 = 1;

/// Version 1. Times are milliseconds since the Unix epoch, file times nanoseconds, paths the raw
/// bytes of a path relative to the library's root, flags 0 or 1. One path is not root-relative:
/// `album.embed_art_path` is Navidrome-relative (the library's Navidrome prefix joined to the
/// root-relative path, as Navidrome stores it) and is not rewritten when the root is re-based.
pub const SCHEMA_V1: &str = r#"
CREATE TABLE library (
    lib INTEGER PRIMARY KEY,
    navidrome_library_id INTEGER NOT NULL DEFAULT 1,
    navidrome_prefix BLOB NOT NULL DEFAULT x'',
    name TEXT NOT NULL,
    root BLOB NOT NULL,
    created_utc INTEGER NOT NULL
) STRICT;

CREATE TABLE folder (
    fk INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    lib INTEGER NOT NULL REFERENCES library(lib),
    rel_path BLOB NOT NULL,
    parent_fk INTEGER REFERENCES folder(fk),
    mtime_ns INTEGER NOT NULL DEFAULT 0,
    images TEXT NOT NULL DEFAULT '[]',
    missing_since INTEGER,
    UNIQUE (lib, rel_path)
) STRICT;
CREATE INDEX folder_parent ON folder(parent_fk);

CREATE TABLE artist (
    rk INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    name_key TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    sort_artist_name TEXT NOT NULL DEFAULT '',
    order_artist_name TEXT NOT NULL DEFAULT '',
    mbz_artist_id TEXT NOT NULL DEFAULT '',
    created_utc INTEGER NOT NULL,
    updated_utc INTEGER NOT NULL,
    missing_since INTEGER
) STRICT;

CREATE TABLE album (
    ak INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    lib INTEGER NOT NULL REFERENCES library(lib),
    rule TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    embed_art_path BLOB,
    album_artist_id TEXT NOT NULL DEFAULT '',
    album_artist TEXT NOT NULL DEFAULT '',
    max_year INTEGER NOT NULL DEFAULT 0,
    min_year INTEGER NOT NULL DEFAULT 0,
    date TEXT NOT NULL DEFAULT '',
    max_original_year INTEGER NOT NULL DEFAULT 0,
    min_original_year INTEGER NOT NULL DEFAULT 0,
    original_date TEXT NOT NULL DEFAULT '',
    release_date TEXT NOT NULL DEFAULT '',
    compilation INTEGER NOT NULL DEFAULT 0 CHECK (compilation IN (0, 1)),
    comment TEXT NOT NULL DEFAULT '',
    song_count INTEGER NOT NULL DEFAULT 0,
    duration REAL NOT NULL DEFAULT 0,
    size INTEGER NOT NULL DEFAULT 0,
    discs TEXT NOT NULL DEFAULT '{}',
    sort_album_name TEXT NOT NULL DEFAULT '',
    sort_album_artist_name TEXT NOT NULL DEFAULT '',
    order_album_name TEXT NOT NULL DEFAULT '',
    order_album_artist_name TEXT NOT NULL DEFAULT '',
    catalog_num TEXT NOT NULL DEFAULT '',
    mbz_album_id TEXT NOT NULL DEFAULT '',
    mbz_album_artist_id TEXT NOT NULL DEFAULT '',
    mbz_album_type TEXT NOT NULL DEFAULT '',
    mbz_album_comment TEXT NOT NULL DEFAULT '',
    mbz_release_group_id TEXT NOT NULL DEFAULT '',
    folder_ids TEXT NOT NULL DEFAULT '[]',
    explicit_status TEXT NOT NULL DEFAULT '',
    rg_album_gain REAL,
    rg_album_peak REAL,
    genre TEXT NOT NULL DEFAULT '',
    tags TEXT NOT NULL DEFAULT '{}',
    credits TEXT NOT NULL DEFAULT '[]',
    created_utc INTEGER NOT NULL,
    birth_utc INTEGER,
    created_source TEXT NOT NULL DEFAULT 'first-sight'
        CHECK (created_source IN ('birth', 'first-sight', 'adopted', 'imported')),
    updated_utc INTEGER NOT NULL,
    missing_since INTEGER
) STRICT;
CREATE INDEX album_lib ON album(lib);

CREATE TABLE song (
    sk INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    id_source TEXT NOT NULL CHECK (id_source IN ('minted', 'adopted', 'imported')),
    lib INTEGER NOT NULL REFERENCES library(lib),
    folder_fk INTEGER REFERENCES folder(fk),
    album_fk INTEGER REFERENCES album(ak),
    rel_path BLOB,
    last_rel_path BLOB NOT NULL,
    claim_released INTEGER NOT NULL DEFAULT 0 CHECK (claim_released IN (0, 1)),
    outside_root INTEGER NOT NULL DEFAULT 0 CHECK (outside_root IN (0, 1)),
    dev INTEGER NOT NULL DEFAULT 0,
    ino INTEGER NOT NULL DEFAULT 0,
    size INTEGER NOT NULL DEFAULT 0,
    mtime_ns INTEGER NOT NULL DEFAULT 0,
    ctime_ns INTEGER NOT NULL DEFAULT 0,
    read_at INTEGER,
    racy INTEGER NOT NULL DEFAULT 0 CHECK (racy IN (0, 1)),
    extract_key TEXT NOT NULL DEFAULT '',
    extract_source TEXT CHECK (extract_source IN ('rust', 'ffprobe')),
    derive_key TEXT NOT NULL DEFAULT '',
    generation INTEGER NOT NULL DEFAULT 0,
    birth_utc INTEGER NOT NULL,
    created_pass INTEGER,
    created_utc INTEGER NOT NULL,
    created_source TEXT NOT NULL
        CHECK (created_source IN ('birth', 'first-sight', 'adopted', 'imported')),
    updated_utc INTEGER NOT NULL,
    missing_since INTEGER,
    read_error TEXT,
    read_error_kind TEXT CHECK (read_error_kind IN ('permanent', 'transient', 'deadline')),
    taint TEXT CHECK (taint IN ('seen', 'unproven')),
    taint_pass INTEGER,
    raw TEXT,
    raw_cut INTEGER NOT NULL DEFAULT 0 CHECK (raw_cut IN (0, 1)),
    raw_lyrics TEXT,
    title TEXT NOT NULL DEFAULT '',
    album TEXT NOT NULL DEFAULT '',
    artist TEXT NOT NULL DEFAULT '',
    artist_id TEXT NOT NULL DEFAULT '',
    album_artist TEXT NOT NULL DEFAULT '',
    album_artist_id TEXT NOT NULL DEFAULT '',
    has_cover_art INTEGER NOT NULL DEFAULT 0 CHECK (has_cover_art IN (0, 1)),
    track_number INTEGER NOT NULL DEFAULT 0,
    disc_number INTEGER NOT NULL DEFAULT 0,
    disc_subtitle TEXT NOT NULL DEFAULT '',
    year INTEGER NOT NULL DEFAULT 0,
    date TEXT NOT NULL DEFAULT '',
    original_year INTEGER NOT NULL DEFAULT 0,
    original_date TEXT NOT NULL DEFAULT '',
    release_year INTEGER NOT NULL DEFAULT 0,
    release_date TEXT NOT NULL DEFAULT '',
    suffix TEXT NOT NULL DEFAULT '',
    duration REAL NOT NULL DEFAULT 0,
    bit_rate INTEGER NOT NULL DEFAULT 0,
    sample_rate INTEGER NOT NULL DEFAULT 0,
    bit_depth INTEGER,
    channels INTEGER NOT NULL DEFAULT 0,
    codec TEXT NOT NULL DEFAULT '',
    genre TEXT NOT NULL DEFAULT '',
    sort_title TEXT NOT NULL DEFAULT '',
    sort_album_name TEXT NOT NULL DEFAULT '',
    sort_artist_name TEXT NOT NULL DEFAULT '',
    sort_album_artist_name TEXT NOT NULL DEFAULT '',
    order_title TEXT NOT NULL DEFAULT '',
    order_album_name TEXT NOT NULL DEFAULT '',
    order_artist_name TEXT NOT NULL DEFAULT '',
    order_album_artist_name TEXT NOT NULL DEFAULT '',
    compilation INTEGER NOT NULL DEFAULT 0 CHECK (compilation IN (0, 1)),
    comment TEXT NOT NULL DEFAULT '',
    lyrics TEXT NOT NULL DEFAULT '',
    bpm INTEGER,
    explicit_status TEXT NOT NULL DEFAULT '',
    catalog_num TEXT NOT NULL DEFAULT '',
    mbz_recording_id TEXT NOT NULL DEFAULT '',
    mbz_release_track_id TEXT NOT NULL DEFAULT '',
    mbz_album_id TEXT NOT NULL DEFAULT '',
    mbz_release_group_id TEXT NOT NULL DEFAULT '',
    mbz_artist_id TEXT NOT NULL DEFAULT '',
    mbz_album_artist_id TEXT NOT NULL DEFAULT '',
    mbz_album_type TEXT NOT NULL DEFAULT '',
    mbz_album_comment TEXT NOT NULL DEFAULT '',
    rg_album_gain REAL,
    rg_album_peak REAL,
    rg_track_gain REAL,
    rg_track_peak REAL,
    tags TEXT NOT NULL DEFAULT '{}',
    track_pid TEXT NOT NULL DEFAULT '',
    album_id TEXT NOT NULL DEFAULT '',
    CHECK ((rel_path IS NULL) = (missing_since IS NOT NULL)),
    CHECK ((taint IS NULL) = (taint_pass IS NULL)),
    CHECK ((read_error IS NULL) = (read_error_kind IS NULL))
) STRICT;
CREATE UNIQUE INDEX song_path ON song(lib, rel_path) WHERE rel_path IS NOT NULL;
CREATE INDEX song_track_pid ON song(track_pid);
CREATE INDEX song_folder ON song(folder_fk);
CREATE INDEX song_album ON song(album_fk);
CREATE INDEX song_last_path ON song(lib, last_rel_path);
CREATE INDEX song_missing ON song(missing_since) WHERE missing_since IS NOT NULL;
CREATE INDEX song_racy ON song(lib, rel_path) WHERE racy = 1;
CREATE INDEX song_deadline ON song(lib, rel_path) WHERE read_error_kind = 'deadline';
CREATE INDEX song_gone ON song(lib, sk) WHERE rel_path IS NULL;
CREATE INDEX song_tainted ON song(taint_pass) WHERE taint IS NOT NULL;

CREATE TABLE song_alias (
    id TEXT PRIMARY KEY NOT NULL,
    sk INTEGER NOT NULL REFERENCES song(sk) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE INDEX song_alias_row ON song_alias(sk);

CREATE TABLE album_alias (
    id TEXT PRIMARY KEY NOT NULL,
    ak INTEGER NOT NULL REFERENCES album(ak) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE INDEX album_alias_row ON album_alias(ak);

CREATE TABLE artist_alias (
    id TEXT PRIMARY KEY NOT NULL,
    rk INTEGER NOT NULL REFERENCES artist(rk) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE INDEX artist_alias_row ON artist_alias(rk);

CREATE TABLE album_moved (
    from_id TEXT NOT NULL,
    to_id TEXT NOT NULL,
    pass INTEGER NOT NULL,
    at_utc INTEGER NOT NULL,
    created_utc INTEGER NOT NULL
) STRICT;
CREATE INDEX album_moved_from ON album_moved(from_id);

CREATE TABLE song_artist (
    sk INTEGER NOT NULL REFERENCES song(sk) ON DELETE CASCADE,
    rk INTEGER NOT NULL REFERENCES artist(rk),
    role TEXT NOT NULL,
    sub_role TEXT NOT NULL DEFAULT '',
    position INTEGER NOT NULL,
    PRIMARY KEY (sk, role, sub_role, rk)
) STRICT, WITHOUT ROWID;
CREATE INDEX song_artist_artist ON song_artist(rk, role);

CREATE TABLE genre (
    gk INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL
) STRICT;

CREATE TABLE song_genre (
    sk INTEGER NOT NULL REFERENCES song(sk) ON DELETE CASCADE,
    gk INTEGER NOT NULL REFERENCES genre(gk),
    position INTEGER NOT NULL,
    PRIMARY KEY (sk, gk)
) STRICT, WITHOUT ROWID;
CREATE INDEX song_genre_genre ON song_genre(gk);

CREATE TABLE album_genre (
    ak INTEGER NOT NULL REFERENCES album(ak) ON DELETE CASCADE,
    gk INTEGER NOT NULL REFERENCES genre(gk),
    position INTEGER NOT NULL,
    PRIMARY KEY (ak, gk)
) STRICT, WITHOUT ROWID;
CREATE INDEX album_genre_genre ON album_genre(gk);

CREATE TABLE pass_open (
    lib INTEGER NOT NULL REFERENCES library(lib),
    pass INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('whole', 'watcher', 'reread')),
    started_utc INTEGER NOT NULL,
    window_first_pass INTEGER,
    PRIMARY KEY (lib, pass)
) STRICT;

CREATE TABLE pass_pending (
    lib INTEGER NOT NULL,
    pass INTEGER NOT NULL,
    rel_path BLOB NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    ctime_ns INTEGER NOT NULL,
    dev INTEGER NOT NULL,
    ino INTEGER NOT NULL,
    extract_key TEXT NOT NULL,
    extract_source TEXT CHECK (extract_source IN ('rust', 'ffprobe')),
    derive_key TEXT NOT NULL,
    raw TEXT,
    raw_cut INTEGER NOT NULL DEFAULT 0 CHECK (raw_cut IN (0, 1)),
    raw_lyrics TEXT,
    track_pid TEXT NOT NULL,
    PRIMARY KEY (lib, pass, rel_path),
    FOREIGN KEY (lib, pass) REFERENCES pass_open(lib, pass) ON DELETE CASCADE
) STRICT;

CREATE TABLE octo_written (
    lib INTEGER NOT NULL REFERENCES library(lib),
    rel_path BLOB NOT NULL,
    proof_epoch INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('placed')),
    at_utc INTEGER NOT NULL,
    PRIMARY KEY (lib, rel_path)
) STRICT;

CREATE TABLE pairing (
    pk INTEGER PRIMARY KEY,
    lib INTEGER NOT NULL REFERENCES library(lib),
    sk INTEGER NOT NULL,
    from_path BLOB,
    to_path BLOB,
    octo_id TEXT NOT NULL,
    navidrome_id TEXT,
    outcome TEXT CHECK (outcome IN ('same', 'octo-kept-navidrome-lost',
        'octo-lost-navidrome-kept', 'both-new', 'order-differs', 'not-comparable')),
    pass INTEGER NOT NULL,
    at_utc INTEGER NOT NULL,
    checked_walk INTEGER,
    checked_utc INTEGER
) STRICT;
CREATE INDEX pairing_unchecked ON pairing(lib) WHERE outcome IS NULL;
CREATE INDEX pairing_song ON pairing(sk);

CREATE TABLE pending_move (
    pk INTEGER PRIMARY KEY,
    lib INTEGER NOT NULL REFERENCES library(lib),
    sks TEXT NOT NULL,
    from_path BLOB NOT NULL,
    to_path BLOB NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('move', 'replace')),
    pass_mark INTEGER NOT NULL,
    at_utc INTEGER NOT NULL
) STRICT;

CREATE TABLE report (
    pk INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    created_utc INTEGER NOT NULL,
    body TEXT NOT NULL
) STRICT;
CREATE INDEX report_kind ON report(kind, pk);

CREATE VIRTUAL TABLE song_fts USING fts5(
    title, album, artist, album_artist,
    content = 'song',
    content_rowid = 'sk',
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER song_fts_insert AFTER INSERT ON song BEGIN
    INSERT INTO song_fts(rowid, title, album, artist, album_artist)
    VALUES (NEW.sk, NEW.title, NEW.album, NEW.artist, NEW.album_artist);
END;

CREATE TRIGGER song_fts_delete AFTER DELETE ON song BEGIN
    INSERT INTO song_fts(song_fts, rowid, title, album, artist, album_artist)
    VALUES ('delete', OLD.sk, OLD.title, OLD.album, OLD.artist, OLD.album_artist);
END;

CREATE TRIGGER song_fts_update AFTER UPDATE OF title, album, artist, album_artist ON song BEGIN
    INSERT INTO song_fts(song_fts, rowid, title, album, artist, album_artist)
    VALUES ('delete', OLD.sk, OLD.title, OLD.album, OLD.artist, OLD.album_artist);
    INSERT INTO song_fts(rowid, title, album, artist, album_artist)
    VALUES (NEW.sk, NEW.title, NEW.album, NEW.artist, NEW.album_artist);
END;

CREATE TRIGGER song_generation AFTER UPDATE ON song
WHEN NEW.generation = OLD.generation BEGIN
    UPDATE song SET generation = OLD.generation + 1 WHERE sk = NEW.sk;
END;

CREATE TRIGGER library_starts_with_none AFTER INSERT ON library BEGIN
    INSERT OR IGNORE INTO meta(key, value) VALUES ('witnesses:' || NEW.lib, '{"none":true}');
END;

CREATE TRIGGER song_present_clears_none AFTER INSERT ON song
WHEN NEW.missing_since IS NULL BEGIN
    UPDATE meta SET value = '[]'
    WHERE key = 'witnesses:' || NEW.lib AND value = '{"none":true}';
END;

CREATE TRIGGER song_revived_clears_none AFTER UPDATE OF missing_since ON song
WHEN NEW.missing_since IS NULL AND OLD.missing_since IS NOT NULL BEGIN
    UPDATE meta SET value = '[]'
    WHERE key = 'witnesses:' || NEW.lib AND value = '{"none":true}';
END;

CREATE TRIGGER song_lib_clears_none AFTER UPDATE OF lib ON song
WHEN NEW.rel_path IS NOT NULL BEGIN
    UPDATE meta SET value = '[]'
    WHERE key = 'witnesses:' || NEW.lib AND value = '{"none":true}';
END;

CREATE TRIGGER song_takes_alias_on_insert AFTER INSERT ON song BEGIN
    DELETE FROM song_alias WHERE id = NEW.id;
END;
CREATE TRIGGER song_takes_alias AFTER UPDATE OF id ON song BEGIN
    DELETE FROM song_alias WHERE id = NEW.id;
END;
CREATE TRIGGER song_alias_not_live BEFORE INSERT ON song_alias
WHEN EXISTS (SELECT 1 FROM song WHERE id = NEW.id) BEGIN
    SELECT RAISE(ABORT, 'an alias may not equal a live song id');
END;
CREATE TRIGGER song_alias_not_live_on_update BEFORE UPDATE OF id ON song_alias
WHEN EXISTS (SELECT 1 FROM song WHERE id = NEW.id) BEGIN
    SELECT RAISE(ABORT, 'an alias may not equal a live song id');
END;

CREATE TRIGGER album_takes_alias_on_insert AFTER INSERT ON album BEGIN
    DELETE FROM album_alias WHERE id = NEW.id;
END;
CREATE TRIGGER album_takes_alias AFTER UPDATE OF id ON album BEGIN
    DELETE FROM album_alias WHERE id = NEW.id;
END;
CREATE TRIGGER album_alias_not_live BEFORE INSERT ON album_alias
WHEN EXISTS (SELECT 1 FROM album WHERE id = NEW.id) BEGIN
    SELECT RAISE(ABORT, 'an alias may not equal a live album id');
END;
CREATE TRIGGER album_alias_not_live_on_update BEFORE UPDATE OF id ON album_alias
WHEN EXISTS (SELECT 1 FROM album WHERE id = NEW.id) BEGIN
    SELECT RAISE(ABORT, 'an alias may not equal a live album id');
END;

CREATE TRIGGER artist_takes_alias_on_insert AFTER INSERT ON artist BEGIN
    DELETE FROM artist_alias WHERE id = NEW.id;
END;
CREATE TRIGGER artist_takes_alias AFTER UPDATE OF id ON artist BEGIN
    DELETE FROM artist_alias WHERE id = NEW.id;
END;
CREATE TRIGGER artist_alias_not_live BEFORE INSERT ON artist_alias
WHEN EXISTS (SELECT 1 FROM artist WHERE id = NEW.id) BEGIN
    SELECT RAISE(ABORT, 'an alias may not equal a live artist id');
END;
CREATE TRIGGER artist_alias_not_live_on_update BEFORE UPDATE OF id ON artist_alias
WHEN EXISTS (SELECT 1 FROM artist WHERE id = NEW.id) BEGIN
    SELECT RAISE(ABORT, 'an alias may not equal a live artist id');
END;

CREATE TRIGGER report_keeps_fifty AFTER INSERT ON report BEGIN
    DELETE FROM report WHERE kind = NEW.kind AND pk NOT IN (
        SELECT pk FROM report WHERE kind = NEW.kind ORDER BY pk DESC LIMIT 50
    );
END;
"#;

/// Version 2: id moves and merges, purges, sort indexes, the cover version, the sidecar lyrics a
/// folder holds, why a song is missing, and where a pending move lands. The FTS update trigger
/// runs only when one of its four text columns changes.
pub const SCHEMA_V2: &str = r#"
CREATE TABLE id_leaving (
    kind TEXT NOT NULL CHECK (kind IN ('album', 'artist')),
    from_key INTEGER NOT NULL,
    to_key INTEGER NOT NULL,
    n INTEGER NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (kind, from_key, to_key)
) STRICT, WITHOUT ROWID;
CREATE INDEX id_leaving_to ON id_leaving(kind, to_key);

CREATE TABLE id_merge (
    seq INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('album', 'artist', 'song', 'undo_carry')),
    old_id TEXT NOT NULL,
    new_id TEXT NOT NULL,
    origin TEXT NOT NULL,
    at INTEGER NOT NULL,
    carried INTEGER NOT NULL DEFAULT 0 CHECK (carried IN (0, 1)),
    target_seq INTEGER
) STRICT;
CREATE INDEX id_merge_open ON id_merge(seq) WHERE carried = 0;

CREATE TABLE purge_log (
    seq INTEGER PRIMARY KEY,
    song_id TEXT NOT NULL,
    at INTEGER NOT NULL,
    cleaned INTEGER NOT NULL DEFAULT 0 CHECK (cleaned IN (0, 1))
) STRICT;
CREATE INDEX purge_log_open ON purge_log(seq) WHERE cleaned = 0;

ALTER TABLE pending_move ADD COLUMN to_lib INTEGER REFERENCES library(lib);
ALTER TABLE pending_move ADD COLUMN sources TEXT;
ALTER TABLE song ADD COLUMN missing_kind TEXT CHECK (missing_kind IN ('gone', 'trashed'));
ALTER TABLE song ADD COLUMN cover_v TEXT;
ALTER TABLE album ADD COLUMN cover_v TEXT;
ALTER TABLE folder ADD COLUMN lyrics TEXT;
ALTER TABLE folder ADD COLUMN cover_v TEXT;

CREATE INDEX song_title_lower ON song(lower(title), id);
CREATE INDEX song_album_lower ON song(lower(album), id);
CREATE INDEX song_artist_lower ON song(lower(artist), id);
CREATE INDEX song_albumartist_lower ON song(lower(album_artist), id);
CREATE INDEX song_year ON song(year, id);
CREATE INDEX song_created ON song(created_utc, id);
CREATE INDEX song_duration ON song(duration, id);
CREATE INDEX album_name_lower ON album(lower(name), id);
CREATE INDEX album_artist_lower ON album(lower(album_artist), id);
CREATE INDEX album_year ON album(max_year, id);
CREATE INDEX album_created ON album(created_utc, id);
CREATE INDEX album_duration ON album(duration, id);
CREATE INDEX artist_name_lower ON artist(lower(name), id);
CREATE INDEX artist_created ON artist(created_utc, id);
CREATE INDEX song_inode ON song(dev, ino) WHERE rel_path IS NOT NULL;

DROP TRIGGER song_fts_update;
CREATE TRIGGER song_fts_update AFTER UPDATE OF title, album, artist, album_artist ON song
WHEN OLD.title IS NOT NEW.title OR OLD.album IS NOT NEW.album
    OR OLD.artist IS NOT NEW.artist OR OLD.album_artist IS NOT NEW.album_artist
BEGIN
    INSERT INTO song_fts(song_fts, rowid, title, album, artist, album_artist)
    VALUES ('delete', OLD.sk, OLD.title, OLD.album, OLD.artist, OLD.album_artist);
    INSERT INTO song_fts(rowid, title, album, artist, album_artist)
    VALUES (NEW.sk, NEW.title, NEW.album, NEW.artist, NEW.album_artist);
END;
"#;

/// Version 3: Manage runs. One `edit_run` row per change a person starts, one `edit_file` row per
/// file it touches. A `member_copy` row names the `pool` row it copies from in `group_item`.
/// `before` and `after` hold the tag values read back from the file, as JSON. No triggers.
pub const SCHEMA_V3: &str = r#"
CREATE TABLE edit_run (
    run TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('edit', 'undo', 'remove', 'cover', 'artist_image', 'merge', 'split',
        'match', 'app', 'app_join', 'app_cover')),
    state TEXT NOT NULL CHECK (state IN ('queued', 'running', 'done', 'cancelled', 'interrupted', 'partial')),
    label TEXT NOT NULL,
    started_by TEXT NOT NULL,
    target_run TEXT,
    set_json TEXT,
    total INTEGER NOT NULL DEFAULT 0,
    big INTEGER NOT NULL DEFAULT 0 CHECK (big IN (0, 1)),
    stop INTEGER NOT NULL DEFAULT 0 CHECK (stop IN (0, 1)),
    created_at INTEGER NOT NULL,
    started_at INTEGER,
    finished_at INTEGER,
    undone_by TEXT
) STRICT;
CREATE INDEX edit_run_recent ON edit_run(created_at);
CREATE INDEX edit_run_open ON edit_run(state) WHERE state IN ('queued', 'running', 'interrupted');

CREATE TABLE edit_file (
    pk INTEGER PRIMARY KEY,
    run TEXT NOT NULL REFERENCES edit_run(run) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('song', 'pool', 'member_copy')),
    sk INTEGER,
    song_id TEXT,
    lib INTEGER,
    rel_path BLOB,
    target TEXT NOT NULL DEFAULT 'library' CHECK (target IN ('library', 'pool')),
    group_item INTEGER REFERENCES edit_file(pk),
    stamp TEXT,
    state TEXT NOT NULL CHECK (state IN ('queued', 'intent', 'done', 'failed', 'cancelled', 'skipped')),
    tier TEXT CHECK (tier IN ('region', 'runs', 'rename', 'inplace')),
    step TEXT CHECK (step IN ('begun', 'backed_up', 'renamed')),
    old_dev INTEGER,
    old_ino INTEGER,
    new_dev INTEGER,
    new_ino INTEGER,
    size INTEGER,
    repoint TEXT,
    notify TEXT,
    "before" TEXT,
    "after" TEXT,
    message TEXT,
    error_kind TEXT,
    trash_path BLOB,
    changed INTEGER NOT NULL DEFAULT 0 CHECK (changed IN (0, 1)),
    at INTEGER,
    intent TEXT,
    undo_of INTEGER REFERENCES edit_file(pk) ON DELETE SET NULL,
    CHECK (role <> 'member_copy' OR group_item IS NOT NULL)
) STRICT;
CREATE INDEX edit_file_run ON edit_file(run, seq);
CREATE INDEX edit_file_open ON edit_file(run) WHERE state IN ('queued', 'intent');
CREATE INDEX edit_file_song ON edit_file(sk) WHERE sk IS NOT NULL;
CREATE INDEX edit_file_undo_of ON edit_file(undo_of) WHERE undo_of IS NOT NULL;
"#;

/// Version 4: the "This is fine" marks of Needs attention. `members` keeps a duplicate group's
/// song ids, so a smaller group inside a marked one stays marked.
pub const SCHEMA_V4: &str = r#"
CREATE TABLE attention_dismissed (
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    members TEXT,
    dismissed_by TEXT NOT NULL,
    dismissed_at INTEGER NOT NULL,
    PRIMARY KEY (kind, key)
) STRICT, WITHOUT ROWID;
"#;

/// Version 5: an artist's albums by album artist, read by every artist's album count.
pub const SCHEMA_V5: &str = r#"
CREATE INDEX album_album_artist ON album(album_artist_id);
"#;

/// Version 6: the libraries added for admins only. One of them reaches another account only when
/// an admin names it for that account.
pub const SCHEMA_V6: &str = r#"
ALTER TABLE library ADD COLUMN admins_only INTEGER NOT NULL DEFAULT 0 CHECK (admins_only IN (0, 1));
"#;

/// What the `joined` search column writes in place of a character: nothing for the punctuation
/// inside names, so "acdc" finds AC/DC and "dont" finds Don't; plain letters for the ones
/// SQLite's tokenizer does not fold.
pub const JOINED_LETTERS: &[(&str, &str)] = &[
    ("''", ""),
    ("\u{2019}", ""),
    ("\u{2018}", ""),
    ("\u{2bc}", ""),
    ("`", ""),
    ("\u{b4}", ""),
    (".", ""),
    ("-", ""),
    ("\u{2010}", ""),
    ("\u{2011}", ""),
    ("\u{2013}", ""),
    ("\u{2014}", ""),
    ("/", ""),
    ("\\", ""),
    ("*", ""),
    ("&", ""),
    ("+", ""),
    ("_", ""),
    ("~", ""),
    ("\u{b7}", ""),
    (",", ""),
    ("$", "s"),
    ("!", "i"),
    ("\u{f8}", "o"),
    ("\u{d8}", "o"),
    ("\u{e6}", "ae"),
    ("\u{c6}", "ae"),
    ("\u{153}", "oe"),
    ("\u{152}", "oe"),
    ("\u{df}", "ss"),
    ("\u{111}", "d"),
    ("\u{110}", "d"),
    ("\u{f0}", "d"),
    ("\u{d0}", "d"),
    ("\u{142}", "l"),
    ("\u{141}", "l"),
    ("\u{fe}", "th"),
    ("\u{de}", "th"),
    ("\u{131}", "i"),
];

/// The SQL of `text` with [`JOINED_LETTERS`] written into it.
fn joined_sql(text: &str) -> String {
    JOINED_LETTERS.iter().fold(text.to_owned(), |sql, (from, to)| {
        format!("replace({sql}, '{from}', '{to}')")
    })
}

/// A tag's first value out of `row`'s `tags` column, or nothing.
fn first_tag_sql(row: &str, tag: &str) -> String {
    format!("coalesce(CASE WHEN json_valid({row}.tags) THEN json_extract({row}.tags, '$.{tag}[0]') END, '')")
}

/// The people credited on song `row` that its artist and album artist do not name: guests,
/// composers, conductors.
pub fn song_credits_sql(row: &str) -> String {
    format!(
        "coalesce((SELECT group_concat(n, ' ') FROM (SELECT DISTINCT ar.name AS n
             FROM song_artist sa JOIN artist ar ON ar.rk = sa.rk
             WHERE sa.sk = {row}.sk AND instr({row}.artist || ' ' || {row}.album_artist, ar.name) = 0)), '')"
    )
}

/// The people credited on album `row` that its album artist does not name.
fn album_credits_sql(row: &str) -> String {
    format!(
        "coalesce((SELECT group_concat(n, ' ') FROM (SELECT DISTINCT json_extract(c.value, '$.name') AS n
             FROM json_each(CASE WHEN json_valid({row}.credits) THEN {row}.credits ELSE '[]' END) c
             WHERE instr({row}.album_artist, json_extract(c.value, '$.name')) = 0)), '')"
    )
}

/// One of the three search tables: where its rows come from and what they hold.
pub struct SearchTable {
    /// The table searched for; its search table is `<content>_fts`.
    pub content: &'static str,
    pub key: &'static str,
    /// The names a search reads, in the order they weigh in a ranking.
    names: &'static [&'static str],
    /// The other columns a row's search text and place are made from.
    others: &'static str,
    /// The sort names, versions, subtitles and other credited people of a row.
    extra: fn(&str) -> String,
    /// Whether a person can find the row.
    present: fn(&str) -> String,
    lib: fn(&str) -> String,
}

/// Songs, albums and artists, in the order the search tables fill.
pub const SEARCH_TABLES: &[SearchTable] = &[
    SearchTable {
        content: "artist",
        key: "rk",
        names: &["name"],
        others: "sort_artist_name, missing_since",
        extra: |row| format!("{row}.sort_artist_name"),
        present: |row| format!("{row}.missing_since IS NULL"),
        lib: |_| "0".to_owned(),
    },
    SearchTable {
        content: "album",
        key: "ak",
        names: &["name", "album_artist"],
        others: "sort_album_name, sort_album_artist_name, tags, credits, missing_since, lib",
        extra: |row| {
            format!(
                "trim({row}.sort_album_name || ' ' || {row}.sort_album_artist_name || ' ' || {} || ' ' || {})",
                first_tag_sql(row, "albumversion"),
                album_credits_sql(row)
            )
        },
        present: |row| format!("{row}.missing_since IS NULL"),
        lib: |row| format!("{row}.lib"),
    },
    SearchTable {
        content: "song",
        key: "sk",
        names: &["title", "album", "artist", "album_artist"],
        others: "sort_title, sort_album_name, sort_artist_name, sort_album_artist_name, disc_subtitle, tags, \
                 rel_path, outside_root, lib",
        extra: |row| {
            format!(
                "trim({row}.sort_title || ' ' || {row}.sort_album_name || ' ' || {row}.sort_artist_name \
                 || ' ' || {row}.sort_album_artist_name || ' ' || {row}.disc_subtitle || ' ' || {} || ' ' || {} \
                 || ' ' || {})",
                first_tag_sql(row, "subtitle"),
                first_tag_sql(row, "albumversion"),
                song_credits_sql(row)
            )
        },
        present: |row| format!("{row}.rel_path IS NOT NULL AND {row}.outside_root = 0"),
        lib: |row| format!("{row}.lib"),
    },
];

impl SearchTable {
    /// Writes one row of `content` into its search table again.
    pub fn refill(&self, conn: &rusqlite::Connection, key: i64) -> rusqlite::Result<()> {
        conn.prepare_cached(&self.fill_sql())?.execute([key - 1, key])?;
        Ok(())
    }

    fn columns(&self) -> String {
        format!("{}, extra, joined, lib", self.names.join(", "))
    }

    fn values(&self, row: &str) -> String {
        let names: Vec<String> = self.names.iter().map(|name| format!("{row}.{name}")).collect();
        let extra = (self.extra)(row);
        let all = format!("{} || ' ' || {extra}", names.join(" || ' ' || "));
        format!(
            "{}, {extra}, {}, {}",
            names.join(", "),
            joined_sql(&all),
            (self.lib)(row)
        )
    }

    /// The rows of `content` past key `?1` up to `?2`, written again into the search table.
    pub fn fill_sql(&self) -> String {
        format!(
            "INSERT OR REPLACE INTO {table}_fts (rowid, {columns})
             SELECT r.{key}, {values} FROM {table} r
             WHERE r.{key} > ?1 AND r.{key} <= ?2 AND {present}",
            table = self.content,
            key = self.key,
            columns = self.columns(),
            values = self.values("r"),
            present = (self.present)("r"),
        )
    }

    fn create_sql(&self) -> String {
        let (table, key, columns) = (self.content, self.key, self.columns());
        let write = format!(
            "INSERT INTO {table}_fts (rowid, {columns}) SELECT NEW.{key}, {} WHERE {};",
            self.values("NEW"),
            (self.present)("NEW")
        );
        let changed: Vec<String> = self
            .names
            .iter()
            .map(|name| format!("OLD.{name} IS NOT NEW.{name}"))
            .chain([
                format!("({}) IS NOT ({})", (self.present)("OLD"), (self.present)("NEW")),
                format!("{} IS NOT {}", (self.lib)("OLD"), (self.lib)("NEW")),
                format!("{} IS NOT {}", (self.extra)("OLD"), (self.extra)("NEW")),
            ])
            .collect();
        format!(
            "CREATE VIRTUAL TABLE {table}_fts USING fts5(
                 {names}, extra, joined, lib UNINDEXED,
                 tokenize = 'unicode61 remove_diacritics 2', prefix = '1 2 3'
             );
             CREATE TRIGGER {table}_fts_insert AFTER INSERT ON {table} BEGIN {write} END;
             CREATE TRIGGER {table}_fts_delete AFTER DELETE ON {table} BEGIN
                 DELETE FROM {table}_fts WHERE rowid = OLD.{key};
             END;
             CREATE TRIGGER {table}_fts_update AFTER UPDATE OF {names}, {others} ON {table}
             WHEN {changed} BEGIN
                 DELETE FROM {table}_fts WHERE rowid = OLD.{key};
                 {write}
             END;",
            names = self.names.join(", "),
            others = self.others,
            changed = changed.join(" OR "),
        )
    }
}

/// The meta key the search tables are whole under; a library with rows fills them in the
/// background after it opens.
pub const SEARCH_FILLED: &str = "search_filled";

/// Version 7: search over songs, albums and artists that reads names without their accents and
/// punctuation; the present songs and the albums' change times by index, so a list picks its page
/// before it reads whole rows; and what each smart playlist held when it last changed.
pub static SCHEMA_V7: LazyLock<String> = LazyLock::new(|| {
    let search: Vec<String> = SEARCH_TABLES.iter().map(SearchTable::create_sql).collect();
    format!(
        "DROP TRIGGER song_fts_insert;
         DROP TRIGGER song_fts_delete;
         DROP TRIGGER song_fts_update;
         DROP TABLE song_fts;
         {search}
         INSERT INTO meta (key, value) SELECT '{SEARCH_FILLED}', '1'
         WHERE NOT EXISTS (SELECT 1 FROM song) AND NOT EXISTS (SELECT 1 FROM album)
           AND NOT EXISTS (SELECT 1 FROM artist);

         CREATE INDEX song_present ON song(sk, lib, album_fk, year, genre, missing_since, outside_root)
             WHERE missing_since IS NULL AND outside_root = 0;
         CREATE INDEX album_changed ON album(lib, updated_utc);
         CREATE INDEX album_gone ON album(lib, missing_since);

         CREATE TABLE smart_playlist_seen (
             playlist_id TEXT NOT NULL,
             viewer TEXT NOT NULL,
             held TEXT NOT NULL,
             changed_utc INTEGER NOT NULL,
             PRIMARY KEY (playlist_id, viewer)
         ) STRICT, WITHOUT ROWID;",
        search = search.join("\n")
    )
});

static MIGRATIONS: LazyLock<Vec<Migration>> = LazyLock::new(|| {
    let texts = [
        SCHEMA_V1,
        SCHEMA_V2,
        SCHEMA_V3,
        SCHEMA_V4,
        SCHEMA_V5,
        SCHEMA_V6,
        SCHEMA_V7.as_str(),
    ];
    (1..)
        .zip(texts)
        .map(|(to_version, sql)| Migration { to_version, sql })
        .collect()
});

/// The schema the store opens the library database with.
pub fn schema() -> Schema {
    Schema {
        version: SCHEMA_VERSION,
        min_reader_version: MIN_READER_VERSION,
        migrations: &MIGRATIONS,
    }
}

/// A library database in memory, set up as the store sets one up, with rows for tests.
#[cfg(test)]
pub(crate) mod test_db {
    use std::path::Path;

    use octo_library::LibPath;
    use rusqlite::{Connection, params};

    use super::schema;
    use crate::services::own_library::meta;

    /// The table the store creates before any migration.
    pub const META_DDL: &str =
        "CREATE TABLE meta (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL) STRICT;";

    /// Foreign keys on, then the store's table and every version in one transaction.
    pub fn apply(conn: &Connection) {
        conn.pragma_update(None, "foreign_keys", true)
            .expect("foreign keys on");
        let versions: Vec<&str> = schema().migrations.iter().map(|m| m.sql).collect();
        conn.execute_batch(&format!("BEGIN;\n{META_DDL}\n{}\nCOMMIT;", versions.join("\n")))
            .expect("the schema applies");
    }

    pub fn conn() -> Connection {
        let conn = Connection::open_in_memory().expect("opens");
        apply(&conn);
        conn
    }

    pub fn add_library(conn: &Connection) -> i64 {
        meta::create_library(conn, "Music", Path::new("/music"), 1, &LibPath::root(), 1_000)
            .expect("the library row")
    }

    /// A present song with no facts.
    pub fn add_song(conn: &Connection, lib: i64, id: &str, rel_path: &str) -> i64 {
        conn.execute(
            "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc,
                 created_source, updated_utc)
             VALUES (?1, 'minted', ?2, ?3, ?3, 1000, 1000, 'first-sight', 1000)",
            params![id, lib, rel_path.as_bytes()],
        )
        .expect("the song row");
        conn.last_insert_rowid()
    }

    /// A missing song: no path, only where it was last.
    pub fn add_missing_song(conn: &Connection, lib: i64, id: &str, last_rel_path: &str) -> i64 {
        conn.execute(
            "INSERT INTO song (id, id_source, lib, last_rel_path, missing_since, birth_utc,
                 created_utc, created_source, updated_utc)
             VALUES (?1, 'minted', ?2, ?3, 2000, 1000, 1000, 'first-sight', 1000)",
            params![id, lib, last_rel_path.as_bytes()],
        )
        .expect("the missing song row");
        conn.last_insert_rowid()
    }

    pub fn add_album(conn: &Connection, lib: i64, id: &str) -> i64 {
        conn.execute(
            "INSERT INTO album (id, lib, rule, created_utc, updated_utc)
             VALUES (?1, ?2, 'musicbrainz_albumid|albumartistid,album,albumversion', 1000, 1000)",
            params![id, lib],
        )
        .expect("the album row");
        conn.last_insert_rowid()
    }

    pub fn add_artist(conn: &Connection, id: &str, name: &str) -> i64 {
        conn.execute(
            "INSERT INTO artist (id, name_key, name, created_utc, updated_utc)
             VALUES (?1, lower(?2), ?2, 1000, 1000)",
            params![id, name],
        )
        .expect("the artist row");
        conn.last_insert_rowid()
    }

    pub fn add_folder(conn: &Connection, lib: i64, id: &str, rel_path: &str) -> i64 {
        conn.execute(
            "INSERT INTO folder (id, lib, rel_path) VALUES (?1, ?2, ?3)",
            params![id, lib, rel_path.as_bytes()],
        )
        .expect("the folder row");
        conn.last_insert_rowid()
    }

    pub fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).expect("counts")
    }
}

#[cfg(test)]
#[path = "schema_tests.rs"]
mod tests;
