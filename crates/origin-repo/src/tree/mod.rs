//! Comparing trees, merging them, and looking up what they hold.
//!
//! In a repository whose remote withholds some paths (see
//! [`Store::with_withheld`]), nothing here reads the withheld content:
//! diffs skip withheld paths, merges compare them by id, and walks leave
//! them out.

mod compose;
mod moves;

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::PathBuf;

use origin_os::Platform;
use origin_shared::access::{Level, PathAccess};
use origin_shared::landing::{ConflictHunk, Projection};
use origin_shared::object::DecodeError;
use origin_shared::{
    Base, Digest, EncodedObject, EntryKind, EntryName, InputSource, Inputs, ObjectId, Record,
    RecordId, RepoPath, Tree, TreeEntry, TreeId,
};

use crate::conflict::{Conflicted, Conflicts, Locations, Origin, Render, TextMerge};
pub use moves::Moves;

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

impl Origin<'_> {
    fn merge_text(
        self,
        [base, left, right]: [&[u8]; 3],
        render: Render<'_>,
        recorded: [&[ConflictHunk]; 3],
        structural: bool,
    ) -> TextMerge {
        let mut text = TextMerge::merge(base, left, right, render, recorded, self);
        if structural
            && let [overlap] = text.hunks.as_slice()
            && overlap.base.count == 0
            && recorded.iter().all(|side| side.is_empty())
            && let Some(content) =
                origin_merge::reconcile(self.path.as_str(), base, [left, right], overlap.base.start)
        {
            text.content = Some(content);
            text.hunks.clear();
        }
        text
    }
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
        Snapshots::new(self).diff_at(dir, old, new)
    }
}

impl<P: Platform> Snapshots<'_, P> {
    /// Makes the trees in `objects` available for lookup before they are stored.
    ///
    /// # Errors
    ///
    /// Fails if an object kind or a tree cannot be decoded.
    pub fn include(&mut self, objects: &[EncodedObject]) -> Result<(), StoreError> {
        for object in objects {
            let id = object.id();
            let decode = |source| StoreError::Decode { id, source };
            if object.kind().map_err(decode)? == origin_shared::ObjectKind::Tree {
                self.trees
                    .insert(id.into(), object.decode_as().map_err(decode)?);
            }
        }
        Ok(())
    }

    pub(crate) fn diff_at(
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
        let read = |id: Option<TreeId>| match id {
            Some(id) => match self.trees.get(&id) {
                Some(tree) => Ok(std::borrow::Cow::Borrowed(tree)),
                None => self.store.get(id).map(std::borrow::Cow::Owned),
            },
            None => Ok(std::borrow::Cow::Owned(Tree::default())),
        };
        let (old, new) = (read(old)?, read(new)?);
        self.diff_entries(dir, &old, &new, changes)
    }

    fn diff_entries(
        &self,
        dir: &RepoPath,
        old: &Tree,
        new: &Tree,
        changes: &mut Vec<FileChange>,
    ) -> Result<(), StoreError> {
        let withheld = self.store.withheld_under(dir);
        let mut left = old.iter().peekable();
        let mut right = new.iter().peekable();
        loop {
            let name = match (left.peek(), right.peek()) {
                (Some(&(a, _)), Some(&(b, _))) => a.min(b),
                (Some(&(a, _)), None) | (None, Some(&(a, _))) => a,
                (None, None) => break,
            };
            let old = left.next_if(|(n, _)| *n == name).map(|(_, e)| *e);
            let new = right.next_if(|(n, _)| *n == name).map(|(_, e)| *e);
            if old == new {
                continue;
            }
            let path = dir.join(name);
            let readable = |entry: Option<TreeEntry>| {
                entry.filter(|entry| Store::<P>::readable(withheld, &path, entry))
            };
            let (old, new) = (readable(old), readable(new));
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
    /// New blobs and trees to store before publishing the snapshot.
    pub objects: Vec<EncodedObject>,
    /// The paths the merge could not combine, with what it left at each.
    pub conflicts: Conflicts,
    pub(crate) locations: HashMap<ObjectId, Locations>,
    /// What our side and theirs moved, each from the other side's snapshot to
    /// `tree`. Leaves out moves that conflict.
    pub moves: [Moves; 2],
    /// Objects to read that the store does not hold.
    inputs: HashMap<ObjectId, EncodedObject>,
}

impl Merge {
    fn blob(&mut self, kind: EntryKind, bytes: &[u8]) -> TreeEntry {
        let file = EncodedObject::blob(bytes);
        let id = file.id();
        self.objects.push(file);
        TreeEntry { kind, id }
    }
}

/// What a merge leaves at a path both sides changed in different ways.
#[derive(Clone, Copy, Debug)]
pub enum OnConflict<'l> {
    /// Our version.
    KeepOurs,
    /// Mark each unresolved text overlap with these labels. Each block recorded
    /// for the base, ours and theirs, in that order, is one unit. Keeps ours
    /// where a conflict cannot be marked.
    Mark([&'l str; 2], [&'l Conflicts; 3]),
    /// Our version, without markers. Records this projection with each text
    /// overlap.
    Project(Projection),
    /// `Store::UNKNOWN`, an entry neither side can have.
    Unknown,
}

impl<P: Platform> Store<P> {
    /// Combines changes from `ours` and `theirs` relative to `base`. Merges
    /// readable text files present in all three trees by line. Keeps `ours`
    /// at unresolved paths, including those with missing blobs. Without a
    /// base, every path on either side counts as added.
    ///
    /// # Errors
    ///
    /// Fails if a required tree is missing or a tree or blob cannot be read or decoded.
    pub fn merge(
        &self,
        base: Option<TreeId>,
        ours: TreeId,
        theirs: TreeId,
    ) -> Result<Merge, StoreError> {
        self.merge_with(base, ours, theirs, OnConflict::KeepOurs, HashMap::new())
    }

    /// The entry a merge of merge bases leaves where they conflict. Its id
    /// belongs to no object, so it equals neither side of a later merge from
    /// it. That merge never reads under it either: any change at or under its
    /// path conflicts, since the bases may have had a directory there.
    const UNKNOWN: TreeEntry = TreeEntry {
        kind: EntryKind::File,
        id: ObjectId::from_bytes([0; ObjectId::LEN]),
    };

    /// Merges like [`Store::merge_moved`], placing an unknown entry at unresolved
    /// paths, in place of any directory there or file above. A later merge using
    /// this base conflicts there unless both sides agree. Writes the objects it
    /// makes.
    ///
    /// # Errors
    ///
    /// Fails if a required tree is missing, a tree or blob cannot be read,
    /// decoded or written, or a conflict is at a path no tree can hold.
    pub fn merge_bases(
        &self,
        base: Option<TreeId>,
        sides: [TreeId; 2],
        moves: [&Moves; 2],
    ) -> Result<Merge, StoreError> {
        let mut merge = self.merge_moved(base, sides, moves, OnConflict::Unknown)?;
        self.write_all(&merge.objects)?;
        merge.tree = self.forget(merge.tree, &merge.conflicts.paths())?;
        Ok(merge)
    }

    /// Returns `tree` with an unknown entry at each of `paths`, which are sorted,
    /// in place of any directory there or file above. Writes the trees it makes.
    fn forget(&self, tree: TreeId, paths: &[RepoPath]) -> Result<TreeId, StoreError> {
        let mut snapshots = Snapshots::new(self);
        let mut unknown = BTreeMap::new();
        for path in paths {
            let mut outermost = path.clone();
            for above in path.ancestors() {
                let entry = snapshots.entry_at(tree, &above)?;
                if paths.binary_search(&above).is_ok() || entry.is_some_and(|e| !e.kind.is_tree()) {
                    outermost = above;
                }
            }
            unknown.insert(outermost, Some(Self::UNKNOWN));
        }
        let id = tree.into();
        let source = DecodeError::NonCanonical("conflicting path");
        let marked = Merge::clean(tree)
            .finish(self, unknown)?
            .ok_or(StoreError::Decode { id, source })?;
        self.write_all(&marked.objects)?;
        Ok(marked.tree)
    }

    fn merge_with(
        &self,
        base: Option<TreeId>,
        ours: TreeId,
        theirs: TreeId,
        on_conflict: OnConflict<'_>,
        inputs: HashMap<ObjectId, EncodedObject>,
    ) -> Result<Merge, StoreError> {
        let mut merge = Merge::clean(ours);
        merge.inputs = inputs;
        let merged = self.merge_dir(
            &RepoPath::root(),
            base,
            Some(ours),
            Some(theirs),
            on_conflict,
            &mut merge,
        )?;
        merge.tree = if let Some(tree) = merged {
            tree
        } else {
            let empty = Tree::default().encode();
            let id = empty.id().into();
            merge.objects.push(empty);
            id
        };
        merge.conflicts.sort_paths();
        merge.objects.sort_unstable_by_key(EncodedObject::id);
        merge.objects.dedup_by_key(|object| object.id());
        Ok(merge)
    }

    fn follow_renames<'a>(
        base: &'a Tree,
        sides: [&'a Tree; 2],
    ) -> HashMap<&'a EntryName, Option<TreeEntry>> {
        let mut result = HashMap::new();
        for [renamed, edited] in [sides, [sides[1], sides[0]]] {
            let mut candidates = HashMap::new();
            for (name, original) in base {
                if matches!(original.kind, EntryKind::File | EntryKind::Executable)
                    && renamed.get(name.as_str()).is_none()
                    && let Some(&changed) = edited.get(name.as_str())
                    && changed != *original
                    && matches!(changed.kind, EntryKind::File | EntryKind::Executable)
                {
                    candidates.insert(original.id, (name, changed, None));
                }
            }
            if candidates.is_empty() {
                continue;
            }
            for (name, original) in base {
                if candidates
                    .get(&original.id)
                    .is_some_and(|(source, _, _)| *source != name)
                {
                    candidates.remove(&original.id);
                }
            }
            for (name, entry) in renamed {
                if let Some((source, _, destination)) = candidates.get_mut(&entry.id) {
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
            for (source, changed, destination) in candidates.into_values() {
                if let Some(destination) = destination {
                    result.insert(source, None);
                    result.insert(destination, Some(changed));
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
        on_conflict: OnConflict<'_>,
        merge: &mut Merge,
    ) -> Result<Option<TreeId>, StoreError> {
        if ours == theirs || base == theirs {
            return Ok(ours);
        }
        if base == ours {
            return Ok(theirs);
        }
        let read = |id: Option<TreeId>| {
            id.map(|id| match merge.inputs.get(&id.into()) {
                Some(object) => object.decode_as().map_err(|source| StoreError::Decode {
                    id: id.into(),
                    source,
                }),
                None => self.get(id),
            })
            .transpose()
        };
        let (base, ours, theirs): (Tree, Tree, Tree) = (
            read(base)?.unwrap_or_default(),
            read(ours)?.unwrap_or_default(),
            read(theirs)?.unwrap_or_default(),
        );
        let mut names: Vec<&EntryName> = [&base, &ours, &theirs]
            .into_iter()
            .flat_map(|tree| tree.iter().map(|(name, _)| name))
            .collect();
        names.sort_unstable();
        names.dedup();
        let withheld = self.withheld_under(dir);
        let renames = if withheld.is_none()
            && !matches!(on_conflict, OnConflict::Mark(_,sides) if sides.iter().any(|side| !side.is_empty()))
        {
            Self::follow_renames(&base, [&ours, &theirs])
        } else {
            HashMap::new()
        };
        let mut merged = Tree::default();
        for name in names {
            let [base, ours, theirs] =
                [&base, &ours, &theirs].map(|tree| tree.get(name.as_str()).copied());
            let readable = withheld.is_none_or(|access| access.reads_under(&dir.join(name)));
            let entry = if let Some(&renamed) = renames.get(name) {
                renamed
            } else if ours == theirs || base == theirs {
                ours
            } else if base == ours {
                theirs
            } else if readable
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
                .map(|tree| TreeEntry {
                    kind: EntryKind::Tree,
                    id: tree.into(),
                })
            } else {
                self.merge_file(dir.join(name), [base, ours, theirs], on_conflict, merge)?
            };
            if let Some(entry) = entry {
                merged.insert(name.clone(), entry);
            }
        }
        if merged.is_empty() {
            return Ok(None);
        }
        let encoded = merged.encode();
        let id = encoded.id().into();
        merge.objects.push(encoded);
        Ok(Some(id))
    }

    /// Merges regular text files and their executable bits. Returns the entry
    /// selected by `mode` for conflicts and records any unresolved ranges in
    /// `merge`. Fails if a blob cannot be read or decoded.
    fn merge_file(
        &self,
        path: RepoPath,
        [base, ours, theirs]: [Option<TreeEntry>; 3],
        mode: OnConflict<'_>,
        merge: &mut Merge,
    ) -> Result<Option<TreeEntry>, StoreError> {
        let (render, recorded) = match mode {
            OnConflict::Mark(labels, conflicts) => (
                Render::Markers(labels),
                conflicts.map(|side| side.at(&path)),
            ),
            OnConflict::Project(p) => (Render::Project(p), [&[][..]; 3]),
            _ => (Render::None, [&[][..]; 3]),
        };
        let mut written = match mode {
            OnConflict::Unknown => Some(Self::UNKNOWN),
            _ => ours,
        };
        let base = base.filter(|entry| *entry != Self::UNKNOWN);
        let entries = [base, ours, theirs];
        let mut hunks = Vec::new();
        if self.read_access().is_none_or(|access| access.reads(&path))
            && let Some([original, left, right]) = self.text_inputs(entries, &merge.inputs)?
        {
            let kind = match (base, ours, theirs) {
                (Some(base), Some(ours), Some(theirs)) if base.kind == ours.kind => theirs.kind,
                _ => ours.or(theirs).map_or(EntryKind::File, |entry| entry.kind),
            };
            let origin = Origin {
                path: &path,
                entries,
            };
            if entries.iter().all(Option::is_some) {
                let text = origin.merge_text(
                    [&original, &left, &right],
                    render,
                    recorded,
                    !matches!(mode, OnConflict::Unknown),
                );
                hunks = text.hunks;
                if let Some(content) = text.content {
                    let blob = merge.blob(kind, &content);
                    if recorded.iter().any(|side| !side.is_empty()) {
                        merge.locations.insert(blob.id, Locations::new(&content));
                    }
                    written = Some(blob);
                    if hunks.is_empty() {
                        return Ok(written);
                    }
                }
            } else if matches!(mode, OnConflict::KeepOurs | OnConflict::Mark(..))
                || matches!(render, Render::Project(_)) && ours.is_some()
            {
                let id = origin.id(0);
                let mut marked = Vec::new();
                if let Render::Markers(labels) = render {
                    Conflicts::write_markers(&mut marked, &left, &right, labels, id);
                    written = Some(merge.blob(kind, &marked));
                }
                let span =
                    |bytes: &[u8]| (0..bytes.split_inclusive(|&b| b == b'\n').count()).into();
                hunks.push(ConflictHunk {
                    id,
                    base: span(&original),
                    ours: span(&left),
                    theirs: span(&right),
                    marked: (!marked.is_empty()).then(|| span(&marked)),
                    projection: match render {
                        Render::Project(p) => Some(Projection {
                            span: Some(span(&left)),
                            ..p
                        }),
                        _ => None,
                    },
                });
            }
            if matches!(render, Render::Project(_))
                && [&original, &left, &right]
                    .iter()
                    .any(|bytes| str::from_utf8(bytes).is_err())
            {
                hunks.clear();
            }
        }
        merge.conflicts.push_unsorted(Conflicted {
            path,
            written: written.map(|entry| entry.id),
            hunks,
        });
        Ok(written)
    }

    /// Returns the text inputs, treating absent entries as empty. Reads blobs
    /// from `made` before the store.
    /// Returns `None` for missing blobs, binary content or non-file entries.
    /// Fails if a blob cannot be read or decoded.
    fn text_inputs<const N: usize>(
        &self,
        entries: [Option<TreeEntry>; N],
        made: &HashMap<ObjectId, EncodedObject>,
    ) -> Result<Option<[Vec<u8>; N]>, StoreError> {
        let mut inputs = std::array::from_fn(|_| Vec::new());
        for (entry, bytes) in entries.into_iter().zip(&mut inputs) {
            let Some(entry) = entry else { continue };
            if entry == Self::UNKNOWN
                || !matches!(entry.kind, EntryKind::File | EntryKind::Executable)
            {
                return Ok(None);
            }
            let id = entry.id;
            let text = match made.get(&id) {
                Some(object) => match object.blob_content() {
                    Ok(content) => Some(content.to_vec()),
                    Err(source) => return Err(StoreError::Decode { id, source }),
                },
                None => self.try_blob(id)?,
            };
            let Some(text) = text else {
                return Ok(None);
            };
            if text.contains(&0) {
                return Ok(None);
            }
            *bytes = text;
        }
        Ok(Some(inputs))
    }
}

impl<P: Platform> Store<P> {
    /// Returns the working copy's tree `files`, with the withheld paths taken
    /// from `kept`, the revision the working copy was. Files the user cannot
    /// read are never in the working copy, so this keeps them in its snapshots
    /// as they were. Returns the tree and the trees it made, which the store may
    /// not have yet. Only the directories leading to withheld paths are read.
    ///
    /// # Errors
    ///
    /// Fails if a tree on the way cannot be read.
    pub fn keep_withheld(
        &self,
        files: TreeId,
        kept: TreeId,
    ) -> Result<(TreeId, Vec<EncodedObject>), StoreError> {
        let mut trees = Vec::new();
        let tree = self.keep_dir(&RepoPath::root(), Some(files), Some(kept), &mut trees)?;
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
        trees: &mut Vec<EncodedObject>,
    ) -> Result<Option<TreeId>, StoreError> {
        let Some(access) = self.withheld_under(dir) else {
            return Ok(files);
        };
        if files == kept {
            return Ok(files);
        }
        let read = |id: Option<TreeId>| id.map(|id| self.get(id)).transpose();
        let (on_disk, held): (Tree, Tree) = (
            read(files)?.unwrap_or_default(),
            read(kept)?.unwrap_or_default(),
        );
        let mut names: Vec<&EntryName> = on_disk
            .iter()
            .chain(held.iter())
            .map(|(name, _)| name)
            .collect();
        names.sort_unstable();
        names.dedup();
        let mut merged = Tree::default();
        for name in names {
            let path = dir.join(name);
            let file = on_disk.get(name.as_str()).copied();
            let kept = held.get(name.as_str()).copied();
            let is_tree =
                |entry: Option<TreeEntry>| entry.is_some_and(|entry| entry.kind.is_tree());
            let entry = if is_tree(file) || file.is_none() && is_tree(kept) {
                if access.reads_under(&path) {
                    let subtree = |entry: Option<TreeEntry>| entry.and_then(TreeEntry::subtree);
                    self.keep_dir(&path, subtree(file), subtree(kept), trees)?
                        .map(|tree| TreeEntry {
                            kind: EntryKind::Tree,
                            id: tree.into(),
                        })
                } else {
                    kept
                }
            } else if access.reads(&path) {
                file
            } else {
                kept
            };
            if let Some(entry) = entry {
                merged.insert(name.clone(), entry);
            }
        }
        if merged.is_empty() {
            return Ok(None);
        }
        let encoded = merged.encode();
        let id = encoded.id().into();
        trees.push(encoded);
        Ok(Some(id))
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

    /// Whether `snapshot`, a merge of merge bases, has an unknown entry at or above
    /// `path`. See [`Store::merge_bases`].
    fn unknown(&mut self, snapshot: TreeId, path: &RepoPath) -> Result<bool, StoreError> {
        for path in path.ancestors() {
            if self.entry_at(snapshot, &path)? == Some(Store::<P>::UNKNOWN) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Returns whether two snapshots hold the same at each of `paths`.
    fn agree<'p>(
        &mut self,
        [a, b]: [TreeId; 2],
        paths: impl IntoIterator<Item = &'p RepoPath>,
    ) -> Result<bool, StoreError> {
        for path in paths {
            if a != b && self.entry_at(a, path)? != self.entry_at(b, path)? {
                return Ok(false);
            }
        }
        Ok(true)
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
        for (name, &entry) in &self.get(tree)? {
            let path = dir.join(name);
            let held = references.iter().filter_map(|tree| tree.get(name.as_str()));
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
        for (name, &entry) in &store.get(tree)? {
            let path = dir.join(name);
            let covered = self.scope.covers(&path);
            if !(covered || entry.kind.is_tree() && self.scope.leads_in(&path)) {
                continue;
            }
            if !Store::<P>::readable(access, &path, &entry) {
                continue;
            }
            let held = have.iter().filter_map(|tree| tree.get(name.as_str()));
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
    fn composing_one_file_applies_shared_edits_once_and_rejects_competing_edits() {
        let repo = crate::test_repo::Repo::new("");
        let file = |text| repo.files(&[("src/code", text)]);
        let base = file("a\nb\nc\nd\ne\n");
        let a = file("header\na\nB\nc\nd\ne\n");
        let b = file("header\na\nb\nc\nD\ne\n");
        let c = file("a\nb\nd\ne\n");
        let expected = file("header\na\nB\nD\ne\n");
        let combine = |sides: &[_]| repo.store.compose(base, sides).expect("compose");
        for sides in [[a, b, c, a], [c, a, b, base]] {
            assert_eq!(combine(&sides).expect("independent").tree, expected);
        }
        for other in [
            file("other\na\nb\nc\nd\ne\n"),
            file("a\nb\nC\nd\ne\n"),
            file("a\nb\nc\nd\ne\0\n"),
            repo.files(&[]),
        ] {
            assert!(combine(&[a, b, c, other]).is_none());
        }
        let no_newline = file("a\nb\nc\nd\ne");
        let append = file("a\nb\nc\nd\ne\nf\n");
        assert!(combine(&[a, no_newline, append]).is_none());
    }

    #[test]
    fn composing_same_base_snapshots_is_order_independent_and_rejects_collisions() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let store = Store::new(dir.path().join(".origin"), Native::default());
        store.init().expect("initialize");
        let make = |x: &str, y: &str, files: &[(&str, &str)]| {
            let text = format!("{x}\ngap\n{y}\n");
            store
                .write_all(&[EncodedObject::blob(text.as_bytes())])
                .expect("code");
            let mut entries = vec![("src/code", text.as_str())];
            entries.extend_from_slice(files);
            build(&store, &entries)
        };
        let base = make("x", "y", &[]);
        let a = make("X", "y", &[("src/a", "a")]);
        let b = make("x", "Y", &[("other/b", "b")]);
        let expected = make("X", "Y", &[("src/a", "a"), ("other/b", "b")]);
        for sides in [[a, b, a], [b, a, base], [a, a, b]] {
            let merged = store
                .compose(base, &sides)
                .expect("compose")
                .expect("independent");
            assert_eq!(merged.tree, expected);
        }
        for other in [
            make("Z", "y", &[]),
            make("x", "y", &[("src/a/nested", "a")]),
        ] {
            assert!(store.compose(base, &[a, other]).expect("compose").is_none());
        }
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
            .keep_withheld(files, kept)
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
                .keep_withheld(unchanged, kept)
                .expect("the withheld records are kept")
                .0,
            kept
        );
    }
}
