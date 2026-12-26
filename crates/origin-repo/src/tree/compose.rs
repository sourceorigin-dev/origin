//! Compose independent changes to the same snapshot.

use std::collections::BTreeMap;

use super::{
    Conflicts, EncodedObject, EntryKind, EntryName, HashMap, Merge, OnConflict, Platform, Record,
    RepoPath, Store, StoreError, Tree, TreeEntry, TreeId,
};

#[derive(Default)]
struct Patch {
    files: BTreeMap<EntryName, Option<TreeEntry>>,
    dirs: BTreeMap<EntryName, Self>,
}

impl Patch {
    fn insert(&mut self, path: &RepoPath, file: Option<TreeEntry>) -> Option<()> {
        let mut parent = self;
        let mut parts = path.components().peekable();
        while let Some(part) = parts.next() {
            let name = EntryName::new(part).ok()?;
            if parent.files.contains_key(&name) {
                return None;
            }
            if parts.peek().is_none() {
                if parent.dirs.contains_key(&name) {
                    return None;
                }
                parent.files.insert(name, file);
                return Some(());
            }
            parent = parent.dirs.entry(name).or_default();
        }
        None
    }

    fn build<P: Platform>(
        self,
        store: &Store<P>,
        base: Option<TreeId>,
        objects: &mut Vec<EncodedObject>,
    ) -> Result<Option<Tree>, StoreError> {
        let mut tree: Tree = base
            .map(|id| store.get(id))
            .transpose()?
            .unwrap_or_default();
        for (name, entry) in self.files {
            if tree.get(name.as_str()).is_some_and(|e| e.kind.is_tree()) {
                return Ok(None);
            }
            if let Some(entry) = entry {
                tree.insert(name, entry);
            } else {
                tree.remove(name.as_str());
            }
        }
        for (name, changes) in self.dirs {
            let dir = match tree.get(name.as_str()) {
                Some(e) if e.kind.is_tree() => e.subtree(),
                Some(_) => return Ok(None),
                None => None,
            };
            let Some(subtree) = changes.build(store, dir, objects)? else {
                return Ok(None);
            };
            if subtree.is_empty() {
                tree.remove(name.as_str());
            } else {
                let object = subtree.encode();
                tree.insert(
                    name,
                    TreeEntry {
                        kind: EntryKind::Tree,
                        id: object.id(),
                    },
                );
                objects.push(object);
            }
        }
        Ok(Some(tree))
    }
}

impl Merge {
    pub(super) fn clean(tree: TreeId) -> Self {
        Self {
            tree,
            objects: Vec::new(),
            conflicts: Conflicts::default(),
            renamed: HashMap::new(),
            locations: HashMap::new(),
        }
    }

    pub(super) fn finish<P: Platform>(
        mut self,
        store: &Store<P>,
        edits: BTreeMap<RepoPath, Option<TreeEntry>>,
    ) -> Result<Option<Self>, StoreError> {
        let mut patch = Patch::default();
        for (path, entry) in edits {
            if patch.insert(&path, entry).is_none() {
                return Ok(None);
            }
        }
        let Some(tree) = patch.build(store, Some(self.tree), &mut self.objects)? else {
            return Ok(None);
        };
        let root = tree.encode();
        self.tree = root.id().into();
        self.objects.push(root);
        self.objects.sort_unstable_by_key(EncodedObject::id);
        self.objects.dedup_by_key(|object| object.id());
        Ok(Some(self))
    }
}

impl<P: Platform> Store<P> {
    /// Combines snapshots made from the same base. Coalesces identical edits
    /// and merges up to two distinct versions of an existing text file.
    /// Returns `None` for unresolved conflicts, more than two edits per
    /// path, file/directory changes or limited read access.
    ///
    /// # Errors
    ///
    /// Fails if a required tree or file cannot be read.
    pub fn compose(&self, base: TreeId, sides: &[TreeId]) -> Result<Option<Merge>, StoreError> {
        if self.read_access().is_some_and(|a| !a.reads_all()) {
            return Ok(None);
        }
        let mut inputs = sides.to_vec();
        inputs.sort_unstable();
        inputs.dedup();
        let root = self.get(base)?;
        let read = |chunk: &[TreeId]| -> Result<_, StoreError> {
            let mut changes = Vec::new();
            let snapshots = super::Snapshots::new(self);
            for &id in chunk {
                if id != base {
                    snapshots.diff_entries(
                        &RepoPath::root(),
                        &root,
                        &self.get(id)?,
                        &mut changes,
                    )?;
                }
            }
            Ok(changes)
        };
        let chunks = if inputs.len() < 32 {
            vec![read(&inputs)]
        } else {
            Self::on_every_core(&inputs, read)
        };
        let mut groups = BTreeMap::new();
        for chunk in chunks {
            for change in chunk? {
                let (_, versions) = groups
                    .entry(change.path)
                    .or_insert((change.old, Vec::new()));
                if !versions.contains(&change.new) {
                    if versions.len() == 2 {
                        return Ok(None);
                    }
                    versions.push(change.new);
                }
            }
        }
        let mut merge = Merge::clean(base);
        let mut edits = BTreeMap::new();
        for (path, (old, versions)) in groups {
            let file = match versions[..] {
                [file] => file,
                [Some(a), Some(b)]
                    if [a, b]
                        .iter()
                        .all(|e| matches!(e.kind, EntryKind::File | EntryKind::Executable))
                        && old.is_some_and(|entry| {
                            matches!(entry.kind, EntryKind::File | EntryKind::Executable)
                        }) =>
                {
                    let result = self.merge_file(
                        path.clone(),
                        [old, Some(a), Some(b)],
                        OnConflict::KeepOurs,
                        &mut merge,
                    )?;
                    if !merge.conflicts.is_empty() {
                        return Ok(None);
                    }
                    result
                }
                _ => return Ok(None),
            };
            edits.insert(path, file);
        }
        merge.finish(self, edits)
    }
}
