//! Compiles rules to one SQL filter over `library.db`, and the sort keys a list is walked by.
//! Every value is bound as a parameter; column names, directions and the random seed come
//! from this file's own tables.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use rusqlite::types::Value as SqlValue;
use serde_json::Value;

use crate::services::accounts::Principal;
use crate::services::library_server::query::LibraryScope;
use crate::services::user_data::rule_fns::IdSets;
use crate::services::user_data::{AnnColumn, ItemType};

use super::rules::{
    self, Field, FieldClass, Group, MatchMode, Node, Op, Rule, RuleError, Rules, SortKey, words,
};

/// A day in milliseconds.
const DAY_MS: i64 = 86_400_000;

/// Songs a list shows unless its rules ask for missing ones: on disk, inside a library root.
const PRESENT: &str = "s.missing_since IS NULL AND s.outside_root = 0 AND s.rel_path IS NOT NULL";

/// A song's genre names from its genre rows, when they are not empty.
const GENRE_ROWS: &str =
    "SELECT 1 FROM song_genre sg JOIN genre g ON g.gk = sg.gk WHERE sg.sk = s.sk AND g.name <> ''";

const GENRE_MATCH_SKS: &str =
    "SELECT sg.sk FROM genre g CROSS JOIN song_genre sg ON sg.gk = g.gk WHERE g.name <> ''";

/// A song's cover: embedded art or an image in its folder.
const HAS_COVER: &str = "(s.has_cover_art = 1 OR EXISTS (SELECT 1 FROM folder f \
     WHERE f.fk = s.folder_fk AND json_array_length(f.images) > 0))";

/// The explicit mark as `explicit`, `clean` or `''`.
const EXPLICIT: &str = "(CASE lower(trim(s.explicit_status)) WHEN 'e' THEN 'explicit' \
     WHEN 'explicit' THEN 'explicit' WHEN 'c' THEN 'clean' WHEN 'clean' THEN 'clean' ELSE '' END)";

/// Which rows a list shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ListKind {
    Song,
    Album,
    Artist,
}

impl ListKind {
    pub fn item_type(self) -> ItemType {
        match self {
            ListKind::Song => ItemType::Song,
            ListKind::Album => ItemType::Album,
            ListKind::Artist => ItemType::Artist,
        }
    }

    /// The item type name `octo_ann` reads.
    fn ann_kind(self) -> &'static str {
        match self {
            ListKind::Song => "song",
            ListKind::Album => "album",
            ListKind::Artist => "artist",
        }
    }

    /// The table a list walks, with its alias.
    pub fn walk_table(self) -> &'static str {
        match self {
            ListKind::Song => "song s",
            ListKind::Album => "album a",
            ListKind::Artist => "artist r",
        }
    }

    /// The tables the filter reads, with their aliases.
    pub fn from_sql(self) -> &'static str {
        match self {
            ListKind::Song => "song s LEFT JOIN album a ON a.ak = s.album_fk",
            ListKind::Album => "album a",
            ListKind::Artist => "artist r",
        }
    }

    /// The row key of the walked table.
    pub fn row_expr(self) -> &'static str {
        match self {
            ListKind::Song => "s.sk",
            ListKind::Album => "a.ak",
            ListKind::Artist => "r.rk",
        }
    }

    /// The public id of the walked table.
    pub fn id_expr(self) -> &'static str {
        match self {
            ListKind::Song => "s.id",
            ListKind::Album => "a.id",
            ListKind::Artist => "r.id",
        }
    }

    fn sort_words(self) -> &'static str {
        match self {
            ListKind::Song => words::SORT_SONGS,
            ListKind::Album => words::SORT_ALBUMS,
            ListKind::Artist => words::SORT_ARTISTS,
        }
    }

    fn default_sort(self) -> Field {
        match self {
            ListKind::Song => Field::Title,
            ListKind::Album => Field::Album,
            ListKind::Artist => Field::Artist,
        }
    }
}

/// SQL text with `?` parameters and their values, in order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sql {
    pub text: String,
    pub params: Vec<SqlValue>,
}

impl Sql {
    pub fn push(&mut self, text: &str) {
        self.text.push_str(text);
    }

    pub fn bind(&mut self, value: impl Into<SqlValue>) {
        self.text.push('?');
        self.params.push(value.into());
    }

    pub fn append(&mut self, other: &Sql) {
        self.text.push_str(&other.text);
        self.params.extend(other.params.iter().cloned());
    }
}

/// What the caller may see: libraries, the kid clause, and the admin-only fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SqlScope {
    /// `None`: every library.
    pub libs: Option<Vec<i64>>,
    pub clean_only: bool,
    pub unrated_is_explicit: bool,
    pub admin: bool,
    pub with_missing: bool,
}

impl SqlScope {
    /// Everything, as Octo's own workers see the library.
    pub fn everything() -> SqlScope {
        SqlScope {
            libs: None,
            clean_only: false,
            unrated_is_explicit: false,
            admin: true,
            with_missing: true,
        }
    }

    /// A saved smart playlist's own view: every library, no kid clause, nothing admin-only.
    pub fn saved() -> SqlScope {
        SqlScope {
            libs: None,
            clean_only: false,
            unrated_is_explicit: false,
            admin: false,
            with_missing: false,
        }
    }

    /// A caller's view: the libraries their scope allows, the kid clause the caller's family
    /// settings ask for (`explicit_filter_for`), admin fields for admins.
    pub fn for_principal(
        principal: &Principal,
        scope: &LibraryScope,
        clean_only: bool,
        unrated_is_explicit: bool,
    ) -> SqlScope {
        let admin = principal.is_admin();
        SqlScope {
            libs: match scope {
                LibraryScope::All => None,
                LibraryScope::Only(ids) => Some(ids.clone()),
            },
            clean_only,
            unrated_is_explicit,
            admin,
            with_missing: admin,
        }
    }
}

/// The songs each playlist a rule names holds, read before compiling: manual playlists by
/// their entries, smart ones by their own rules one level deep.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistBindings {
    pub manual: HashMap<String, Vec<String>>,
    pub smart: HashMap<String, Vec<String>>,
    /// Every rated song's average rating over everyone, in hundredths, read before compiling
    /// when a rule compares `averagerating`.
    pub average_ratings: Option<Arc<HashMap<String, i64>>>,
}

impl PlaylistBindings {
    fn ids(&self, id: &str) -> Option<&Vec<String>> {
        self.manual.get(id).or_else(|| self.smart.get(id))
    }
}

/// One sort key as SQL over the walked table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyExpr {
    pub sql: String,
    pub desc: bool,
    /// Set when the key reads an annotation column.
    pub ann: Option<AnnColumn>,
}

/// A rule set compiled for one list.
#[derive(Debug, Clone)]
pub struct Compiled {
    pub kind: ListKind,
    /// Holds for a row of `kind.from_sql()` that the list shows.
    pub filter: Sql,
    /// At least one key; ties after all of them break by id.
    pub keys: Vec<KeyExpr>,
    /// The id tie-break runs descending when the first key does.
    pub id_desc: bool,
    pub sets: Arc<IdSets>,
    pub uses_annotations: bool,
    pub uses_playlists: bool,
    pub seed: u32,
    /// Stands for what the filter matches (not its order), for the count cache.
    pub fingerprint: String,
}

/// What to compile.
pub struct CompileInput<'a> {
    pub kind: ListKind,
    pub rules: &'a Rules,
    /// Overrides the rules' own sort when not empty.
    pub sort: &'a [SortKey],
    pub scope: &'a SqlScope,
    pub owner: &'a str,
    pub now_ms: i64,
    pub playlists: &'a PlaylistBindings,
    /// Orders a random sort; a cursor keeps it so later pages follow the same order.
    pub seed: u32,
}

/// Compiles rules for one list. Refuses missing or trashed rules outside an admin's view, an
/// unreadable or path rule for anyone but an admin, a sort the list cannot use, and a playlist
/// that was not bound.
pub fn compile(input: &CompileInput<'_>) -> Result<Compiled, RuleError> {
    let rules = input.rules;
    let hidden = rules.uses_field(&|field| matches!(field, Field::Missing | Field::Trashed));
    if hidden && !input.scope.with_missing {
        return Err(RuleError::new(words::MISSING_ADMIN));
    }
    if rules.uses_field(&|field| *field == Field::ReadError) && !input.scope.admin {
        return Err(RuleError::new(words::MISSING_ADMIN));
    }
    if rules.uses_field(&|field| *field == Field::Path) && !input.scope.admin {
        return Err(RuleError::new(words::PATH_ADMIN));
    }
    let mut builder = Builder {
        kind: input.kind,
        now_ms: input.now_ms,
        playlists: input.playlists,
        set_ids: Vec::new(),
        sets: Vec::new(),
    };
    let mut song = Sql::default();
    song.push(if hidden { "s.outside_root = 0" } else { PRESENT });
    match &input.scope.libs {
        None => {}
        Some(libs) if libs.is_empty() => song.push(" AND 0 = 1"),
        Some(libs) => {
            song.push(" AND s.lib IN (");
            for (index, lib) in libs.iter().enumerate() {
                if index > 0 {
                    song.push(", ");
                }
                song.bind(*lib);
            }
            song.push(")");
        }
    }
    song.push(clean_clause(input.scope));
    song.push(" AND ");
    builder.group(&rules.top, &mut song)?;
    let filter = match input.kind {
        ListKind::Song => song,
        ListKind::Album => wrap("EXISTS (SELECT 1 FROM song s WHERE s.album_fk = a.ak AND ", song),
        ListKind::Artist => wrap(
            "EXISTS (SELECT 1 FROM song_artist sa JOIN song s ON s.sk = sa.sk \
             LEFT JOIN album a ON a.ak = s.album_fk \
             WHERE sa.rk = r.rk AND sa.role IN ('albumartist', 'artist') AND ",
            song,
        ),
    };
    let sort = if input.sort.is_empty() {
        &rules.sort[..]
    } else {
        input.sort
    };
    let keys = sort_keys(input.kind, sort, input.seed)?;
    let id_desc = keys.first().is_some_and(|key| key.desc);
    let uses_annotations = rules.uses_field(&Field::uses_annotations)
        || keys.iter().any(|key| key.ann.is_some())
        || sort.iter().any(|key| key.field.uses_annotations());
    let uses_playlists = !builder.set_ids.is_empty();
    let sets = IdSets { sets: builder.sets };
    let fingerprint = fingerprint(input, &sets);
    Ok(Compiled {
        kind: input.kind,
        filter,
        keys,
        id_desc,
        sets: Arc::new(sets),
        uses_annotations,
        uses_playlists,
        seed: input.seed,
        fingerprint,
    })
}

/// The kid clause over the song row `s`: `""` unless the scope keeps a kid to clean songs. An
/// album or artist shows a kid when one of its songs passes it.
pub fn clean_clause(scope: &SqlScope) -> &'static str {
    match (scope.clean_only, scope.unrated_is_explicit) {
        (false, _) => "",
        (true, true) => " AND lower(trim(s.explicit_status)) IN ('c', 'clean')",
        (true, false) => " AND lower(trim(s.explicit_status)) NOT IN ('e', 'explicit')",
    }
}

fn wrap(prefix: &str, inner: Sql) -> Sql {
    Sql {
        text: format!("{prefix}{})", inner.text),
        params: inner.params,
    }
}

fn fingerprint(input: &CompileInput<'_>, sets: &IdSets) -> String {
    let mut digest = DefaultHasher::new();
    for set in &sets.sets {
        let mut ids: Vec<&String> = set.iter().collect();
        ids.sort();
        ids.hash(&mut digest);
    }
    format!(
        "{:?}|{}|{}|{:?}|{:016x}",
        input.kind,
        input.owner.trim().to_ascii_lowercase(),
        rules::group_value(&input.rules.top),
        input.scope,
        digest.finish()
    )
}

struct Builder<'a> {
    /// The list's kind: an artist list reads `artistloved` and `artistrating` of its own row.
    kind: ListKind,
    now_ms: i64,
    playlists: &'a PlaylistBindings,
    set_ids: Vec<String>,
    sets: Vec<HashSet<String>>,
}

impl Builder<'_> {
    fn group(&mut self, group: &Group, out: &mut Sql) -> Result<(), RuleError> {
        if group.rules.is_empty() {
            out.push("1");
            return Ok(());
        }
        let joiner = match group.match_mode {
            MatchMode::All => " AND ",
            MatchMode::Any => " OR ",
        };
        out.push("(");
        for (index, node) in group.rules.iter().enumerate() {
            if index > 0 {
                out.push(joiner);
            }
            match node {
                Node::Rule(rule) => self.rule(rule, out)?,
                Node::Group(inner) => self.group(inner, out)?,
            }
        }
        out.push(")");
        Ok(())
    }

    /// One rule, in parentheses. A comparison the field does not take, or a value that does
    /// not read, matches nothing, as the first evaluator did.
    fn rule(&mut self, rule: &Rule, out: &mut Sql) -> Result<(), RuleError> {
        out.push("(");
        if !rule.field.allows(rule.op) {
            out.push("0");
        } else {
            match &rule.field {
                Field::Artist => artist_rule(rule.op, &rule.value, out),
                Field::Genre => genre_rule(rule.op, &rule.value, out),
                Field::Tag(name) => tag_rule(name, rule.op, &rule.value, out),
                Field::Role(name) => role_rule(name, rule.op, &rule.value, out),
                Field::Playlist => self.playlist_rule(rule, out)?,
                Field::AverageRating => self.average_rule(rule, out),
                field => match field.class() {
                    FieldClass::Text => match text_column(field) {
                        Some(column) => text_op(column, rule.op, &fold_value(&rule.value), out),
                        None => out.push("0"),
                    },
                    FieldClass::Number => number_rule(self.kind, field, rule.op, &rule.value, out),
                    FieldClass::Bool => bool_rule(self.kind, field, rule.op, &rule.value, out),
                    FieldClass::Time => self.time_rule(field, rule.op, &rule.value, out),
                    FieldClass::Date => date_rule(date_column(field), rule.op, &rule.value, out),
                    FieldClass::Enum => enum_rule(rule.op, &rule.value, out),
                    FieldClass::MultiText | FieldClass::Playlist | FieldClass::SortOnly => out.push("0"),
                },
            }
        }
        out.push(")");
        Ok(())
    }

    fn playlist_rule(&mut self, rule: &Rule, out: &mut Sql) -> Result<(), RuleError> {
        let id = rules::value_text(&rule.value).trim().to_string();
        let Some(ids) = self.playlists.ids(&id) else {
            return Err(RuleError::new(words::PLAYLIST_REFUSED));
        };
        let index = match self.set_ids.iter().position(|known| *known == id) {
            Some(index) => index,
            None => {
                self.sets.push(ids.iter().cloned().collect());
                self.set_ids.push(id);
                self.sets.len() - 1
            }
        };
        out.push("octo_in_set(");
        out.bind(i64::try_from(index).unwrap_or(i64::MAX));
        out.push(if rule.op == Op::InPlaylist {
            ", s.id) = 1"
        } else {
            ", s.id) = 0"
        });
        Ok(())
    }

    /// `averagerating` holds for the songs whose average (0 when nobody rated them) passes the
    /// comparison: bound as the set of rated songs that pass it, or, when an unrated song passes
    /// it too, as the set of rated songs that fail it.
    fn average_rule(&mut self, rule: &Rule, out: &mut Sql) {
        let empty = HashMap::new();
        let averages = self.playlists.average_ratings.as_deref().unwrap_or(&empty);
        let wanted = |value: &Value| rules::value_as_f64(value);
        let holds: Box<dyn Fn(f64) -> bool> = match rule.op {
            Op::IsPresent => Box::new(|avg| avg != 0.0),
            Op::IsMissing => Box::new(|avg| avg == 0.0),
            Op::Between => match rules::between_of(&rule.value)
                .and_then(|(low, high)| Some((wanted(low)?, wanted(high)?)))
            {
                Some((low, high)) => {
                    let (low, high) = if low <= high { (low, high) } else { (high, low) };
                    Box::new(move |avg| low <= avg && avg <= high)
                }
                None => {
                    out.push("0");
                    return;
                }
            },
            op => match wanted(&rule.value) {
                Some(bound) => match op {
                    Op::Is => Box::new(move |avg| avg == bound),
                    Op::IsNot => Box::new(move |avg| avg != bound),
                    Op::Gt => Box::new(move |avg| avg > bound),
                    Op::Gte => Box::new(move |avg| avg >= bound),
                    Op::Lt => Box::new(move |avg| avg < bound),
                    Op::Lte => Box::new(move |avg| avg <= bound),
                    _ => {
                        out.push("0");
                        return;
                    }
                },
                None => {
                    out.push("0");
                    return;
                }
            },
        };
        let unrated_holds = holds(0.0);
        let ids: HashSet<String> = averages
            .iter()
            .filter(|(_, hundredths)| holds(**hundredths as f64 / 100.0) != unrated_holds)
            .map(|(id, _)| id.clone())
            .collect();
        let index = self.sets.len();
        self.sets.push(ids);
        self.set_ids.push(format!("averagerating:{index}"));
        out.push("octo_in_set(");
        out.bind(i64::try_from(index).unwrap_or(i64::MAX));
        out.push(if unrated_holds {
            ", s.id) = 0"
        } else {
            ", s.id) = 1"
        });
    }

    fn time_rule(&self, field: &Field, op: Op, value: &Value, out: &mut Sql) {
        if let Some(column) = self.ann_time_column(field) {
            self.played_rule(column, op, value, out);
            return;
        }
        let column = match field {
            Field::AlbumAdded => "COALESCE(a.created_utc, 0)",
            Field::DateModified => "s.updated_utc",
            Field::AlbumDateModified => "COALESCE(a.updated_utc, 0)",
            _ => "s.created_utc",
        };
        let ms = |date: NaiveDate| {
            date.and_hms_opt(0, 0, 0)
                .map(|time| time.and_utc().timestamp_millis())
        };
        let bound = match op {
            Op::Before => rules::date_of(value)
                .and_then(ms)
                .map(|start| vec![(" < ", start)]),
            Op::After => rules::date_of(value)
                .and_then(|date| date.succ_opt())
                .and_then(ms)
                .map(|start| vec![(" >= ", start)]),
            Op::Between => date_range(value)
                .and_then(|(low, high)| Some(vec![(" >= ", ms(low)?), (" < ", ms(high.succ_opt()?)?)])),
            Op::InTheLast => rules::days_of(value).map(|days| vec![(" >= ", self.now_ms - days * DAY_MS)]),
            Op::NotInTheLast => rules::days_of(value).map(|days| vec![(" < ", self.now_ms - days * DAY_MS)]),
            Op::IsPresent => Some(vec![(" > ", 0)]),
            Op::IsMissing => Some(vec![(" = ", 0)]),
            _ => None,
        };
        match bound {
            Some(parts) => {
                for (index, (cmp, at)) in parts.into_iter().enumerate() {
                    if index > 0 {
                        out.push(" AND ");
                    }
                    out.push(column);
                    out.push(cmp);
                    out.bind(at);
                }
            }
            None => out.push("0"),
        }
    }

    /// The annotation time a field reads (last played, the time of a star), as `octo_ann` text.
    fn ann_time_column(&self, field: &Field) -> Option<String> {
        let album = "COALESCE(a.id, s.album_id)";
        let artist = match self.kind {
            ListKind::Artist => "r.id",
            _ => "s.artist_id",
        };
        Some(match field {
            Field::LastPlayed => "octo_ann('song', s.id, 'last_played_utc')".to_string(),
            Field::DateLoved => "octo_ann('song', s.id, 'starred_utc')".to_string(),
            Field::AlbumLastPlayed => format!("octo_ann('album', {album}, 'last_played_utc')"),
            Field::AlbumDateLoved => format!("octo_ann('album', {album}, 'starred_utc')"),
            Field::ArtistLastPlayed => format!("octo_ann('artist', {artist}, 'last_played_utc')"),
            Field::ArtistDateLoved => format!("octo_ann('artist', {artist}, 'starred_utc')"),
            Field::DateRated => "octo_ann('song', s.id, 'rated_utc')".to_string(),
            Field::AlbumDateRated => format!("octo_ann('album', {album}, 'rated_utc')"),
            Field::ArtistDateRated => format!("octo_ann('artist', {artist}, 'rated_utc')"),
            _ => return None,
        })
    }

    /// An annotation time is text (`2024-05-31T10:00:00Z`); cutoffs compare as text in the same
    /// shape. Never played (or never starred) counts as not in the last days.
    fn played_rule(&self, column: String, op: Op, value: &Value, out: &mut Sql) {
        let column = column.as_str();
        let day = |date: NaiveDate| format!("{}T00:00:00", date.format("%Y-%m-%d"));
        let ago = |days: i64| {
            DateTime::<Utc>::from_timestamp_millis(self.now_ms - days * DAY_MS)
                .map(|at| at.format("%Y-%m-%dT%H:%M:%S").to_string())
        };
        match op {
            Op::Before => match rules::date_of(value) {
                Some(date) => {
                    out.push("COALESCE(");
                    out.push(column);
                    out.push(", '') <> '' AND ");
                    out.push(column);
                    out.push(" < ");
                    out.bind(day(date));
                }
                None => out.push("0"),
            },
            Op::After => match rules::date_of(value).and_then(|date| date.succ_opt()) {
                Some(next) => {
                    out.push(column);
                    out.push(" >= ");
                    out.bind(day(next));
                }
                None => out.push("0"),
            },
            Op::Between => match date_range(value).and_then(|(low, high)| Some((low, high.succ_opt()?))) {
                Some((low, after)) => {
                    out.push(column);
                    out.push(" >= ");
                    out.bind(day(low));
                    out.push(" AND ");
                    out.push(column);
                    out.push(" < ");
                    out.bind(day(after));
                }
                None => out.push("0"),
            },
            Op::InTheLast => match rules::days_of(value).and_then(ago) {
                Some(cutoff) => {
                    out.push(column);
                    out.push(" >= ");
                    out.bind(cutoff);
                }
                None => out.push("0"),
            },
            Op::NotInTheLast => match rules::days_of(value).and_then(ago) {
                Some(cutoff) => {
                    out.push("COALESCE(");
                    out.push(column);
                    out.push(", '') = '' OR ");
                    out.push(column);
                    out.push(" < ");
                    out.bind(cutoff);
                }
                None => out.push("0"),
            },
            Op::IsPresent => {
                out.push("COALESCE(");
                out.push(column);
                out.push(", '') <> ''");
            }
            Op::IsMissing => {
                out.push("COALESCE(");
                out.push(column);
                out.push(", '') = ''");
            }
            _ => out.push("0"),
        }
    }
}

/// A rule value folded the way `octo_fold` folds a column: trimmed, then lower case.
fn fold_value(value: &Value) -> String {
    rules::value_text(value).trim().to_lowercase()
}

/// Whether a text comparison holds for `actual`, as the first evaluator decides it.
fn text_holds(op: Op, actual: &str, needle: &str) -> bool {
    let folded = actual.trim().to_lowercase();
    match op {
        Op::Is => folded == needle,
        Op::IsNot => folded != needle,
        Op::Contains => folded.contains(needle),
        Op::NotContains => !folded.contains(needle),
        Op::StartsWith => folded.starts_with(needle),
        Op::EndsWith => folded.ends_with(needle),
        Op::IsPresent => !folded.is_empty(),
        Op::IsMissing => folded.is_empty(),
        _ => false,
    }
}

/// One text comparison of a column with a folded needle. Substrings compare with `instr` and
/// `substr`, so `%`, `_` and `\` in a value are plain characters.
fn text_op(column: &str, op: Op, needle: &str, out: &mut Sql) {
    let folded = format!("octo_fold({column})");
    let chars = i64::try_from(needle.chars().count()).unwrap_or(i64::MAX);
    match op {
        Op::Is | Op::IsNot => {
            out.push(&folded);
            out.push(if op == Op::Is { " = " } else { " <> " });
            out.bind(needle.to_string());
        }
        Op::Contains | Op::StartsWith | Op::EndsWith if needle.is_empty() => out.push("1"),
        Op::NotContains if needle.is_empty() => out.push("0"),
        Op::Contains | Op::NotContains => {
            out.push("instr(");
            out.push(&folded);
            out.push(", ");
            out.bind(needle.to_string());
            out.push(if op == Op::Contains { ") > 0" } else { ") = 0" });
        }
        Op::StartsWith => {
            out.push("substr(");
            out.push(&folded);
            out.push(", 1, ");
            out.bind(chars);
            out.push(") = ");
            out.bind(needle.to_string());
        }
        Op::EndsWith => {
            out.push("substr(");
            out.push(&folded);
            out.push(", -");
            out.bind(chars);
            out.push(") = ");
            out.bind(needle.to_string());
        }
        Op::IsPresent => {
            out.push(&folded);
            out.push(" <> ''");
        }
        Op::IsMissing => {
            out.push(&folded);
            out.push(" = ''");
        }
        _ => out.push("0"),
    }
}

fn text_column(field: &Field) -> Option<&'static str> {
    Some(match field {
        Field::Title => "s.title",
        Field::AlbumArtist => "s.album_artist",
        Field::Album => "s.album",
        Field::Suffix => "s.suffix",
        Field::Comment => "s.comment",
        Field::Mbid => "s.mbz_recording_id",
        Field::Path => "CAST(COALESCE(s.rel_path, s.last_rel_path) AS TEXT)",
        Field::SortTitle => "s.sort_title",
        Field::SortAlbum => "s.sort_album_name",
        Field::SortArtist => "s.sort_artist_name",
        Field::SortAlbumArtist => "s.sort_album_artist_name",
        Field::AlbumComment => "s.mbz_album_comment",
        Field::CatalogNumber => "s.catalog_num",
        Field::DiscSubtitle => "s.disc_subtitle",
        Field::Lyrics => LYRICS_TEXT,
        Field::Codec => "s.codec",
        Field::MbzAlbumId => "s.mbz_album_id",
        Field::MbzAlbumArtistId => "s.mbz_album_artist_id",
        Field::MbzArtistId => "s.mbz_artist_id",
        Field::MbzReleaseTrackId => "s.mbz_release_track_id",
        Field::MbzReleaseGroupId => "s.mbz_release_group_id",
        _ => return None,
    })
}

/// The text date column a date field compares: `2024`, `2024-05` or `2024-05-31`.
fn date_column(field: &Field) -> &'static str {
    match field {
        Field::OriginalDate => "s.original_date",
        Field::ReleaseDate => "s.release_date",
        _ => "s.date",
    }
}

/// Role candidates: the names of the artists the song credits in the role; with none, one empty
/// name. A positive comparison holds for any name, a negative one for every name.
fn role_rule(role: &str, op: Op, value: &Value, out: &mut Sql) {
    let needle = fold_value(value);
    let names = |out: &mut Sql| {
        out.push(
            "SELECT 1 FROM song_artist sa JOIN artist ar ON ar.rk = sa.rk WHERE sa.sk = s.sk AND sa.role = ",
        );
        out.bind(role.to_string());
        out.push(" AND ");
    };
    match op {
        Op::IsPresent | Op::IsMissing => {
            out.push(if op == Op::IsMissing {
                "NOT EXISTS ("
            } else {
                "EXISTS ("
            });
            names(out);
            out.push("octo_fold(ar.name) <> '')");
        }
        op if op.is_negative() => {
            out.push("NOT EXISTS (");
            names(out);
            out.push("NOT (");
            text_op("ar.name", op, &needle, out);
            out.push("))");
            if !text_holds(op, "", &needle) {
                out.push(" AND EXISTS (");
                names(out);
                out.push("ar.name <> '')");
            }
        }
        op => {
            out.push("EXISTS (");
            names(out);
            text_op("ar.name", op, &needle, out);
            out.push(")");
            if text_holds(op, "", &needle) {
                out.push(" OR NOT EXISTS (");
                names(out);
                out.push("ar.name <> '')");
            }
        }
    }
}

/// Artist candidates: the artist, and the album artist when it is set and differs from the
/// artist (ASCII case ignored). A positive comparison holds for any candidate, a negative one
/// for every candidate.
fn artist_rule(op: Op, value: &Value, out: &mut Sql) {
    let needle = fold_value(value);
    let second = "s.album_artist <> '' AND lower(s.album_artist) <> lower(s.artist)";
    match op {
        Op::IsPresent | Op::IsMissing => {
            if op == Op::IsMissing {
                out.push("NOT ");
            }
            out.push("(octo_fold(s.artist) <> '' OR (");
            out.push(second);
            out.push(" AND octo_fold(s.album_artist) <> ''))");
        }
        op if op.is_negative() => {
            text_op("s.artist", op, &needle, out);
            out.push(" AND (NOT (");
            out.push(second);
            out.push(") OR ");
            text_op("s.album_artist", op, &needle, out);
            out.push(")");
        }
        op => {
            text_op("s.artist", op, &needle, out);
            out.push(" OR (");
            out.push(second);
            out.push(" AND ");
            text_op("s.album_artist", op, &needle, out);
            out.push(")");
        }
    }
}

/// Genre candidates: the genre column when set, each genre row; with neither, one empty genre.
fn genre_rule(op: Op, value: &Value, out: &mut Sql) {
    let needle = fold_value(value);
    let none = format!("(s.genre = '' AND NOT EXISTS ({GENRE_ROWS}))");
    match op {
        Op::IsPresent | Op::IsMissing => {
            if op == Op::IsMissing {
                out.push("NOT ");
            }
            out.push("(octo_fold(s.genre) <> '' OR EXISTS (");
            out.push(GENRE_ROWS);
            out.push(" AND octo_fold(g.name) <> ''))");
        }
        op if op.is_negative() => {
            out.push("(s.genre = '' OR ");
            text_op("s.genre", op, &needle, out);
            out.push(") AND s.sk NOT IN (");
            out.push(GENRE_MATCH_SKS);
            out.push(" AND NOT (");
            text_op("g.name", op, &needle, out);
            out.push("))");
            if !text_holds(op, "", &needle) {
                out.push(" AND NOT ");
                out.push(&none);
            }
        }
        op => {
            out.push("(s.genre <> '' AND ");
            text_op("s.genre", op, &needle, out);
            out.push(") OR s.sk IN (");
            out.push(GENRE_MATCH_SKS);
            out.push(" AND ");
            text_op("g.name", op, &needle, out);
            out.push(")");
            if text_holds(op, "", &needle) {
                out.push(" OR ");
                out.push(&none);
            }
        }
    }
}

/// Tag candidates: the values of `s.tags` under the name; with none, one empty value.
fn tag_rule(name: &str, op: Op, value: &Value, out: &mut Sql) {
    let needle = fold_value(value);
    let path = format!("$.\"{name}\"");
    let values = |out: &mut Sql| {
        out.push("SELECT 1 FROM json_each(s.tags, ");
        out.bind(path.clone());
        out.push(") j WHERE ");
    };
    match op {
        Op::IsPresent | Op::IsMissing => {
            out.push(if op == Op::IsMissing {
                "NOT EXISTS ("
            } else {
                "EXISTS ("
            });
            values(out);
            out.push("octo_fold(j.value) <> '')");
        }
        op if op.is_negative() => {
            out.push("NOT EXISTS (");
            values(out);
            out.push("NOT (");
            text_op("j.value", op, &needle, out);
            out.push("))");
            if !text_holds(op, "", &needle) {
                out.push(" AND EXISTS (");
                values(out);
                out.push("j.value <> '')");
            }
        }
        op => {
            out.push("EXISTS (");
            values(out);
            text_op("j.value", op, &needle, out);
            out.push(")");
            if text_holds(op, "", &needle) {
                out.push(" OR NOT EXISTS (");
                values(out);
                out.push("j.value <> '')");
            }
        }
    }
}

/// `artistrating` and `artistloved` read an artist list's own row (`r`, in scope inside the
/// `EXISTS` the filter is wrapped in), else the song's artist.
fn artist_ann(kind: ListKind, column: &str) -> &'static str {
    match (kind, column) {
        (ListKind::Artist, "rating") => "octo_ann('artist', r.id, 'rating')",
        (ListKind::Artist, _) => "octo_ann('artist', r.id, 'starred')",
        (_, "rating") => "octo_ann('artist', s.artist_id, 'rating')",
        (_, _) => "octo_ann('artist', s.artist_id, 'starred')",
    }
}

fn number_column(kind: ListKind, field: &Field) -> Option<&'static str> {
    if *field == Field::ArtistRating {
        return Some(artist_ann(kind, "rating"));
    }
    Some(match field {
        Field::Year => "s.year",
        Field::BitRate => "s.bit_rate",
        Field::SampleRate => "s.sample_rate",
        Field::BitDepth => "COALESCE(s.bit_depth, 0)",
        Field::Channels => "s.channels",
        Field::Bpm => "COALESCE(s.bpm, 0)",
        Field::Track => "s.track_number",
        Field::Disc => "s.disc_number",
        Field::Duration => "s.duration",
        Field::Rating => "octo_ann('song', s.id, 'rating')",
        Field::PlayCount => "octo_ann('song', s.id, 'play_count')",
        Field::AlbumRating => "octo_ann('album', COALESCE(a.id, s.album_id), 'rating')",
        Field::OriginalYear => "s.original_year",
        Field::ReleaseYear => "s.release_year",
        Field::Size => "s.size",
        Field::LibraryId => "s.lib",
        Field::AlbumPlayCount => "octo_ann('album', COALESCE(a.id, s.album_id), 'play_count')",
        Field::AlbumDuration => "COALESCE(a.duration, 0)",
        Field::AlbumSongCount => "COALESCE(a.song_count, 0)",
        Field::AlbumSize => "COALESCE(a.size, 0)",
        Field::ArtistPlayCount => match kind {
            ListKind::Artist => "octo_ann('artist', r.id, 'play_count')",
            _ => "octo_ann('artist', s.artist_id, 'play_count')",
        },
        Field::RgAlbumGain => "s.rg_album_gain",
        Field::RgAlbumPeak => "s.rg_album_peak",
        Field::RgTrackGain => "s.rg_track_gain",
        Field::RgTrackPeak => "s.rg_track_peak",
        _ => return None,
    })
}

/// Whether a number field holds a fraction: compared without rounding.
fn fractional(field: &Field) -> bool {
    matches!(
        field,
        Field::Duration
            | Field::AlbumDuration
            | Field::RgAlbumGain
            | Field::RgAlbumPeak
            | Field::RgTrackGain
            | Field::RgTrackPeak
    )
}

/// Whether a number field is NULL when the file does not set it (a gain of 0 is a real value).
fn nullable_number(field: &Field) -> bool {
    matches!(
        field,
        Field::RgAlbumGain | Field::RgAlbumPeak | Field::RgTrackGain | Field::RgTrackPeak
    )
}

/// A number the column compares with: seconds or decibels with a fraction for the fractional
/// fields, whole numbers (rounded, as the first evaluator rounds) for the rest.
fn number_value(field: &Field, value: &Value) -> Option<SqlValue> {
    if fractional(field) {
        rules::value_as_f64(value).map(SqlValue::Real)
    } else {
        rules::value_as_i64(value).map(SqlValue::Integer)
    }
}

fn number_rule(kind: ListKind, field: &Field, op: Op, value: &Value, out: &mut Sql) {
    let Some(column) = number_column(kind, field) else {
        out.push("0");
        return;
    };
    let cmp = match op {
        Op::Is => " = ",
        Op::IsNot => " <> ",
        Op::Gt => " > ",
        Op::Gte => " >= ",
        Op::Lt => " < ",
        Op::Lte => " <= ",
        Op::IsPresent | Op::IsMissing => {
            out.push(column);
            out.push(match (nullable_number(field), op == Op::IsPresent) {
                (true, true) => " IS NOT NULL",
                (true, false) => " IS NULL",
                (false, true) => " <> 0",
                (false, false) => " = 0",
            });
            return;
        }
        Op::Between => {
            let pair = rules::between_of(value)
                .and_then(|(low, high)| Some((number_value(field, low)?, number_value(field, high)?)));
            match pair {
                Some((low, high)) => {
                    let (low, high) = if as_f64(&low) <= as_f64(&high) {
                        (low, high)
                    } else {
                        (high, low)
                    };
                    out.push(column);
                    out.push(" BETWEEN ");
                    out.bind(low);
                    out.push(" AND ");
                    out.bind(high);
                }
                None => out.push("0"),
            }
            return;
        }
        _ => {
            out.push("0");
            return;
        }
    };
    match number_value(field, value) {
        Some(bound) => {
            out.push(column);
            out.push(cmp);
            out.bind(bound);
        }
        None => out.push("0"),
    }
}

fn as_f64(value: &SqlValue) -> f64 {
    match value {
        SqlValue::Integer(number) => *number as f64,
        SqlValue::Real(number) => *number,
        _ => 0.0,
    }
}

/// Whether the song's tags hold lyrics: the `lyrics` column is a JSON list, `[]` without any.
const TAG_LYRICS: &str = "(s.lyrics NOT IN ('', '[]'))";

/// The words of the song's tag lyrics, a line each, out of the `lyrics` column's JSON list.
const LYRICS_TEXT: &str = "(CASE WHEN s.lyrics IN ('', '[]') THEN '' \
     WHEN json_valid(s.lyrics) THEN COALESCE((SELECT group_concat(json_extract(l.value, '$.value'), char(10)) \
         FROM json_each(s.lyrics) e, json_each(e.value, '$.line') l), '') \
     ELSE s.lyrics END)";

/// The song's file name without its extension, from its path, as the lyrics scan names stems.
fn file_stem_sql() -> String {
    let path = "CAST(s.rel_path AS TEXT)";
    let name = format!("substr({path}, length(rtrim({path}, replace({path}, '/', ''))) + 1)");
    let dotted = format!("rtrim({name}, replace({name}, '.', ''))");
    format!("(CASE WHEN length({dotted}) <= 1 THEN {name} ELSE substr({name}, 1, length({dotted}) - 1) END)")
}

fn bool_rule(kind: ListKind, field: &Field, op: Op, value: &Value, out: &mut Sql) {
    let Some(wanted) = rules::value_as_bool(value) else {
        out.push("0");
        return;
    };
    let yes = match op {
        Op::Is => wanted,
        Op::IsNot => !wanted,
        _ => {
            out.push("0");
            return;
        }
    };
    let flag = |out: &mut Sql, sql: &str| {
        out.push(sql);
        out.push(if yes { " = 1" } else { " = 0" });
    };
    match field {
        Field::Loved => flag(out, "octo_ann('song', s.id, 'starred')"),
        Field::AlbumLoved => flag(out, "octo_ann('album', COALESCE(a.id, s.album_id), 'starred')"),
        Field::ArtistLoved => flag(out, artist_ann(kind, "starred")),
        Field::Compilation => flag(out, "s.compilation"),
        Field::HasCover => {
            if !yes {
                out.push("NOT ");
            }
            out.push(HAS_COVER);
        }
        Field::HasLyrics => {
            let stem = file_stem_sql();
            let listed = format!(
                "EXISTS (SELECT 1 FROM folder f, json_each(f.lyrics) j \
                 WHERE f.fk = s.folder_fk AND f.lyrics IS NOT NULL AND j.value = {stem})"
            );
            if yes {
                out.push(TAG_LYRICS);
                out.push(" OR ");
                out.push(&listed);
            } else {
                out.push("NOT ");
                out.push(TAG_LYRICS);
                out.push(
                    " AND EXISTS (SELECT 1 FROM folder f \
                     WHERE f.fk = s.folder_fk AND f.lyrics IS NOT NULL) AND NOT ",
                );
                out.push(&listed);
            }
        }
        Field::Missing => {
            if !yes {
                out.push("NOT ");
            }
            out.push("(s.missing_since IS NOT NULL AND COALESCE(s.missing_kind, 'gone') = 'gone')");
        }
        Field::Trashed => {
            if !yes {
                out.push("NOT ");
            }
            out.push("(s.missing_since IS NOT NULL AND COALESCE(s.missing_kind, '') = 'trashed')");
        }
        Field::ReadError => out.push(if yes {
            "s.read_error IS NOT NULL"
        } else {
            "s.read_error IS NULL"
        }),
        _ => out.push("0"),
    }
}

/// The two dates of a `between` rule, earlier first.
fn date_range(value: &Value) -> Option<(NaiveDate, NaiveDate)> {
    let (low, high) = rules::between_of(value)?;
    let (low, high) = (rules::date_of(low)?, rules::date_of(high)?);
    Some(if low <= high { (low, high) } else { (high, low) })
}

/// The first day of the period a text date column names.
fn date_first_day(column: &str) -> String {
    format!("({column} || CASE length({column}) WHEN 4 THEN '-01-01' WHEN 7 THEN '-01' ELSE '' END)")
}

/// The last day of the period a text date column names.
fn date_last_day(column: &str) -> String {
    format!(
        "(CASE length({column}) WHEN 4 THEN {column} || '-12-31' \
         WHEN 7 THEN date({column} || '-01', '+1 month', '-1 day') ELSE {column} END)"
    )
}

/// A release date is text (`2024`, `2024-05` or `2024-05-31`). A year or a month stands for
/// its whole period: a rule matches when the period overlaps the rule's dates.
fn date_rule(column: &str, op: Op, value: &Value, out: &mut Sql) {
    let text = |date: NaiveDate| date.format("%Y-%m-%d").to_string();
    let set = format!("{column} <> '' AND ");
    match op {
        Op::Before => match rules::date_of(value) {
            Some(date) => {
                out.push(&set);
                out.push(&date_first_day(column));
                out.push(" < ");
                out.bind(text(date));
            }
            None => out.push("0"),
        },
        Op::After => match rules::date_of(value) {
            Some(date) => {
                out.push(&set);
                out.push(&date_last_day(column));
                out.push(" > ");
                out.bind(text(date));
            }
            None => out.push("0"),
        },
        Op::Between => match date_range(value) {
            Some((low, high)) => {
                out.push(&set);
                out.push(&date_last_day(column));
                out.push(" >= ");
                out.bind(text(low));
                out.push(" AND ");
                out.push(&date_first_day(column));
                out.push(" <= ");
                out.bind(text(high));
            }
            None => out.push("0"),
        },
        op => text_op(column, op, &fold_value(value), out),
    }
}

fn enum_rule(op: Op, value: &Value, out: &mut Sql) {
    match op {
        Op::IsPresent | Op::IsMissing => {
            out.push(EXPLICIT);
            out.push(if op == Op::IsPresent { " <> ''" } else { " = ''" });
        }
        Op::Is | Op::IsNot => match rules::explicit_value(value) {
            Some(mark) => {
                out.push(EXPLICIT);
                out.push(if op == Op::Is { " = " } else { " <> " });
                out.bind(mark.to_string());
            }
            None => out.push("0"),
        },
        _ => out.push("0"),
    }
}

/// The sort keys of a list, repeated fields dropped; the list's default when none is given.
fn sort_keys(kind: ListKind, sort: &[SortKey], seed: u32) -> Result<Vec<KeyExpr>, RuleError> {
    let fallback = [SortKey {
        field: kind.default_sort(),
        desc: false,
    }];
    let wanted = if sort.is_empty() { &fallback[..] } else { sort };
    let mut seen: Vec<&Field> = Vec::new();
    let mut keys = Vec::new();
    for key in wanted {
        if seen.contains(&&key.field) {
            continue;
        }
        seen.push(&key.field);
        let (sql, ann) = key_sql(kind, &key.field, seed).ok_or_else(|| RuleError::new(kind.sort_words()))?;
        keys.push(KeyExpr {
            sql,
            desc: key.desc,
            ann,
        });
    }
    Ok(keys)
}

/// A sort key's SQL. Keys never read NULL: a time never played reads `''`.
///
/// Each kind takes exactly the keys `catalog::{SONG_SORTS, ALBUM_SORTS, ARTIST_SORTS}` name, whether
/// they come from the `sort` parameter or from the rules' own sort: songs every song sort; albums
/// album, album artist, year, added, duration, play count, rating and star; artists artist, added,
/// rating and star. An album's or artist's rating and star are its own annotations
/// (`albumrating`, `artistloved` and the rest name the same key on their own kind).
fn key_sql(kind: ListKind, field: &Field, seed: u32) -> Option<(String, Option<AnnColumn>)> {
    let item = kind.ann_kind();
    let id = kind.id_expr();
    let ann = |column: AnnColumn| {
        let sql = match column {
            AnnColumn::LastPlayed => format!("COALESCE(octo_ann('{item}', {id}, 'last_played_utc'), '')"),
            other => format!("octo_ann('{item}', {id}, '{}')", other.column()),
        };
        Some((sql, Some(column)))
    };
    let plain = |sql: &str| Some((sql.to_string(), None));
    match (kind, field) {
        (ListKind::Song, Field::Title) => plain("lower(s.title)"),
        (ListKind::Song, Field::Artist) => plain("lower(s.artist)"),
        (ListKind::Song, Field::AlbumArtist) => plain("lower(s.album_artist)"),
        (ListKind::Song, Field::Album) => plain("lower(s.album)"),
        (ListKind::Song, Field::Year) => plain("s.year"),
        (ListKind::Song, Field::Added) => plain("s.created_utc"),
        (ListKind::Song, Field::Duration) => plain("s.duration"),
        (ListKind::Song, Field::Disc) => plain("s.disc_number"),
        (ListKind::Song, Field::Track) => plain("s.track_number"),
        (ListKind::Song, Field::Rating) => ann(AnnColumn::Rating),
        (ListKind::Song, Field::PlayCount) => ann(AnnColumn::PlayCount),
        (ListKind::Song, Field::LastPlayed) => ann(AnnColumn::LastPlayed),
        (ListKind::Song, Field::Loved) => ann(AnnColumn::Starred),
        (ListKind::Song, Field::Random) => Some((format!("octo_shuffle({}, {seed})", kind.row_expr()), None)),
        (ListKind::Song, field) => song_key_sql(field).map(|sql| (sql, None)),
        (ListKind::Album, Field::Album) => plain("lower(a.name)"),
        (ListKind::Album, Field::AlbumArtist) => plain("lower(a.album_artist)"),
        (ListKind::Album, Field::Year) => plain("a.max_year"),
        (ListKind::Album, Field::Added) => plain("a.created_utc"),
        (ListKind::Album, Field::Duration) => plain("a.duration"),
        (ListKind::Album, Field::PlayCount) => ann(AnnColumn::PlayCount),
        (ListKind::Album, Field::Rating | Field::AlbumRating) => ann(AnnColumn::Rating),
        (ListKind::Album, Field::Loved | Field::AlbumLoved) => ann(AnnColumn::Starred),
        (ListKind::Artist, Field::Artist) => plain("lower(r.name)"),
        (ListKind::Artist, Field::Added) => plain("r.created_utc"),
        (ListKind::Artist, Field::Rating | Field::ArtistRating) => ann(AnnColumn::Rating),
        (ListKind::Artist, Field::Loved | Field::ArtistLoved) => ann(AnnColumn::Starred),
        _ => None,
    }
}

/// A song sort key that reads the song's own row or its album's: a text column in lower case, a
/// number or time as it is, a tag's or a role's first value, an annotation as its value (a time
/// never set reads `''`). Never NULL.
fn song_key_sql(field: &Field) -> Option<String> {
    let annotation = |kind: &str, id: &str, column: &str| match column {
        "last_played_utc" | "starred_utc" | "rated_utc" => {
            format!("COALESCE(octo_ann('{kind}', {id}, '{column}'), '')")
        }
        _ => format!("octo_ann('{kind}', {id}, '{column}')"),
    };
    let album = "COALESCE(a.id, s.album_id)";
    Some(match field {
        Field::Tag(name) => format!("lower(COALESCE(json_extract(s.tags, '$.\"{name}\"[0]'), ''))"),
        Field::Role(name) => format!(
            "lower(COALESCE((SELECT ar.name FROM song_artist sa JOIN artist ar ON ar.rk = sa.rk \
             WHERE sa.sk = s.sk AND sa.role = '{name}' ORDER BY sa.position LIMIT 1), ''))"
        ),
        Field::Genre => "lower(s.genre)".to_string(),
        Field::Date | Field::OriginalDate | Field::ReleaseDate => date_column(field).to_string(),
        Field::DateModified => "s.updated_utc".to_string(),
        Field::AlbumAdded => "COALESCE(a.created_utc, 0)".to_string(),
        Field::AlbumDateModified => "COALESCE(a.updated_utc, 0)".to_string(),
        Field::Compilation => "s.compilation".to_string(),
        Field::HasCover => HAS_COVER.to_string(),
        Field::ExplicitStatus => EXPLICIT.to_string(),
        Field::DateLoved => annotation("song", "s.id", "starred_utc"),
        Field::AlbumRating => annotation("album", album, "rating"),
        Field::AlbumLoved => annotation("album", album, "starred"),
        Field::AlbumPlayCount => annotation("album", album, "play_count"),
        Field::AlbumLastPlayed => annotation("album", album, "last_played_utc"),
        Field::AlbumDateLoved => annotation("album", album, "starred_utc"),
        Field::ArtistRating => annotation("artist", "s.artist_id", "rating"),
        Field::ArtistLoved => annotation("artist", "s.artist_id", "starred"),
        Field::ArtistPlayCount => annotation("artist", "s.artist_id", "play_count"),
        Field::ArtistLastPlayed => annotation("artist", "s.artist_id", "last_played_utc"),
        Field::ArtistDateLoved => annotation("artist", "s.artist_id", "starred_utc"),
        Field::DateRated => annotation("song", "s.id", "rated_utc"),
        Field::AlbumDateRated => annotation("album", album, "rated_utc"),
        Field::ArtistDateRated => annotation("artist", "s.artist_id", "rated_utc"),
        Field::AverageRating => return None,
        field if field.class() == FieldClass::Text => {
            format!("lower({})", text_column(field)?)
        }
        field if field.class() == FieldClass::Number => {
            let column = number_column(ListKind::Song, field)?;
            if nullable_number(field) {
                format!("COALESCE({column}, 0)")
            } else {
                column.to_string()
            }
        }
        _ => return None,
    })
}

/// Whether a `kind` list can be sorted by `field`: the one allowlist `compile` and
/// `catalog::sort_keys` both read.
pub fn sorts(kind: ListKind, field: &Field) -> bool {
    key_sql(kind, field, 0).is_some()
}
