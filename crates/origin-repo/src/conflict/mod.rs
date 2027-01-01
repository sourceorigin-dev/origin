//! Conflicts: the paths a merge could not combine.
//!
//! A merge into a working copy, such as `origin converge`, marks each
//! unresolved overlap in a text file with the names of the sides.
//!
//! ```text
//! <<<<<<< 3f1c9a2e07b4 [origin:<id>]
//! our version
//! =======
//! their version
//! >>>>>>> 8d02e5b1c4f9 [origin:<id>]
//! ```
//!
//! The merge then issues a `core.conflict` statement about the new revision,
//! listing each conflicted path, the entry it wrote there and the ranges
//! of the unresolved overlaps. See "Conflicts" in `docs/design.md`.

mod identity;
mod lines;

use std::collections::{BTreeSet, HashMap, HashSet};

use origin_os::Platform;
use origin_shared::access::PathAccess;
use origin_shared::landing::{Blocked, ConflictHunk, LineRange, Projection};
use origin_shared::{
    AttachmentId, Digest, EncodedObject, Kind, ObjectId, Principal, RecordId, RepoPath, Revision,
    RevisionId, Statement, StatementId, TreeId,
};

use crate::annotations::Claim;
use crate::store::{Store, StoreError};
use crate::tree::{Merge, Snapshots};

pub(crate) use identity::{Locations, Origin};
pub(crate) use lines::{Edit, LineEdits, Render, TextMerge};

/// A path a merge left conflicted, and the entry it wrote there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflicted {
    /// The path.
    pub path: RepoPath,
    /// The id of the entry written there: the marked file,
    /// or the side kept. `None` if the merge left nothing there.
    pub written: Option<ObjectId>,
    /// Unresolved text ranges, empty when only the path is known.
    pub hunks: Vec<ConflictHunk>,
}

/// Conflicted paths, sorted, each at most once: those a merge left, or a
/// revision's unresolved ones.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Conflicts(Vec<Conflicted>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Match {
    Entry,
    IntactBlock,
    Boundaries,
}

impl Conflicts {
    /// How to resolve the paths listed by status and a refused landing.
    pub const GUIDANCE: &str = "Replace the marked blocks or submit a plan for listed blocks. \
        If there are no blocks, inspect the entire file. \
        Run `origin resolve <path>...` to accept files as they are.";

    /// The marker that starts our side, followed by its label.
    const OURS: &str = "<<<<<<< ";
    /// The marker between the two sides.
    const BETWEEN: &str = "=======";
    /// The marker that ends their side, followed by its label.
    const THEIRS: &str = ">>>>>>> ";

    /// Builds the conflicts from `conflicted`, sorted by path. When a path
    /// appears more than once, keep the last version. A whole-file conflict
    /// on that version takes precedence over individual overlaps.
    #[must_use]
    pub fn new(mut conflicted: Vec<Conflicted>) -> Self {
        conflicted.reverse();
        conflicted.sort_by(|a, b| a.path.cmp(&b.path));
        conflicted.dedup_by(|older, newer| {
            if older.path != newer.path {
                return false;
            }
            if older.written == newer.written {
                if older.hunks.is_empty() || newer.hunks.is_empty() {
                    newer.hunks.clear();
                    return true;
                }
                newer.hunks.append(&mut older.hunks);
                newer.hunks.sort_by_key(|h| {
                    (
                        h.marked
                            .or_else(|| h.projection?.span)
                            .map(|span| span.start),
                        h.base.start,
                    )
                });
                newer.hunks.dedup_by(|a, b| {
                    a == b
                        || a.marked.is_some() && a.marked == b.marked
                        || a.projection.is_some() && b.projection.is_some() && a.id == b.id
                });
                let mut previous = None::<LineRange>;
                let invalid = newer.hunks.iter().filter_map(|h| h.projection).any(|p| {
                    let Some(span) = p.span else {
                        return true;
                    };
                    previous.replace(span).is_some_and(|last| {
                        last.start == span.start
                            || last.start.saturating_add(last.count) > span.start
                    })
                });
                if invalid {
                    for p in newer.hunks.iter_mut().filter_map(|h| h.projection.as_mut()) {
                        p.span = None;
                    }
                }
            }
            true
        });
        Self(conflicted)
    }

    pub(crate) fn push_unsorted(&mut self, conflicted: Conflicted) {
        self.0.push(conflicted);
    }

    pub(crate) fn sort_paths(&mut self) {
        self.0.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    }

    /// Whether there are no conflicts.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The conflicted paths, sorted.
    #[must_use]
    pub fn paths(&self) -> Vec<RepoPath> {
        self.0
            .iter()
            .map(|conflicted| conflicted.path.clone())
            .collect()
    }

    /// The unresolved text ranges, grouped by path.
    pub fn hunks(&self) -> impl Iterator<Item = (&RepoPath, &[ConflictHunk])> {
        self.0
            .iter()
            .filter(|entry| !entry.hunks.is_empty())
            .map(|entry| (&entry.path, entry.hunks.as_slice()))
    }

    fn get(&self, path: &RepoPath) -> Option<&Conflicted> {
        self.0
            .binary_search_by(|entry| entry.path.cmp(path))
            .ok()
            .map(|i| &self.0[i])
    }

    pub(crate) fn difference<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a RepoPath> {
        self.0
            .iter()
            .filter(|entry| other.get(&entry.path) != Some(*entry))
            .map(|entry| &entry.path)
    }

    pub(crate) fn at(&self, path: &RepoPath) -> &[ConflictHunk] {
        self.get(path).map_or(&[], |entry| entry.hunks.as_slice())
    }

    pub(crate) fn blocked(&self, statement: StatementId) -> Blocked {
        Blocked::Conflict {
            statement,
            paths: self.paths(),
            hunks: self
                .hunks()
                .map(|(path, hunks)| (path.clone(), hunks.to_vec()))
                .collect(),
        }
    }

    /// Returns these conflicts merged with `newer`, whose entries replace those
    /// on the same paths. This is what a merge of a revision with these
    /// conflicts leaves.
    #[must_use]
    pub fn with(mut self, newer: Self) -> Self {
        self.0.extend(newer.0);
        Self::new(self.0)
    }

    /// Removes the conflicts on `paths` and returns the paths that had one.
    pub fn resolve(&mut self, paths: &[RepoPath]) -> Vec<RepoPath> {
        let mut resolved = Vec::new();
        self.0.retain(|conflicted| {
            let listed = paths.contains(&conflicted.path);
            if listed {
                resolved.push(conflicted.path.clone());
            }
            !listed
        });
        resolved
    }

    pub(crate) fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
        bytes.split_inclusive(|&byte| byte == b'\n')
    }

    pub(crate) fn write_markers(
        marked: &mut Vec<u8>,
        ours: &[u8],
        theirs: &[u8],
        labels: [&str; 2],
        id: Digest,
    ) {
        let side = |marked: &mut Vec<u8>, content: &[u8]| {
            marked.extend_from_slice(content);
            if !content.is_empty() && !content.ends_with(b"\n") {
                marked.push(b'\n');
            }
        };
        marked.extend_from_slice(format!("{}{} [origin:{id}]\n", Self::OURS, labels[0]).as_bytes());
        side(marked, ours);
        marked.extend_from_slice(format!("{}\n", Self::BETWEEN).as_bytes());
        side(marked, theirs);
        marked
            .extend_from_slice(format!("{}{} [origin:{id}]\n", Self::THEIRS, labels[1]).as_bytes());
    }

    /// Replaces the source revisions of structured conflicts with their copies,
    /// which `revisions` maps them to. Returns the new payload, or `None` if
    /// nothing changed.
    #[must_use]
    pub fn remap_sources(
        mut self,
        revisions: &HashMap<RevisionId, RevisionId>,
    ) -> Option<EncodedObject> {
        let mut changed = false;
        for entry in &mut self.0 {
            for hunk in &mut entry.hunks {
                if let Some(projection) = &mut hunk.projection
                    && let Some(&source) = revisions.get(&projection.source)
                {
                    projection.source = source;
                    changed = true;
                }
            }
        }
        changed.then(|| self.payload())
    }

    /// Drops the line ranges of the conflicts at `paths`, so each covers its
    /// whole file.
    pub(crate) fn forget_lines(&mut self, paths: &BTreeSet<RepoPath>) {
        for entry in &mut self.0 {
            if paths.contains(&entry.path) {
                entry.hunks.clear();
            }
        }
    }

    fn payload(&self) -> EncodedObject {
        let mut list = String::new();
        for conflicted in &self.0 {
            match conflicted.written {
                Some(id) => list.push_str(&id.to_string()),
                None => list.push('-'),
            }
            list.push(' ');
            list.push_str(conflicted.path.as_str());
            list.push('\0');
            for hunk in &conflicted.hunks {
                list.push('@');
                list.push_str(&hunk.id.to_hex());
                for range in [hunk.base, hunk.ours, hunk.theirs]
                    .into_iter()
                    .chain(hunk.marked)
                {
                    list.push(' ');
                    list.push_str(&range.start.to_string());
                    list.push(',');
                    list.push_str(&range.count.to_string());
                }
                if let Some(p) = hunk.projection {
                    list.push_str(" ~");
                    list.push_str(&p.source.to_string());
                    list.push(' ');
                    list.push_str(&p.target.to_string());
                    if let Some(span) = p.span {
                        list.push(' ');
                        list.push_str(&span.start.to_string());
                        list.push(',');
                        list.push_str(&span.count.to_string());
                    }
                }
                list.push('\0');
            }
        }
        EncodedObject::attachment(list.as_bytes())
    }

    /// Builds the `core.conflict` statement about `subject` from `issuer`, and
    /// the payload listing these conflicts, and returns both. Each conflict is
    /// written as the entry id (or `-` for none), a space and the path, ended
    /// by a NUL byte. NUL-terminated `@` records follow for text overlaps,
    /// with the overlap id and `start,count` pairs for the base, ours,
    /// theirs and any marked block. For a marker-free overlap, `~` precedes
    /// the source revision id, target acceptance id and, when available,
    /// the provisional `start,count` pair.
    #[must_use]
    pub fn statement(
        &self,
        timestamp: origin_shared::Timestamp,
        subject: RecordId,
        issuer: Principal,
        supersedes: Option<StatementId>,
    ) -> (EncodedObject, Statement) {
        let payload = self.payload();
        let statement = Statement {
            timestamp,
            subject,
            kind: Kind::CONFLICT,
            verdict: None,
            issuer,
            inputs: None,
            payload: Some(payload.id().into()),
            supersedes,
            promoted_from: None,
        };
        (payload, statement)
    }

    /// Whether `statement` is of a kind whose payload lists conflicts.
    #[must_use]
    pub fn lists(statement: &Statement) -> bool {
        [Kind::BLOCKED, Kind::CONFLICT].contains(&statement.kind)
    }

    /// Whether `access` reads every path of the list `payload` holds, which these
    /// conflicts were read from. False if it holds anything else, too.
    pub(crate) fn readable(&self, payload: AttachmentId, access: &PathAccess) -> bool {
        let exact = self.payload().id() == payload.into();
        exact && self.0.iter().all(|entry| access.reads(&entry.path))
    }

    /// Reads the conflicts listed in a `core.conflict` or `core.blocked`
    /// statement. Returns an empty list if the statement names no payload.
    ///
    /// # Errors
    ///
    /// Fails with [`StoreError::WithheldConflicts`] if the store lacks the payload,
    /// or if it cannot be read.
    pub fn listed<P: Platform>(
        store: &Store<P>,
        statement: &Statement,
    ) -> Result<Self, StoreError> {
        let Some(payload) = statement.payload else {
            return Ok(Self::default());
        };
        let content = store
            .try_attachment(payload)?
            .ok_or(StoreError::WithheldConflicts(statement.subject))?;
        let mut conflicted: Vec<Conflicted> = Vec::new();
        for line in String::from_utf8_lossy(&content).split_terminator('\0') {
            if let Some(fields) = line.strip_prefix('@') {
                if let Some(entry) = conflicted.last_mut()
                    && let Some(hunk) = Self::read_hunk(fields)
                {
                    entry.hunks.push(hunk);
                }
                continue;
            }
            let Some((written, path)) = line.split_once(' ') else {
                continue;
            };
            let written = match written {
                "-" => None,
                id => match id.parse() {
                    Ok(id) => Some(id),
                    Err(_) => continue,
                },
            };
            if let Ok(path) = RepoPath::new(path) {
                conflicted.push(Conflicted {
                    path,
                    written,
                    hunks: Vec::new(),
                });
            }
        }
        Ok(Self::new(conflicted))
    }

    fn read_hunk(fields: &str) -> Option<ConflictHunk> {
        let (id, fields) = fields.split_once(' ')?;
        let (fields, projection) = match fields.split_once(" ~") {
            Some((ranges, data)) => {
                let mut data = data.split_ascii_whitespace();
                let source = data.next()?.parse().ok()?;
                let target = data.next()?.parse().ok()?;
                let span = if let Some(position) = data.next() {
                    let (start, count) = position.split_once(',')?;
                    Some(LineRange {
                        start: start.parse().ok()?,
                        count: count.parse().ok()?,
                    })
                } else {
                    None
                };
                (
                    ranges,
                    Some(Projection {
                        source,
                        target,
                        span,
                    }),
                )
            }
            None => (fields, None),
        };
        let mut fields = fields.split_ascii_whitespace();
        let mut range = || {
            let (start, count) = fields.next()?.split_once(',')?;
            Some(LineRange {
                start: start.parse().ok()?,
                count: count.parse().ok()?,
            })
        };
        Some(ConflictHunk {
            id: id.parse().ok()?,
            base: range()?,
            ours: range()?,
            theirs: range()?,
            marked: range(),
            projection,
        })
    }

    /// Returns the unresolved conflicts of `revision`, given `claims`, the
    /// claims about it that hold. These are the paths listed in the latest
    /// `core.conflict` from the revision's author where the revision still has
    /// the written entry.
    ///
    /// # Errors
    ///
    /// Fails if the statement's payload is missing, or if it or a tree on the
    /// way to a path cannot be read.
    pub fn of<P: Platform>(
        store: &Store<P>,
        claims: &[Claim],
        revision: &Revision,
    ) -> Result<Self, StoreError> {
        Self::latest(store, claims.iter().map(Claim::statement), revision)
    }

    /// Returns the unresolved conflicts of `revision`, like [`Conflicts::of`],
    /// from `statements` about it in arrival order.
    ///
    /// # Errors
    ///
    /// Fails like [`Conflicts::of`].
    pub fn latest<'s, P: Platform>(
        store: &Store<P>,
        statements: impl IntoIterator<Item = &'s Statement>,
        revision: &Revision,
    ) -> Result<Self, StoreError> {
        let latest = statements.into_iter().filter(|statement| {
            statement.kind == Kind::CONFLICT && statement.issuer == revision.author
        });
        let Some(statement) = latest.last() else {
            return Ok(Self::default());
        };
        let remaining = Self::listed(store, statement)?.remaining(store, revision.snapshot);
        remaining.map_err(|error| match error {
            StoreError::NotFound(_) if store.read_access().is_some() => {
                StoreError::WithheldConflicts(statement.subject)
            }
            error => error,
        })
    }

    /// Returns the conflicts that `snapshot` still has: those whose path still
    /// holds the entry the merge wrote.
    ///
    /// # Errors
    ///
    /// Fails if a tree on the way to a path cannot be read.
    pub fn remaining<P: Platform>(
        self,
        store: &Store<P>,
        snapshot: TreeId,
    ) -> Result<Self, StoreError> {
        self.filter(store, snapshot, Match::Entry, None)
    }

    /// Keeps conflicts at unchanged paths and updates the ranges of marked
    /// blocks that survive edits to readable files.
    ///
    /// # Errors
    ///
    /// Fails if a tree or blob cannot be read or decoded.
    pub fn after_edit<P: Platform>(
        self,
        store: &Store<P>,
        snapshot: TreeId,
    ) -> Result<Self, StoreError> {
        self.filter(store, snapshot, Match::Boundaries, None)
    }

    /// Carries conflicts to a stored merge. An edit can resolve a whole-file
    /// conflict only if `shared` contains the same conflict entry. Removing a
    /// file or replacing it with a symlink or directory leaves a whole-file
    /// conflict unless `shared` contains the same entry, including all blocks.
    ///
    /// # Errors
    ///
    /// Fails if a required tree or blob cannot be read or decoded.
    pub fn carry<P: Platform>(
        self,
        store: &Store<P>,
        merge: &Merge,
        shared: &Self,
    ) -> Result<Self, StoreError> {
        self.filter(store, merge.tree, Match::Boundaries, Some((merge, shared)))
    }

    /// Keeps only unchanged entries and byte-identical blocks in `snapshot`.
    ///
    /// # Errors
    ///
    /// Fails if a required tree or blob cannot be read or decoded.
    pub fn intact<P: Platform>(
        self,
        store: &Store<P>,
        snapshot: TreeId,
    ) -> Result<Self, StoreError> {
        self.filter(store, snapshot, Match::IntactBlock, None)
    }

    /// Removes the entries and individual blocks in `accepted` from
    /// conflicts recorded against the same snapshot.
    pub fn remove(&mut self, accepted: &Self) {
        let mut entries = accepted.0.iter().peekable();
        self.0.retain_mut(|entry| {
            while entries.next_if(|other| other.path < entry.path).is_some() {}
            let Some(old) = entries.next_if(|other| other.path == entry.path) else {
                return true;
            };
            if entry.written != old.written {
                return true;
            }
            if old.hunks.is_empty() {
                return false;
            }
            if entry.hunks.is_empty() {
                return true;
            }
            let span = |hunk: &ConflictHunk| hunk.marked.map(|block| (block.start, block.count));
            let blocks: HashSet<_> = old.hunks.iter().filter_map(span).collect();
            entry.hunks.retain(|hunk| match span(hunk) {
                Some(range) => !blocks.contains(&range),
                None => !old.hunks.contains(hunk),
            });
            !entry.hunks.is_empty()
        });
    }

    fn filter<P: Platform>(
        mut self,
        store: &Store<P>,
        snapshot: TreeId,
        matching: Match,
        merge: Option<(&Merge, &Self)>,
    ) -> Result<Self, StoreError> {
        let mut snapshots = Snapshots::new(store);
        let mut remaining = Vec::with_capacity(self.0.len());
        for mut conflicted in self.0.drain(..) {
            let entry = snapshots.entry_at(snapshot, &conflicted.path)?;
            let regular = entry.is_some_and(|e| {
                matches!(
                    e.kind,
                    origin_shared::EntryKind::File | origin_shared::EntryKind::Executable
                )
            });
            if entry.map(|entry| entry.id) == conflicted.written
                && (regular || conflicted.hunks.is_empty())
            {
                remaining.push(conflicted);
            } else if let Some((_, shared)) = merge
                && (!regular || conflicted.hunks.is_empty())
                && shared.get(&conflicted.path) != Some(&conflicted)
            {
                conflicted.hunks.clear();
                conflicted.written = entry.map(|e| e.id);
                remaining.push(conflicted);
            } else if matching == Match::Boundaries
                && regular
                && conflicted.hunks.iter().any(|h| h.projection.is_some())
            {
                for hunk in &mut conflicted.hunks {
                    hunk.marked = None;
                    if let Some(p) = &mut hunk.projection {
                        p.span = None;
                    }
                }
                conflicted.written = entry.map(|e| e.id);
                remaining.push(conflicted);
            } else if matching != Match::Entry
                && regular
                && !conflicted.hunks.is_empty()
                && store
                    .read_access()
                    .is_none_or(|access| access.reads(&conflicted.path))
                && let (Some(old), Some(new)) = (
                    conflicted.written,
                    entry.and_then(origin_shared::TreeEntry::file),
                )
            {
                if let Some(locations) = merge.and_then(|(m, _)| m.locations.get(&new.id)) {
                    locations.carry(&mut conflicted.hunks);
                } else if let (Some(before), Some(after)) =
                    (store.try_blob(old)?, store.try_blob(new.id)?)
                {
                    conflicted.relocate(&before, &after, matching);
                } else {
                    continue;
                }
                if !conflicted.hunks.is_empty() {
                    conflicted.written = Some(new.id);
                    remaining.push(conflicted);
                }
            }
        }
        Ok(Self(remaining))
    }
}

#[cfg(test)]
mod tests;
