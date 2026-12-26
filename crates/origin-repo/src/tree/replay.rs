//! Replay checked transfers on a newer target.

use std::collections::{BTreeMap, HashSet};

use origin_shared::Revision;
use origin_shared::object::work::{Recipe, Step, Transfer, Work};

use super::{
    Conflicted, Conflicts, EncodedObject, EntryKind, FileChange, HashMap, Merge, Platform,
    RepoPath, Snapshots, Store, StoreError, Tree, TreeEntry, TreeId,
};

enum Replay {
    Install(TreeEntry),
    CheckRemoval,
    Merge,
}

struct Movement<'a> {
    source: &'a FileChange,
    destination: &'a FileChange,
    destination_input: Option<TreeEntry>,
}

impl Movement<'_> {
    fn boundaries(block: &[u8]) -> Option<(&[u8], &[u8])> {
        let mut lines = block.split_inclusive(|&b| b == b'\n');
        let first = lines.next()?;
        let last = lines.next_back()?;
        let edges = [first, last].map(<[u8]>::trim_ascii);
        if edges[0].is_empty()
            || edges[1].is_empty()
            || edges[0] == edges[1]
            || lines.any(|line| edges.contains(&line.trim_ascii()))
        {
            return None;
        }
        let indent = first
            .iter()
            .zip(last)
            .take_while(|(a, b)| a == b && matches!(a, b' ' | b'\t'))
            .count();
        Some((&first[indent..], &last[indent..]))
    }

    fn transplant(
        &self,
        transfer: &Transfer,
        original: &[u8],
        range: std::ops::Range<usize>,
        dest: &[u8],
        current: &[u8],
    ) -> Option<Vec<u8>> {
        let std::ops::Range { start, end } = range;
        let gap = FileChange::offset(dest, transfer.before)?;
        let (prefix, suffix) = (&original[..start], &original[end..]);
        let moved = current.strip_prefix(prefix)?.strip_suffix(suffix)?;
        if moved.is_empty()
            || [current, dest].iter().any(|b| b.contains(&0))
            || (!suffix.is_empty() || gap < dest.len()) && !moved.ends_with(b"\n")
        {
            return None;
        }
        let block = &original[start..end];
        if moved != block {
            if transfer.count == 1 {
                if moved.split_inclusive(|&b| b == b'\n').nth(1).is_some() {
                    return None;
                }
            } else if Self::boundaries(block)? != Self::boundaries(moved)? {
                return None;
            }
        }
        let insert = |bytes: &[u8]| [&dest[..gap], bytes, &dest[gap..]].concat();
        if self.destination.new?.id != EncodedObject::blob(&insert(block)).id() {
            return None;
        }
        Some(insert(moved))
    }

    fn replay<P: Platform>(
        &self,
        store: &Store<P>,
        transfer: Option<&Transfer>,
        current: Option<TreeEntry>,
        same_destination: bool,
        merge: &mut Merge,
    ) -> Result<Replay, StoreError> {
        let (Some(old), Some(result)) = (self.source.old, self.destination.new) else {
            return Ok(Replay::Merge);
        };
        if !matches!(old.kind, EntryKind::File | EntryKind::Executable) {
            return Ok(Replay::Merge);
        }
        let Some(t) = transfer else {
            if self.source.new.is_some() || self.destination.old.is_some() || old != result {
                return Ok(Replay::Merge);
            }
            return Ok(match current {
                Some(entry) if same_destination && entry.kind == old.kind => Replay::Install(entry),
                None => Replay::CheckRemoval,
                _ => Replay::Merge,
            });
        };
        if self.source.new.is_none_or(|e| e.kind != old.kind)
            || !matches!(result.kind, EntryKind::File | EntryKind::Executable)
            || self.destination.old.map_or(EntryKind::File, |e| e.kind) != result.kind
        {
            return Ok(Replay::Merge);
        }
        let Some(before) = store.try_blob(old.id)? else {
            return Ok(Replay::Merge);
        };
        let Some((range, true)) = self.source.removal(t, &before) else {
            return Ok(Replay::Merge);
        };
        let Some(current) = current.filter(|entry| entry.kind == old.kind && same_destination)
        else {
            return Ok(Replay::CheckRemoval);
        };
        let dest = match self.destination_input {
            None => Vec::new(),
            Some(entry) => {
                let Some(bytes) = store.try_blob(entry.id)? else {
                    return Ok(Replay::Merge);
                };
                bytes
            }
        };
        let Some(now) = store.try_blob(current.id)? else {
            return Ok(Replay::Merge);
        };
        Ok(self
            .transplant(t, &before, range, &dest, &now)
            .map_or(Replay::CheckRemoval, |bytes| {
                Replay::Install(merge.blob(result.kind, &bytes))
            }))
    }
}

impl<P: Platform> Store<P> {
    fn transfer_plan<'a>(&self, work: &'a Work) -> Option<&'a Recipe> {
        let Work::Plan(recipe) = work else {
            return None;
        };
        (recipe.has_transfers() && self.read_access().is_none_or(super::PathAccess::reads_all))
            .then_some(recipe)
    }

    /// Returns moves with either path still different from `onto` after a clean
    /// rebase, renames that changed both paths, and the remaining writes.
    /// Follows exact renames in `merge`, keeping positions relative to
    /// the original input. Returns [`Work::Snapshot`] if no transfers remain or the
    /// caller lacks full read access.
    ///
    /// # Errors
    ///
    /// Fails if a required tree cannot be read or decoded or an object's
    /// kind cannot be decoded.
    pub fn rebased_work(
        &self,
        work: &Work,
        onto: TreeId,
        merge: &Merge,
    ) -> Result<Work, StoreError> {
        let Some(recipe) = self.transfer_plan(work) else {
            return Ok(Work::Snapshot);
        };
        let mut snapshots = Snapshots::new(self);
        snapshots.include(&merge.objects)?;
        let changed: HashMap<_, _> = snapshots
            .diff_at(&RepoPath::root(), Some(onto), Some(merge.tree))?
            .into_iter()
            .map(|change| (change.path, change.new))
            .collect();
        let mut plan = Box::new(recipe.clone());
        plan.steps.retain_mut(|step| match step {
            Step::Move(t) => {
                let original = t.paths.clone();
                for key in [&mut t.paths.from, &mut t.paths.to] {
                    if let Some(path) = merge.renamed.get(key) {
                        key.clone_from(path);
                    }
                }
                if t.paths != original {
                    t.original.get_or_insert_with(|| Box::new(original));
                }
                changed.contains_key(&t.paths.to) || changed.contains_key(&t.paths.from)
            }
            Step::Rename(paths) => {
                changed.contains_key(&paths.from) && changed.contains_key(&paths.to)
            }
            Step::Write(origin_shared::object::work::Write { path, .. }) | Step::Delete(path) => {
                let Some(&entry) = changed.get(path) else {
                    return false;
                };
                *step = Step::change(path.clone(), entry);
                true
            }
            _ => false,
        });
        Ok(if plan.has_transfers() {
            Work::Plan(plan)
        } else {
            Work::Snapshot
        })
    }

    /// Carries concurrent edits through a revision's recorded moves and renames.
    /// Uses `fallback` to merge the snapshots if the plan cannot be replayed.
    /// Reports a conflict if a merge restores a transfer at its destination
    /// while leaving the target's removal at the source unchanged.
    ///
    /// # Errors
    ///
    /// Fails if a required tree or file cannot be read or the fallback fails.
    pub fn replay_transfers(
        &self,
        base: TreeId,
        revision: &Revision,
        onto: TreeId,
        fallback: impl FnOnce() -> Result<Merge, StoreError>,
    ) -> Result<Merge, StoreError> {
        let Some(recipe) = self.transfer_plan(&revision.work) else {
            return fallback();
        };
        if base == revision.snapshot {
            return fallback();
        }
        let mut changes: HashMap<_, _> = self
            .diff(base, revision.snapshot)?
            .into_iter()
            .map(|c| (c.path.clone(), c))
            .collect();
        let mut drafts = HashMap::new();
        let mut originals = BTreeMap::new();
        if recipe.steps.iter().any(|s| matches!(s, Step::Move(_))) {
            drafts = self.transfer_inputs(base, recipe)?;
            if !drafts.is_empty()
                && let Some((_, prior)) = self.plan_input(revision, recipe)?
            {
                originals = self.edited_sources(&prior, revision, recipe)?;
            }
        }
        let mut snapshots = Snapshots::new(self);
        let mut edits = BTreeMap::new();
        let mut merge = Merge::clean(onto);
        let mut removals = Vec::new();
        let mut concurrent = Vec::new();
        let mut unchanged_sources = HashMap::new();
        let mut dirs = HashSet::new();
        let mut check_renames = |path: &RepoPath| {
            dirs.insert(path.ancestors().nth(1).unwrap_or_default());
        };
        let mut complete = true;
        for step in &recipe.steps {
            let (paths, transfer) = match step {
                Step::Rename(paths) => (paths, None),
                Step::Move(t) => (&t.paths, Some(t)),
                Step::Write(_) | Step::Delete(_) => continue,
                _ => return fallback(),
            };
            let Some(destination) = changes.remove(&paths.to).or_else(|| {
                transfer.and_then(|_| drafts.get(&paths.to).map(FileChange::unchanged))
            }) else {
                complete = false;
                continue;
            };
            let dest = snapshots.entry_at(onto, &destination.path)?;
            if destination.old == destination.new && dest.is_none() {
                check_renames(&destination.path);
            }
            let Some(source) = changes.remove(&paths.from) else {
                if let Some(t) = transfer
                    && dest != destination.new
                {
                    unchanged_sources.insert(paths.from.clone(), (t, destination.path));
                }
                complete = false;
                continue;
            };
            let current = snapshots.entry_at(onto, &source.path)?;
            if let Some(t) = transfer
                && current != source.new
                && (dest != destination.old || drafts.contains_key(&paths.to))
            {
                concurrent.push((t, source.clone(), destination.clone()));
            }
            if let Some(t) = transfer
                && let Some(draft) = drafts.get(&paths.from)
            {
                complete = false;
                if current != draft.old
                    && dest != destination.new
                    && self.removes_lines(
                        draft.new,
                        draft.old,
                        current,
                        t,
                        Some((&source, &destination, originals.remove(&paths.from))),
                    )?
                {
                    removals.push((paths.clone(), None, destination.path));
                }
                continue;
            }
            let movement = Movement {
                source: &source,
                destination: &destination,
                destination_input: drafts
                    .get(&paths.to)
                    .map_or(destination.old, |file| file.new),
            };
            let same_destination = dest == destination.old;
            match movement.replay(self, transfer, current, same_destination, &mut merge)? {
                Replay::Install(target) => {
                    edits.insert(source.path, source.new);
                    edits.insert(destination.path, Some(target));
                }
                Replay::CheckRemoval => {
                    if current == source.new && dest == destination.old {
                        edits.insert(destination.path.clone(), destination.new);
                    } else if current != source.new || dest != destination.new {
                        complete = false;
                    }
                    if current != source.old && dest != destination.new {
                        removals.push((
                            paths.clone(),
                            Some((source.path, current)),
                            destination.path,
                        ));
                    }
                }
                Replay::Merge => {
                    complete = false;
                    if current == source.old || dest == destination.new {
                        continue;
                    }
                    let removed = match transfer {
                        Some(t) => {
                            current == source.new
                                || self.removes_lines(
                                    source.old,
                                    source.old,
                                    current,
                                    t,
                                    Some((&source, &destination, None)),
                                )?
                        }
                        None => current.is_none_or(|entry| {
                            !matches!(entry.kind, EntryKind::File | EntryKind::Executable)
                        }),
                    };
                    if removed {
                        removals.push((paths.clone(), None, destination.path));
                    }
                }
            }
        }
        if complete {
            for change in changes.into_values() {
                let now = snapshots.entry_at(onto, &change.path)?;
                if now != change.old && now != change.new {
                    complete = false;
                    break;
                }
                edits.insert(change.path, change.new);
            }
        }
        let replayed = if complete {
            merge.finish(self, edits)?
        } else {
            None
        };
        let installed = replayed.is_some();
        let mut result = match replayed {
            Some(merged) => merged,
            None => fallback()?,
        };
        if !unchanged_sources.is_empty() {
            for change in self.diff(base, onto)? {
                let key = change.path.clone();
                if let Some((t, to)) = unchanged_sources.remove(&key) {
                    if change.new.is_none() {
                        check_renames(&change.path);
                    }
                    let input = drafts.get(&key).map_or(change.old, |file| file.new);
                    if self.removes_lines(input, change.old, change.new, t, None)? {
                        removals.push((t.paths.clone(), None, to));
                    }
                }
            }
        }
        for dir in dirs {
            let mut read = |tree| -> Result<Tree, StoreError> {
                match snapshots.entry_at(tree, &dir)?.and_then(TreeEntry::subtree) {
                    Some(id) => self.get(id),
                    None => Ok(Tree::default()),
                }
            };
            let (old, target, pending) = (read(base)?, read(onto)?, read(revision.snapshot)?);
            for (from, to, _) in Self::exact_renames(&old, &target, &pending, PartialEq::eq) {
                result.renamed.insert(dir.join(from), dir.join(to));
            }
        }
        if removals.is_empty() && concurrent.is_empty() {
            return Ok(result);
        }
        snapshots.include(&result.objects)?;
        let mut disputed = Vec::new();
        for (transfer, source, mut destination) in concurrent {
            if let Some(to) = result.renamed.get(&transfer.paths.to) {
                destination.path.clone_from(to);
            }
            let path = result
                .renamed
                .get(&transfer.paths.from)
                .unwrap_or(&source.path);
            let current = snapshots.entry_at(onto, path)?;
            let target = snapshots.entry_at(onto, &destination.path)?;
            let Some(file) = snapshots.entry_at(result.tree, path)? else {
                continue;
            };
            if Some(file) == current {
                continue;
            }
            let inputs = [&transfer.paths.from, &transfer.paths.to].map(|key| drafts.get(key));
            let disputed_move = if installed && current != source.old && target == destination.old {
                if let Some(draft) = inputs[1] {
                    snapshots.competing_replacement([base, onto], transfer, &source, draft)?
                } else {
                    false
                }
            } else {
                result.move_needs_review(
                    &mut snapshots,
                    transfer,
                    inputs,
                    [&source, &destination],
                    [base, onto],
                    [current, Some(file), target],
                )?
            };
            if disputed_move {
                disputed.push(Conflicted {
                    path: path.clone(),
                    written: Some(file.id),
                    hunks: Vec::new(),
                });
            }
        }
        for (paths, source, to) in removals {
            if result.renamed.contains_key(&paths.from) {
                continue;
            }
            let to = result.renamed.get(&paths.to).unwrap_or(&to);
            let dest = snapshots.entry_at(onto, to)?;
            if let Some((from, current)) = source
                && snapshots.entry_at(result.tree, &from)? != current
            {
                continue;
            }
            if let Some(file) = snapshots.entry_at(result.tree, to)?
                && Some(file) != dest
            {
                disputed.push(Conflicted {
                    path: to.clone(),
                    written: Some(file.id),
                    hunks: Vec::new(),
                });
            }
        }
        result.conflicts = Conflicts::new(disputed).with(result.conflicts);
        Ok(result)
    }
}
