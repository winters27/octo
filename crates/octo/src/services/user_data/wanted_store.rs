//! Wanted's rows in `userdata.db`: the artists each person watches, their release requests, what
//! MusicBrainz and ListenBrainz said about each release group, and the downloads or import songs
//! that failed and can be tried again. Every function takes an open connection, so a caller groups
//! several in one transaction. Times are milliseconds since the epoch; dates are MusicBrainz text.

use rusqlite::{Connection, OptionalExtension, Row, params};

/// The most artists one person watches at once.
pub const WATCH_CAP: i64 = 500;
/// The most open release requests one person has at once.
pub const OPEN_CAP: i64 = 500;
pub const WATCH_FULL: &str =
    "You are watching 500 artists, the most at once. Stop watching one to watch another.";
pub const OPEN_FULL: &str = "You have 500 open requests, the most at once. Remove one to ask for another.";

pub const WANTED_V4_SQL: &str = "
        CREATE TABLE watched_artist (
            username TEXT NOT NULL COLLATE NOCASE,
            mbid TEXT NOT NULL,
            name TEXT NOT NULL,
            auto_get INTEGER NOT NULL DEFAULT 0 CHECK (auto_get IN (0, 1)),
            created_utc INTEGER NOT NULL,
            PRIMARY KEY (username, mbid)
        ) STRICT;
        CREATE INDEX idx_watched_artist_mbid ON watched_artist(mbid);

        CREATE TABLE watched_artist_check (
            mbid TEXT PRIMARY KEY NOT NULL,
            next_utc INTEGER NOT NULL,
            fails INTEGER NOT NULL DEFAULT 0,
            checked_utc INTEGER
        ) STRICT;

        CREATE TABLE wanted_watch_alias (
            username TEXT NOT NULL COLLATE NOCASE,
            old_mbid TEXT NOT NULL,
            new_mbid TEXT NOT NULL,
            at INTEGER NOT NULL,
            PRIMARY KEY (username, old_mbid)
        ) STRICT;

        CREATE TABLE release_source (
            rg_mbid TEXT NOT NULL,
            artist_mbid TEXT NOT NULL,
            artist TEXT NOT NULL DEFAULT '',
            title TEXT NOT NULL,
            date TEXT NOT NULL DEFAULT '',
            date_precision TEXT NOT NULL CHECK (date_precision IN ('day', 'month', 'year', 'unknown')),
            primary_type TEXT NOT NULL DEFAULT '',
            secondary_types TEXT NOT NULL DEFAULT '[]',
            first_credited INTEGER NOT NULL DEFAULT 1 CHECK (first_credited IN (0, 1)),
            first_seen_utc INTEGER NOT NULL,
            checked_utc INTEGER NOT NULL,
            source TEXT NOT NULL CHECK (source IN ('musicbrainz', 'listenbrainz')),
            PRIMARY KEY (rg_mbid, artist_mbid)
        ) STRICT;
        CREATE INDEX idx_release_source_artist ON release_source(artist_mbid);

        CREATE TABLE release_request (
            username TEXT NOT NULL COLLATE NOCASE,
            rg_mbid TEXT NOT NULL,
            artist_mbid TEXT NOT NULL,
            artist TEXT NOT NULL,
            title TEXT NOT NULL,
            date TEXT NOT NULL DEFAULT '',
            date_precision TEXT NOT NULL CHECK (date_precision IN ('day', 'month', 'year', 'unknown')),
            primary_type TEXT NOT NULL DEFAULT '',
            secondary_types TEXT NOT NULL DEFAULT '[]',
            origin TEXT NOT NULL CHECK (origin IN ('manual', 'auto')),
            state TEXT NOT NULL CHECK (state IN ('waiting', 'not-on-provider-yet', 'waiting-approval',
                'over-limit', 'getting', 'retrying', 'not-found-yet', 'declined', 'refused', 'here', 'dropped')),
            detail TEXT NOT NULL DEFAULT '',
            provider TEXT,
            external_id TEXT,
            family_request_id TEXT,
            acquisition_key TEXT,
            retry_utc INTEGER,
            created_utc INTEGER NOT NULL,
            updated_utc INTEGER NOT NULL,
            explicit INTEGER CHECK (explicit IN (0, 1)),
            tracks_known INTEGER CHECK (tracks_known IN (0, 1)),
            ask_person_utc INTEGER,
            PRIMARY KEY (username, rg_mbid)
        ) STRICT;
        CREATE INDEX idx_release_request_rg ON release_request(rg_mbid);
        CREATE INDEX idx_release_request_key ON release_request(acquisition_key);

        CREATE TABLE wanted_failure (
            username TEXT NOT NULL COLLATE NOCASE,
            key TEXT NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('acq', 'imp')),
            title TEXT NOT NULL DEFAULT '',
            artist TEXT NOT NULL DEFAULT '',
            album TEXT NOT NULL DEFAULT '',
            why TEXT NOT NULL DEFAULT '',
            at INTEGER NOT NULL,
            gave_up INTEGER NOT NULL DEFAULT 0 CHECK (gave_up IN (0, 1)),
            PRIMARY KEY (username, key)
        ) STRICT;

        CREATE TABLE wanted_meta (
            name TEXT PRIMARY KEY NOT NULL,
            value INTEGER NOT NULL
        ) STRICT;
    ";

/// Gives `release_source` its key of group and artist, so a group two watched artists share keeps
/// a row for each. It rebuilds the table and keeps every row, whatever key the file had before.
pub const WANTED_V5_SQL: &str = "
        CREATE TABLE release_source_v5 (
            rg_mbid TEXT NOT NULL,
            artist_mbid TEXT NOT NULL,
            artist TEXT NOT NULL DEFAULT '',
            title TEXT NOT NULL,
            date TEXT NOT NULL DEFAULT '',
            date_precision TEXT NOT NULL CHECK (date_precision IN ('day', 'month', 'year', 'unknown')),
            primary_type TEXT NOT NULL DEFAULT '',
            secondary_types TEXT NOT NULL DEFAULT '[]',
            first_credited INTEGER NOT NULL DEFAULT 1 CHECK (first_credited IN (0, 1)),
            first_seen_utc INTEGER NOT NULL,
            checked_utc INTEGER NOT NULL,
            source TEXT NOT NULL CHECK (source IN ('musicbrainz', 'listenbrainz')),
            PRIMARY KEY (rg_mbid, artist_mbid)
        ) STRICT;
        INSERT INTO release_source_v5 (rg_mbid, artist_mbid, artist, title, date, date_precision,
            primary_type, secondary_types, first_credited, first_seen_utc, checked_utc, source)
        SELECT rg_mbid, artist_mbid, artist, title, date, date_precision,
            primary_type, secondary_types, first_credited, first_seen_utc, checked_utc, source
        FROM release_source;
        DROP TABLE release_source;
        ALTER TABLE release_source_v5 RENAME TO release_source;
        CREATE INDEX idx_release_source_artist ON release_source(artist_mbid);
    ";

/// How much of a release date is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DatePrecision {
    Day,
    Month,
    Year,
    Unknown,
}

impl DatePrecision {
    pub fn as_str(self) -> &'static str {
        match self {
            DatePrecision::Day => "day",
            DatePrecision::Month => "month",
            DatePrecision::Year => "year",
            DatePrecision::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> DatePrecision {
        match text {
            "day" => DatePrecision::Day,
            "month" => DatePrecision::Month,
            "year" => DatePrecision::Year,
            _ => DatePrecision::Unknown,
        }
    }

    /// How much a MusicBrainz date says: "2026-12-08" a day, "2026-12" a month, "2026" a year.
    pub fn of(date: &str) -> DatePrecision {
        let digits = |part: &str, n: usize| part.len() == n && part.bytes().all(|b| b.is_ascii_digit());
        let parts: Vec<&str> = date.trim().split('-').collect();
        match parts.as_slice() {
            [y, m, d] if digits(y, 4) && digits(m, 2) && digits(d, 2) => DatePrecision::Day,
            [y, m] if digits(y, 4) && digits(m, 2) => DatePrecision::Month,
            [y] if digits(y, 4) => DatePrecision::Year,
            _ => DatePrecision::Unknown,
        }
    }
}

/// Where a release request stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WantedState {
    Waiting,
    NotOnProviderYet,
    WaitingApproval,
    OverLimit,
    Getting,
    Retrying,
    NotFoundYet,
    Declined,
    Refused,
    Here,
    Dropped,
}

impl WantedState {
    pub const ALL: [WantedState; 11] = [
        WantedState::Waiting,
        WantedState::NotOnProviderYet,
        WantedState::WaitingApproval,
        WantedState::OverLimit,
        WantedState::Getting,
        WantedState::Retrying,
        WantedState::NotFoundYet,
        WantedState::Declined,
        WantedState::Refused,
        WantedState::Here,
        WantedState::Dropped,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            WantedState::Waiting => "waiting",
            WantedState::NotOnProviderYet => "not-on-provider-yet",
            WantedState::WaitingApproval => "waiting-approval",
            WantedState::OverLimit => "over-limit",
            WantedState::Getting => "getting",
            WantedState::Retrying => "retrying",
            WantedState::NotFoundYet => "not-found-yet",
            WantedState::Declined => "declined",
            WantedState::Refused => "refused",
            WantedState::Here => "here",
            WantedState::Dropped => "dropped",
        }
    }

    pub fn parse(text: &str) -> Option<WantedState> {
        WantedState::ALL.into_iter().find(|state| state.as_str() == text)
    }

    /// Counted toward the open-request cap.
    pub fn is_open(self) -> bool {
        !matches!(self, WantedState::Here | WantedState::Dropped)
    }

    /// Moved on by the worker: neither settled nor stopped.
    pub fn moves(self) -> bool {
        !matches!(
            self,
            WantedState::Here
                | WantedState::Dropped
                | WantedState::Declined
                | WantedState::Refused
                | WantedState::NotFoundYet
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Manual,
    Auto,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Manual => "manual",
            Origin::Auto => "auto",
        }
    }

    pub fn parse(text: &str) -> Origin {
        if text == "auto" {
            Origin::Auto
        } else {
            Origin::Manual
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// A download that gave up.
    Acq,
    /// An import song no source had.
    Imp,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureKind::Acq => "acq",
            FailureKind::Imp => "imp",
        }
    }

    pub fn parse(text: &str) -> FailureKind {
        if text == "imp" {
            FailureKind::Imp
        } else {
            FailureKind::Acq
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    MusicBrainz,
    ListenBrainz,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::MusicBrainz => "musicbrainz",
            SourceKind::ListenBrainz => "listenbrainz",
        }
    }

    pub fn parse(text: &str) -> SourceKind {
        if text == "listenbrainz" {
            SourceKind::ListenBrainz
        } else {
            SourceKind::MusicBrainz
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watch {
    pub username: String,
    pub mbid: String,
    pub name: String,
    pub auto_get: bool,
    pub created_utc: i64,
}

/// One release group as MusicBrainz or ListenBrainz described it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseFact {
    pub rg_mbid: String,
    pub artist_mbid: String,
    pub artist: String,
    pub title: String,
    pub date: String,
    pub precision: DatePrecision,
    pub primary_type: String,
    pub secondary_types: Vec<String>,
    /// The watched artist is the group's first credit.
    pub first_credited: bool,
    pub first_seen_utc: i64,
    pub checked_utc: i64,
    pub source: SourceKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub username: String,
    pub rg_mbid: String,
    pub artist_mbid: String,
    pub artist: String,
    pub title: String,
    pub date: String,
    pub precision: DatePrecision,
    pub primary_type: String,
    pub secondary_types: Vec<String>,
    pub origin: Origin,
    pub state: WantedState,
    pub detail: String,
    pub provider: Option<String>,
    pub external_id: Option<String>,
    pub family_request_id: Option<String>,
    pub acquisition_key: Option<String>,
    pub retry_utc: Option<i64>,
    pub created_utc: i64,
    pub updated_utc: i64,
    /// The matched store album is marked explicit; None before a match or when the store does not say.
    pub explicit: Option<bool>,
    /// Whether the match was checked against a MusicBrainz track count; None before a match.
    pub tracks_known: Option<bool>,
    /// Set when only the person's own Navidrome sign-in can say whether the album is here: the
    /// last time their `getWanted` asked (0 before the first ask). None when the worker can say.
    pub ask_person_utc: Option<i64>,
}

impl Request {
    /// A new request for `fact`, in `state`.
    pub fn for_fact(
        username: &str,
        fact: &ReleaseFact,
        origin: Origin,
        state: WantedState,
        now: i64,
    ) -> Request {
        Request {
            username: username.to_string(),
            rg_mbid: fact.rg_mbid.clone(),
            artist_mbid: fact.artist_mbid.clone(),
            artist: fact.artist.clone(),
            title: fact.title.clone(),
            date: fact.date.clone(),
            precision: fact.precision,
            primary_type: fact.primary_type.clone(),
            secondary_types: fact.secondary_types.clone(),
            origin,
            state,
            detail: String::new(),
            provider: None,
            external_id: None,
            family_request_id: None,
            acquisition_key: None,
            retry_utc: None,
            created_utc: now,
            updated_utc: now,
            explicit: None,
            tracks_known: None,
            ask_person_utc: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub username: String,
    pub key: String,
    pub kind: FailureKind,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub why: String,
    pub at: i64,
    pub gave_up: bool,
}

/// A request matched to a store album, and where routing put it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matched {
    pub provider: String,
    pub external_id: String,
    pub acquisition_key: String,
    pub family_request_id: Option<String>,
    pub state: WantedState,
    pub detail: String,
    pub explicit: Option<bool>,
    pub tracks_known: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Watched {
    Added,
    Updated,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inserted {
    Added,
    Exists,
    Full,
}

fn types_text(types: &[String]) -> String {
    serde_json::to_string(types).unwrap_or_else(|_| "[]".to_string())
}

fn types_of(text: &str) -> Vec<String> {
    serde_json::from_str(text).unwrap_or_default()
}

// ── Watches ──────────────────────────────────────────────────────────

const WATCH_COLS: &str = "username, mbid, name, auto_get, created_utc";

fn watch_row(row: &Row<'_>) -> rusqlite::Result<Watch> {
    Ok(Watch {
        username: row.get(0)?,
        mbid: row.get(1)?,
        name: row.get(2)?,
        auto_get: row.get::<_, i64>(3)? != 0,
        created_utc: row.get(4)?,
    })
}

/// Watches `mbid` for `username`, or updates the name and auto-get of a watch they have. A new
/// artist is checked at once.
pub fn watch(
    conn: &Connection,
    username: &str,
    mbid: &str,
    name: &str,
    auto_get: bool,
    now: i64,
) -> rusqlite::Result<Watched> {
    let updated = conn.execute(
        "UPDATE watched_artist SET name = ?3, auto_get = ?4 WHERE username = ?1 AND mbid = ?2",
        params![username, mbid, name, auto_get],
    )?;
    if updated > 0 {
        return Ok(Watched::Updated);
    }
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM watched_artist WHERE username = ?1",
        [username],
        |row| row.get(0),
    )?;
    if count >= WATCH_CAP {
        return Ok(Watched::Full);
    }
    conn.execute(
        "INSERT INTO watched_artist (username, mbid, name, auto_get, created_utc) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![username, mbid, name, auto_get, now],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO watched_artist_check (mbid, next_utc, fails, checked_utc) VALUES (?1, ?2, 0, NULL)",
        params![mbid, now],
    )?;
    Ok(Watched::Added)
}

const UNSTARTED: &str = "('waiting', 'not-on-provider-yet', 'waiting-approval', 'over-limit')";

/// Removes `username`'s automatic requests for `artist_mbid` that nothing fetches yet; answers them.
pub fn remove_auto_unstarted(
    conn: &Connection,
    username: &str,
    artist_mbid: &str,
) -> rusqlite::Result<Vec<Request>> {
    let filter =
        format!("WHERE username = ?1 AND artist_mbid = ?2 AND origin = 'auto' AND state IN {UNSTARTED}");
    let removed = query_requests(conn, &filter, params![username, artist_mbid])?;
    conn.execute(
        &format!("DELETE FROM release_request {filter}"),
        params![username, artist_mbid],
    )?;
    Ok(removed)
}

/// Stops `username` watching `mbid`; answers the automatic requests that went with it.
pub fn unwatch(conn: &Connection, username: &str, mbid: &str) -> rusqlite::Result<Vec<Request>> {
    conn.execute(
        "DELETE FROM watched_artist WHERE username = ?1 AND mbid = ?2",
        params![username, mbid],
    )?;
    let removed = remove_auto_unstarted(conn, username, mbid)?;
    forget_unwatched_checks(conn)?;
    Ok(removed)
}

fn forget_unwatched_checks(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM watched_artist_check WHERE mbid NOT IN (SELECT mbid FROM watched_artist)",
        [],
    )?;
    Ok(())
}

/// One person's watches, or everyone's.
pub fn watches_of(conn: &Connection, username: Option<&str>) -> rusqlite::Result<Vec<Watch>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {WATCH_COLS} FROM watched_artist WHERE ?1 IS NULL OR username = ?1 ORDER BY name COLLATE NOCASE, mbid"
    ))?;
    let rows = statement.query_map([username], watch_row)?;
    rows.collect()
}

/// Everyone watching `mbid`.
pub fn watchers_of(conn: &Connection, mbid: &str) -> rusqlite::Result<Vec<Watch>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {WATCH_COLS} FROM watched_artist WHERE mbid = ?1"
    ))?;
    let rows = statement.query_map([mbid], watch_row)?;
    rows.collect()
}

/// Watched MBIDs whose check is due, soonest first, with their failures in a row.
pub fn checks_due(conn: &Connection, now: i64, limit: usize) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut statement = conn.prepare(
        "SELECT c.mbid, c.fails FROM watched_artist_check c
         WHERE c.next_utc <= ?1 AND EXISTS (SELECT 1 FROM watched_artist w WHERE w.mbid = c.mbid)
         ORDER BY c.next_utc, c.mbid LIMIT ?2",
    )?;
    let rows = statement.query_map(params![now, limit as i64], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

pub fn schedule_check(
    conn: &Connection,
    mbid: &str,
    next_utc: i64,
    fails: i64,
    checked_utc: Option<i64>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE watched_artist_check SET next_utc = ?2, fails = ?3, checked_utc = COALESCE(?4, checked_utc)
         WHERE mbid = ?1",
        params![mbid, next_utc, fails, checked_utc],
    )?;
    Ok(())
}

/// The watched MBID that `mbid` stands for: itself when watched, or the id a merge moved it to.
pub fn watched_artist_for(conn: &Connection, mbid: &str) -> rusqlite::Result<Option<String>> {
    let direct: Option<String> = conn
        .query_row(
            "SELECT mbid FROM watched_artist WHERE mbid = ?1 LIMIT 1",
            [mbid],
            |row| row.get(0),
        )
        .optional()?;
    if direct.is_some() {
        return Ok(direct);
    }
    conn.query_row(
        "SELECT new_mbid FROM wanted_watch_alias
         WHERE old_mbid = ?1 AND new_mbid IN (SELECT mbid FROM watched_artist) LIMIT 1",
        [mbid],
        |row| row.get(0),
    )
    .optional()
}

/// MusicBrainz merged `old` into `new`: every watch, alias, source and request on `old` moves to
/// `new`; a person already watching `new` keeps one row (auto-get if either had it, the earlier
/// start). Answers how many watches moved.
pub fn rekey_artist(conn: &Connection, old: &str, new: &str, now: i64) -> rusqlite::Result<usize> {
    if old == new {
        return Ok(0);
    }
    let moved = watchers_of(conn, old)?;
    for watch in &moved {
        let theirs: Option<(i64, i64)> = conn
            .query_row(
                "SELECT auto_get, created_utc FROM watched_artist WHERE username = ?1 AND mbid = ?2",
                params![watch.username, new],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match theirs {
            Some((auto_get, created)) => {
                conn.execute(
                    "UPDATE watched_artist SET auto_get = ?3, created_utc = ?4 WHERE username = ?1 AND mbid = ?2",
                    params![
                        watch.username,
                        new,
                        auto_get != 0 || watch.auto_get,
                        created.min(watch.created_utc)
                    ],
                )?;
                conn.execute(
                    "DELETE FROM watched_artist WHERE username = ?1 AND mbid = ?2",
                    params![watch.username, old],
                )?;
            }
            None => {
                conn.execute(
                    "UPDATE watched_artist SET mbid = ?3 WHERE username = ?1 AND mbid = ?2",
                    params![watch.username, old, new],
                )?;
            }
        }
        conn.execute(
            "INSERT INTO wanted_watch_alias (username, old_mbid, new_mbid, at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (username, old_mbid) DO UPDATE SET new_mbid = excluded.new_mbid, at = excluded.at",
            params![watch.username, old, new, now],
        )?;
    }
    conn.execute(
        "UPDATE wanted_watch_alias SET new_mbid = ?2 WHERE new_mbid = ?1",
        params![old, new],
    )?;
    conn.execute(
        "UPDATE OR IGNORE release_source SET artist_mbid = ?2 WHERE artist_mbid = ?1",
        params![old, new],
    )?;
    conn.execute("DELETE FROM release_source WHERE artist_mbid = ?1", [old])?;
    conn.execute(
        "UPDATE release_request SET artist_mbid = ?2 WHERE artist_mbid = ?1",
        params![old, new],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO watched_artist_check (mbid, next_utc, fails, checked_utc)
         SELECT ?2, next_utc, fails, checked_utc FROM watched_artist_check WHERE mbid = ?1",
        params![old, new],
    )?;
    conn.execute("DELETE FROM watched_artist_check WHERE mbid = ?1", [old])?;
    Ok(moved.len())
}

// ── Release groups ──────────────────────────────────────────────────

const SOURCE_COLS: &str = "rg_mbid, artist_mbid, artist, title, date, date_precision, primary_type,
    secondary_types, first_credited, first_seen_utc, checked_utc, source";

fn source_row(row: &Row<'_>) -> rusqlite::Result<ReleaseFact> {
    Ok(ReleaseFact {
        rg_mbid: row.get(0)?,
        artist_mbid: row.get(1)?,
        artist: row.get(2)?,
        title: row.get(3)?,
        date: row.get(4)?,
        precision: DatePrecision::parse(&row.get::<_, String>(5)?),
        primary_type: row.get(6)?,
        secondary_types: types_of(&row.get::<_, String>(7)?),
        first_credited: row.get::<_, i64>(8)? != 0,
        first_seen_utc: row.get(9)?,
        checked_utc: row.get(10)?,
        source: SourceKind::parse(&row.get::<_, String>(11)?),
    })
}

/// Saves what a source said about one group for one artist (`artist_mbid`); a group two watched
/// artists share has a row for each. `replace` (MusicBrainz) overwrites what was known for that
/// artist and moves the dates and titles of every request for the group that is not settled;
/// otherwise (ListenBrainz) the row is written only when that artist had none. Answers whether a
/// row changed.
pub fn put_source(conn: &Connection, fact: &ReleaseFact, replace: bool) -> rusqlite::Result<bool> {
    let types = types_text(&fact.secondary_types);
    let verb = if replace { "INSERT" } else { "INSERT OR IGNORE" };
    let conflict = if replace {
        " ON CONFLICT (rg_mbid, artist_mbid) DO UPDATE SET artist = excluded.artist,
            title = excluded.title, date = excluded.date, date_precision = excluded.date_precision,
            primary_type = excluded.primary_type, secondary_types = excluded.secondary_types,
            first_credited = excluded.first_credited, checked_utc = excluded.checked_utc,
            source = excluded.source"
    } else {
        ""
    };
    let changed = conn.execute(
        &format!(
            "{verb} INTO release_source ({SOURCE_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12){conflict}"
        ),
        params![
            fact.rg_mbid,
            fact.artist_mbid,
            fact.artist,
            fact.title,
            fact.date,
            fact.precision.as_str(),
            fact.primary_type,
            types,
            fact.first_credited,
            fact.first_seen_utc,
            fact.checked_utc,
            fact.source.as_str()
        ],
    )?;
    if replace {
        // The artist moves too: a ListenBrainz credit ("Beyonce feat. JAY-Z") gives way to the
        // first credited name, which store searches look the artist up by.
        conn.execute(
            "UPDATE release_request SET title = ?2, date = ?3, date_precision = ?4, primary_type = ?5,
                 secondary_types = ?6, artist = CASE WHEN ?7 <> '' THEN ?7 ELSE artist END
             WHERE rg_mbid = ?1 AND state NOT IN ('here', 'dropped')",
            params![
                fact.rg_mbid,
                fact.title,
                fact.date,
                fact.precision.as_str(),
                fact.primary_type,
                types,
                fact.artist
            ],
        )?;
    }
    Ok(changed > 0)
}

/// What is known of one group: of its artists' rows, the first credited artist's, then the one
/// checked last.
pub fn source(conn: &Connection, rg_mbid: &str) -> rusqlite::Result<Option<ReleaseFact>> {
    conn.query_row(
        &format!(
            "SELECT {SOURCE_COLS} FROM release_source WHERE rg_mbid = ?1
             ORDER BY first_credited DESC, checked_utc DESC LIMIT 1"
        ),
        [rg_mbid],
        source_row,
    )
    .optional()
}

pub fn sources_of_artist(conn: &Connection, artist_mbid: &str) -> rusqlite::Result<Vec<ReleaseFact>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {SOURCE_COLS} FROM release_source WHERE artist_mbid = ?1 ORDER BY date, title COLLATE NOCASE"
    ))?;
    let rows = statement.query_map([artist_mbid], source_row)?;
    rows.collect()
}

/// MusicBrainz merged group `old` into `new`: each artist's source row and each person's request
/// move to `new`. A row already under `new` wins; a request there takes the old row's store match
/// when it had none, so a hold the old row kept is still known. Answers how many requests moved or
/// merged.
pub fn rekey_group(conn: &Connection, old: &str, new: &str) -> rusqlite::Result<usize> {
    if old == new {
        return Ok(0);
    }
    conn.execute(
        "UPDATE OR IGNORE release_source SET rg_mbid = ?2 WHERE rg_mbid = ?1",
        params![old, new],
    )?;
    conn.execute("DELETE FROM release_source WHERE rg_mbid = ?1", [old])?;
    let olds = query_requests(conn, "WHERE rg_mbid = ?1", params![old])?;
    for request in &olds {
        match self::request(conn, &request.username, new)? {
            Some(theirs) => {
                if theirs.provider.is_none() && request.provider.is_some() {
                    conn.execute(
                        "UPDATE release_request SET provider = ?3, external_id = ?4, acquisition_key = ?5,
                             family_request_id = ?6, state = ?7, detail = ?8, explicit = ?9, tracks_known = ?10
                         WHERE username = ?1 AND rg_mbid = ?2",
                        params![
                            request.username,
                            new,
                            request.provider,
                            request.external_id,
                            request.acquisition_key,
                            request.family_request_id,
                            request.state.as_str(),
                            request.detail,
                            request.explicit,
                            request.tracks_known
                        ],
                    )?;
                }
                conn.execute(
                    "DELETE FROM release_request WHERE username = ?1 AND rg_mbid = ?2",
                    params![request.username, old],
                )?;
            }
            None => {
                conn.execute(
                    "UPDATE release_request SET rg_mbid = ?3 WHERE username = ?1 AND rg_mbid = ?2",
                    params![request.username, old, new],
                )?;
            }
        }
    }
    Ok(olds.len())
}

/// MusicBrainz answered 404 for `rg_mbid`: requests not already here become `dropped`, and the
/// source row goes. Answers the requests as they were before.
pub fn drop_group(conn: &Connection, rg_mbid: &str, now: i64) -> rusqlite::Result<Vec<Request>> {
    let dropped = query_requests(
        conn,
        "WHERE rg_mbid = ?1 AND state NOT IN ('here', 'dropped')",
        params![rg_mbid],
    )?;
    conn.execute(
        "UPDATE release_request SET state = 'dropped', detail = '', updated_utc = ?2
         WHERE rg_mbid = ?1 AND state NOT IN ('here', 'dropped')",
        params![rg_mbid, now],
    )?;
    conn.execute("DELETE FROM release_source WHERE rg_mbid = ?1", [rg_mbid])?;
    Ok(dropped)
}

// ── Requests ─────────────────────────────────────────────────────────

const REQUEST_COLS: &str = "username, rg_mbid, artist_mbid, artist, title, date, date_precision,
    primary_type, secondary_types, origin, state, detail, provider, external_id, family_request_id,
    acquisition_key, retry_utc, created_utc, updated_utc, explicit, tracks_known, ask_person_utc";

fn request_row(row: &Row<'_>) -> rusqlite::Result<Request> {
    let state_text: String = row.get(10)?;
    Ok(Request {
        username: row.get(0)?,
        rg_mbid: row.get(1)?,
        artist_mbid: row.get(2)?,
        artist: row.get(3)?,
        title: row.get(4)?,
        date: row.get(5)?,
        precision: DatePrecision::parse(&row.get::<_, String>(6)?),
        primary_type: row.get(7)?,
        secondary_types: types_of(&row.get::<_, String>(8)?),
        origin: Origin::parse(&row.get::<_, String>(9)?),
        state: WantedState::parse(&state_text).unwrap_or(WantedState::Retrying),
        detail: row.get(11)?,
        provider: row.get(12)?,
        external_id: row.get(13)?,
        family_request_id: row.get(14)?,
        acquisition_key: row.get(15)?,
        retry_utc: row.get(16)?,
        created_utc: row.get(17)?,
        updated_utc: row.get(18)?,
        explicit: row.get::<_, Option<i64>>(19)?.map(|v| v != 0),
        tracks_known: row.get::<_, Option<i64>>(20)?.map(|v| v != 0),
        ask_person_utc: row.get(21)?,
    })
}

fn query_requests(
    conn: &Connection,
    filter: &str,
    values: impl rusqlite::Params,
) -> rusqlite::Result<Vec<Request>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {REQUEST_COLS} FROM release_request {filter} ORDER BY date, title COLLATE NOCASE, username"
    ))?;
    let rows = statement.query_map(values, request_row)?;
    rows.collect()
}

pub fn request(conn: &Connection, username: &str, rg_mbid: &str) -> rusqlite::Result<Option<Request>> {
    conn.query_row(
        &format!("SELECT {REQUEST_COLS} FROM release_request WHERE username = ?1 AND rg_mbid = ?2"),
        params![username, rg_mbid],
        request_row,
    )
    .optional()
}

/// One person's requests, or everyone's.
pub fn requests_of(conn: &Connection, username: Option<&str>) -> rusqlite::Result<Vec<Request>> {
    query_requests(conn, "WHERE ?1 IS NULL OR username = ?1", params![username])
}

/// Every request the worker still moves on.
pub fn moving_requests(conn: &Connection) -> rusqlite::Result<Vec<Request>> {
    query_requests(
        conn,
        "WHERE state NOT IN ('here', 'dropped', 'declined', 'refused', 'not-found-yet')",
        params![],
    )
}

/// Requests that follow a Family request.
pub fn family_requests(conn: &Connection) -> rusqlite::Result<Vec<Request>> {
    query_requests(
        conn,
        "WHERE family_request_id IS NOT NULL AND state IN ('waiting-approval', 'getting')",
        params![],
    )
}

/// `username`'s requests whose album download is `acquisition_key`.
pub fn requests_for_key(
    conn: &Connection,
    username: &str,
    acquisition_key: &str,
) -> rusqlite::Result<Vec<Request>> {
    query_requests(
        conn,
        "WHERE username = ?1 AND acquisition_key = ?2",
        params![username, acquisition_key],
    )
}

/// Adds a request unless the person has one for the group or has [`OPEN_CAP`] open ones. A request
/// a clean-only account's filter blocked (refused, explicit) is hidden from them and does not count.
pub fn insert_request(conn: &Connection, request: &Request) -> rusqlite::Result<Inserted> {
    if self::request(conn, &request.username, &request.rg_mbid)?.is_some() {
        return Ok(Inserted::Exists);
    }
    let open: i64 = conn.query_row(
        "SELECT COUNT(*) FROM release_request WHERE username = ?1 AND state NOT IN ('here', 'dropped')
             AND NOT (state = 'refused' AND explicit IS 1)",
        [&request.username],
        |row| row.get(0),
    )?;
    if open >= OPEN_CAP {
        return Ok(Inserted::Full);
    }
    conn.execute(
        &format!(
            "INSERT INTO release_request ({REQUEST_COLS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19,
                 ?20, ?21, ?22)"
        ),
        params![
            request.username,
            request.rg_mbid,
            request.artist_mbid,
            request.artist,
            request.title,
            request.date,
            request.precision.as_str(),
            request.primary_type,
            types_text(&request.secondary_types),
            request.origin.as_str(),
            request.state.as_str(),
            request.detail,
            request.provider,
            request.external_id,
            request.family_request_id,
            request.acquisition_key,
            request.retry_utc,
            request.created_utc,
            request.updated_utc,
            request.explicit,
            request.tracks_known,
            request.ask_person_utc
        ],
    )?;
    Ok(Inserted::Added)
}

pub fn set_state(
    conn: &Connection,
    username: &str,
    rg_mbid: &str,
    state: WantedState,
    detail: &str,
    now: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE release_request SET state = ?3, detail = ?4, updated_utc = ?5 WHERE username = ?1 AND rg_mbid = ?2",
        params![username, rg_mbid, state.as_str(), detail, now],
    )?;
    Ok(())
}

/// Records the store album a request matched, its explicit mark, whether its track count was
/// checked, and where routing put it, only while the request is still in state `old`. Whether it
/// was written.
pub fn set_match(
    conn: &Connection,
    username: &str,
    rg_mbid: &str,
    old: WantedState,
    matched: &Matched,
    now: i64,
) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE release_request SET provider = ?3, external_id = ?4, acquisition_key = ?5,
             family_request_id = ?6, state = ?7, detail = ?8, updated_utc = ?9, explicit = ?10,
             tracks_known = ?11
         WHERE username = ?1 AND rg_mbid = ?2 AND state = ?12",
        params![
            username,
            rg_mbid,
            matched.provider,
            matched.external_id,
            matched.acquisition_key,
            matched.family_request_id,
            matched.state.as_str(),
            matched.detail,
            now,
            matched.explicit,
            matched.tracks_known,
            old.as_str()
        ],
    )?;
    Ok(changed > 0)
}

/// Forgets a request's Family request (it failed; the next refresh asks again).
pub fn clear_family(conn: &Connection, username: &str, rg_mbid: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE release_request SET family_request_id = NULL WHERE username = ?1 AND rg_mbid = ?2",
        params![username, rg_mbid],
    )?;
    Ok(())
}

/// Retry on a stopped request: `retrying` again, with a new 30-day window from `now`.
pub fn set_retry(conn: &Connection, username: &str, rg_mbid: &str, now: i64) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE release_request SET state = 'retrying', detail = '', retry_utc = ?3, updated_utc = ?3
         WHERE username = ?1 AND rg_mbid = ?2 AND state = 'not-found-yet'",
        params![username, rg_mbid, now],
    )?;
    Ok(changed > 0)
}

pub fn delete_request(conn: &Connection, username: &str, rg_mbid: &str) -> rusqlite::Result<Option<Request>> {
    let found = self::request(conn, username, rg_mbid)?;
    if found.is_some() {
        conn.execute(
            "DELETE FROM release_request WHERE username = ?1 AND rg_mbid = ?2",
            params![username, rg_mbid],
        )?;
    }
    Ok(found)
}

/// The albums `username`'s requests hold for them: `(provider, external id)`.
pub fn held_keys(conn: &Connection, username: &str) -> rusqlite::Result<Vec<(String, String)>> {
    let mut statement = conn.prepare(
        "SELECT provider, external_id FROM release_request
         WHERE username = ?1 AND provider IS NOT NULL AND external_id IS NOT NULL
           AND family_request_id IS NULL AND state IN ('getting', 'retrying')",
    )?;
    let rows = statement.query_map([username], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

/// Marks a request as one only its person's own sign-in can settle (`on`), or clears the mark.
/// A mark already set keeps its last-asked time.
pub fn set_ask_person(conn: &Connection, username: &str, rg_mbid: &str, on: bool) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE release_request SET ask_person_utc = CASE WHEN ?3 THEN COALESCE(ask_person_utc, 0) ELSE NULL END
         WHERE username = ?1 AND rg_mbid = ?2",
        params![username, rg_mbid, on],
    )?;
    Ok(())
}

/// Up to `limit` of `username`'s open, marked requests, the longest unasked first, so a long list
/// is asked about a few at a time in turn.
pub fn asked_of_person(conn: &Connection, username: &str, limit: i64) -> rusqlite::Result<Vec<Request>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {REQUEST_COLS} FROM release_request
         WHERE username = ?1 AND ask_person_utc IS NOT NULL
           AND state NOT IN ('here', 'dropped', 'declined', 'refused', 'not-found-yet')
         ORDER BY ask_person_utc, rg_mbid LIMIT ?2"
    ))?;
    let rows = statement.query_map(params![username, limit], request_row)?;
    rows.collect()
}

/// Everyone with an open, marked request.
pub fn users_with_person_asks(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT username FROM release_request
         WHERE ask_person_utc IS NOT NULL
           AND state NOT IN ('here', 'dropped', 'declined', 'refused', 'not-found-yet')",
    )?;
    let rows = statement.query_map([], |row| row.get(0))?;
    rows.collect()
}

/// The Family requests behind `username`'s rows.
pub fn family_ids_of(conn: &Connection, username: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT family_request_id FROM release_request WHERE username = ?1 AND family_request_id IS NOT NULL",
    )?;
    let rows = statement.query_map([username], |row| row.get(0))?;
    rows.collect()
}

/// The person's own sign-in was asked about a marked request at `now`.
pub fn note_person_asked(conn: &Connection, username: &str, rg_mbid: &str, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE release_request SET ask_person_utc = ?3
         WHERE username = ?1 AND rg_mbid = ?2 AND ask_person_utc IS NOT NULL",
        params![username, rg_mbid, now],
    )?;
    Ok(())
}

// ── Moving a person's rows ───────────────────────────────────────────

/// Gives every Wanted row of `from` to `to`. First `from`'s rows lose their Family requests (the
/// caller cancelled them), with `reroute` their getting, retrying and waiting-for-approval requests
/// wait again so they are routed under `to`'s own rules, and without `keep_auto_get` their watches
/// lose Get it automatically. Where `to` already has the same watch or request, the two become one:
/// `to`'s row stays, with the older of the two created times (and a watch keeps Get it
/// automatically when either had it); where both have the same failure or alias, `to`'s stays.
/// Answers how many of `from`'s rows moved or merged.
pub fn move_user(
    conn: &Connection,
    from: &str,
    to: &str,
    reroute: bool,
    keep_auto_get: bool,
) -> rusqlite::Result<usize> {
    conn.execute(
        // Every right-hand side reads the row as it was, so a Family row (whose request was
        // cancelled) always waits again, whatever `reroute` says.
        "UPDATE release_request SET family_request_id = NULL,
             detail = CASE WHEN (?2 OR family_request_id IS NOT NULL)
                 AND state IN ('getting', 'retrying', 'waiting-approval') THEN '' ELSE detail END,
             acquisition_key = CASE WHEN (?2 OR family_request_id IS NOT NULL)
                 AND state IN ('getting', 'retrying', 'waiting-approval') THEN NULL ELSE acquisition_key END,
             state = CASE WHEN (?2 OR family_request_id IS NOT NULL)
                 AND state IN ('getting', 'retrying', 'waiting-approval') THEN 'waiting' ELSE state END
         WHERE username = ?1",
        params![from, reroute],
    )?;
    if !keep_auto_get {
        conn.execute(
            "UPDATE watched_artist SET auto_get = 0 WHERE username = ?1",
            [from],
        )?;
    }
    let count: i64 = conn.query_row(
        "SELECT (SELECT COUNT(*) FROM watched_artist WHERE username = ?1)
              + (SELECT COUNT(*) FROM wanted_watch_alias WHERE username = ?1)
              + (SELECT COUNT(*) FROM release_request WHERE username = ?1)
              + (SELECT COUNT(*) FROM wanted_failure WHERE username = ?1)",
        [from],
        |row| row.get(0),
    )?;
    conn.execute(
        "UPDATE watched_artist SET
             created_utc = MIN(created_utc, (SELECT f.created_utc FROM watched_artist f
                 WHERE f.username = ?1 AND f.mbid = watched_artist.mbid)),
             auto_get = MAX(auto_get, (SELECT f.auto_get FROM watched_artist f
                 WHERE f.username = ?1 AND f.mbid = watched_artist.mbid))
         WHERE username = ?2 AND mbid IN (SELECT mbid FROM watched_artist WHERE username = ?1)",
        params![from, to],
    )?;
    conn.execute(
        "DELETE FROM watched_artist
         WHERE username = ?1 AND mbid IN (SELECT mbid FROM watched_artist WHERE username = ?2)",
        params![from, to],
    )?;
    conn.execute(
        "UPDATE watched_artist SET username = ?2 WHERE username = ?1",
        params![from, to],
    )?;
    conn.execute(
        "DELETE FROM wanted_watch_alias
         WHERE username = ?1 AND old_mbid IN (SELECT old_mbid FROM wanted_watch_alias WHERE username = ?2)",
        params![from, to],
    )?;
    conn.execute(
        "UPDATE wanted_watch_alias SET username = ?2 WHERE username = ?1",
        params![from, to],
    )?;
    conn.execute(
        "UPDATE release_request SET
             created_utc = MIN(created_utc, (SELECT f.created_utc FROM release_request f
                 WHERE f.username = ?1 AND f.rg_mbid = release_request.rg_mbid))
         WHERE username = ?2 AND rg_mbid IN (SELECT rg_mbid FROM release_request WHERE username = ?1)",
        params![from, to],
    )?;
    conn.execute(
        "DELETE FROM release_request
         WHERE username = ?1 AND rg_mbid IN (SELECT rg_mbid FROM release_request WHERE username = ?2)",
        params![from, to],
    )?;
    conn.execute(
        "UPDATE release_request SET username = ?2 WHERE username = ?1",
        params![from, to],
    )?;
    conn.execute(
        "DELETE FROM wanted_failure
         WHERE username = ?1 AND key IN (SELECT key FROM wanted_failure WHERE username = ?2)",
        params![from, to],
    )?;
    conn.execute(
        "UPDATE wanted_failure SET username = ?2 WHERE username = ?1",
        params![from, to],
    )?;
    Ok(usize::try_from(count).unwrap_or(0))
}

// ── Failures ─────────────────────────────────────────────────────────

const FAILURE_COLS: &str = "username, key, kind, title, artist, album, why, at, gave_up";

fn failure_row(row: &Row<'_>) -> rusqlite::Result<Failure> {
    Ok(Failure {
        username: row.get(0)?,
        key: row.get(1)?,
        kind: FailureKind::parse(&row.get::<_, String>(2)?),
        title: row.get(3)?,
        artist: row.get(4)?,
        album: row.get(5)?,
        why: row.get(6)?,
        at: row.get(7)?,
        gave_up: row.get::<_, i64>(8)? != 0,
    })
}

pub fn put_failure(conn: &Connection, failure: &Failure) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO wanted_failure ({FAILURE_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (username, key) DO UPDATE SET kind = excluded.kind, title = excluded.title,
                 artist = excluded.artist, album = excluded.album, why = excluded.why, at = excluded.at,
                 gave_up = excluded.gave_up"
        ),
        params![
            failure.username,
            failure.key,
            failure.kind.as_str(),
            failure.title,
            failure.artist,
            failure.album,
            failure.why,
            failure.at,
            failure.gave_up
        ],
    )?;
    Ok(())
}

pub fn failure(conn: &Connection, username: &str, key: &str) -> rusqlite::Result<Option<Failure>> {
    conn.query_row(
        &format!("SELECT {FAILURE_COLS} FROM wanted_failure WHERE username = ?1 AND key = ?2"),
        params![username, key],
        failure_row,
    )
    .optional()
}

/// One person's failures, or everyone's, newest first.
pub fn failures_of(conn: &Connection, username: Option<&str>) -> rusqlite::Result<Vec<Failure>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {FAILURE_COLS} FROM wanted_failure WHERE ?1 IS NULL OR username = ?1 ORDER BY at DESC, key"
    ))?;
    let rows = statement.query_map([username], failure_row)?;
    rows.collect()
}

pub fn delete_failure(conn: &Connection, username: &str, key: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM wanted_failure WHERE username = ?1 AND key = ?2",
        params![username, key],
    )
}

// ── Schedule and people ──────────────────────────────────────────────

pub fn meta(conn: &Connection, name: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row("SELECT value FROM wanted_meta WHERE name = ?1", [name], |row| {
        row.get(0)
    })
    .optional()
}

pub fn set_meta(conn: &Connection, name: &str, value: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO wanted_meta (name, value) VALUES (?1, ?2)
         ON CONFLICT (name) DO UPDATE SET value = excluded.value",
        params![name, value],
    )?;
    Ok(())
}

/// Everyone with a Wanted row.
pub fn users(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT username FROM watched_artist
         UNION SELECT username FROM release_request
         UNION SELECT username FROM wanted_failure
         UNION SELECT username FROM wanted_watch_alias",
    )?;
    let rows = statement.query_map([], |row| row.get(0))?;
    rows.collect()
}

/// Removes every Wanted row of `username`.
pub fn purge(conn: &Connection, username: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM watched_artist WHERE username = ?1", [username])?;
    conn.execute("DELETE FROM wanted_watch_alias WHERE username = ?1", [username])?;
    conn.execute("DELETE FROM release_request WHERE username = ?1", [username])?;
    conn.execute("DELETE FROM wanted_failure WHERE username = ?1", [username])?;
    forget_unwatched_checks(conn)
}

#[cfg(test)]
#[path = "wanted_store_tests.rs"]
mod tests;
