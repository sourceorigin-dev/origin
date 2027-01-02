//! Comparing trees, merging them, and looking up what they hold.
//!
//! In a repository whose remote withholds some paths (see
//! [`Store::with_withheld`]), nothing here reads the withheld content:
//! diffs skip withheld paths, merges compare them by id, and walks leave
//! them out.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::PathBuf;

use origin_os::Platform;
use origin_shared::access::{Level, PathAccess};
use origin_shared::{
    Base, Conflict, Digest, EncodedObject, EntryKind, EntryName, InputSource, Inputs, ObjectId,
    Record, RecordId, RepoPath, Tree, TreeEntry, TreeId,
};

use crate::conflict::{Conflicted, Conflicts};
use crate::store::{Batch, Store, StoreError};

/// A file that differs between two trees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    /// Where the file is.
    pub path: RepoPath,
    /// The file before, if it existed.
    pub old: Option<TreeEntry>,
    /// The file after, if it exists.
    pub new: Option<TreeEntry>,
}

impl<P: Platform> Store<P> {
    /// Returns this repository's path rules, or `None` if everything at and
    /// under `dir` is readable and no rule is below `dir`.
    #[must_use]
    pub fn withheld_under(&self, dir: &RepoPath) -> Option<&PathAccess> {
        Self::unsettled(self.read_access(), dir)
    }

    /// Whether a tree operation may read the entry at `path`, in a directory
    /// whose withheld paths are `withheld`: a file it may read, or a directory
    /// it may read something under.
    fn readable(withheld: Option<&PathAccess>, path: &RepoPath, entry: &TreeEntry) -> bool {
        withheld.is_none_or(|access| access.reads_entry(path, entry))
    }

    /// Lists readable conflicts in a snapshot, descending only into marked subtrees.
    ///
    /// # Errors
    ///
    /// Fails if a required tree cannot be read.
    pub fn unresolved(&self, snapshot: TreeId) -> Result<BTreeMap<RepoPath, Conflict>, StoreError> {
        let mut found = BTreeMap::new();
        let mut pending = vec![(RepoPath::root(), snapshot)];
        while let Some((dir, id)) = pending.pop() {
            let tree = self.get(id)?;
            let access = self.withheld_under(&dir);
            for (name, conflict) in tree.conflicts() {
                let path = dir.join(name);
                if access.is_none_or(|a| a.reads(&path)) {
                    found.insert(path, conflict.clone());
                }
            }
            for (name, entry) in &tree {
                if entry.kind == EntryKind::ConflictedTree {
                    let path = dir.join(name);
                    if access.is_none_or(|a| a.reads_under(&path)) {
                        pending.push((path, entry.id.into()));
                    }
                }
            }
        }
        Ok(found)
    }

    /// Lists the files that differ between two trees, sorted by path. Subtrees
    /// with equal ids are skipped without being read, so the cost follows the
    /// size of the change. Withheld paths are skipped.
    ///
    /// # Errors
    ///
    /// Fails if a tree that differs cannot be read.
    pub fn diff(&self, old: TreeId, new: TreeId) -> Result<Vec<FileChange>, StoreError> {
        self.diff_at(&RepoPath::root(), Some(old), Some(new))
    }

    /// Lists the files that differ between two versions of the directory `dir`,
    /// like [`Store::diff`]. `None` stands for a version that doesn't exist.
    ///
    /// # Errors
    ///
    /// Fails if a tree that differs cannot be read.
    pub fn diff_at(
        &self,
        dir: &RepoPath,
        old: Option<TreeId>,
        new: Option<TreeId>,
    ) -> Result<Vec<FileChange>, StoreError> {
        let mut changes = Vec::new();
        self.diff_dir(dir, old, new, &mut changes)?;
        Ok(changes)
    }

    /// Diffs the directory `dir` between two trees, adding each changed file
    /// to `changes`. `None` stands for a directory that doesn't exist.
    fn diff_dir(
        &self,
        dir: &RepoPath,
        old: Option<TreeId>,
        new: Option<TreeId>,
        changes: &mut Vec<FileChange>,
    ) -> Result<(), StoreError> {
        if old == new {
            return Ok(());
        }
        let read = |id: Option<TreeId>| id.map(|id| self.get(id)).transpose();
        let (old, new): (Tree, Tree) = (
            read(old)?.unwrap_or_default(),
            read(new)?.unwrap_or_default(),
        );
        let withheld = self.withheld_under(dir);
        let mut names: Vec<&EntryName> =
            old.iter().chain(new.iter()).map(|(name, _)| name).collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            let path = dir.join(name);
            let readable = |entry: Option<TreeEntry>| {
                entry.filter(|entry| Self::readable(withheld, &path, entry))
            };
            let (old, new) = (
                readable(old.get(name.as_str()).copied()),
                readable(new.get(name.as_str()).copied()),
            );
            if old == new {
                continue;
            }
            let old_file = old.and_then(TreeEntry::file);
            let new_file = new.and_then(TreeEntry::file);
            if old_file.is_some() || new_file.is_some() {
                changes.push(FileChange {
                    path: path.clone(),
                    old: old_file,
                    new: new_file,
                });
            }
            let old_tree = old.and_then(TreeEntry::subtree);
            let new_tree = new.and_then(TreeEntry::subtree);
            self.diff_dir(&path, old_tree, new_tree, changes)?;
        }
        Ok(())
    }
}

/// The result of merging two trees that each changed a common base.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merge {
    /// The merged tree, holding both sides' changes. Where they conflict, it
    /// holds what the kind of merge leaves there.
    pub tree: TreeId,
    /// New trees and blobs to store before publishing the result.
    pub objects: Vec<EncodedObject>,
    /// The paths both sides changed in different ways, with what the merge
    /// left at each.
    pub conflicts: Conflicts,
}

enum Rename {
    Resolved(Option<TreeEntry>),
    Disputed,
}

/// What a merge leaves at a path both sides changed in different ways.
#[derive(Clone, Copy, Debug)]
enum OnConflict {
    /// Our version.
    KeepOurs,
    /// The alternatives and an editable draft.
    Draft { markers: bool },
    /// `Store::UNKNOWN`, an entry neither side can have.
    Unknown,
}

impl<P: Platform> Store<P> {
    /// Merges `ours` and `theirs` from `base`, taking one-sided changes and
    /// combining independent edits to regular text files by line. Edits follow
    /// unique unchanged renames in the same directory. With no base, every
    /// path counts as changed. Conflicts keep `ours`, including withheld
    /// directories both sides changed. Skips identical subtrees.
    ///
    /// # Errors
    ///
    /// Fails if a tree that differs cannot be read.
    pub fn merge(
        &self,
        base: Option<TreeId>,
        ours: TreeId,
        theirs: TreeId,
    ) -> Result<Merge, StoreError> {
        self.merge_with(base, ours, theirs, OnConflict::KeepOurs)
    }

    /// Merges like [`Store::merge`], keeping unresolved alternatives in the
    /// tree. Text drafts keep our lines at overlaps unless `markers` is set,
    /// in which case they show both sides. Other conflicts keep our version.
    ///
    /// # Errors
    ///
    /// Fails if a tree that differs, or a file that conflicts, cannot be read.
    pub fn merge_draft(
        &self,
        base: Option<TreeId>,
        ours: TreeId,
        theirs: TreeId,
        markers: bool,
    ) -> Result<Merge, StoreError> {
        self.merge_with(base, ours, theirs, OnConflict::Draft { markers })
    }

    /// The entry a merge of merge bases leaves where they conflict. Its id
    /// belongs to no object, so it equals neither side of a later merge from
    /// it. That merge never reads under it either: any change at or under its
    /// path conflicts, since the bases may have had a directory there.
    const UNKNOWN: TreeEntry = TreeEntry {
        kind: EntryKind::File,
        id: ObjectId::from_bytes([0; ObjectId::LEN]),
    };

    /// Merges like [`Store::merge`], but puts `Store::UNKNOWN` where both
    /// sides changed a path. This is how several merge bases become one, so
    /// that a merge from the result conflicts at those paths unless both sides
    /// agree.
    ///
    /// # Errors
    ///
    /// Fails if a tree that differs cannot be read.
    pub fn merge_bases(
        &self,
        base: Option<TreeId>,
        ours: TreeId,
        theirs: TreeId,
    ) -> Result<Merge, StoreError> {
        self.merge_with(base, ours, theirs, OnConflict::Unknown)
    }

    fn merge_with(
        &self,
        base: Option<TreeId>,
        ours: TreeId,
        theirs: TreeId,
        on_conflict: OnConflict,
    ) -> Result<Merge, StoreError> {
        let mut merge = Merge {
            tree: ours,
            objects: Vec::new(),
            conflicts: Conflicts::default(),
        };
        if ours == theirs || Some(theirs) == base || Some(ours) == base {
            if Some(ours) == base {
                merge.tree = theirs;
            }
            return Ok(merge);
        }
        let merged = self.merge_dir(
            &RepoPath::root(),
            base,
            Some(ours),
            Some(theirs),
            on_conflict,
            &mut merge,
        )?;
        merge.tree = if let Some(tree) = merged {
            tree.id.into()
        } else {
            let empty = Tree::default().encode();
            let id = empty.id().into();
            merge.objects.push(empty);
            id
        };
        merge.objects.sort_unstable_by_key(EncodedObject::id);
        merge.objects.dedup_by_key(|tree| tree.id());
        Ok(merge)
    }

    fn follow_renames<'a>(base: &'a Tree, sides: [&'a Tree; 2]) -> HashMap<&'a EntryName, Rename> {
        let mut result = HashMap::new();
        for [renamed, edited] in [sides, [sides[1], sides[0]]] {
            let mut candidates = HashMap::new();
            for (name, original) in base {
                if matches!(original.kind, EntryKind::File | EntryKind::Executable)
                    && renamed.get(name.as_str()).is_none()
                    && edited.get(name.as_str()).is_none_or(|changed| {
                        changed != original
                            && matches!(changed.kind, EntryKind::File | EntryKind::Executable)
                    })
                {
                    candidates.insert(original.id, (name, None));
                }
            }
            if candidates.is_empty() {
                continue;
            }
            for (name, original) in base {
                if candidates
                    .get(&original.id)
                    .is_some_and(|(source, _)| *source != name)
                {
                    candidates.remove(&original.id);
                }
            }
            for (name, entry) in renamed {
                if let Some((source, destination)) = candidates.get_mut(&entry.id) {
                    if destination.is_none()
                        && base.get(source.as_str()) == Some(entry)
                        && base.get(name.as_str()).is_none()
                        && edited.get(name.as_str()).is_none()
                    {
                        *destination = Some(name);
                    } else {
                        candidates.remove(&entry.id);
                    }
                }
            }
            for (source, destination) in candidates.into_values() {
                if let Some(destination) = destination {
                    if let Some(&changed) = edited.get(source.as_str()) {
                        result.insert(source, Rename::Resolved(None));
                        result.insert(destination, Rename::Resolved(Some(changed)));
                    } else {
                        result.insert(destination, Rename::Disputed);
                    }
                }
            }
        }
        result
    }

    /// Merges three versions of the directory `dir`, base, ours and theirs,
    /// `None` standing for one that doesn't exist. Resolves conflicts as
    /// `on_conflict` says and records the trees it makes and the conflicts in
    /// `merge`. Returns the merged directory, or `None` if it's empty.
    fn merge_dir(
        &self,
        dir: &RepoPath,
        base: Option<TreeId>,
        ours: Option<TreeId>,
        theirs: Option<TreeId>,
        on_conflict: OnConflict,
        merge: &mut Merge,
    ) -> Result<Option<TreeEntry>, StoreError> {
        let read = |id: Option<TreeId>| id.map(|id| self.get(id)).transpose();
        let (base, ours, theirs): (Tree, Tree, Tree) = (
            read(base)?.unwrap_or_default(),
            read(ours)?.unwrap_or_default(),
            read(theirs)?.unwrap_or_default(),
        );
        let mut names: Vec<&EntryName> = [&base, &ours, &theirs]
            .into_iter()
            .flat_map(|tree| {
                tree.iter()
                    .map(|(name, _)| name)
                    .chain(tree.conflicts().keys())
            })
            .collect();
        names.sort_unstable();
        names.dedup();
        let withheld = self.withheld_under(dir);
        let renames = if withheld.is_none()
            && [&base, &ours, &theirs]
                .iter()
                .all(|tree| tree.conflicts().is_empty())
        {
            Self::follow_renames(&base, [&ours, &theirs])
        } else {
            HashMap::new()
        };
        let mut merged = Tree::default();
        for name in names {
            let values = [&base, &ours, &theirs]
                .map(|tree| (tree.get(name.as_str()).copied(), tree.conflicts().get(name)));
            let [b, l, r] = values;
            let [base, ours, theirs] = values.map(|(entry, _)| entry);
            let path = dir.join(name);
            let selected = match renames.get(name) {
                Some(Rename::Resolved(entry)) => Some((*entry, None)),
                None if l == r || b == r => Some(l),
                None if b == l => Some(r),
                Some(Rename::Disputed) | None => None,
            };
            let entry = if let Some((entry, conflict)) = selected {
                if let Some(conflict) = conflict {
                    merged.set_conflict(name.clone(), conflict.clone());
                }
                entry
            } else if withheld.is_none_or(|access| access.reads_under(&path))
                && values.iter().all(|(_, c)| c.is_none())
                && base != Some(Self::UNKNOWN)
                && ours.is_none_or(|ours| ours.kind.is_tree())
                && theirs.is_none_or(|theirs| theirs.kind.is_tree())
            {
                let subtree = |entry: Option<TreeEntry>| entry.and_then(TreeEntry::subtree);
                self.merge_dir(
                    &dir.join(name),
                    subtree(base),
                    subtree(ours),
                    subtree(theirs),
                    on_conflict,
                    merge,
                )?
            } else {
                let inherited = values.iter().any(|(_, c)| c.is_some());
                let edited = values.iter().any(|(_, c)| c.is_some_and(|c| c.edited));
                let readable = withheld.is_none_or(|a| a.reads(&path));
                let mut terms = Vec::new();
                let mut inputs = [base.filter(|_| b.1.is_none()), ours, theirs];
                if inherited {
                    for (entry, conflict) in [l, b, r] {
                        if let Some(existing) = conflict {
                            terms.extend_from_slice(existing.terms());
                        } else {
                            terms.push(entry.filter(|entry| *entry != Self::UNKNOWN));
                        }
                    }
                    if readable && base != Some(Self::UNKNOWN) && b.1.is_none() {
                        Self::cancel(&mut terms, [l.1, r.1], edited);
                        match terms.as_slice() {
                            [single] => {
                                if let Some(entry) = single {
                                    merged.insert(name.clone(), *entry);
                                }
                                continue;
                            }
                            [left, original, right] if !edited => {
                                inputs = [*original, *left, *right];
                                terms.clear();
                            }
                            _ => {}
                        }
                    }
                }
                let (written, conflict) = if readable {
                    self.merge_file(inputs, on_conflict, merge)?
                } else {
                    (ours, true)
                };
                if terms.is_empty() {
                    if !conflict {
                        if let Some(entry) = written {
                            merged.insert(name.clone(), entry);
                        }
                        continue;
                    }
                    let [base, ours, theirs] = inputs;
                    terms.extend([ours, base.filter(|e| *e != Self::UNKNOWN), theirs]);
                }
                if matches!(on_conflict, OnConflict::Draft { .. })
                    && let Some(value) = Conflict::new(terms, edited)
                {
                    merged.set_conflict(name.clone(), value);
                }
                // INVARIANT: paths come in order, each once.
                merge.conflicts.push(Conflicted {
                    path: dir.join(name),
                    written: written.map(|entry| entry.id),
                });
                written
            };
            if let Some(entry) = entry {
                merged.insert(name.clone(), entry);
            }
        }
        Ok(Self::finish_directory(&merged, &mut merge.objects))
    }

    fn cancel(terms: &mut Vec<Option<TreeEntry>>, inherited: [Option<&Conflict>; 2], edited: bool) {
        let mut counts = HashMap::new();
        for (index, &entry) in terms.iter().enumerate() {
            *counts.entry(entry).or_insert(0_isize) += if index.is_multiple_of(2) { 1 } else { -1 };
        }
        if counts.values().all(|&count| count >= 0) {
            let mut bases = inherited
                .into_iter()
                .flatten()
                .flat_map(|c| c.terms().iter().skip(1).step_by(2));
            if let Some(base) =
                bases.find(|&base| (edited || base.is_none()) && counts.get(base) == Some(&0))
            {
                counts.remove(base);
            } else if edited {
                return;
            }
        }
        let mut remaining = [Vec::new(), Vec::new()];
        for (index, entry) in terms.drain(..).enumerate() {
            if let Some(count) = counts.get_mut(&entry) {
                let sign = if index.is_multiple_of(2) { 1 } else { -1 };
                if count.signum() != sign {
                    continue;
                }
                *count -= sign;
            } else if remaining[index % 2].contains(&entry) {
                continue;
            }
            remaining[index % 2].push(entry);
        }
        let [sides, bases] = remaining;
        let mut sides = sides.into_iter();
        terms.extend(sides.next());
        for (base, side) in bases.into_iter().zip(sides) {
            terms.extend([base, side]);
        }
        if !edited && terms.len() == 3 && terms[0] == terms[2] {
            terms.truncate(1);
        }
    }

    fn finish_directory(tree: &Tree, objects: &mut Vec<EncodedObject>) -> Option<TreeEntry> {
        if tree.is_empty() {
            return None;
        }
        let object = tree.encode();
        let entry = TreeEntry {
            kind: tree.kind(),
            id: object.id(),
        };
        objects.push(object);
        Some(entry)
    }

    fn merge_file(
        &self,
        [base, ours, theirs]: [Option<TreeEntry>; 3],
        mode: OnConflict,
        merge: &mut Merge,
    ) -> Result<(Option<TreeEntry>, bool), StoreError> {
        let unresolved = match mode {
            OnConflict::Unknown => Some(Self::UNKNOWN),
            _ => ours,
        };
        let content = |entry: Option<TreeEntry>| match entry {
            None => Ok(Some(Vec::new())),
            Some(entry) if matches!(entry.kind, EntryKind::File | EntryKind::Executable) => {
                self.try_blob(entry.id)
            }
            Some(_) => Ok(None),
        };
        let (Some(original), Some(left), Some(right)) =
            (content(base)?, content(ours)?, content(theirs)?)
        else {
            return Ok((unresolved, true));
        };
        if [&original, &left, &right]
            .iter()
            .any(|bytes| bytes.contains(&0))
        {
            return Ok((unresolved, true));
        }
        let labels =
            matches!(mode, OnConflict::Draft { markers: true }).then_some(["ours", "theirs"]);
        let (bytes, conflict) = if base.is_some() && ours.is_some() && theirs.is_some() {
            Conflicts::merge_text([&original, &left, &right], labels)
        } else if let Some(labels) = labels {
            let mut bytes = Vec::new();
            Conflicts::write_markers(&mut bytes, &left, &right, labels);
            (bytes, true)
        } else {
            return Ok((unresolved, true));
        };
        if conflict && !matches!(mode, OnConflict::Draft { .. }) {
            return Ok((unresolved, true));
        }
        let kind = match (base, ours, theirs) {
            (Some(b), Some(l), Some(r)) if b.kind == l.kind => r.kind,
            _ => ours.or(theirs).map_or(EntryKind::File, |entry| entry.kind),
        };
        let file = EncodedObject::blob(&bytes);
        let entry = TreeEntry {
            kind,
            id: file.id(),
        };
        merge.objects.push(file);
        Ok((Some(entry), conflict))
    }
}

impl<P: Platform> Store<P> {
    /// Restores withheld paths and all conflicts except `resolved` from
    /// `kept` into `files`. Each resolution accepts the draft or supplies
    /// a replacement. Returns the snapshot and new directory objects.
    ///
    /// # Errors
    ///
    /// Fails if a required tree cannot be read or a file hides unresolved children.
    pub fn draft(
        &self,
        files: TreeId,
        kept: TreeId,
        resolved: &[(RepoPath, Option<TreeEntry>)],
    ) -> Result<(TreeId, Vec<EncodedObject>), StoreError> {
        if files == kept && resolved.is_empty() {
            return Ok((files, Vec::new()));
        }
        let mut trees = Vec::new();
        let tree = self
            .keep_dir(
                &RepoPath::root(),
                Some(files),
                Some(kept),
                resolved,
                &mut trees,
            )?
            .map(|e| TreeId::from(e.id));
        let tree = tree.unwrap_or_else(|| {
            let empty = Tree::default().encode();
            let id = empty.id().into();
            trees.push(empty);
            id
        });
        Ok((tree, trees))
    }

    /// Copies the withheld paths of `kept` into `files`, both versions of
    /// `dir` (`None` for one that doesn't exist). Returns the result, or `None`
    /// if it is empty.
    fn keep_dir(
        &self,
        dir: &RepoPath,
        files: Option<TreeId>,
        kept: Option<TreeId>,
        resolved: &[(RepoPath, Option<TreeEntry>)],
        trees: &mut Vec<EncodedObject>,
    ) -> Result<Option<TreeEntry>, StoreError> {
        let access = self.withheld_under(dir);
        let read = |id: Option<TreeId>| id.map(|id| self.get(id)).transpose();
        let (on_disk, held): (Tree, Tree) = (
            read(files)?.unwrap_or_default(),
            read(kept)?.unwrap_or_default(),
        );
        if access.is_none() && held.kind() == EntryKind::Tree {
            return Ok(files.map(|id| TreeEntry {
                kind: on_disk.kind(),
                id: id.into(),
            }));
        }
        let mut names: Vec<&EntryName> = on_disk
            .iter()
            .chain(held.iter())
            .map(|(name, _)| name)
            .chain(held.conflicts().keys())
            .collect();
        names.sort_unstable();
        names.dedup();
        let mut merged = Tree::default();
        for name in names {
            let path = dir.join(name);
            let replacement = resolved
                .iter()
                .find(|(at, _)| *at == path)
                .and_then(|(_, e)| *e);
            let file = replacement.or_else(|| on_disk.get(name.as_str()).copied());
            let kept = held.get(name.as_str()).copied();
            let is_tree =
                |entry: Option<TreeEntry>| entry.is_some_and(|entry| entry.kind.is_tree());
            let conflicted = kept.is_some_and(|e| e.kind == EntryKind::ConflictedTree);
            let entry = if is_tree(file) || file.is_none() && is_tree(kept) {
                if access.is_some_and(|a| !a.reads_under(&path)) {
                    kept
                } else if !conflicted && self.withheld_under(&path).is_none() {
                    file
                } else {
                    let subtree = |entry: Option<TreeEntry>| entry.and_then(TreeEntry::subtree);
                    self.keep_dir(&path, subtree(file), subtree(kept), resolved, trees)?
                }
            } else if conflicted {
                return Err(StoreError::UnresolvedDirectory(path));
            } else if access.is_none_or(|a| a.reads(&path)) {
                file
            } else {
                kept
            };
            if let Some(entry) = entry {
                merged.insert(name.clone(), entry);
            }
        }
        for (name, conflict) in held.conflicts() {
            let path = dir.join(name);
            let choice = resolved.iter().find(|(at, _)| *at == path);
            if choice.is_none() || access.is_some_and(|a| !a.reads(&path)) {
                let mut conflict = conflict.clone();
                conflict.edited |= held.get(name.as_str()) != merged.get(name.as_str());
                merged.set_conflict(name.clone(), conflict);
            }
        }
        Ok(Self::finish_directory(&merged, trees))
    }
}

/// Looks up the entries of snapshots by path, caching each tree it reads,
/// so a tree shared by several snapshots is read once.
#[derive(Debug)]
pub struct Snapshots<'a, P> {
    store: &'a Store<P>,
    trees: HashMap<TreeId, Tree>,
}

impl<'a, P: Platform> Snapshots<'a, P> {
    /// Creates a lookup over the snapshots in `store`.
    pub fn new(store: &'a Store<P>) -> Self {
        Self {
            store,
            trees: HashMap::new(),
        }
    }

    /// Returns what `snapshot` holds at `path`, or `None` if nothing is
    /// there. At the root, that's the snapshot's own tree.
    ///
    /// # Errors
    ///
    /// Fails if a tree on the way cannot be read.
    pub fn entry_at(
        &mut self,
        snapshot: TreeId,
        path: &RepoPath,
    ) -> Result<Option<TreeEntry>, StoreError> {
        let mut entry = TreeEntry {
            kind: EntryKind::Tree,
            id: snapshot.into(),
        };
        for name in path.components() {
            let Some(id) = entry.subtree() else {
                return Ok(None);
            };
            let tree = match self.trees.entry(id) {
                Entry::Occupied(tree) => tree.into_mut(),
                Entry::Vacant(vacant) => vacant.insert(self.store.get(id)?),
            };
            match tree.get(name) {
                Some(&next) => entry = next,
                None => return Ok(None),
            }
        }
        Ok(Some(entry))
    }

    /// Computes the input digest of the record whose trees are `trees`, with
    /// one lookup per path of `inputs`. Returns `None` if `inputs` read the
    /// target and the record is on no target, or the store lacks its base.
    ///
    /// # Errors
    ///
    /// Fails if a record, or a tree on the way to a path, cannot be read.
    pub fn input_digest(
        &mut self,
        trees: &mut InputTrees,
        inputs: &Inputs,
    ) -> Result<Option<Digest>, StoreError> {
        let target = if inputs.target_paths.is_empty() {
            None
        } else {
            let Some(state) = trees.target(self.store)? else {
                return Ok(None);
            };
            Some(state)
        };
        let snapshot = trees.snapshot;
        inputs
            .digest(|source, path| match (source, target) {
                (InputSource::Snapshot, _) => self.entry_at(snapshot, path),
                (InputSource::Target, Some(state)) => self.entry_at(state, path),
                // INVARIANT: there's a state whenever there are target paths.
                (InputSource::Target, None) => Ok(None),
            })
            .map(Some)
    }
}

/// The trees a record's input digest reads: its snapshot, and the state of
/// the target it is on, read once when first needed.
#[derive(Clone, Copy, Debug)]
pub struct InputTrees {
    snapshot: TreeId,
    target: TargetState,
}

/// The state of the target a record is on.
#[derive(Clone, Copy, Debug)]
enum TargetState {
    /// Not read yet: the state of the acceptance that a revision's base leads
    /// to.
    Unread(Base),
    /// Read: `None` if the record is on no target, or the store lacks its
    /// base.
    Read(Option<TreeId>),
}

impl InputTrees {
    /// Returns the state of the target the record is on, reading it from
    /// `store` the first time.
    fn target<P: Platform>(&mut self, store: &Store<P>) -> Result<Option<TreeId>, StoreError> {
        let state = match self.target {
            TargetState::Read(state) => state,
            TargetState::Unread(base) => store.base_state(base)?,
        };
        self.target = TargetState::Read(state);
        Ok(state)
    }
}

impl<P: Platform> Store<P> {
    /// Returns the snapshot `base` names: an acceptance's state or a revision's
    /// snapshot.
    ///
    /// # Errors
    ///
    /// Fails if the record cannot be read.
    pub fn base_snapshot(&self, base: Base) -> Result<TreeId, StoreError> {
        Ok(match base {
            Base::Acceptance(id) => self.get(id)?.body().state,
            Base::Revision(id) => self.get(id)?.snapshot,
        })
    }

    /// Returns the trees that the input digest of `record` reads (see
    /// [`InputTrees`]). A statement has none, and a snapshot is on no target.
    ///
    /// # Errors
    ///
    /// Fails if the record cannot be read.
    pub fn input_trees(&self, record: RecordId) -> Result<Option<InputTrees>, StoreError> {
        let (snapshot, target) = match record {
            RecordId::Snapshot(id) => (id, TargetState::Read(None)),
            RecordId::Revision(id) => {
                let revision = self.get(id)?;
                (revision.snapshot, TargetState::Unread(revision.base))
            }
            RecordId::Acceptance(id) => {
                let state = self.get(id)?.body().state;
                (state, TargetState::Read(Some(state)))
            }
            RecordId::Statement(_) => return Ok(None),
        };
        Ok(Some(InputTrees { snapshot, target }))
    }

    /// Returns the snapshot of a record: a revision's snapshot, an acceptance's
    /// state, or the snapshot itself. Statements have none.
    ///
    /// # Errors
    ///
    /// Fails if the record cannot be read.
    pub fn snapshot_of(&self, record: RecordId) -> Result<Option<TreeId>, StoreError> {
        Ok(match record {
            RecordId::Snapshot(id) => Some(id),
            RecordId::Revision(id) => Some(self.get(id)?.snapshot),
            RecordId::Acceptance(id) => Some(self.get(id)?.body().state),
            RecordId::Statement(_) => None,
        })
    }
}

/// A durable mark in the store's `fetching/` directory, saying a snapshot is
/// being fetched. A fetch publishes trees before their contents, so the mark
/// keeps an interrupted fetch from being taken for a whole snapshot (see
/// [`Store::holds`]). Dropping it without [`Fetching::done`] leaves the
/// mark; fetching the snapshot again completes it.
#[derive(Debug)]
pub struct Fetching {
    path: PathBuf,
}

impl Fetching {
    /// Removes the mark. Call it once everything fetched is durable. If a crash
    /// loses the removal, the snapshot is just fetched again.
    ///
    /// # Errors
    ///
    /// Fails if the mark cannot be removed.
    pub fn done(self) -> Result<(), StoreError> {
        match fs::remove_file(&self.path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(StoreError::io(&self.path, error))
            }
            _ => Ok(()),
        }
    }
}

impl<P: Platform> Store<P> {
    /// The directory holding the marks of snapshots being fetched.
    const FETCHING: &str = "fetching";

    fn fetching_path(&self, snapshot: TreeId) -> PathBuf {
        self.root().join(Self::FETCHING).join(snapshot.to_hex())
    }

    /// Returns whether the store holds all of `snapshot`: it has the root, and
    /// no unfinished fetch of it (see [`Fetching`]).
    ///
    /// # Errors
    ///
    /// Fails like [`Store::contains`].
    pub fn holds(&self, snapshot: TreeId) -> Result<bool, StoreError> {
        Ok(self.contains(snapshot.into())? && !self.fetching_path(snapshot).exists())
    }

    /// Returns those of `snapshots` that the store [holds](Store::holds) whole,
    /// in order.
    ///
    /// # Errors
    ///
    /// Fails like [`Store::contains`].
    pub fn held_whole(
        &self,
        snapshots: impl IntoIterator<Item = TreeId>,
    ) -> Result<Vec<TreeId>, StoreError> {
        let mut held = Vec::new();
        for snapshot in snapshots {
            if self.holds(snapshot)? {
                held.push(snapshot);
            }
        }
        Ok(held)
    }

    /// Marks `snapshot` as being fetched. The mark becomes durable before
    /// anything `batch` stages is published, synced together with the batch.
    ///
    /// # Errors
    ///
    /// Fails if the mark, or the directory holding it, cannot be created.
    pub fn fetching(&self, snapshot: TreeId, batch: &Batch<'_, P>) -> Result<Fetching, StoreError> {
        let dir = self.root().join(Self::FETCHING);
        if !dir.is_dir() {
            fs::create_dir_all(&dir).map_err(|source| StoreError::io(&dir, source))?;
            self.sync_dir(self.root())?;
        }
        let path = dir.join(snapshot.to_hex());
        File::create(&path).map_err(|source| StoreError::io(&path, source))?;
        batch.sync_first(&path);
        batch.sync_first(dir);
        Ok(Fetching { path })
    }
}

/// An object of a snapshot and its path, as [`Store::added`] lists them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    /// Its path: the root for the snapshot's own tree.
    pub path: RepoPath,
    /// The object and its kind.
    pub entry: TreeEntry,
}

/// The part of a snapshot that [`Store::added`] walks.
struct Scope<'p>(&'p [RepoPath]);

impl Scope<'_> {
    /// Whether `path` and everything under it is in scope.
    fn covers(&self, path: &RepoPath) -> bool {
        self.0.is_empty() || self.0.iter().any(|prefix| path.starts_with(prefix))
    }

    /// Whether `path` is a directory that leads to something in scope.
    fn leads_in(&self, path: &RepoPath) -> bool {
        self.0.iter().any(|prefix| prefix.starts_with(path))
    }
}

impl<P: Platform> Store<P> {
    /// Lists objects missing from the store that `snapshot` holds at
    /// paths where `reference` has a different entry or none. An empty
    /// `paths` covers the whole snapshot. Otherwise, only changes at or
    /// under those paths are included.
    ///
    /// # Errors
    ///
    /// Fails if the store cannot read a required tree or its packs.
    pub fn missing_changes(
        &self,
        snapshot: TreeId,
        reference: TreeId,
        paths: &[RepoPath],
    ) -> Result<Vec<Placed>, StoreError> {
        let mut missing = Vec::new();
        for placed in self.added(snapshot, &[reference], paths, None)? {
            if !self.contains(placed.entry.id)? {
                missing.push(placed);
            }
        }
        Ok(missing)
    }

    /// Returns the objects of `snapshot` that none of the snapshots `have` holds
    /// at the same path, parents before children: what someone holding `have`
    /// lacks. With `paths`, only the objects under them, and the trees leading
    /// to them. With `access`, only what it allows reading, and the trees
    /// leading to it; the rest keeps its tree entries, but its content is left
    /// out. Subtrees that a `have` holds unchanged are skipped without being
    /// read, so the cost follows the size of the change. Each object appears
    /// once, at its first path.
    ///
    /// # Errors
    ///
    /// Fails if a tree of `snapshot` or of a `have` cannot be read.
    pub fn added(
        &self,
        snapshot: TreeId,
        have: &[TreeId],
        paths: &[RepoPath],
        access: Option<&PathAccess>,
    ) -> Result<Vec<Placed>, StoreError> {
        let mut added = Vec::new();
        let mut seen = HashSet::new();
        let walk = Walk {
            scope: Scope(paths),
            seen: &mut seen,
            added: &mut added,
        };
        let access = access.or(self.read_access());
        let root = RepoPath::root();
        walk.dir(self, &root, snapshot, have, Self::unsettled(access, &root))?;
        Ok(added)
    }

    /// Returns `access` if reading isn't fully allowed at and under `path`, or
    /// `None` if it is. Walks only check paths while this is some.
    fn unsettled<'a>(access: Option<&'a PathAccess>, path: &RepoPath) -> Option<&'a PathAccess> {
        access.filter(|access| access.settled(path).is_none_or(|level| level < Level::Read))
    }

    /// Returns the first path of `snapshot` whose object is neither in
    /// `supplied` nor at the same path in one of the snapshots `references`, if
    /// any. A revision may only hold content its writer supplied, or content
    /// that a snapshot it refers to holds at the same path. Subtrees a reference
    /// holds unchanged are skipped without being read.
    ///
    /// # Errors
    ///
    /// Fails if a tree of `snapshot` or of a reference cannot be read.
    pub fn unsupplied(
        &self,
        snapshot: TreeId,
        references: &[TreeId],
        supplied: &HashSet<ObjectId>,
    ) -> Result<Option<RepoPath>, StoreError> {
        self.unsupplied_dir(&RepoPath::root(), snapshot, references, supplied)
    }

    fn unsupplied_dir(
        &self,
        dir: &RepoPath,
        tree: TreeId,
        references: &[TreeId],
        supplied: &HashSet<ObjectId>,
    ) -> Result<Option<RepoPath>, StoreError> {
        if references.contains(&tree) {
            return Ok(None);
        }
        if !supplied.contains(&tree.into()) {
            return Ok(Some(dir.clone()));
        }
        let references: Vec<Tree> = references
            .iter()
            .map(|&id| self.get(id))
            .collect::<Result<_, _>>()?;
        for (name, &entry) in self.get(tree)?.references() {
            let path = dir.join(name);
            let held = references.iter().flat_map(|tree| tree.references_at(name));
            if held.clone().any(|held| *held == entry) {
                continue;
            }
            let unsupplied = match entry.subtree() {
                Some(subtree) => {
                    let held: Vec<_> = held.filter_map(|held| held.subtree()).collect();
                    self.unsupplied_dir(&path, subtree, &held, supplied)?
                }
                None => (!supplied.contains(&entry.id)).then_some(path),
            };
            if unsupplied.is_some() {
                return Ok(unsupplied);
            }
        }
        Ok(None)
    }
}

/// A walk of [`Store::added`].
struct Walk<'w> {
    scope: Scope<'w>,
    seen: &'w mut HashSet<ObjectId>,
    added: &'w mut Vec<Placed>,
}

impl Walk<'_> {
    fn dir<P: Platform>(
        mut self,
        store: &Store<P>,
        dir: &RepoPath,
        tree: TreeId,
        have: &[TreeId],
        access: Option<&PathAccess>,
    ) -> Result<Self, StoreError> {
        if have.contains(&tree) {
            return Ok(self);
        }
        if self.seen.insert(tree.into()) {
            self.added.push(Placed {
                path: dir.clone(),
                entry: TreeEntry {
                    kind: EntryKind::Tree,
                    id: tree.into(),
                },
            });
        }
        let have: Vec<Tree> = have
            .iter()
            .map(|&id| store.get(id))
            .collect::<Result<_, _>>()?;
        for (name, &entry) in store.get(tree)?.references() {
            let path = dir.join(name);
            let covered = self.scope.covers(&path);
            if !(covered || entry.kind.is_tree() && self.scope.leads_in(&path)) {
                continue;
            }
            if !Store::<P>::readable(access, &path, &entry) {
                continue;
            }
            let held = have.iter().flat_map(|tree| tree.references_at(name));
            if held.clone().any(|held| *held == entry) {
                continue;
            }
            match entry.subtree() {
                Some(subtree) => {
                    let held: Vec<_> = held.filter_map(|held| held.subtree()).collect();
                    let access = Store::<P>::unsettled(access, &path);
                    self = self.dir(store, &path, subtree, &held, access)?;
                }
                None if self.seen.insert(entry.id) => self.added.push(Placed { path, entry }),
                None => {}
            }
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_repo::{build, file};
    use origin_os::Native;

    #[test]
    fn diffs_files_across_directories() {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("the repository initializes");
        let old = build(
            &store,
            &[
                ("same", "s"),
                ("edit", "1"),
                ("gone", "g"),
                ("dir/inner", "i"),
                ("swap", "f"),
            ],
        );
        let new = build(
            &store,
            &[
                ("same", "s"),
                ("edit", "2"),
                ("added/deep", "d"),
                ("swap/now-dir", "n"),
            ],
        );

        let changes = store.diff(old, new).expect("the diff is computed");
        let summary: Vec<_> = changes
            .iter()
            .map(|c| (c.path.as_str(), c.old.is_some(), c.new.is_some()))
            .collect();
        assert_eq!(
            summary,
            [
                ("added/deep", false, true),
                ("dir/inner", true, false),
                ("edit", true, true),
                ("gone", true, false),
                ("swap", true, false),
                ("swap/now-dir", false, true),
            ]
        );
        assert_eq!(store.diff(old, old).expect("the diff is computed"), []);
        let empty = build(&store, &[]);
        assert_eq!(
            store.diff(empty, old).expect("the diff is computed").len(),
            5
        );
    }

    #[test]
    fn lists_what_the_haves_lack() {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("the repository initializes");
        let old = build(
            &store,
            &[
                ("same/a", "1"),
                ("edit/b", "2"),
                ("file", "3"),
                ("docs/x", "4"),
            ],
        );
        let new = build(
            &store,
            &[
                ("same/a", "1"),
                ("edit/b", "changed"),
                ("file/now-dir", "4"),
                ("docs/x", "4"),
                ("docs/copy", "4"),
            ],
        );
        let paths = |placed: Vec<Placed>| -> Vec<String> {
            placed
                .iter()
                .map(|placed| placed.path.to_string())
                .collect()
        };

        assert_eq!(
            paths(
                store
                    .added(new, &[old], &[], None)
                    .expect("the paths are added")
            ),
            ["/", "docs", "docs/copy", "edit", "edit/b", "file"],
            "`file/now-dir` has the content of `docs/copy`, listed first"
        );
        assert_eq!(
            store
                .added(new, &[], &[], None)
                .expect("the paths are added")
                .len(),
            8,
            "5 trees, and 5 files of 3 contents"
        );
        assert_eq!(
            store
                .added(new, &[new], &[], None)
                .expect("the paths are added"),
            []
        );
        let empty = build(&store, &[]);
        assert_eq!(
            paths(
                store
                    .added(new, &[empty, old], &[], None)
                    .expect("the paths are added")
            ),
            paths(
                store
                    .added(new, &[old], &[], None)
                    .expect("the paths are added")
            ),
            "any have holding an object is enough"
        );

        let only = |path: &str| [RepoPath::new(path).expect("the path is valid")];
        assert_eq!(
            paths(
                store
                    .added(new, &[], &only("edit/b"), None)
                    .expect("the paths are added")
            ),
            ["/", "edit", "edit/b"],
            "the trees on the way, then the path"
        );
        assert_eq!(
            paths(
                store
                    .added(new, &[old], &only("same"), None)
                    .expect("the paths are added")
            ),
            ["/"]
        );
    }

    /// The files of `tree`, by path, with their contents' ids.
    fn files(store: &Store, tree: TreeId) -> Vec<(String, ObjectId)> {
        let empty = build(store, &[]);
        store
            .diff(empty, tree)
            .expect("the diff is computed")
            .into_iter()
            .map(|change| {
                (
                    change.path.as_str().to_owned(),
                    change.new.expect("the path is in the new tree").id,
                )
            })
            .collect()
    }

    #[test]
    fn exact_renames_carry_edits_only_to_an_unambiguous_destination() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("initialize");
        let base = build(&store, &[("src/old", "original")]);
        let edited = build(&store, &[("src/old", "fixed")]);
        let renamed = build(&store, &[("src/new", "original")]);
        let expected = build(&store, &[("src/new", "fixed")]);
        let duplicate = build(&store, &[("src/old", "original"), ("src/copy", "original")]);
        for (base, ours, theirs, clean) in [
            (base, edited, renamed, true),
            (
                base,
                renamed,
                build(&store, &[("src/other", "original")]),
                false,
            ),
            (base, renamed, build(&store, &[]), false),
            (
                base,
                edited,
                build(
                    &store,
                    &[("src/new", "original"), ("src/other", "original")],
                ),
                false,
            ),
            (duplicate, edited, renamed, false),
            (
                base,
                edited,
                build(&store, &[("src/new", "different")]),
                false,
            ),
            (
                base,
                build(&store, &[("src/old", "fixed"), ("src/new", "taken")]),
                renamed,
                false,
            ),
        ] {
            for (left, right) in [(ours, theirs), (theirs, ours)] {
                let merged = store.merge(Some(base), left, right).expect("merge");
                assert_eq!(merged.conflicts.is_empty(), clean);
                if clean {
                    assert_eq!(merged.tree, expected);
                }
            }
        }

        let deleted = build(&store, &[]);
        let disputed = store
            .merge_draft(Some(base), deleted, renamed, false)
            .expect("disputed rename");
        store
            .write_all(&disputed.objects)
            .expect("save disputed rename");
        let later = store
            .merge_draft(Some(renamed), disputed.tree, expected, false)
            .expect("edit after rename");
        assert!(!later.conflicts.is_empty());
        let agreed = store
            .merge_draft(Some(deleted), disputed.tree, renamed, false)
            .expect("both sides chose the same destination");
        assert!(agreed.conflicts.is_empty());
        assert_eq!(agreed.tree, renamed);

        let removed = store
            .merge_draft(Some(base), edited, deleted, false)
            .expect("modify against deletion");
        store
            .write_all(&removed.objects)
            .expect("save deletion conflict");
        let restored = store
            .merge_draft(Some(deleted), removed.tree, base, false)
            .expect("restore the original file");
        assert!(restored.conflicts.is_empty());
        assert_eq!(restored.tree, edited);
    }

    #[test]
    fn merges_changes_to_different_files() {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("the repository initializes");
        let base = build(
            &store,
            &[
                ("src/a", "a"),
                ("src/b", "b"),
                ("gone/x", "x"),
                ("same", "s"),
            ],
        );
        let ours = build(&store, &[("src/a", "a2"), ("src/b", "b"), ("same", "s2")]);
        let theirs = build(
            &store,
            &[
                ("src/a", "a"),
                ("src/b", "b2"),
                ("gone/x", "x"),
                ("new/deep", "n"),
                ("same", "s2"),
            ],
        );
        let merge = store
            .merge(Some(base), ours, theirs)
            .expect("the trees merge");
        assert_eq!(merge.conflicts, Conflicts::default());
        let expected = build(
            &store,
            &[
                ("src/a", "a2"),
                ("src/b", "b2"),
                ("new/deep", "n"),
                ("same", "s2"),
            ],
        );
        assert_eq!(files(&store, merge.tree), files(&store, expected));
        assert_eq!(merge.tree, expected, "trees are canonical");
        assert!(
            merge
                .objects
                .iter()
                .any(|tree| tree.id() == expected.into()),
            "the merged trees are returned to be written"
        );

        let unchanged = store
            .merge(Some(base), ours, base)
            .expect("the trees merge");
        assert_eq!((unchanged.tree, unchanged.objects), (ours, Vec::new()));
    }

    #[test]
    fn conflicts_keep_ours() {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("the repository initializes");
        let base = build(
            &store,
            &[("edit", "1"), ("dir/removed", "r"), ("file", "f")],
        );
        let ours = build(
            &store,
            &[("edit", "ours"), ("dir/removed", "r2"), ("file", "f")],
        );
        let theirs = build(
            &store,
            &[("edit", "theirs"), ("file/now-dir", "d"), ("other", "o")],
        );
        let merge = store
            .merge(Some(base), ours, theirs)
            .expect("the trees merge");
        let paths: Vec<_> = merge
            .conflicts
            .paths()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            paths,
            ["dir/removed", "edit"],
            "both edited `edit`; ours edited what theirs removed"
        );
        let expected = build(
            &store,
            &[
                ("edit", "ours"),
                ("dir/removed", "r2"),
                ("file/now-dir", "d"),
                ("other", "o"),
            ],
        );
        assert_eq!(files(&store, merge.tree), files(&store, expected));

        let unrelated = store.merge(None, ours, theirs).expect("the trees merge");
        let paths: Vec<_> = unrelated
            .conflicts
            .paths()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(paths, ["edit", "file"]);
    }

    #[test]
    fn looks_entries_up_by_path() {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("the repository initializes");
        let root = build(&store, &[("src/lib.rs", "lib"), ("README", "r")]);
        let mut snapshots = Snapshots::new(&store);
        let mut at = |path: &str| {
            snapshots
                .entry_at(root, &RepoPath::new(path).expect("the path is valid"))
                .expect("the snapshot reads")
        };

        assert_eq!(at("src/lib.rs"), Some(file("lib")));
        assert_eq!(
            at("").expect("the revision exists").id,
            root.into(),
            "the root is the snapshot"
        );
        assert!(at("src").expect("the revision exists").kind.is_tree());
        for missing in ["nope", "src/nope", "README/inside"] {
            assert_eq!(at(missing), None, "{missing}");
        }
    }
}

#[cfg(test)]
mod withheld_tests {
    use origin_os::Native;
    use origin_shared::access::{Level, PathAccess};

    use super::*;
    use crate::test_repo::build;

    fn path(path: &str) -> RepoPath {
        RepoPath::new(path).expect("the path is valid")
    }

    /// Builds a snapshot of `src/lib.rs` and `secrets/key` for each of `keys`,
    /// the content of `secrets/key`, in a store that lacks `secrets` because its
    /// remote withholds it.
    fn withheld(keys: &[&str]) -> (tempfile::TempDir, Store, Vec<TreeId>) {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("the repository initializes");
        let snapshots: Vec<_> = keys
            .iter()
            .map(|key| build(&store, &[("src/lib.rs", "lib"), ("secrets/key", key)]))
            .collect();
        let secrets: Vec<ObjectId> = snapshots
            .iter()
            .map(|&snapshot| {
                Snapshots::new(&store)
                    .entry_at(snapshot, &path("secrets"))
                    .expect("the snapshot reads")
                    .expect("the entry exists")
                    .id
            })
            .collect();
        store.remove(&secrets).expect("the entry is removed");
        let readable = PathAccess::new(Level::Write, [(path("secrets"), Level::None)]);
        (dir, store.with_withheld(readable), snapshots)
    }

    #[test]
    fn withheld_paths_are_never_read() {
        let (_dir, store, snapshots) = withheld(&["a", "b", "c"]);
        let [base, ours, theirs] = snapshots[..] else {
            unreachable!()
        };
        assert_eq!(
            store.diff(base, ours).expect("the diff is computed"),
            [],
            "only the secret differs"
        );
        let merge = store
            .merge(Some(base), ours, theirs)
            .expect("the trees merge");
        assert_eq!(
            merge.conflicts.paths(),
            [path("secrets")],
            "compared by id, as a file"
        );
        assert_eq!(
            store
                .merge(Some(base), base, theirs)
                .expect("the trees merge")
                .tree,
            theirs
        );
        let walked = store
            .added(ours, &[], &[], None)
            .expect("the paths are added");
        assert!(
            walked
                .iter()
                .all(|placed| !placed.path.starts_with(&path("secrets")))
        );
    }

    #[test]
    fn snapshots_keep_withheld_paths_as_they_were() {
        let (_dir, store, snapshots) = withheld(&["a"]);
        let kept = snapshots[0];
        let files = build(&store, &[("src/lib.rs", "edited"), ("new", "n")]);
        let (tree, trees) = store
            .draft(files, kept, &[])
            .expect("the withheld records are kept");
        store.write_all(&trees).expect("the objects are stored");
        let changes = store.diff(kept, tree).expect("the diff is computed");
        let paths: Vec<_> = changes.iter().map(|change| change.path.as_str()).collect();
        assert_eq!(paths, ["new", "src/lib.rs"]);
        let secrets = |tree| {
            Snapshots::new(&store)
                .entry_at(tree, &path("secrets"))
                .expect("the snapshot reads")
        };
        assert_eq!(secrets(tree), secrets(kept), "the secret stays as it was");

        let unchanged = build(&store, &[("src/lib.rs", "lib")]);
        assert_eq!(
            store
                .draft(unchanged, kept, &[])
                .expect("the withheld records are kept")
                .0,
            kept
        );
    }
}
