//! Text search over the search tables of `library.db`: words in any order, without accents and
//! punctuation, an exact name first, then names that start with the words, then the rest by how
//! well they match. Words no name starts with, and text written without spaces, are looked for
//! inside the names; so is everything while an older library still fills its search tables.

use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use super::{IGNORED_ARTICLES, LibraryScope, like_contains};
use crate::services::own_library::schema::JOINED_LETTERS;
use crate::services::own_library::upkeep::search_is_filled;

/// What is searched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wanted {
    Song,
    Album,
    Artist,
}

struct Table {
    name: &'static str,
    key: &'static str,
    /// The names a person reads, the row's own first.
    names: &'static [&'static str],
    sort_names: &'static str,
    present: &'static str,
    /// A hit in the row's own name counts most.
    weights: &'static str,
}

impl Wanted {
    fn table(self) -> Table {
        match self {
            Wanted::Song => Table {
                name: "song",
                key: "sk",
                names: &["title", "album", "artist", "album_artist"],
                sort_names: "sort_title",
                present: "rel_path IS NOT NULL AND outside_root = 0",
                weights: "10.0, 5.0, 3.0, 3.0, 1.0, 1.0",
            },
            Wanted::Album => Table {
                name: "album",
                key: "ak",
                names: &["name", "album_artist"],
                sort_names: "sort_album_name",
                present: "missing_since IS NULL",
                weights: "10.0, 3.0, 1.0, 1.0",
            },
            Wanted::Artist => Table {
                name: "artist",
                key: "rk",
                names: &["name"],
                sort_names: "sort_artist_name",
                present: "missing_since IS NULL",
                weights: "10.0, 1.0, 1.0",
            },
        }
    }
}

/// The letters `JOINED_LETTERS` writes for `c`, without its accent, in lower case.
fn plain(c: char, out: &mut String) {
    let mut buffer = [0u8; 4];
    let text: &str = c.encode_utf8(&mut buffer);
    let key = if c == '\'' { "''" } else { text };
    match JOINED_LETTERS.iter().find(|(from, _)| *from == key) {
        Some((_, to)) => out.push_str(to),
        None => out.extend(c.to_lowercase()),
    }
}

fn without_accents(text: &str) -> impl Iterator<Item = char> + '_ {
    text.nfd().filter(|c| !is_combining_mark(*c))
}

/// `text` with the punctuation inside its words removed: "AC/DC" reads "acdc".
fn joined(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in without_accents(text) {
        plain(c, &mut out);
    }
    words_of(&out)
}

/// `text` with a space for its punctuation: "AC/DC" reads "ac dc".
fn spaced(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in without_accents(text) {
        if c.is_alphanumeric() {
            plain(c, &mut out);
        } else {
            out.push(' ');
        }
    }
    words_of(&out)
}

fn words_of(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether two names read the same, also when one leaves out its leading article.
fn same_name(name: &str, asked: &str) -> bool {
    let asked = [joined(asked), spaced(asked)];
    let reads = |name: &str| {
        [joined(name), spaced(name)]
            .iter()
            .any(|name| !name.is_empty() && asked.contains(name))
    };
    reads(name)
        || name.split_once(' ').is_some_and(|(first, rest)| {
            IGNORED_ARTICLES
                .split(' ')
                .any(|article| article.eq_ignore_ascii_case(first))
                && reads(rest)
        })
}

/// Letters of a script written without spaces between its words.
fn is_unspaced(c: char) -> bool {
    matches!(c,
        '\u{0e00}'..='\u{0eff}' | '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}'
        | '\u{ac00}'..='\u{d7af}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{2fa1f}')
}

/// The FTS5 expressions of a search: rows holding every word, and those whose name starts with
/// them.
struct Match {
    all: String,
    start: String,
}

/// One word as FTS5 looks for it: its parts side by side, or the parts joined, each as a prefix.
fn word_match(word: &str) -> Option<String> {
    let nfc: String = word.nfc().collect();
    let parts: Vec<&str> = nfc
        .split(|c: char| !c.is_alphanumeric() && !is_combining_mark(c))
        .filter(|part| !part.is_empty())
        .collect();
    let mut forms: Vec<String> = Vec::new();
    if !parts.is_empty() {
        forms.push(format!("\"{}\"*", parts.join(" ")));
    }
    let joined = joined(word);
    if !joined.is_empty() && joined != spaced(word) || parts.iter().any(|part| has_mapped_letter(part)) {
        forms.push(format!("\"{joined}\"*"));
    }
    (!forms.is_empty()).then(|| format!("({})", forms.join(" OR ")))
}

fn has_mapped_letter(text: &str) -> bool {
    text.chars().any(|c| {
        c.is_alphanumeric()
            && JOINED_LETTERS
                .iter()
                .any(|(from, _)| from.chars().eq(std::iter::once(c)))
    })
}

impl Match {
    /// None for text FTS5 cannot look for.
    fn of(text: &str, name: &str) -> Option<Match> {
        if text.chars().any(is_unspaced) {
            return None;
        }
        let words: Vec<String> = text.split_whitespace().filter_map(word_match).collect();
        if words.is_empty() {
            return None;
        }
        let mut starts = vec![spaced(text), joined(text)];
        starts.dedup();
        starts.retain(|start| !start.is_empty());
        let forms: Vec<String> = starts
            .iter()
            .flat_map(|start| {
                std::iter::once(format!("^\"{start}\"*")).chain(
                    IGNORED_ARTICLES
                        .split(' ')
                        .map(move |article| format!("^\"{article} {start}\"*")),
                )
            })
            .collect();
        Some(Match {
            all: words.join(" AND "),
            start: format!("{{{name} joined}} : ({})", forms.join(" OR ")),
        })
    }
}

/// `<column>` held to the libraries of `scope`, or nothing when it sees all there are.
fn lib_filter(conn: &Connection, scope: &LibraryScope, column: &str) -> rusqlite::Result<String> {
    let LibraryScope::Only(ids) = scope else {
        return Ok(String::new());
    };
    let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let other: bool = conn.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM library WHERE lib NOT IN ({list}))"),
        [],
        |row| row.get(0),
    )?;
    Ok(if other {
        format!(" AND {column} IN ({list})")
    } else {
        String::new()
    })
}

/// `key` held to rows the scope may see. An artist is in every library it has a song in.
fn scope_filter(
    conn: &Connection,
    wanted: Wanted,
    scope: &LibraryScope,
    lib: &str,
    key: &str,
) -> rusqlite::Result<String> {
    if wanted != Wanted::Artist {
        return lib_filter(conn, scope, lib);
    }
    let held = lib_filter(conn, scope, "s.lib")?;
    Ok(if held.is_empty() {
        held
    } else {
        format!(
            " AND EXISTS (SELECT 1 FROM song_artist sa JOIN song s ON s.sk = sa.sk
                 WHERE sa.rk = {key} AND s.rel_path IS NOT NULL AND s.outside_root = 0{held})"
        )
    })
}

/// The keys of one page of what `text` finds, best first.
pub(super) fn find(
    conn: &Connection,
    wanted: Wanted,
    text: &str,
    scope: &LibraryScope,
    limit: i64,
    offset: i64,
) -> rusqlite::Result<Vec<i64>> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let table = wanted.table();
    let filled = search_is_filled(conn)?;
    if filled
        && let Some(matched) = Match::of(text, table.names[0])
        && any_match(conn, &table, &matched.all)?
    {
        return ranked(conn, wanted, &table, text, &matched, scope, (limit, offset));
    }
    contained(conn, wanted, &table, text, filled, scope, (limit, offset))
}

fn any_match(conn: &Connection, table: &Table, all: &str) -> rusqlite::Result<bool> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT 1 FROM {0}_fts WHERE {0}_fts MATCH ?1 LIMIT 1",
            table.name
        ))?
        .query_row([all], |_| Ok(()))
        .optional()?
        .is_some())
}

/// The rows whose own name is what was asked for.
fn exact(conn: &Connection, table: &Table, text: &str, start: &str) -> rusqlite::Result<Vec<i64>> {
    let longest = i64::try_from(text.chars().count())
        .unwrap_or(i64::MAX / 4)
        .saturating_mul(2)
        + 8;
    let rows: Vec<(i64, String)> = conn
        .prepare_cached(&format!(
            "SELECT rowid, {1} FROM {0}_fts WHERE {0}_fts MATCH ?1 AND length({1}) <= ?2",
            table.name, table.names[0]
        ))?
        .query_map(params![start, longest], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows
        .into_iter()
        .filter(|(_, name)| same_name(name, text))
        .map(|(key, _)| key)
        .collect())
}

/// One page of the names that start with the words, then of every other row holding them. The
/// rest is ranked only when a page reaches it, so a letter or two stay quick in a large library.
fn ranked(
    conn: &Connection,
    wanted: Wanted,
    table: &Table,
    text: &str,
    matched: &Match,
    scope: &LibraryScope,
    (limit, offset): (i64, i64),
) -> rusqlite::Result<Vec<i64>> {
    let exact = exact(conn, table, text, &matched.start)?;
    let fts = format!("{}_fts", table.name);
    let held = scope_filter(
        conn,
        wanted,
        scope,
        &format!("{fts}.lib"),
        &format!("{fts}.rowid"),
    )?;
    let exact = serde_json::to_string(&exact).unwrap_or_else(|_| "[]".to_string());
    let best_of = |words: &str, limit: i64, offset: i64| -> rusqlite::Result<Vec<i64>> {
        conn.prepare_cached(&format!(
            "SELECT {fts}.rowid FROM {fts} WHERE {fts} MATCH ?1{held}
             ORDER BY {fts}.rowid IN (SELECT value FROM json_each(?2)) DESC,
                      bm25({fts}, {}), {fts}.rowid
             LIMIT ?3 OFFSET ?4",
            table.weights
        ))?
        .query_map(params![words, exact, limit, offset], |row| row.get(0))?
        .collect()
    };
    let starting = format!("({}) AND ({})", matched.start, matched.all);
    let mut keys = best_of(&starting, limit, offset)?;
    let left = limit - i64::try_from(keys.len()).unwrap_or(limit);
    if left > 0 {
        let before: i64 = conn
            .prepare_cached(&format!("SELECT COUNT(*) FROM {fts} WHERE {fts} MATCH ?1{held}"))?
            .query_row([&starting], |row| row.get(0))?;
        let rest = format!("({}) NOT ({})", matched.all, matched.start);
        keys.extend(best_of(&rest, left, (offset - before).max(0))?);
    }
    Ok(keys)
}

/// Rows whose names hold every word anywhere, read from the search table once it is filled.
fn contained(
    conn: &Connection,
    wanted: Wanted,
    table: &Table,
    text: &str,
    filled: bool,
    scope: &LibraryScope,
    (limit, offset): (i64, i64),
) -> rusqlite::Result<Vec<i64>> {
    let names = table.names.join(" || ' ' || ");
    let (from, key, hay, present) = if filled {
        (
            format!("{}_fts", table.name),
            "rowid",
            format!("{names} || ' ' || extra || ' ' || joined"),
            "1 = 1",
        )
    } else {
        (
            table.name.to_string(),
            table.key,
            format!("{names} || ' ' || {}", table.sort_names),
            table.present,
        )
    };
    let held = scope_filter(
        conn,
        wanted,
        scope,
        &format!("{from}.lib"),
        &format!("{from}.{key}"),
    )?;
    let mut binds: Vec<Value> = vec![
        Value::Text(text.to_lowercase()),
        Value::Integer(limit),
        Value::Integer(offset),
    ];
    let mut words = String::new();
    for word in text.split_whitespace() {
        binds.push(Value::Text(like_contains(word)));
        words.push_str(&format!(" AND {hay} LIKE ?{} ESCAPE '\\'", binds.len()));
    }
    let name = table.names[0];
    let sql = format!(
        "SELECT {from}.{key} FROM {from} WHERE {present}{words}{held}
         ORDER BY lower({name}) = ?1 DESC, instr(lower({name}), ?1) = 1 DESC, lower({name}), {from}.{key}
         LIMIT ?2 OFFSET ?3"
    );
    conn.prepare(&sql)?
        .query_map(params_from_iter(binds), |row| row.get(0))?
        .collect()
}

/// A condition on `key`, the key of a `wanted` row, and its values: the row is one `text` finds,
/// as [`find`] finds it. `hay` is the row's names, read while the search tables are not whole.
pub(crate) fn condition(wanted: Wanted, key: &str, hay: &str, text: &str) -> (String, Vec<Value>) {
    let table = wanted.table();
    let mut words: Vec<String> = Vec::new();
    let mut like_binds: Vec<Value> = Vec::new();
    for word in text.split_whitespace() {
        words.push(format!("{hay} LIKE ? ESCAPE '\\'"));
        like_binds.push(Value::Text(like_contains(word)));
    }
    let inside = if words.is_empty() {
        "1 = 1".to_string()
    } else {
        words.join(" AND ")
    };
    let Some(matched) = Match::of(text, table.names[0]) else {
        return (format!("({inside})"), like_binds);
    };
    let fts = format!("{}_fts", table.name);
    let mut binds = vec![Value::Text(matched.all.clone()), Value::Text(matched.all)];
    binds.extend(like_binds);
    (
        format!(
            "CASE WHEN EXISTS (SELECT 1 FROM meta WHERE key = '{}')
                   AND EXISTS (SELECT 1 FROM {fts} WHERE {fts} MATCH ?)
                  THEN {key} IN (SELECT rowid FROM {fts} WHERE {fts} MATCH ?)
                  ELSE {inside} END",
            crate::services::own_library::schema::SEARCH_FILLED
        ),
        binds,
    )
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
