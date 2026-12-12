//! Remove and Put back of a Family pool file, for every member at once. What each member has is
//! recorded in the run item's `before` (key `pool`) before any file moves: the member, the file's
//! place in their library, and where their own copy waits when they hold a copy, not a link.
//! Remove moves the pool file to `<members>/.octo-trash/<run>/pool/<relative>` and each copy to
//! `<members>/.octo-trash/<run>/members/<member>/<relative>`, then lets every member go through
//! the pool; with the file already out of the pool, nothing goes to the Family trash. Put back
//! moves the files home, records the file in the pool again, and links each recorded member
//! through the pool; a member who left the family is skipped and counted, and a member whose
//! library is stopped gets the file back and is counted apart. The pool's record then lists the
//! members again, so its tidy and sweep keep the file.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::remove::{self, Moved, TRASH_DIR, settle_move};
use super::runs::words;
use crate::services::family::PoolFile;
use crate::services::family::pool::{FamilyPool, PoolError};
use crate::services::gate::gated_fs::{self, GatedFsError, PassSet};

/// The key of a pool item's `before` that holds what its removal took away.
pub const KEY: &str = "pool";

/// One member who had the pool file when it went to the trash.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolLink {
    /// The member; their library is the pool's `member_root(member)`.
    pub member: String,
    /// The file's place in the member's library, relative to its root (the same as in the pool).
    pub rel: String,
    /// Where the member's own copy waits in the trash; None for a link, which the pool makes again.
    #[serde(default)]
    pub copy: Option<String>,
    /// The member's library song for the file, once its row was marked trashed.
    #[serde(default)]
    pub song: Option<String>,
}

/// What a pool file's removal took away.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolRemoved {
    pub pool: String,
    pub trash: String,
    /// The pool's record of the file as it was; None when the pool kept none.
    #[serde(default)]
    pub record: Option<PoolFile>,
    pub links: Vec<PoolLink>,
}

impl PoolRemoved {
    /// The item's `before` that holds it.
    pub fn to_before(&self) -> Value {
        json!({ KEY: self })
    }
}

/// What a pool item's `before` says its removal took away.
pub fn removed_of(before: &Map<String, Value>) -> Option<PoolRemoved> {
    before
        .get(KEY)
        .and_then(|value| serde_json::from_value(value.clone()).ok())
}

/// Where run `run` keeps pool file `rel` (relative to the pool).
pub fn trash_of(members_root: &str, run: &str, rel: &str) -> String {
    format!("{members_root}/{TRASH_DIR}/{run}/pool/{rel}")
}

/// Where run `run` keeps member `member`'s own copy of pool file `rel`.
pub fn copy_trash_of(members_root: &str, run: &str, member: &str, rel: &str) -> String {
    format!("{members_root}/{TRASH_DIR}/{run}/members/{member}/{rel}")
}

/// The member's place of the file.
pub fn place_of(family: &FamilyPool, link: &PoolLink) -> PathBuf {
    PathBuf::from(format!("{}/{}", family.member_root(&link.member), link.rel))
}

/// Whether a member's own copy is at `place` (a file, not a link).
pub fn copy_at(passes: &PassSet, place: &Path) -> Result<bool, GatedFsError> {
    match gated_fs::lstat(passes, place) {
        Ok(stat) if stat.is_symlink() => Ok(false),
        Ok(stat) => Ok(stat.is_file()),
        Err(error) if error.is_not_found() => Ok(false),
        Err(error) => Err(error),
    }
}

/// What removing pool file `pool` by run `run` takes away: every member the pool's record lists,
/// with a trash place for each one's own copy (`is_copy` says which places hold a copy). None for
/// a path outside the pool.
pub fn plan<E>(
    family: &FamilyPool,
    run: &str,
    pool: &str,
    is_copy: impl Fn(&Path) -> Result<bool, E>,
) -> Result<Option<PoolRemoved>, E> {
    let Some(rel) = family.relative_in_pool(pool) else {
        return Ok(None);
    };
    let root = family.members_root();
    let record = family.store().get(pool);
    let mut links = Vec::new();
    for member in record.iter().flat_map(|file| file.refs.iter()) {
        let mut link = PoolLink {
            member: member.clone(),
            rel: rel.clone(),
            ..PoolLink::default()
        };
        if is_copy(&place_of(family, &link))? {
            link.copy = Some(copy_trash_of(&root, run, member, &rel));
        }
        links.push(link);
    }
    Ok(Some(PoolRemoved {
        pool: pool.to_string(),
        trash: trash_of(&root, run, &rel),
        record,
        links,
    }))
}

/// Moves the pool file, then each member's own copy, to the trash.
pub fn move_out(passes: &PassSet, family: &FamilyPool, removed: &PoolRemoved) -> Result<Moved, GatedFsError> {
    let moved = settle_move(passes, Path::new(&removed.pool), Path::new(&removed.trash))?;
    if moved != Moved::Done {
        return Ok(moved);
    }
    for link in &removed.links {
        let Some(copy) = &link.copy else {
            continue;
        };
        if settle_move(passes, &place_of(family, link), Path::new(copy))? == Moved::Taken {
            return Ok(Moved::Taken);
        }
    }
    Ok(Moved::Done)
}

/// Moves the pool file, then the own copy of each member who is still in the family, back. A
/// member whose library is stopped is still a member: their copy comes home, and their library
/// reads it when it starts. A copy of a member who left stays in the trash, so no file appears in
/// a folder no library reads; the link step counts that member as gone. A copy whose place holds
/// something new stays in the trash too; the member's link step leaves that place as it is.
/// Answers the members whose copy came home, beside what became of the pool file.
pub fn move_back(
    passes: &PassSet,
    family: &FamilyPool,
    removed: &PoolRemoved,
) -> Result<(Moved, Vec<String>), GatedFsError> {
    let mut home = Vec::new();
    let moved = settle_move(passes, Path::new(&removed.trash), Path::new(&removed.pool))?;
    if moved != Moved::Done {
        return Ok((moved, home));
    }
    for link in &removed.links {
        if let Some(copy) = &link.copy
            && family.has_member(&link.member)
            && copy_at(passes, Path::new(copy))?
            && settle_move(passes, Path::new(copy), &place_of(family, link))? == Moved::Done
        {
            home.push(link.member.clone());
        }
    }
    Ok((Moved::Done, home))
}

/// After [`link_back`]: the copies of `home` ([`move_back`]) that the pool's record says Octo made
/// are Octo's again, so they go to the trash once their member lets go of the song.
pub fn mark_copies_home(family: &FamilyPool, removed: &PoolRemoved, home: &[String]) {
    let Some(record) = &removed.record else {
        return;
    };
    for member in home.iter().filter(|member| record.is_copied_for(member)) {
        family.store().mark_copied(&removed.pool, member);
    }
}

/// Deletes a trashed pool file and the members' trashed copies for good. A file already gone
/// counts as deleted.
pub fn delete_trashed(passes: &PassSet, removed: &PoolRemoved) -> Result<(), GatedFsError> {
    remove::delete_trashed(passes, Path::new(&removed.trash))?;
    for link in &removed.links {
        if let Some(copy) = &link.copy {
            remove::delete_trashed(passes, Path::new(copy))?;
        }
    }
    Ok(())
}

/// After the file left the pool: every member's link and reference goes, through the pool. The
/// pool's tidy then finds no file to send to the Family trash and drops its record.
pub async fn let_go_all(family: &FamilyPool, removed: &PoolRemoved) {
    for link in &removed.links {
        match family.unlink_if_present(&removed.pool, &link.member).await {
            Ok(_) | Err(PoolError::NotMember(_)) => {}
            Err(error) => tracing::warn!(
                "manage: the pool could not let {} go of {}: {error}",
                link.member,
                removed.pool
            ),
        }
    }
    if family
        .store()
        .get(&removed.pool)
        .is_some_and(|file| file.refs.is_empty())
    {
        family.gc(&removed.pool).await;
    }
}

/// What a put back linked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkedBack {
    pub linked: Vec<PoolLink>,
    /// Members who left the family since (the pool answers `NotMember`). A member whose library
    /// is stopped is linked, not counted here.
    pub gone: usize,
    /// Members whose link the pool could not make.
    pub failed: usize,
}

/// After the file is home in the pool: its record comes back (unless the pool keeps a newer
/// one), and each recorded member is linked again through the pool, which adds them to the
/// record, tells the index and scans their library.
pub async fn link_back(family: &FamilyPool, removed: &PoolRemoved) -> LinkedBack {
    if let Some(record) = &removed.record
        && family.store().get(&removed.pool).is_none()
    {
        family.record(PoolFile {
            refs: Vec::new(),
            ..record.clone()
        });
    }
    let mut back = LinkedBack::default();
    for link in &removed.links {
        match family.link(&removed.pool, &link.member).await {
            Ok(_) => back.linked.push(link.clone()),
            Err(PoolError::NotMember(_)) => back.gone += 1,
            Err(error) => {
                tracing::warn!(
                    "manage: the pool could not link {} back to {}: {error}",
                    removed.pool,
                    link.member
                );
                back.failed += 1;
            }
        }
    }
    back
}

/// Splits the linked members by whether their library is running now: `library_of` answers a
/// running library's handle for a member's place. Answers the running ones' handles and how many
/// members' libraries are stopped; those read the file when they start.
pub fn running<T>(
    family: &FamilyPool,
    linked: &[PoolLink],
    library_of: impl Fn(&Path) -> Option<T>,
) -> (Vec<T>, usize) {
    let mut handles = Vec::new();
    let mut stopped = 0;
    for link in linked {
        match library_of(&place_of(family, link)) {
            Some(handle) => handles.push(handle),
            None => stopped += 1,
        }
    }
    (handles, stopped)
}

/// The put back item's words: the members who left, the stopped libraries that show it once they
/// start, the members refused, and whether a library shows it late. None when every member was
/// linked and every library took it.
pub fn put_back_words(back: &LinkedBack, stopped: usize, late: bool) -> Option<String> {
    let mut parts = Vec::new();
    if back.gone > 0 {
        parts.push(words::not_linked_back(back.gone));
    }
    if stopped > 0 {
        parts.push(words::waiting_for_start(stopped));
    }
    if back.failed > 0 {
        parts.push(words::not_linked(back.failed));
    }
    if late {
        parts.push(words::SHORTLY.to_string());
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}
