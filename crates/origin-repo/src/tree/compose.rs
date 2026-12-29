//! Compose independent changes to the same snapshot.

use std::collections::{BTreeMap, HashSet};

use super::{
    Conflicted, Conflicts, Digest, EncodedObject, EntryKind, EntryName, HashMap, Merge, OnConflict,
    PartialResolution, Platform, Recipe, Record, RepoPath, Resolution, ResolutionOrigins,
    ResolutionReplay, RevisionId, Snapshots, Store, StoreError, Tree, TreeEntry, TreeId,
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
        snapshots: &Snapshots<'_, P>,
        base: Option<TreeId>,
        objects: &mut Vec<EncodedObject>,
    ) -> Result<Option<Tree>, StoreError> {
        let mut tree: Tree = base
            .map(|id| match snapshots.trees.get(&id) {
                Some(tree) => Ok(tree.clone()),
                None => snapshots.store.get(id),
            })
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
            let Some(subtree) = changes.build(snapshots, dir, objects)? else {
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

impl<P: Platform> Snapshots<'_, P> {
    /// Locate carried blocks in the target on which they were finally resolved.
    ///
    /// # Errors
    ///
    /// Fails if a target tree or blob cannot be read.
    pub fn locate_incoming(
        &mut self,
        choice: &mut Resolution,
        origins: &ResolutionOrigins,
    ) -> Result<(), StoreError> {
        if choice.hunks.iter().any(|h| {
            origins.ranges.get(&h.id).is_some_and(|files| {
                files
                    .iter()
                    .any(|(tree, path, _)| *tree != choice.source || *path != choice.path)
            })
        }) && let Some(entry) = self.entry_at(choice.source, &choice.path)?
            && let Some([bytes]) = self.store.text_inputs([Some(entry)])?
        {
            self.project_ranges(
                choice.hunks.iter_mut().map(|h| (h.id, &mut h.theirs)),
                origins,
                entry,
                &bytes,
            )?;
        }
        Ok(())
    }

    fn project_ranges<'a>(
        &mut self,
        blocks: impl Iterator<Item = (Digest, &'a mut origin_shared::landing::LineRange)>,
        origins: &ResolutionOrigins,
        before: TreeEntry,
        prior: &[u8],
    ) -> Result<(), StoreError> {
        let mut projections = HashMap::new();
        for (id, block) in blocks {
            let Some(ranges) = origins.ranges.get(&id) else {
                continue;
            };
            let mut extent: Option<std::ops::Range<usize>> = None;
            let mut precise = false;
            let check = ranges.len() > 1 && !origins.expanded.contains(&id);
            for (tree, path, range) in ranges {
                let Some(entry) = self.entry_at(*tree, path)? else {
                    continue;
                };
                let (at, exact) = if entry == before {
                    let Some(start) = range.start.checked_sub(1) else {
                        continue;
                    };
                    (start..start.saturating_add(range.count), true)
                } else {
                    let key = (entry.id, check);
                    if let std::collections::hash_map::Entry::Vacant(slot) = projections.entry(key)
                    {
                        let Some([bytes]) = self.store.text_inputs([Some(entry)])? else {
                            continue;
                        };
                        slot.insert(super::TextMerge::project_base(&bytes, prior, check));
                    }
                    let Some(mapped) = projections[&key](*range) else {
                        continue;
                    };
                    mapped
                };
                if exact && !precise {
                    extent = None;
                    precise = true;
                } else if precise && !exact {
                    continue;
                }
                if let Some(all) = &mut extent {
                    all.start = all.start.min(at.start);
                    all.end = all.end.max(at.end);
                } else {
                    extent = Some(at);
                }
            }
            if let Some(at) = extent {
                *block = at.into();
            }
        }
        Ok(())
    }

    /// Find disputed edits the branch made independently before pulling.
    ///
    /// # Errors
    ///
    /// Fails if a tree or file cannot be read.
    pub fn clean_choices(
        &mut self,
        head: RevisionId,
        later_pulls: usize,
        tree: TreeId,
        [prior, local]: [Option<TreeEntry>; 2],
        decisions: &[Resolution],
    ) -> Result<Vec<Resolution>, StoreError> {
        let mut matches = Vec::new();
        if prior != local {
            for decision in decisions {
                if decision.head == head || decision.hunks.is_empty() {
                    continue;
                }
                let source = self.entry_at(decision.source, &decision.path)?;
                if let Some([ours, old, incoming]) =
                    self.store.text_inputs([local, prior, source])?
                {
                    let hunks = super::TextMerge::matched(
                        &ours,
                        &old,
                        &incoming,
                        &decision.hunks,
                        super::Origin {
                            path: &decision.path,
                            entries: [prior, local, source],
                        },
                    );
                    if !hunks.is_empty() {
                        matches.push(Resolution {
                            head,
                            later_pulls,
                            tree,
                            marked: None,
                            source: decision.source,
                            path: decision.path.clone(),
                            hunks,
                            checked: Vec::new(),
                        });
                    }
                }
            }
        }
        Ok(matches)
    }
}

impl Merge {
    /// Follow a path through the target renames applied by this replay.
    #[must_use]
    pub fn destination(&self, path: &RepoPath) -> Option<&RepoPath> {
        self.renamed.get(&Recipe::key(path))
    }

    /// Use the choices all branches share as the input for later edits.
    /// Record the source of expanded blocks in `origins`, paths to replay
    /// in `agreed` and the target with missing choices applied in `adjusted`.
    /// Return `None` for conflicting paths.
    ///
    /// # Errors
    ///
    /// Fails if a tree or file cannot be read.
    pub fn resolution_base<P: Platform>(
        &self,
        store: &Store<P>,
        [base, target]: [TreeId; 2],
        choices: HashMap<RepoPath, Vec<Resolution>>,
        origins: &mut ResolutionOrigins,
        agreed: &mut HashSet<RepoPath>,
        adjusted: &mut HashMap<RevisionId, ResolutionReplay>,
    ) -> Result<Option<Self>, StoreError> {
        let mut snapshots = Snapshots::new(store);
        let mut merged = Self::clean(base);
        let mut edits = BTreeMap::new();
        let mut replayed = Vec::new();
        let mut fills = Vec::new();
        for (path, trees) in choices {
            let mut heads = Vec::new();
            let mut branches = HashMap::new();
            for choice in &trees {
                branches.entry(choice.head).or_insert_with(|| {
                    heads.push(choice);
                    heads.len() - 1
                });
            }
            let entries = heads
                .iter()
                .map(|t| snapshots.entry_at(t.tree, &path))
                .collect::<Result<Vec<_>, _>>()?;
            let Some(&first) = entries.first() else {
                continue;
            };
            let marked = snapshots.entry_at(self.tree, &path)?;
            let mut shared = first;
            if entries.iter().all(|entry| *entry == first) {
                replayed.push(path.clone());
            } else {
                shared = Some(Store::<P>::UNKNOWN);
                if let Some(original) = marked
                    && entries
                        .iter()
                        .all(|e| e.is_some_and(|entry| entry.kind == original.kind))
                    && let Some([mut text, mut common]) = store.text_inputs([marked, first])?
                {
                    let mut recorded = self.conflicts.at(&path).to_vec();
                    let mut sources = Vec::new();
                    let mut seen = HashSet::new();
                    for choice in &trees {
                        if choice.hunks.is_empty() {
                            continue;
                        }
                        let entry = snapshots.entry_at(choice.source, &choice.path)?;
                        let side = branches[&choice.head];
                        if let Some([incoming]) = store.text_inputs([entry])? {
                            let earlier = if heads[side].tree == choice.tree {
                                None
                            } else {
                                let saved = snapshots.entry_at(choice.tree, &path)?;
                                store.text_inputs([saved])?.map(|[bytes]| bytes)
                            };
                            let mut checked = None;
                            let mut saved = None;
                            let marked = if let Some([tree, resolved]) = choice.marked {
                                let entry = snapshots.entry_at(resolved, &choice.path)?;
                                let unchanged = entry == snapshots.entry_at(choice.tree, &path)?;
                                if !unchanged {
                                    saved = store.text_inputs([entry])?.map(|[bytes]| bytes);
                                }
                                if unchanged || saved.is_some() {
                                    checked = Some(choice.checked.as_slice());
                                }
                                let original = snapshots.entry_at(tree, &choice.path)?;
                                store.text_inputs([original])?.map(|[bytes]| bytes)
                            } else {
                                None
                            };
                            let latest = if seen.insert(choice.head) {
                                let tip = store.get(choice.head)?.snapshot;
                                let current = snapshots.entry_at(tip, &path)?;
                                if current == entries[side] {
                                    None
                                } else {
                                    store.text_inputs([current])?.map(|[bytes]| bytes)
                                }
                            } else {
                                None
                            };
                            sources.push(crate::conflict::BlockChoice {
                                latest,
                                side,
                                marked,
                                incoming,
                                earlier,
                                hunks: &choice.hunks,
                                checked,
                                saved,
                            });
                        }
                    }
                    let mut answers = vec![common];
                    for &other in &entries[1..] {
                        let Some([bytes]) = store.text_inputs([other])? else {
                            answers.clear();
                            break;
                        };
                        answers.push(bytes);
                    }
                    if answers.is_empty() {
                        edits.insert(path, shared);
                        continue;
                    }
                    let mut marked = Vec::new();
                    let incoming = snapshots.entry_at(target, &path)?;
                    let bytes = store.text_inputs([incoming])?;
                    let mut agreements = HashMap::new();
                    let missing = super::TextMerge::overlay(
                        &text,
                        bytes.as_ref().map(|[v]| v.as_slice()),
                        &mut marked,
                        (&mut recorded, |id, range, contributors| {
                            let mut ranges = origins.ranges.remove(&id).unwrap_or_default();
                            for source in contributors {
                                if let Some(others) = origins.ranges.get(source) {
                                    ranges.extend_from_slice(others);
                                }
                            }
                            if let Some(range) = range {
                                origins.expanded.insert(id);
                                ranges.push((target, path.clone(), range));
                            }
                            ranges.sort_unstable_by(|(tree, path, a), (other, name, b)| {
                                (tree, path, a.start, a.count).cmp(&(other, name, b.start, b.count))
                            });
                            ranges.dedup();
                            origins.ranges.insert(id, ranges);
                        }),
                        &sources,
                        &mut answers,
                        &mut agreements,
                    );
                    for (side, answer, target) in missing {
                        if let (Some(entry), Some(before)) = (incoming, entries[side]) {
                            let after = merged.blob(before.kind, &answer);
                            let onto = merged.blob(entry.kind, &target);
                            let choice = heads[side];
                            fills.push((
                                choice.head,
                                path.clone(),
                                PartialResolution {
                                    source: choice.path.clone(),
                                    before,
                                    after,
                                    target: onto,
                                },
                            ));
                        }
                    }
                    if !marked.is_empty() {
                        text = marked;
                    }
                    common = std::mem::take(&mut answers[0]);
                    for bytes in &answers[1..] {
                        common = super::TextMerge::common(
                            &text,
                            &recorded,
                            [&common, bytes],
                            &agreements,
                        );
                    }
                    if !recorded.is_empty() {
                        replayed.push(path.clone());
                        let written = merged.blob(original.kind, &text);
                        merged.conflicts.push_unsorted(Conflicted {
                            path: path.clone(),
                            written: Some(written.id),
                            hunks: recorded,
                        });
                    }
                    shared = Some(merged.blob(original.kind, &common));
                }
            }
            edits.insert(path, shared);
        }
        merged.conflicts.sort_paths();
        let result = merged.finish(store, edits)?;
        if result.is_some() {
            agreed.extend(replayed);
            for (head, path, entries) in fills {
                adjusted
                    .entry(head)
                    .or_default()
                    .partial
                    .insert(path, entries);
            }
        }
        Ok(result)
    }

    /// Overlay just the moved files from a stored replay onto the common
    /// pull, following renames on the target. Returns `None` if a path
    /// would have to be both a file and a directory.
    ///
    /// # Errors
    ///
    /// Fails if a required tree cannot be read.
    pub fn move_base<P: Platform>(
        &self,
        store: &Store<P>,
        base: TreeId,
        mut paths: HashSet<Digest>,
    ) -> Result<Option<Self>, StoreError> {
        for (old, new) in &self.renamed {
            if paths.contains(old) {
                paths.insert(Recipe::key(new));
            }
        }
        let edits = store
            .diff(base, self.tree)?
            .into_iter()
            .filter(|file| paths.contains(&Recipe::key(&file.path)))
            .map(|file| (file.path, file.new))
            .collect();
        Self::clean(base).finish(store, edits)
    }

    pub(super) fn clean(tree: TreeId) -> Self {
        Self {
            tree,
            objects: Vec::new(),
            conflicts: Conflicts::default(),
            absorbed: HashSet::new(),
            transplanted: HashSet::new(),
            renamed: HashMap::new(),
            locations: HashMap::new(),
        }
    }

    pub(super) fn finish<P: Platform>(
        mut self,
        store: &Store<P>,
        edits: BTreeMap<RepoPath, Option<TreeEntry>>,
    ) -> Result<Option<Self>, StoreError> {
        Ok(self.patch(&Snapshots::new(store), edits)?.then_some(self))
    }

    pub(super) fn patch<P: Platform>(
        &mut self,
        snapshots: &Snapshots<'_, P>,
        edits: BTreeMap<RepoPath, Option<TreeEntry>>,
    ) -> Result<bool, StoreError> {
        let mut patch = Patch::default();
        for (path, entry) in edits {
            if patch.insert(&path, entry).is_none() {
                return Ok(false);
            }
        }
        let Some(tree) = patch.build(snapshots, Some(self.tree), &mut self.objects)? else {
            return Ok(false);
        };
        let root = tree.encode();
        self.tree = root.id().into();
        self.objects.push(root);
        self.objects.sort_unstable_by_key(EncodedObject::id);
        self.objects.dedup_by_key(|object| object.id());
        Ok(true)
    }
}

impl<P: Platform> Store<P> {
    /// Replay lagging edits over agreed choices and leave pending disputes
    /// for the merge between heads. Other files replay against the target.
    /// Returns no pair if either overlay would cross a file boundary.
    ///
    /// # Errors
    ///
    /// Fails if a required tree cannot be read.
    pub fn convergence_inputs(
        &self,
        [base, head, state]: [TreeId; 3],
        [prior, shared]: [TreeId; 2],
        paths: &HashSet<RepoPath>,
        (inherited, origins): (&Conflicts, &ResolutionOrigins),
        replay: &ResolutionReplay,
        renamed: &HashMap<RepoPath, RepoPath>,
    ) -> Result<Option<[Merge; 2]>, StoreError> {
        let mut snapshots = Snapshots::new(self);
        let mut left = BTreeMap::new();
        let mut right = BTreeMap::new();
        let mut target = Merge::clean(state);
        let mut sources = HashMap::new();
        for path in paths {
            let from = replay.sources.get(path).unwrap_or(path);
            let old = snapshots.entry_at(prior, from)?;
            let local = snapshots.entry_at(head, from)?;
            let transferred =
                old.is_some() && local.is_none() || replay.moved.contains(&Recipe::key(path));
            if local.is_none() && transferred && !inherited.at(path).is_empty() {
                continue;
            }
            if let Some(choice) = replay.partial.get(path) {
                let from = if snapshots.entry_at(base, from)?.is_none() {
                    &choice.source
                } else {
                    from
                };
                if snapshots.entry_at(base, from)? == snapshots.entry_at(state, path)? {
                    left.insert(from.clone(), Some(choice.before));
                    right.insert(path.clone(), Some(choice.after));
                    sources.insert(path, from);
                } else {
                    right.insert(path.clone(), Some(choice.target));
                }
                continue;
            }
            if old.is_none()
                && renamed
                    .iter()
                    .any(|(from, to)| to == path && paths.contains(from))
            {
                continue;
            }
            if old != local && !replay.untouched.contains(path) {
                if !replay.transfers && transferred {
                    continue;
                }
                if local.is_some() {
                    let mut check = Merge::clean(prior);
                    self.merge_file(
                        path.clone(),
                        [old, local, snapshots.entry_at(base, from)?],
                        OnConflict::Unknown,
                        &mut check,
                    )?;
                    if !check.conflicts.is_empty() {
                        continue;
                    }
                }
            }
            let name = if let Some(name) = renamed.get(path)
                && paths.contains(name)
                && old.is_some()
                && snapshots.entry_at(head, name)?.is_none()
                && snapshots.entry_at(state, path)?.is_none()
            {
                name
            } else {
                path
            };
            left.insert(from.clone(), old);
            right.insert(name.clone(), snapshots.entry_at(shared, name)?);
            sources.insert(name, from);
        }
        for (path, entry) in &mut right {
            let disputed = inherited.at(path);
            let from = sources.get(path).copied().unwrap_or(path);
            let before = left
                .get(from)
                .copied()
                .unwrap_or(snapshots.entry_at(base, from)?);
            let local = snapshots.entry_at(head, from)?;
            if before == local {
                continue;
            }
            let preserve = from != path
                && (replay.partial.contains_key(path)
                    || local.is_some() && before == snapshots.entry_at(state, path)?);
            let labels = ["working copy", "other workspaces"];
            if !disputed.is_empty()
                && let (Some(before), Some(local), Some(incoming)) = (before, local, *entry)
                && let Some(bytes) =
                    self.text_inputs([Some(before), Some(local), Some(incoming)])?
                && let Some(answer) =
                    super::TextMerge::keep_edits(bytes.each_ref().map(Vec::as_slice), {
                        let mut blocks = disputed.to_vec();
                        snapshots.project_ranges(
                            blocks.iter_mut().map(|h| (h.id, &mut h.base)),
                            origins,
                            before,
                            &bytes[0],
                        )?;
                        blocks
                    })
            {
                if from == path {
                    *entry = Some(target.blob(incoming.kind, &answer));
                    continue;
                }
                let origin = super::Origin {
                    path,
                    entries: [Some(before), Some(local), Some(incoming)],
                };
                let render = if preserve {
                    super::Render::Markers(labels)
                } else {
                    super::Render::None
                };
                let text =
                    origin.merge_text([&bytes[0], &bytes[1], &answer], render, [&[]; 3], false);
                if let Some(content) = text.content {
                    let blob = target.blob(origin.merged_kind(), &content);
                    if !text.hunks.is_empty() {
                        target.conflicts.push_unsorted(Conflicted {
                            path: path.clone(),
                            written: Some(blob.id),
                            hunks: text.hunks,
                        });
                    }
                    *entry = Some(blob);
                    left.insert(from.clone(), Some(local));
                    continue;
                }
            }
            if from != path {
                let mut check = Merge::clean(shared);
                let clean = Conflicts::default();
                let mode = if preserve {
                    OnConflict::Mark(labels, [&clean; 3])
                } else {
                    OnConflict::Unknown
                };
                let adjusted =
                    self.merge_file(path.clone(), [before, local, *entry], mode, &mut check)?;
                if check.conflicts.is_empty() || preserve {
                    target.conflicts = target.conflicts.with(check.conflicts);
                    target.objects.extend(check.objects);
                    left.insert(from.clone(), local);
                    *entry = adjusted;
                } else {
                    left.remove(from);
                    *entry = snapshots.entry_at(state, path)?;
                }
            }
        }
        let first = Merge::clean(base).finish(self, left)?;
        let second = target.finish(self, right)?;
        Ok(first.zip(second).map(|(a, b)| [a, b]))
    }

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
