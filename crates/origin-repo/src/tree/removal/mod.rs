//! Check recorded moves against competing deletions, including ambiguous matches.

mod recorded;

pub(super) use recorded::RecordedMove;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use origin_shared::object::work::{Recipe, Step, Transfer, Work};
use origin_shared::{Digest, RepoPath, Revision, RevisionId, TreeId};

use super::replay::MoveRanges;
use super::{
    EncodedObject, EntryKind, FileChange, Merge, Origin, Platform, Render, Snapshots, Store,
    StoreError, TreeEntry,
};

/// Destination and insertion gap in the plan that wrote a moved block.
#[derive(Clone, Copy)]
pub(super) struct WrittenMove {
    input: Option<TreeEntry>,
    entry: TreeEntry,
    before: u64,
    replaced: u64,
    pub(super) rewritten: bool,
}

impl WrittenMove {
    pub(super) fn new(
        entry: TreeEntry,
        input: Option<TreeEntry>,
        t: &Transfer,
        rewritten: bool,
    ) -> Self {
        Self {
            input,
            entry,
            before: t.before,
            replaced: t.replaced,
            rewritten,
        }
    }
}

impl<P: Platform> Store<P> {
    /// Follow the single parent of a plan, or the revision restored by
    /// undo. A convergence without an exact restored plan breaks the chain.
    ///
    /// # Errors
    ///
    /// Fails if a possible restored revision cannot be read.
    pub fn plan_parent(&self, revision: &Revision) -> Result<Option<RevisionId>, StoreError> {
        let Some((&last, others)) = revision.predecessors.split_last() else {
            return Ok(None);
        };
        if !others.is_empty() {
            let restored = self.get(last)?;
            if restored.change != revision.change
                || restored.base != revision.base
                || restored.snapshot != revision.snapshot
                || restored.work != revision.work
            {
                return Ok(None);
            }
        }
        Ok(Some(last))
    }

    /// Finds the predecessor whose snapshot supplied the plan input, following
    /// revisions that kept the same plan or continued the same draft.
    /// Follow the plan through a convergence when a branch kept the
    /// original plan, its moves survive in a combined plan with the same
    /// input, or every head kept identical work.
    /// Returns `None` if the chain breaks.
    ///
    /// # Errors
    ///
    /// Fails if a predecessor cannot be read.
    pub fn plan_input(
        &self,
        revision: &Revision,
        recipe: &Recipe,
    ) -> Result<Option<(RevisionId, Revision)>, StoreError> {
        let Some(mut parent) = self.plan_parent(revision)? else {
            return Ok(None);
        };
        let mut expected = None;
        let mut digest = recipe.digest;
        loop {
            let prior = self.get(parent)?;
            if let Some(tree) = expected
                && tree != prior.snapshot
                && !(prior.change == revision.change
                    && matches!(&prior.work, Work::Plan(p) if p.digest == digest && p.input == tree))
            {
                return Ok(None);
            }
            if prior.snapshot == recipe.input {
                return Ok(Some((parent, prior)));
            }
            let Work::Plan(plan) = &prior.work else {
                if prior.change != revision.change || prior.predecessors.len() < 2 {
                    return Ok(None);
                }
                let mut work = None;
                let mut same = true;
                let mut source = None;
                for &head in &prior.predecessors {
                    let peer = self.get(head)?;
                    if peer.change != prior.change {
                        return Ok(None);
                    }
                    let mut candidate = head;
                    let mut saved = &peer;
                    let mut earlier;
                    while let Work::Plan(p) = &saved.work {
                        let mut moves = p
                            .steps
                            .iter()
                            .filter(|s| matches!(s, Step::Move(_)))
                            .peekable();
                        if p.input == recipe.input
                            && p.has_transfers()
                            && (p.digest == digest
                                || moves.peek().is_some()
                                    && moves.all(|s| recipe.steps.contains(s)))
                        {
                            source = Some(candidate);
                            break;
                        }
                        let Some(id) = self.plan_parent(saved)? else {
                            break;
                        };
                        if p.steps.iter().any(|s| matches!(s, Step::Resolve(_))) {
                            break;
                        }
                        let input = p.input;
                        earlier = self.get(id)?;
                        if earlier.change != prior.change || earlier.snapshot != input {
                            break;
                        }
                        candidate = id;
                        saved = &earlier;
                    }
                    same &= peer.snapshot == prior.snapshot
                        && peer.base == prior.base
                        && work.as_ref().is_none_or(|w| *w == peer.work);
                    work = Some(peer.work);
                }
                let Some(head) = source.or_else(|| same.then_some(prior.predecessors[0])) else {
                    return Ok(None);
                };
                parent = head;
                continue;
            };
            if plan.digest == digest && plan.input == recipe.input {
                expected = None;
            } else if prior.change == revision.change
                && !plan.steps.iter().any(|s| matches!(s, Step::Resolve(_)))
            {
                expected = (plan.input != recipe.input).then_some(plan.input);
            } else {
                return Ok(None);
            }
            let Some(next) = self.plan_parent(&prior)? else {
                return Ok(None);
            };
            digest = plan.digest;
            parent = next;
        }
    }

    /// Returns the base entries of files edited before a move and then
    /// rebased, keyed by their current source paths. Pass the revision
    /// returned by [`Self::plan_input`] as `prior`.
    ///
    /// # Errors
    ///
    /// Fails if the original base or a required tree cannot be read.
    pub fn edited_sources(
        &self,
        prior: &Revision,
        revision: &Revision,
        recipe: &Recipe,
    ) -> Result<BTreeMap<RepoPath, TreeEntry>, StoreError> {
        let mut originals = BTreeMap::new();
        if prior.base == revision.base {
            return Ok(originals);
        }
        let paths: HashMap<_, _> = recipe
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Move(t) => Some((
                    t.original.as_ref().unwrap_or(&t.paths).from.clone(),
                    t.paths.from.clone(),
                )),
                _ => None,
            })
            .collect();
        if !paths.is_empty() {
            for file in self.diff(self.base_snapshot(prior.base)?, recipe.input)? {
                if let Some(key) = paths.get(&file.path).cloned()
                    && let Some(entry) = file.old
                {
                    originals.insert(key, entry);
                }
            }
        }
        Ok(originals)
    }

    /// Returns differences from `base` to `recipe.input`, keyed by path.
    /// For each renamed source or destination of a move, compares its current
    /// path in `base` with its original path in `recipe.input`.
    ///
    /// # Errors
    ///
    /// Fails if a required tree cannot be read.
    pub fn transfer_inputs(
        &self,
        base: TreeId,
        recipe: &Recipe,
    ) -> Result<HashMap<RepoPath, FileChange>, StoreError> {
        let mut changes: HashMap<_, _> = self
            .diff(base, recipe.input)?
            .into_iter()
            .map(|c| (c.path.clone(), c))
            .collect();
        let mut snapshots = Snapshots::new(self);
        let visible = |path| self.read_access().is_none_or(|a| a.reads(path));
        for step in &recipe.steps {
            let Step::Move(t) = step else { continue };
            let Some(input) = &t.original else { continue };
            for (before, now) in [(&input.from, &t.paths.from), (&input.to, &t.paths.to)] {
                if before == now || !visible(now) {
                    continue;
                }
                let old = snapshots.entry_at(base, now)?.and_then(TreeEntry::file);
                if old.is_none()
                    && snapshots
                        .entry_at(recipe.input, now)?
                        .and_then(TreeEntry::file)
                        .is_none()
                {
                    continue;
                }
                let new = if visible(before) {
                    snapshots
                        .entry_at(recipe.input, before)?
                        .and_then(TreeEntry::file)
                } else {
                    None
                };
                changes.insert(
                    now.clone(),
                    FileChange {
                        path: now.clone(),
                        old,
                        new,
                    },
                );
            }
        }
        changes.retain(|_, file| file.old != file.new);
        Ok(changes)
    }

    /// Does a deletion from `old` to `new` put the moved lines in dispute?
    /// Pass the pending source and destination changes together with the
    /// entry from [`Self::edited_sources`] when both paths changed. If the
    /// draft edited the source or a rebase shifted the removal, deleting
    /// even one moved or replaced line can require a decision.
    /// LF and CRLF match. Invalid ranges return `false`. A missing or binary
    /// blob in `old` or `input` returns `false`, in `new` counts as empty,
    /// and in `pending` returns `true`. Exceeding the diff budget returns `true`.
    ///
    /// # Errors
    ///
    /// Fails if a blob cannot be read or decoded.
    pub fn removes_lines(
        &self,
        input: Option<TreeEntry>,
        old: Option<TreeEntry>,
        new: Option<TreeEntry>,
        transfer: &Transfer,
        pending: Option<(&FileChange, &FileChange, Option<TreeEntry>)>,
    ) -> Result<bool, StoreError> {
        let draft = input.filter(|&entry| Some(entry) != old);
        let Some([before, recorded]) = self.text_inputs([old, draft])? else {
            return Ok(false);
        };
        let [after] = self.text_inputs([new])?.unwrap_or_default();
        let [rest, from, to, initial] = match pending {
            Some((src, dst, initial)) => {
                let Some(files) = self.text_inputs([
                    src.new,
                    dst.old,
                    dst.new,
                    initial.filter(|&e| Some(e) != old),
                ])?
                else {
                    return Ok(true);
                };
                files
            }
            None => Default::default(),
        };
        let [base, changed, source, rest, from, to, initial] =
            [&before, &after, &recorded, &rest, &from, &to, &initial]
                .map(|bytes| FileChange::lines(bytes).collect::<Vec<_>>());
        let source = if input == old { &base } else { &source };
        let Some(range) = FileChange::line_range(transfer, source.len()) else {
            return Ok(false);
        };
        let exact_removal = rest.strip_prefix(&source[..range.start]) == Some(&source[range.end..]);
        let pending = pending.filter(|_| input != old || !exact_removal);
        Ok(Alignment::disputed(
            &base,
            &changed,
            source,
            range.clone(),
            input != old || pending.is_some(),
            pending.map(|_| {
                let block = &source[range.clone()];
                let exact_insertion = Alignment::insertion(&from, &to, block).is_some();
                let unchanged = || {
                    let moved: HashSet<_> = block.iter().copied().collect();
                    !Alignment::touched(&initial, &base, &moved)
                        && !Alignment::touched(
                            &[&source[..range.start], &source[range.end..]].concat(),
                            &rest,
                            &moved,
                        )
                };
                let carried = if exact_insertion && (exact_removal || unchanged()) {
                    &[][..]
                } else {
                    to.as_slice()
                };
                [
                    rest.as_slice(),
                    from.as_slice(),
                    carried,
                    initial.as_slice(),
                ]
            }),
        )
        .unwrap_or(true))
    }
}

impl Merge {
    /// Reconcile matching moves to one file. If one side also deleted
    /// adjacent lines, merge the remaining edits around the shared insertions.
    ///
    /// # Errors
    ///
    /// Fails if a required blob cannot be read.
    pub fn share_insertions<P: Platform>(
        &mut self,
        snapshots: &mut Snapshots<'_, P>,
        dst: &FileChange,
        peer: Option<TreeEntry>,
        moves: &[&Transfer],
    ) -> Result<bool, StoreError> {
        let store = snapshots.store;
        let Some([base, ours, theirs]) = store.text_inputs([dst.old, dst.new, peer])? else {
            return Ok(false);
        };
        let old = FileChange::normalized(&base);
        let [left, right] = [&ours, &theirs].map(|text| FileChange::normalized(text));
        let [local, remote] = [&left, &right].map(|lines| {
            Alignment::edits(&Alignment::fixed_positions(&old, lines), lines.len())
                .into_iter()
                .map(|[gap, new]| (gap.start as u64 + 1, (gap, new)))
                .collect::<BTreeMap<_, _>>()
        });
        let mut blocks = BTreeMap::new();
        for t in moves {
            if t.replaced > 0
                && FileChange::retains(&base, &ours, t)
                && FileChange::retains(&base, &theirs, t)
            {
                continue;
            }
            let Some(((insert, a), (other, b))) = local.get(&t.before).zip(remote.get(&t.before))
            else {
                return Ok(false);
            };
            if (a.len() as u64) < t.count || left[a.clone()] != right[b.clone()] {
                return Ok(false);
            }
            if insert != other {
                let shared = if insert.len() < other.len() {
                    insert
                } else {
                    other
                };
                if (a.len().saturating_sub(shared.len()) as u64) < t.count
                    || !left[a.clone()].ends_with(&old[shared.clone()])
                {
                    return Ok(false);
                }
                let block = FileChange::slice(&ours, a);
                if block != FileChange::slice(&theirs, b) {
                    return Ok(false);
                }
                blocks.insert(t.before, (shared, block));
            }
        }
        if blocks.is_empty() {
            return Ok(true);
        }
        let mut common = Vec::new();
        let mut start = 0;
        for (gap, (shared, block)) in blocks {
            let Some(at) = FileChange::offset(&base, gap) else {
                return Ok(false);
            };
            common.extend_from_slice(&base[start..at]);
            common.extend_from_slice(block);
            start = at + FileChange::slice(&base, shared).len();
        }
        common.extend_from_slice(&base[start..]);
        let origin = Origin {
            path: &dst.path,
            entries: [dst.old, dst.new, peer],
        };
        snapshots.include(&self.objects)?;
        let Some(file) = snapshots.entry_at(self.tree, &dst.path)? else {
            return Ok(false);
        };
        let current = self.text(store, Some(file))?;
        let lines;
        let render = if let Some(conflict) = self.conflicts.get(&dst.path) {
            if conflict.hunks.is_empty() || conflict.written != Some(file.id) {
                return Ok(true);
            }
            let Some(bytes) = &current else {
                return Ok(true);
            };
            lines = bytes.split_inclusive(|&b| b == b'\n').collect::<Vec<_>>();
            Render::Preserve(&conflict.hunks, &lines)
        } else {
            Render::None
        };
        let merged = origin.merge_text([&common, &ours, &theirs], render, [&[]; 3], false);
        let Some(text) = merged.content else {
            return Ok(false);
        };
        if current.as_deref() == Some(&text) {
            return Ok(true);
        }
        let updated = self.blob(file.kind, &text);
        let applied = self.patch(
            snapshots,
            BTreeMap::from([(dst.path.clone(), Some(updated))]),
        )?;
        if applied && let Some(conflict) = self.conflicts.get_mut(&dst.path) {
            conflict.written = Some(updated.id);
            conflict.hunks = merged.hunks;
        }
        snapshots.include(&self.objects)?;
        Ok(applied)
    }

    /// Check that the entire insertion from a refilled source survives
    /// on top of the competing destination. Include the merge objects first.
    ///
    /// # Errors
    ///
    /// Fails if a required tree or blob cannot be read.
    pub fn keeps_insertion<P: Platform>(
        &self,
        snapshots: &mut Snapshots<'_, P>,
        dst: &FileChange,
        peer: Option<TreeEntry>,
    ) -> Result<bool, StoreError> {
        let to = snapshots.entry_at(self.tree, &dst.path)?;
        let store = snapshots.store;
        let Some([base, pending, target]) = store.text_inputs([dst.old, dst.new, peer])? else {
            return Ok(false);
        };
        let Some(merged) = self.text(store, to)? else {
            return Ok(false);
        };
        Ok(Alignment::keeps_insertions(
            [&base, &pending, &target, &merged],
            None,
        ))
    }

    /// Returns whether the merge may have removed lines from the source
    /// without adding a separate copy at the destination. Include the
    /// merge objects in `snapshots` first. Pass the source and destination
    /// changes from the base to the plan input and to the pending revision,
    /// then the base and competing trees, the competing and merged source
    /// entries and the destination with the other revisions' edits.
    ///
    /// # Errors
    ///
    /// Fails if a required tree or blob cannot be read or decoded.
    pub fn move_needs_review<P: Platform>(
        &self,
        snapshots: &mut Snapshots<'_, P>,
        transfer: &Transfer,
        drafts: [Option<&FileChange>; 2],
        changes: [&FileChange; 2],
        [base_tree, onto]: [TreeId; 2],
        [current, from, target_entry]: [Option<TreeEntry>; 3],
    ) -> Result<bool, StoreError> {
        let [src, dst] = changes;
        let store = snapshots.store;
        let [original, prior] = [0, 1].map(|i| drafts[i].map_or(changes[i].old, |file| file.new));
        let Some([source]) = store.text_inputs([current])? else {
            return Ok(true);
        };
        let rest = if from.is_none() {
            std::borrow::Cow::default()
        } else {
            let Some(rest) = self.text(store, from)? else {
                return Ok(true);
            };
            rest
        };
        let mut remaining = FileChange::lines(&rest);
        if FileChange::lines(&source).all(|line| remaining.any(|other| other == line)) {
            return Ok(false);
        }
        let Some([input]) = store.text_inputs([original])? else {
            return Ok(true);
        };
        let Some([base, pending]) = store.text_inputs([dst.old, dst.new])? else {
            return Ok(true);
        };
        let Some((range, exact)) = src.removal(transfer, &input) else {
            return Ok(true);
        };
        let draft;
        let prior_bytes = if dst.old == prior {
            &base
        } else {
            let Some([bytes]) = store.text_inputs([prior])? else {
                return Ok(true);
            };
            draft = bytes;
            &draft
        };
        let strip =
            |block: &[u8]| FileChange::without_move(prior_bytes, &pending, block, transfer.before);
        let stripped = strip(&input[range.clone()]);
        let (input, range, stripped) = if stripped.is_none()
            && original != src.old
            && let Some([updated, remaining]) = store.text_inputs([src.old, src.new])?
            && let Some(span) = FileChange::carried_range(&updated, &remaining, transfer.count)
            && let Some(restored) = strip(&updated[span.clone()])
        {
            (updated, span, Some(restored))
        } else {
            (input, range, stripped)
        };
        let (stripped, location) = stripped.unzip();
        let block = &input[range.clone()];
        if (exact || stripped.is_some())
            && FileChange::removes_block(&source, &rest, &input, range) == Some(false)
        {
            return Ok(false);
        }
        let to = snapshots.entry_at(self.tree, &dst.path)?;
        let Some(destination) = self.text(store, to)? else {
            return Ok(true);
        };
        let other;
        let target = if target_entry == to {
            destination.as_ref()
        } else {
            let Some([bytes]) = store.text_inputs([target_entry])? else {
                return Ok(true);
            };
            other = bytes;
            &other
        };
        if transfer.replaced > 0 {
            if !FileChange::retains(prior_bytes, &destination, transfer) {
                return Ok(true);
            }
            if current == src.old
                && FileChange::retains(prior_bytes, target, transfer)
                && Alignment::keeps_insertions([&base, &pending, target, &destination], None)
            {
                return Ok(false);
            }
        }
        let moved = FileChange::lines(block).collect::<Vec<_>>();
        if prior == dst.old
            && current == src.old
            && Alignment::keeps_insertions(
                [&base, &pending, target, &destination],
                Some((transfer.before, &moved)),
            )
        {
            return Ok(false);
        }
        let competing_removal = || {
            let lines = FileChange::significant(block);
            if let Some(span) = location
                && pending != *destination
            {
                let [before, after] =
                    [pending.as_slice(), destination.as_ref()].map(FileChange::normalized);
                if Alignment::deletions(&before, &after).is_none_or(|deleted| {
                    deleted.get(span.clone()).is_none_or(|removed| {
                        Alignment::removes_any(&before[span], removed, &lines)
                    })
                }) {
                    return Ok(true);
                }
            }
            let present: HashSet<_> = FileChange::lines(target)
                .map(<[u8]>::trim_ascii_start)
                .filter(|line| lines.contains(line))
                .collect();
            let present_in_target = !present.is_empty();
            let selected = if present_in_target { present } else { lines };
            let mut lines: HashMap<_, _> = selected
                .into_iter()
                .map(|line| (line, [0usize; 4]))
                .collect();
            if present_in_target {
                let entry = snapshots.entry_at(onto, &dst.path)?;
                let other;
                let competing = if entry == target_entry {
                    target
                } else {
                    let Some([bytes]) = store.text_inputs([entry])? else {
                        return Ok(true);
                    };
                    other = bytes;
                    &other
                };
                for (i, bytes) in [base.as_slice(), competing, &pending, &destination]
                    .into_iter()
                    .enumerate()
                {
                    for line in FileChange::lines(bytes) {
                        if let Some(count) = lines.get_mut(line.trim_ascii_start()) {
                            count[i] += 1;
                        }
                    }
                }
            }
            let checks = lines
                .into_iter()
                .map(|(line, [old, new, proposed, merged])| {
                    let added = new.saturating_sub(old).min(merged.saturating_sub(proposed));
                    (Digest::of(line), added)
                });
            snapshots.removed_block([base_tree, onto], checks, present_in_target, None)
        };
        if target == destination.as_ref() {
            return Ok(dst.old != dst.new || stripped.is_none() || competing_removal()?);
        }
        let without = if stripped.as_ref() == Some(&base) {
            None
        } else if let Some(before) = stripped {
            let origin = Origin {
                path: &dst.path,
                entries: [dst.old, prior, target_entry],
            };
            let Some(text) = origin
                .merge_text([&base, &before, target], Render::None, [&[]; 3], true)
                .content
            else {
                let (Some(old), Some(new)) = (
                    FileChange::deleted_range(&base, target),
                    FileChange::deleted_range(&pending, &destination),
                ) else {
                    return Ok(true);
                };
                return Ok(base[old] != pending[new] || competing_removal()?);
            };
            Some(text)
        } else {
            let [old, new] =
                [&base, &pending].map(|text| FileChange::lines(text).collect::<Vec<_>>());
            if Alignment::insertion(&old, &new, &moved).is_none() {
                return Ok(true);
            }
            if !exact
                && !store
                    .text_inputs([src.old, src.new])?
                    .is_some_and(|[old, new]| {
                        FileChange::carried_range(&old, &new, transfer.count)
                            .is_some_and(|span| old[span] == *block)
                    })
            {
                return Ok(true);
            }
            None
        };
        let [before, after] = [without.as_deref().unwrap_or(target), destination.as_ref()]
            .map(|text| FileChange::lines(text).collect::<Vec<_>>());
        let Some(span) = Alignment::insertion(&before, &after, &moved) else {
            let gap = FileChange::lines(&base)
                .zip(FileChange::lines(&pending))
                .take_while(|(a, b)| a == b)
                .count()
                + 1;
            return Ok(
                origin_merge::reconcile(dst.path.as_str(), &base, [&pending, target], gap)
                    .as_deref()
                    != Some(destination.as_ref()),
            );
        };
        if without.is_none() {
            return Ok(false);
        }
        let [after, target_lines] = [destination.as_ref(), target].map(FileChange::normalized);
        if Alignment::new(&after, &target_lines).is_some_and(|diff| diff.can_drop(span.clone()))
            && Alignment::deletions(&target_lines, &after).is_some_and(|removed| {
                !Alignment::removes_any(
                    &target_lines,
                    &removed,
                    &after[span].iter().copied().collect(),
                )
            })
        {
            return Ok(false);
        }
        competing_removal()
    }

    fn text<'a, P: Platform>(
        &'a self,
        store: &Store<P>,
        file: Option<TreeEntry>,
    ) -> Result<Option<std::borrow::Cow<'a, [u8]>>, StoreError> {
        if let Some(TreeEntry {
            id,
            kind: EntryKind::File | EntryKind::Executable,
        }) = file
            && let Some(object) = self.objects.iter().find(|o| o.id() == id)
        {
            return object
                .blob_content()
                .map(|bytes| (!bytes.contains(&0)).then_some(bytes.into()))
                .map_err(|source| StoreError::Decode { id, source });
        }
        Ok(store.text_inputs([file])?.map(|[bytes]| bytes.into()))
    }
}

#[derive(Debug, Default)]
pub(super) struct Removals {
    candidates: HashMap<[u8; 2], Vec<usize>>,
    files: Vec<FileChange>,
    counts: HashMap<Digest, (usize, Option<usize>)>,
}

impl Removals {
    /// Returns the first two bytes of the line digest.
    fn bucket(line: Digest) -> [u8; 2] {
        let [a, b, ..] = *line.as_bytes();
        [a, b]
    }

    /// Caches possible removal counts for the requested line digests.
    fn count<P: Platform>(
        &mut self,
        store: &Store<P>,
        lines: &[(Digest, usize)],
    ) -> Result<(), StoreError> {
        let mut wanted: HashMap<_, _> = lines
            .iter()
            .filter(|(line, _)| !self.counts.contains_key(line))
            .map(|&(line, _)| (line, (0usize, None)))
            .collect();
        let candidates: HashSet<_> = wanted
            .keys()
            .filter_map(|&line| self.candidates.get(&Self::bucket(line)))
            .flatten()
            .copied()
            .collect();
        for index in candidates {
            let file = &self.files[index];
            let Some([bytes]) = store.text_inputs([file.old])? else {
                for count in wanted.values_mut() {
                    *count = (usize::MAX, None);
                }
                break;
            };
            let [updated] = store.text_inputs([file.new])?.unwrap_or_default();
            let [old, new] = [&bytes, &updated].map(|text| FileChange::normalized(text));
            let (start, tail) = Alignment::common_ends(&old, &new);
            let old = &old[start..old.len() - tail];
            let new = &new[start..new.len() - tail];
            let possible = Alignment::deletion_positions(old, new, false);
            for (i, line) in old.iter().enumerate() {
                if possible.as_ref().is_none_or(|indices| indices[i])
                    && let Some((count, only)) = wanted.get_mut(&Digest::of(line))
                {
                    if *count == 0 {
                        *only = Some(index);
                    } else if *only != Some(index) {
                        *only = None;
                    }
                    *count += 1;
                }
            }
        }
        self.counts.extend(wanted);
        Ok(())
    }
}

impl<P: Platform> Snapshots<'_, P> {
    /// Returns whether another file may have lost a moved line that the
    /// destination draft also removed. Fails if a required tree or blob cannot be read.
    pub(super) fn competing_replacement(
        &mut self,
        trees: [TreeId; 2],
        transfer: &Transfer,
        source: &FileChange,
        draft: &FileChange,
    ) -> Result<bool, StoreError> {
        let Some([input, base, prior]) =
            self.store.text_inputs([source.old, draft.old, draft.new])?
        else {
            return Ok(true);
        };
        let Some(span) = FileChange::block(transfer, &input) else {
            return Ok(true);
        };
        let moved = FileChange::significant(&input[span]);
        let [before, after] = [&base, &prior].map(|text| FileChange::normalized(text));
        let Some(removed) = Alignment::deletions(&before, &after) else {
            return Ok(true);
        };
        let mut lines = before
            .into_iter()
            .zip(removed)
            .filter(|(line, gone)| *gone && moved.contains(line))
            .map(|(line, _)| (Digest::of(line), 0))
            .peekable();
        Ok(lines.peek().is_some() && self.removed_block(trees, lines, true, Some(&source.path))?)
    }

    fn removed_block(
        &mut self,
        trees: [TreeId; 2],
        lines: impl Iterator<Item = (Digest, usize)>,
        replaced: bool,
        exclude: Option<&RepoPath>,
    ) -> Result<bool, StoreError> {
        if !self.removals.contains_key(&trees) {
            let removed = self.removed_lines(trees)?;
            self.removals.insert(trees, removed);
        }
        let Some(Some(removed)) = self.removals.get_mut(&trees) else {
            return Ok(true);
        };
        let lines = lines.collect::<Vec<_>>();
        if !replaced
            && lines
                .iter()
                .any(|&(line, _)| !removed.candidates.contains_key(&Removals::bucket(line)))
        {
            return Ok(false);
        }
        removed.count(self.store, &lines)?;
        let missing = |&(line, added): &(Digest, usize)| {
            let (count, only) = removed.counts[&line];
            count > added && only.is_none_or(|i| Some(&removed.files[i].path) != exclude)
        };
        Ok(if replaced {
            lines.iter().any(missing)
        } else {
            lines.iter().all(missing)
        })
    }

    fn removed_lines(&mut self, [base, onto]: [TreeId; 2]) -> Result<Option<Removals>, StoreError> {
        let mut removed = Removals::default();
        let changes = self.diff_at(&RepoPath::root(), Some(base), Some(onto))?;
        let directory = |change: &FileChange| change.path.ancestors().nth(1).unwrap_or_default();
        let mut added = HashMap::new();
        for change in &changes {
            if change.old.is_none()
                && let Some(entry) = change.new
            {
                *added.entry((directory(change), entry)).or_insert(0usize) += 1;
            }
        }
        for change in changes {
            let Some(entry) = change.old else { continue };
            if !matches!(entry.kind, EntryKind::File | EntryKind::Executable)
                || change.new.is_some_and(|new| new.id == entry.id)
            {
                continue;
            }
            if change.new.is_none()
                && let Some(count) = added.get_mut(&(directory(&change), entry))
                && *count > 0
            {
                *count -= 1;
                continue;
            }
            let Some(bytes) = self.store.try_blob(entry.id)? else {
                return Ok(None);
            };
            if bytes.contains(&0) {
                continue;
            }
            let [updated] = self.store.text_inputs([change.new])?.unwrap_or_default();
            if (updated.starts_with(&bytes) && bytes.ends_with(b"\n"))
                || updated
                    .strip_suffix(bytes.as_slice())
                    .is_some_and(|prefix| prefix.ends_with(b"\n"))
            {
                continue;
            }
            let index = removed.files.len();
            removed.files.push(change);
            for line in FileChange::lines(&bytes) {
                let files = removed
                    .candidates
                    .entry(Removals::bucket(Digest::of(line.trim_ascii_start())))
                    .or_default();
                if files.last() != Some(&index) {
                    files.push(index);
                }
            }
        }
        Ok(Some(removed))
    }
}

impl FileChange {
    /// Returns the moved block’s content lines without leading ASCII whitespace.
    /// If there are none, returns punctuation-only lines or a single empty
    /// line for an all-blank block.
    fn significant(block: &[u8]) -> HashSet<&[u8]> {
        Self::content_lines(Self::lines(block).map(<[u8]>::trim_ascii_start))
    }

    fn content_lines<'a>(lines: impl Iterator<Item = &'a [u8]>) -> HashSet<&'a [u8]> {
        let mut lines: HashSet<_> = lines.collect();
        if lines.len() > 1 {
            lines.remove(b"".as_slice());
        }
        let content = |line: &&[u8]| !line.iter().all(u8::is_ascii_punctuation);
        if lines.iter().any(content) {
            lines.retain(content);
        }
        lines
    }

    /// Map each line to its zero-based position in the other file when
    /// all shortest diffs agree, ignoring indentation and line endings.
    #[must_use]
    pub fn fixed_lines(before: &[u8], after: &[u8]) -> Vec<Option<usize>> {
        Alignment::fixed_positions(&Self::normalized(before), &Self::normalized(after))
    }

    /// Map inserted lines to one-based gaps between consecutive input lines.
    /// Pass the output-to-input positions from [`Self::fixed_lines`].
    #[must_use]
    pub fn fixed_gaps(positions: &[Option<usize>]) -> Vec<Option<u64>> {
        let mut gaps = vec![None; positions.len()];
        let mut previous = None;
        for (i, &position) in positions.iter().enumerate() {
            let Some(line) = position else { continue };
            if let Some((start, next)) = previous
                && line == next
            {
                gaps[start..i].fill(Some(line as u64 + 1));
            }
            previous = Some((i + 1, line + 1));
        }
        gaps
    }

    /// Returns zero-based ranges between lines that every shortest diff
    /// matches to the same position, ignoring indentation and line endings.
    #[must_use]
    pub fn replacement_edits(before: &[u8], after: &[u8]) -> Vec<[Range<usize>; 2]> {
        let [before, after] = [before, after].map(Self::normalized);
        Alignment::edits(&Alignment::fixed_positions(&before, &after), after.len())
    }

    /// Return the input position and edit flag for each reordered line.
    /// Unplaced lines can come from any unmatched input. Returns `None`
    /// if the matched lines stayed in order without an ambiguous edit.
    /// Interchangeable copies share a representative.
    #[must_use]
    pub fn line_order(before: &[u8], after: &[u8]) -> Option<Vec<Option<(usize, bool)>>> {
        let [before, after] = [before, after].map(Self::normalized);
        let fixed = Alignment::fixed_positions(&after, &before);
        let mut order = if let Some(order) = Alignment::permutation(&before, &after, fixed.clone())
        {
            order
        } else {
            if !fixed.contains(&None) {
                return None;
            }
            let placed: HashSet<_> = fixed.iter().flatten().copied().collect();
            let matched: HashSet<_> = placed.iter().map(|&i| before[i]).collect();
            if !before
                .iter()
                .enumerate()
                .any(|(i, line)| !placed.contains(&i) && matched.contains(line))
            {
                return None;
            }
            fixed.clone()
        };
        let mut representatives = HashMap::new();
        for ((pos, anchor), line) in order.iter_mut().zip(fixed).zip(&after) {
            if anchor.is_none()
                && let Some(i) = pos
                && before[*i] == *line
            {
                *i = *representatives.entry(line).or_insert(*i);
            }
        }
        Some(
            order
                .into_iter()
                .zip(after)
                .map(|(pos, line)| pos.map(|i| (i, before[i] != line)))
                .collect(),
        )
    }

    /// Map later moves back to the insertion before other edits in the plan.
    pub(super) fn insertion_ranges<P: Platform>(
        store: &Store<P>,
        files: &HashMap<RepoPath, FileChange>,
        t: &Transfer,
        later: &MoveRanges,
    ) -> Result<Option<MoveRanges>, StoreError> {
        let original = t.original.as_ref().unwrap_or(&t.paths);
        let Some([source, before, after]) = store.text_inputs([
            files.get(&original.from).and_then(|file| file.old),
            files.get(&original.to).and_then(|file| file.old),
            files.get(&t.paths.to).and_then(|file| file.new),
        ])?
        else {
            return Ok(None);
        };
        let (Some(span), Some(gap)) = (Self::block(t, &source), Self::offset(&before, t.before))
        else {
            return Ok(None);
        };
        let mut expected = Self::normalized(&before[..gap]);
        expected.extend(Self::normalized(&source[span]));
        expected.extend(Self::normalized(&before[gap..]));
        Ok(Alignment::rewind(
            &Self::normalized(&after),
            &expected,
            later,
        ))
    }

    /// Map the surviving parts of each later move back across a staging edit.
    pub(super) fn rewind_ranges<P: Platform>(
        &self,
        store: &Store<P>,
        ranges: &mut MoveRanges,
    ) -> Result<(), StoreError> {
        let Some([after, before]) = store.text_inputs([self.new, self.old])? else {
            ranges.clear();
            return Ok(());
        };
        *ranges = Alignment::rewind(
            &Self::normalized(&after),
            &Self::normalized(&before),
            ranges,
        )
        .unwrap_or_default();
        Ok(())
    }

    fn slice<'a>(text: &'a [u8], range: &Range<usize>) -> &'a [u8] {
        let offset = |index: usize| Self::offset(text, index as u64 + 1).unwrap_or(text.len());
        &text[offset(range.start)..offset(range.end)]
    }

    fn normalized(text: &[u8]) -> Vec<&[u8]> {
        Self::lines(text).map(<[u8]>::trim_ascii_start).collect()
    }

    /// Can an onward move take a line already present before staging?
    pub(super) fn may_refill<P: Platform>(
        &self,
        store: &Store<P>,
        t: &Transfer,
    ) -> Result<bool, StoreError> {
        let Some([base, input]) = store.text_inputs([self.old, self.new])? else {
            return Ok(true);
        };
        let Some(range) = Self::block(t, &input) else {
            return Ok(true);
        };
        let moved = Self::significant(&input[range]);
        Ok(Self::lines(&base).any(|line| moved.contains(line.trim_ascii_start())))
    }

    /// Whether this edit removes a contiguous range of whole lines.
    ///
    /// # Errors
    ///
    /// Fails if a file cannot be read.
    pub fn deletes_lines<P: Platform>(&self, store: &Store<P>) -> Result<bool, StoreError> {
        Ok(self.new.is_some()
            && store
                .text_inputs([self.old, self.new])?
                .is_some_and(|[old, new]| Self::deleted_range(&old, &new).is_some()))
    }

    /// Whether a later edit can have removed one of the moved lines.
    pub(super) fn drops_lines<P: Platform>(&self, store: &Store<P>) -> Result<bool, StoreError> {
        Self::missing_lines(store, [self.old, self.new])
    }

    /// Does the final destination contain lines absent from the input to the move?
    pub(super) fn adds_lines<P: Platform>(
        &self,
        store: &Store<P>,
        input: Option<TreeEntry>,
    ) -> Result<bool, StoreError> {
        Self::missing_lines(store, [self.new, input])
    }

    fn missing_lines<P: Platform>(
        store: &Store<P>,
        files: [Option<TreeEntry>; 2],
    ) -> Result<bool, StoreError> {
        let Some([old, new]) = store.text_inputs(files)? else {
            return Ok(false);
        };
        let mut lines = Self::lines(&new);
        Ok(!Self::lines(&old).all(|line| lines.any(|other| other == line)))
    }

    /// Compare the destination before the move, after it and on the peer.
    /// Did the peer drop a copy of a source line already present before the move?
    pub(super) fn drops_copy<P: Platform>(
        store: &Store<P>,
        [input, moved, peer]: [Option<TreeEntry>; 3],
        source: Option<TreeEntry>,
        t: &Transfer,
    ) -> Result<bool, StoreError> {
        if moved == peer {
            return Ok(false);
        }
        let Some([base, src, previous, current]) =
            store.text_inputs([input, source, moved, peer])?
        else {
            return Ok(false);
        };
        let Some(span) = Self::block(t, &src) else {
            return Ok(false);
        };
        let mut moved = Self::significant(&src[span]);
        let existing: HashSet<_> = Self::lines(&base).map(<[u8]>::trim_ascii_start).collect();
        moved.retain(|line| existing.contains(line));
        if moved.is_empty() {
            return Ok(false);
        }
        let before = Self::normalized(&previous);
        Ok(Alignment::deletions(&before, &Self::normalized(&current))
            .is_none_or(|deleted| Alignment::removes_any(&before, &deleted, &moved)))
    }

    /// A single line must disappear to be rewritten. An insertion can split a longer block.
    pub(super) fn may_change_block<P: Platform>(
        &self,
        store: &Store<P>,
        t: &Transfer,
    ) -> Result<bool, StoreError> {
        Ok(self.old != self.new && (t.count > 1 || self.drops_lines(store)?))
    }

    /// Distinguish an intact insertion from a possible surviving fragment.
    pub(super) fn insertion_state<P: Platform>(
        &self,
        store: &Store<P>,
        input: Option<TreeEntry>,
        source: Option<TreeEntry>,
        t: &Transfer,
    ) -> Result<Insertion, StoreError> {
        let Some([base, previous, current]) = store.text_inputs([input, self.old, self.new])?
        else {
            return Ok(Insertion::Gone);
        };
        let block = store.text_inputs([source])?.and_then(|[src]| {
            let span = Self::block(t, &src)?;
            Self::move_bounds(&base, &previous, &src[span], t.before, t.replaced)
        });
        let [base, previous, current] = [&base, &previous, &current].map(|s| Self::normalized(s));
        let Some(diff) = Alignment::new(&previous, &current) else {
            return Ok(Insertion::Partial);
        };
        let mapped = block
            .as_ref()
            .and_then(|lines| diff.matches_in(&previous, &current, lines.clone()));
        let intact = block
            .as_ref()
            .zip(mapped.as_ref())
            .is_some_and(|(lines, matched)| {
                lines.len() as u64 == t.count
                    && matched.len() == lines.len()
                    && !diff.removals(previous.len())[lines.clone()].contains(&true)
            });
        if t.replaced > 0 {
            return Ok(if intact {
                Insertion::Intact
            } else {
                Insertion::Partial
            });
        }
        if intact
            && let Some(lines) = &block
            && current.starts_with(&previous[..lines.end])
        {
            return Ok(Insertion::Intact);
        }
        if self.old != self.new {
            let inserted = Self::inserted_at(&base, &previous, t.before);
            if !inserted.is_empty() {
                let mut locations = Alignment::insertions(&base, &current)
                    .filter(|(_, range)| {
                        current[range.clone()]
                            .iter()
                            .any(|line| inserted.contains(line))
                    })
                    .map(|(before, _)| before);
                if let Some(before) = locations.next() {
                    if locations.next().is_some() {
                        return Ok(Insertion::Split);
                    }
                    if before != t.before {
                        return Ok(Insertion::Relocated(before));
                    }
                }
            }
        }
        if mapped.is_some() {
            return Ok(if intact {
                Insertion::Intact
            } else {
                Insertion::Partial
            });
        }
        if block.is_none() {
            let anchors = Alignment::fixed_positions(&base, &previous);
            for [old, new] in Alignment::edits(&anchors, previous.len()) {
                if (old.start as u64 + 1..=old.end as u64 + 1).contains(&t.before)
                    && diff.matches_in(&previous, &current, new).is_some()
                {
                    return Ok(Insertion::Partial);
                }
            }
        }
        Ok(Insertion::Gone)
    }

    fn inserted_at<'a>(input: &[&[u8]], output: &[&'a [u8]], before: u64) -> HashSet<&'a [u8]> {
        Alignment::edits(&Alignment::fixed_positions(input, output), output.len())
            .into_iter()
            .find(|[old, _]| (old.start as u64 + 1..=old.end as u64 + 1).contains(&before))
            .map_or_else(HashSet::new, |[_, range]| {
                output[range].iter().copied().collect()
            })
    }

    /// Did the peer remove a base line that this move may have restored?
    pub(super) fn restored_lines<P: Platform>(
        &self,
        store: &Store<P>,
        input: Option<TreeEntry>,
        peer: Option<TreeEntry>,
        (source, written): (Option<TreeEntry>, Option<WrittenMove>),
        t: &Transfer,
    ) -> Result<Restoration, StoreError> {
        if self.old == input || self.new == peer {
            return Ok(Restoration::Absent);
        }
        let Some([base, prior, output]) = store.text_inputs([self.old, input, self.new])? else {
            return Ok(Restoration::Absent);
        };
        let [base, prior, output] = [&base, &prior, &output].map(|s| Self::normalized(s));
        let deleted = Alignment::fixed_positions(&base, &prior);
        if deleted.iter().all(Option::is_some) {
            return Ok(Restoration::Absent);
        }
        let inserted = Alignment::fixed_positions(&output, &prior);
        if inserted.iter().all(Option::is_some) {
            return Ok(Restoration::Absent);
        }
        let [peer] = store.text_inputs([peer])?.unwrap_or_default();
        let removed = Alignment::deletions(&base, &Self::normalized(&peer));
        let [src, previous] = store
            .text_inputs([
                source,
                written.map(|w| w.entry).filter(|e| Some(*e) != self.new),
            ])?
            .unwrap_or_default();
        let mut moved = Self::block(t, &src).map(|range| {
            Self::normalized(&src[range])
                .into_iter()
                .collect::<HashSet<_>>()
        });
        let gaps = Self::fixed_gaps(&inserted);
        let placement = t.before.saturating_sub(t.replaced)..=t.before;
        let mut rewritten = written.is_some_and(|w| w.rewritten);
        if let Some(saved) = written
            && !previous.is_empty()
            && let Some(lines) = &mut moved
        {
            let previous = Self::normalized(&previous);
            let [original_input] = store.text_inputs([saved.input])?.unwrap_or_default();
            let anchors = Alignment::fixed_positions(&Self::normalized(&original_input), &previous);
            let surviving = Alignment::fixed_positions(&previous, &output);
            let original = saved.before.saturating_sub(saved.replaced)..=saved.before;
            for [old, new] in Alignment::edits(&anchors, previous.len()) {
                if original.contains(&(old.start as u64 + 1))
                    || (old.start as u64 + 1..=old.end as u64 + 1).contains(&saved.before)
                {
                    let positions = &surviving[new.clone()];
                    rewritten |= positions.iter().enumerate().any(|(offset, position)| {
                        position.is_none_or(|i| {
                            inserted[i].is_some()
                                || positions[0].map(|start| start + offset) != Some(i)
                        })
                    });
                    lines.extend(&previous[new]);
                }
            }
        }
        let mut result = Restoration::Absent;
        if Alignment::new(&base, &output).is_none_or(|diff| {
            diff.any_match(&base, &output, |i, j| {
                if deleted[i].is_some()
                    || inserted[j].is_some()
                    || removed.as_ref().is_some_and(|lines| !lines[i])
                {
                    return false;
                }
                result = Restoration::CheckHistory;
                rewritten
                    || gaps[j].is_none_or(|gap| placement.contains(&gap))
                    || moved.as_ref().is_none_or(|lines| lines.contains(base[i]))
            })
        }) {
            result = Restoration::Disputed;
        }
        Ok(result)
    }

    /// Find a destination block that a later edit reduced from two
    /// possible copies to one. Check edits at the gap independently of
    /// unrelated changes elsewhere in the destination.
    pub(super) fn collapsed_replacement<P: Platform>(
        &self,
        store: &Store<P>,
        [input, peer]: [Option<TreeEntry>; 2],
        t: &Transfer,
        edited: bool,
    ) -> Result<Option<Transfer>, StoreError> {
        let Some([base, previous, current]) = store.text_inputs([input, self.old, self.new])?
        else {
            return Ok(None);
        };
        let [base, previous, current] = [&base, &previous, &current].map(|s| Self::normalized(s));
        let Ok(gap) = usize::try_from(t.before.saturating_sub(1)) else {
            return Ok(None);
        };
        let Some(diff) = Alignment::new(&base, &previous) else {
            return Ok(None);
        };
        let mut span = diff.repeated_at(&base, &previous, gap);
        if edited && span.is_empty() && gap <= base.len() {
            let anchors = Alignment::fixed_positions(&base, &previous);
            let Some([_, new]) = Alignment::edits(&anchors, previous.len())
                .into_iter()
                .find(|[old, new]| old.start <= gap && gap <= old.end && !new.is_empty())
            else {
                return Ok(None);
            };
            let count = usize::try_from(t.count)
                .unwrap_or(usize::MAX)
                .min(new.len());
            let start = gap.saturating_sub(count);
            let end = gap.saturating_add(count).min(base.len());
            if Alignment::bounds(&previous, &current, new).is_none() {
                if input == peer {
                    span = start..end;
                    if Alignment::bounds(&base, &current, span.clone()).is_none() {
                        span = if Alignment::bounds(&base, &current, gap..end).is_some() {
                            gap..end
                        } else {
                            start..gap
                        };
                    }
                } else {
                    let [target] = store.text_inputs([peer])?.unwrap_or_default();
                    let target = Self::normalized(&target);
                    let anchors = Alignment::fixed_positions(&base, &target);
                    for [old, _] in Alignment::edits(&anchors, target.len()) {
                        if !old.is_empty() && old.start < end && start < old.end {
                            span = old.start.max(start)..old.end.min(end);
                            break;
                        }
                    }
                }
            }
        }
        Ok(
            (!span.is_empty() && Alignment::bounds(&base, &current, span.clone()).is_some()).then(
                || Transfer {
                    before: span.end as u64 + 1,
                    replaced: span.len() as u64,
                    ..t.clone()
                },
            ),
        )
    }

    /// Find a repeated block beside the insertion, falling back to
    /// the original source lines when the destination no longer repeats.
    pub(super) fn replacement_gap<P: Platform>(
        store: &Store<P>,
        [before, after]: [Option<TreeEntry>; 2],
        source: Option<TreeEntry>,
        t: &Transfer,
    ) -> Result<Option<Range<usize>>, StoreError> {
        let Some([base, output]) = store.text_inputs([before, after])? else {
            return Ok(None);
        };
        let Ok(gap) = usize::try_from(t.before.saturating_sub(1)) else {
            return Ok(None);
        };
        let [base, output] = [&base, &output].map(|s| Self::normalized(s));
        if gap > base.len() {
            return Ok(None);
        }
        if let Some(diff) = Alignment::new(&base, &output) {
            let span = diff.repeated_at(&base, &output, gap);
            if !span.is_empty() {
                return Ok(Some(span));
            }
        }
        let Some([input]) = store.text_inputs([source])? else {
            return Ok(None);
        };
        let Some(span) = Self::block(t, &input) else {
            return Ok(None);
        };
        let block = Self::normalized(&input[span]);
        Ok(if base[..gap].ends_with(&block) {
            Some(gap - block.len()..gap)
        } else if base[gap..].starts_with(&block) {
            Some(gap..gap + block.len())
        } else {
            None
        })
    }

    /// Does the peer keep the replacement immediately before the first
    /// surviving input line after the move?
    ///
    /// # Errors
    ///
    /// Fails if a required blob cannot be read.
    pub fn keeps_replacement<P: Platform>(
        &self,
        store: &Store<P>,
        t: &Transfer,
    ) -> Result<bool, StoreError> {
        let Some([base, peer]) = store.text_inputs([self.old, self.new])? else {
            return Ok(false);
        };
        Ok(Self::retains(&base, &peer, t))
    }

    /// Can any of the replaced lines still be present after later edits?
    pub(super) fn may_keep_replacement<P: Platform>(
        &self,
        store: &Store<P>,
        t: &Transfer,
    ) -> Result<bool, StoreError> {
        let Some([base, output]) = store.text_inputs([self.old, self.new])? else {
            return Ok(false);
        };
        let Some(span) = Self::replaced_span(t) else {
            return Ok(false);
        };
        let [base, output] = [&base, &output].map(|s| Self::normalized(s));
        Ok(Alignment::new(&base, &output)
            .is_none_or(|diff| diff.matches_in(&base, &output, span).is_some()))
    }

    /// Map an insertion from a plan input to its unique gap in the old file.
    ///
    /// # Errors
    ///
    /// Fails if a required blob cannot be read.
    pub fn base_insertion<P: Platform>(
        &self,
        store: &Store<P>,
        input: Option<TreeEntry>,
        t: &Transfer,
    ) -> Result<Option<Transfer>, StoreError> {
        if t.replaced != 0 || t.original.is_some() {
            return Ok(None);
        }
        let mut mapped = t.clone();
        Ok(self
            .map_to_base(store, input, &mut mapped, false)?
            .then_some(mapped))
    }

    /// Map the source range (`source`), destination gap or replacement
    /// from `input` to the old file.
    /// Return false if there is no unique position.
    ///
    /// # Errors
    ///
    /// Fails if a required blob cannot be read.
    pub fn map_to_base<P: Platform>(
        &self,
        store: &Store<P>,
        input: Option<TreeEntry>,
        t: &mut Transfer,
        source: bool,
    ) -> Result<bool, StoreError> {
        if input == self.old {
            return Ok(true);
        }
        let reverse = Self {
            old: input,
            new: self.old,
            path: self.path.clone(),
        };
        reverse.translate_move(store, t, source)
    }

    /// Translate a move into another input only if the selected lines or gap
    /// still have a unique location there.
    pub(super) fn translate_move<P: Platform>(
        &self,
        store: &Store<P>,
        t: &mut Transfer,
        source: bool,
    ) -> Result<bool, StoreError> {
        let Some([old, new]) = store.text_inputs([self.old, self.new])? else {
            return Ok(false);
        };
        let [old, new] = [&old, &new].map(|s| Self::normalized(s));
        if source {
            let Some(span) = Self::line_range(t, old.len())
                .and_then(|span| Alignment::relocate(&old, &new, span))
            else {
                return Ok(false);
            };
            t.start = span.start as u64 + 1;
        } else if t.replaced > 0 {
            let Some(span) =
                Self::replaced_span(t).and_then(|span| Alignment::relocate(&old, &new, span))
            else {
                return Ok(false);
            };
            t.before = span.end as u64 + 1;
        } else {
            let Ok(gap) = usize::try_from(t.before.saturating_sub(1)) else {
                return Ok(false);
            };
            let positions = Alignment::fixed_positions(&old, &new);
            let left = if gap == 0 {
                Some(0)
            } else {
                positions.get(gap - 1).copied().flatten().map(|p| p + 1)
            };
            let right = if gap == old.len() {
                Some(new.len())
            } else {
                positions.get(gap).copied().flatten()
            };
            let Some(at) = left.filter(|p| Some(*p) == right) else {
                return Ok(false);
            };
            t.before = at as u64 + 1;
        }
        Ok(true)
    }

    fn replaced_span(t: &Transfer) -> Option<Range<usize>> {
        let count = if t.replaced == 0 { t.count } else { t.replaced };
        let end = usize::try_from(t.before).ok()?.checked_sub(1)?;
        Some(end.checked_sub(usize::try_from(count).ok()?)?..end)
    }

    fn retains(base: &[u8], peer: &[u8], t: &Transfer) -> bool {
        Self::replaced_span(t).is_some_and(|span| {
            Alignment::bounds(&Self::normalized(base), &Self::normalized(peer), span).is_some()
        })
    }

    /// Check that both sides kept the same move, through unrelated edits on either side.
    pub(super) fn shares_insertion<P: Platform>(
        &self,
        store: &Store<P>,
        source: &Self,
        target: Option<TreeEntry>,
        t: &Transfer,
    ) -> Result<bool, StoreError> {
        let Some([input, base, left, right]) =
            store.text_inputs([source.old, self.old, self.new, target])?
        else {
            return Ok(false);
        };
        let Some((span, true)) = source.removal(t, &input) else {
            return Ok(false);
        };
        let block = &input[span];
        let lines = Self::normalized(&base);
        let moved = Self::significant(block);
        Ok([&left, &right].into_iter().all(|text| {
            Self::without_move(&base, text, block, t.before).is_some_and(|(rest, _)| {
                rest == base || !Alignment::touched(&lines, &Self::normalized(&rest), &moved)
            })
        }))
    }

    /// Could the insertion restore a line removed from the destination draft?
    pub(super) fn replaces_lines<P: Platform>(
        &self,
        store: &Store<P>,
        source: &Self,
        drafts: [Option<&Self>; 2],
        transfer: &Transfer,
    ) -> Result<bool, StoreError> {
        if self.old == self.new {
            return Ok(true);
        }
        let [from, Some(to)] = drafts else {
            return Ok(false);
        };
        let original = from.map_or(source.old, |file| file.new);
        let Some([input, base, prior, pending]) =
            store.text_inputs([original, self.old, to.new, self.new])?
        else {
            return Ok(true);
        };
        let Some((span, _)) = source.removal(transfer, &input) else {
            return Ok(true);
        };
        let block = &input[span];
        let Some((_, range)) = Self::without_move(&prior, &pending, block, transfer.before) else {
            return Ok(true);
        };
        let [after, before] = [&pending, &base].map(|text| Self::normalized(text));
        let lines = Self::significant(block);
        let draft = Self::normalized(&prior);
        if Alignment::deletions(&before, &draft)
            .is_none_or(|deleted| Alignment::removes_any(&before, &deleted, &lines))
        {
            return Ok(true);
        }
        Ok(Alignment::new(&after, &before).is_none_or(|diff| {
            diff.any_match(&after, &before, |i, _| {
                range.contains(&i) && lines.contains(after[i])
            })
        }))
    }

    /// Returns this path with both entries set to its value before the change.
    #[must_use]
    pub fn unchanged(&self) -> Self {
        Self {
            path: self.path.clone(),
            old: self.old,
            new: self.old,
        }
    }

    pub(super) fn offset(text: &[u8], line: u64) -> Option<usize> {
        let n = usize::try_from(line.checked_sub(1)?).ok()?;
        if n == 0 {
            return Some(0);
        }
        text.iter()
            .enumerate()
            .filter(|(_, b)| **b == b'\n')
            .nth(n - 1)
            .map(|(i, _)| i + 1)
    }

    pub(super) fn removal(
        &self,
        transfer: &Transfer,
        original: &[u8],
    ) -> Option<(Range<usize>, bool)> {
        let range = Self::block(transfer, original)?;
        let remaining = [&original[..range.start], &original[range.end..]].concat();
        Some((
            range,
            self.new
                .is_some_and(|entry| entry.id == EncodedObject::blob(&remaining).id()),
        ))
    }

    fn line_range(transfer: &Transfer, len: usize) -> Option<Range<usize>> {
        let start = usize::try_from(transfer.start.checked_sub(1)?).ok()?;
        let end = start.checked_add(usize::try_from(transfer.count).ok()?)?;
        (start < end && end <= len).then_some(start..end)
    }

    fn block(transfer: &Transfer, original: &[u8]) -> Option<Range<usize>> {
        let start = Self::offset(original, transfer.start)?;
        let finish = transfer.start.checked_add(transfer.count)?;
        let end = Self::offset(original, finish).or_else(|| {
            (!original.ends_with(b"\n")
                && original.split_inclusive(|&b| b == b'\n').count()
                    == usize::try_from(finish - 1).ok()?)
            .then_some(original.len())
        })?;
        if start >= end || original.contains(&0) {
            return None;
        }
        Some(start..end)
    }

    fn carried_range(before: &[u8], after: &[u8], count: u64) -> Option<Range<usize>> {
        let range = Self::deleted_range(before, after)?;
        (Self::lines(&before[range.clone()]).count() == usize::try_from(count).ok()?)
            .then_some(range)
    }

    /// Returns the byte range removed by one deletion of complete lines.
    fn deleted_range(before: &[u8], after: &[u8]) -> Option<Range<usize>> {
        let size = before.len().checked_sub(after.len())?;
        let newline = |&b: &u8| b == b'\n';
        let start = before
            .split_inclusive(newline)
            .zip(after.split_inclusive(newline))
            .take_while(|(a, b)| a == b)
            .map(|(line, _)| line.len())
            .sum::<usize>();
        let end = start + size;
        (size > 0
            && before[end..] == after[start..]
            && (end == before.len() || before[..end].ends_with(b"\n")))
        .then_some(start..end)
    }

    fn removes_block(
        before: &[u8],
        after: &[u8],
        input: &[u8],
        range: Range<usize>,
    ) -> Option<bool> {
        let before = Self::lines(before).collect::<Vec<_>>();
        let after = Self::lines(after).collect::<Vec<_>>();
        let removed = Alignment::deletions(&before, &after)?;
        let block: HashSet<_> = Self::lines(&input[range.clone()]).collect();
        if Alignment::removes_any(&before, &removed, &block) {
            return Some(true);
        }
        let start = Self::lines(&input[..range.start]).count();
        let end = start + Self::lines(&input[range]).count();
        let draft = Self::lines(input).collect::<Vec<_>>();
        Some(Alignment::new(&before, &draft)?.replaces(&removed, start..end))
    }

    /// Returns the pending destination without the move and the line range
    /// it occupied, or `None` if the range is uncertain.
    fn without_move(
        prior: &[u8],
        pending: &[u8],
        block: &[u8],
        before: u64,
    ) -> Option<(Vec<u8>, Range<usize>)> {
        let mapped = Self::move_bounds(prior, pending, block, before, 0)?;
        if mapped.len() != Self::lines(block).count() {
            return None;
        }
        let mut lines = pending.split_inclusive(|&b| b == b'\n');
        let offset: usize = lines.by_ref().take(mapped.start).map(<[u8]>::len).sum();
        let size: usize = lines.take(mapped.len()).map(<[u8]>::len).sum();
        Some((
            [&pending[..offset], &pending[offset + size..]].concat(),
            mapped,
        ))
    }

    /// Smallest range covering every possible location of the inserted lines.
    fn move_bounds(
        prior: &[u8],
        pending: &[u8],
        block: &[u8],
        before: u64,
        replaced: u64,
    ) -> Option<Range<usize>> {
        let first = before.checked_sub(replaced)?;
        let prefix = &prior[..Self::offset(prior, first)?];
        let suffix = &prior[Self::offset(prior, before)?..];
        if pending
            .strip_prefix(prefix)
            .and_then(|tail| tail.strip_suffix(suffix))
            == Some(block)
        {
            let start = usize::try_from(first).ok()?.checked_sub(1)?;
            return Some(start..start + Self::lines(block).count());
        }
        let mut expected = Self::lines(prefix).collect::<Vec<_>>();
        let start = expected.len();
        expected.extend(Self::lines(block));
        let span = start..expected.len();
        expected.extend(Self::lines(suffix));
        let actual = Self::lines(pending).collect::<Vec<_>>();
        Alignment::bounds(&expected, &actual, span)
    }

    /// Iterate over the lines of a file without LF or CRLF terminators.
    pub fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
        bytes
            .split_inclusive(|&b| b == b'\n')
            .map(|line| match line {
                [body @ .., b'\r', b'\n'] | [body @ .., b'\n'] => body,
                _ => line,
            })
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum Restoration {
    Absent,
    CheckHistory,
    Disputed,
}

#[derive(PartialEq, Eq)]
pub(super) enum Insertion {
    Intact,
    Relocated(u64),
    Split,
    Partial,
    Gone,
}

impl Insertion {
    pub(super) fn rewritten(&self) -> bool {
        matches!(self, Self::Gone | Self::Partial)
    }
}

struct Alignment {
    base: Vec<usize>,
    other: Vec<usize>,
    forward: Vec<Vec<usize>>,
    backward: Vec<Vec<usize>>,
}

impl Alignment {
    fn new(base: &[&[u8]], other: &[&[u8]]) -> Option<Self> {
        Self::align(base, other, Self::shared(other, base))
    }

    fn align(base: &[&[u8]], other: &[&[u8]], right: Vec<usize>) -> Option<Self> {
        let left = Self::shared(base, other);
        let forward = Self::frontiers(base, other, &left, &right, false)?;
        let backward = Self::frontiers(base, other, &left, &right, true)?;
        Some(Self {
            base: left,
            other: right,
            forward,
            backward,
        })
    }

    fn removes_any(lines: &[&[u8]], removed: &[bool], moved: &HashSet<&[u8]>) -> bool {
        lines
            .iter()
            .zip(removed)
            .any(|(line, &deleted)| deleted && moved.contains(line))
    }

    fn touched(initial: &[&[u8]], base: &[&[u8]], moved: &HashSet<&[u8]>) -> bool {
        if initial.is_empty() {
            return true;
        }
        let (start, tail) = Self::common_ends(initial, base);
        [initial, base].iter().any(|lines| {
            lines[start..lines.len() - tail]
                .iter()
                .any(|line| moved.contains(line))
        })
    }

    /// Maps `span` in `expected` to a contiguous range in `actual` if every
    /// shortest diff agrees on its position. Returns `None` for an empty
    /// or invalid span, a split or deleted range, ambiguity or budget exhaustion.
    fn relocate(expected: &[&[u8]], actual: &[&[u8]], span: Range<usize>) -> Option<Range<usize>> {
        let len = span.len();
        Self::bounds(expected, actual, span).filter(|mapped| mapped.len() == len)
    }

    /// Returns the range covering all matches in `actual` if every shortest
    /// diff preserves `span`. Returns `None` for an empty or invalid span
    /// or if the alignment exceeds its budget.
    fn bounds(expected: &[&[u8]], actual: &[&[u8]], span: Range<usize>) -> Option<Range<usize>> {
        let diff = Self::new(expected, actual)?;
        if diff
            .removals(expected.len())
            .get(span.clone())?
            .contains(&true)
        {
            return None;
        }
        diff.matches_in(expected, actual, span)
    }

    fn permutation(
        before: &[&[u8]],
        after: &[&[u8]],
        mut order: Vec<Option<usize>>,
    ) -> Option<Vec<Option<usize>>> {
        if before == after {
            return None;
        }
        let mut assigned = vec![false; before.len()];
        for &i in order.iter().flatten() {
            assigned[i] = true;
        }
        let mut positions = HashMap::<_, Vec<_>>::new();
        for (i, &line) in before.iter().enumerate().rev() {
            if !assigned[i] {
                positions.entry(line).or_default().push(i);
            }
        }
        for (pos, line) in order.iter_mut().zip(after) {
            if pos.is_none() {
                *pos = positions.get_mut(line).and_then(Vec::pop);
            }
        }
        let mut missing = positions.into_values().flatten();
        if let Some(i) = missing.next()
            && missing.next().is_none()
        {
            for pos in &mut order {
                pos.get_or_insert(i);
            }
        }
        if order.iter().flatten().is_sorted() {
            return None;
        }
        Some(order)
    }

    /// Input lines beside the gap that match multiple copies in the result.
    fn repeated_at(&self, base: &[&[u8]], previous: &[&[u8]], gap: usize) -> Range<usize> {
        let (_, repeated) = self.alternatives(base, previous);
        let mut span = gap..gap;
        while span.start > 0 && repeated.get(span.start - 1) == Some(&true) {
            span.start -= 1;
        }
        while repeated.get(span.end) == Some(&true) {
            span.end += 1;
        }
        span
    }

    /// Return a match for each input line and flag those with multiple matches.
    fn alternatives(&self, before: &[&[u8]], after: &[&[u8]]) -> (Vec<Option<usize>>, Vec<bool>) {
        let mut matches = vec![None; before.len()];
        let mut repeated = vec![false; before.len()];
        self.for_each_match(before, after, |i, j| {
            repeated[i] |= matches[i].replace(j).is_some_and(|prior| prior != j);
        });
        (matches, repeated)
    }

    /// Map only the lines that every shortest diff puts in the same place.
    fn fixed_positions(before: &[&[u8]], after: &[&[u8]]) -> Vec<Option<usize>> {
        let Some(diff) = Self::new(before, after) else {
            return vec![None; before.len()];
        };
        let (mut matches, repeated) = diff.alternatives(before, after);
        for ((position, multiple), removed) in matches
            .iter_mut()
            .zip(repeated)
            .zip(diff.removals(before.len()))
        {
            if multiple || removed {
                *position = None;
            }
        }
        matches
    }

    /// One-based gaps and inserted ranges, including the first and last gaps.
    fn insertions(input: &[&[u8]], output: &[&[u8]]) -> impl Iterator<Item = (u64, Range<usize>)> {
        Self::edits(&Self::fixed_positions(input, output), output.len())
            .into_iter()
            .filter(|[old, _]| old.is_empty())
            .map(|[old, new]| (old.start as u64 + 1, new))
    }

    fn edits(anchors: &[Option<usize>], len: usize) -> Vec<[Range<usize>; 2]> {
        let mut edits = Vec::new();
        let mut old = 0;
        let mut new = 0;
        for (i, &position) in anchors.iter().enumerate() {
            if let Some(j) = position {
                if i != old || j != new {
                    edits.push([old..i, new..j]);
                }
                old = i + 1;
                new = j + 1;
            }
        }
        if old != anchors.len() || new != len {
            edits.push([old..anchors.len(), new..len]);
        }
        edits
    }

    /// Did the merge add every inserted block on top of the peer's text?
    /// A single insertion of the full move may have rotated to another gap.
    fn keeps_insertions(files: [&[u8]; 4], movement: Option<(u64, &[&[u8]])>) -> bool {
        let [old, proposed, peer, merged] =
            files.map(|text| FileChange::lines(text).collect::<Vec<_>>());
        if let Some((before, moved)) = movement
            && let Ok(gap) = usize::try_from(before.saturating_sub(1))
        {
            for start in [gap.checked_sub(moved.len()), Some(gap)]
                .into_iter()
                .flatten()
            {
                let span = start..start.saturating_add(moved.len());
                if old.get(span.clone()) == Some(moved)
                    && Self::bounds(&old, &proposed, span.clone()).is_some()
                    && Self::bounds(&old, &merged, span).is_none()
                {
                    return false;
                }
            }
        }
        let at_gap = |start: usize, added: &[&[u8]]| {
            movement.is_none_or(|(before, moved)| {
                usize::try_from(before)
                    .ok()
                    .and_then(|i| i.checked_sub(start + 1))
                    .is_some_and(|offset| {
                        offset == 0
                            || added
                                .get(offset..)
                                .is_some_and(|rest| rest.starts_with(moved))
                    })
            })
        };
        let (start, tail) = Self::common_ends(&old, &proposed);
        if start + tail == old.len() {
            let added = &proposed[start..proposed.len() - tail];
            return !added.is_empty()
                && (at_gap(start, added)
                    || movement.is_some_and(|(_, moved)| added.len() == moved.len()))
                && Self::insertion(&peer, &merged, added).is_some();
        }
        if (movement.is_some() && old.len() >= proposed.len())
            || proposed.len() + peer.len() != merged.len() + old.len()
        {
            return false;
        }
        let pending = Self::edits(&Self::fixed_positions(&old, &proposed), proposed.len());
        let result = Self::edits(&Self::fixed_positions(&peer, &merged), merged.len());
        pending.len() == result.len()
            && pending
                .iter()
                .any(|[gap, new]| !new.is_empty() && at_gap(gap.start, &proposed[new.clone()]))
            && pending.into_iter().zip(result).all(|([a, b], [c, d])| {
                (a.is_empty() || movement.is_none())
                    && old[a] == peer[c]
                    && proposed[b] == merged[d]
            })
    }

    /// Keep every contiguous run of input lines that can reach a later move.
    fn rewind(after: &[&[u8]], before: &[&[u8]], later: &MoveRanges) -> Option<MoveRanges> {
        if after == before {
            return Some(later.clone());
        }
        let anchors = Self::fixed_positions(after, before);
        let (positions, edits) = if let Some(order) =
            Self::permutation(before, after, anchors.clone()).filter(|order| {
                order
                    .iter()
                    .zip(after)
                    .all(|(&i, line)| i.is_some_and(|i| before[i] == *line))
            }) {
            (order, Vec::new())
        } else {
            let edits = Self::edits(&anchors, before.len());
            (anchors, edits)
        };
        let mut ranges = MoveRanges::new();
        let mut forwarded = vec![false; after.len()];
        let mut spans = Vec::with_capacity(later.len());
        for ((start, count), to) in later.iter().cloned() {
            let first = usize::try_from(start.checked_sub(1)?).ok()?;
            let span = first..first.checked_add(usize::try_from(count).ok()?)?;
            if to.is_some() {
                forwarded[first.min(after.len())..span.end.min(after.len())].fill(true);
            }
            spans.push((span, to));
        }
        let shifted = edits
            .iter()
            .any(|[output, input]| input.is_empty() && forwarded[output.clone()].contains(&true));
        for [output, input] in &edits {
            let moved = &forwarded[output.clone()];
            if !input.is_empty() && (shifted || moved.contains(&true)) && moved.contains(&false) {
                ranges.insert((((input.start + 1) as u64, input.len() as u64), None));
            }
        }
        let mut matched = vec![false; before.len()];
        for (span, to) in spans {
            matched.fill(false);
            for &line in positions.iter().skip(span.start).take(span.len()).flatten() {
                matched[line] = true;
            }
            let mut shifted = HashSet::new();
            let mut inserted = false;
            for [output, input] in &edits {
                let overlap = output.start.max(span.start)..output.end.min(span.end);
                if !overlap.is_empty() {
                    matched[input.clone()].fill(true);
                    inserted |= input.is_empty();
                    shifted.extend(after[overlap].iter().copied());
                }
            }
            if !shifted.is_empty() {
                for i in edits.iter().flat_map(|[_, input]| input.clone()) {
                    matched[i] |= inserted || shifted.contains(before[i]);
                }
                if inserted {
                    for (line, yes) in before.iter().zip(&mut matched) {
                        *yes |= shifted.contains(line);
                    }
                }
            }
            let mut line = 1;
            for run in matched.chunk_by(|a, b| a == b) {
                let len = u64::try_from(run.len()).ok()?;
                if run[0] {
                    ranges.insert(((line, len), to.clone()));
                }
                line += len;
            }
        }
        Some(ranges)
    }

    fn matches_in(
        &self,
        expected: &[&[u8]],
        actual: &[&[u8]],
        span: Range<usize>,
    ) -> Option<Range<usize>> {
        let mut first = actual.len();
        let mut end = 0;
        self.any_match(expected, actual, |i, j| {
            if span.contains(&i) {
                first = first.min(j);
                end = end.max(j + 1);
            }
            false
        });
        (first < end).then_some(first..end)
    }

    fn insertion(before: &[&[u8]], after: &[&[u8]], block: &[&[u8]]) -> Option<Range<usize>> {
        if after.len() != before.len() + block.len() {
            return None;
        }
        let (last, tail) = Self::common_ends(before, after);
        if last + tail != before.len() {
            return None;
        }
        if &after[last..last + block.len()] == block {
            return Some(last..last + block.len());
        }
        let first = before[..last]
            .iter()
            .zip(&after[block.len()..])
            .rposition(|(a, b)| a != b)
            .map_or(0, |i| i + 1);
        if first == last {
            return None;
        }
        let mut prefix = vec![0; block.len()];
        let advance = |mut matched: usize, line: &[u8], prefix: &[usize]| {
            while matched > 0 && block[matched] != line {
                matched = prefix[matched - 1];
            }
            matched + usize::from(block[matched] == line)
        };
        for i in 1..block.len() {
            prefix[i] = advance(prefix[i - 1], block[i], &prefix);
        }
        let mut matched = 0;
        let end = first
            + 1
            + after[first..last + block.len() - 1]
                .iter()
                .position(|line| {
                    matched = advance(matched, line, &prefix);
                    matched == block.len()
                })?;
        Some(end - block.len()..end)
    }

    fn common_ends(lines: &[&[u8]], other: &[&[u8]]) -> (usize, usize) {
        let start = lines.iter().zip(other).take_while(|(a, b)| a == b).count();
        let tail = lines[start..]
            .iter()
            .rev()
            .zip(other[start..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        (start, tail)
    }

    fn shared(lines: &[&[u8]], other: &[&[u8]]) -> Vec<usize> {
        let (start, tail) = Self::common_ends(lines, other);
        let end = lines.len() - tail;
        let mut shared = Vec::with_capacity(lines.len());
        shared.extend(0..start);
        if end - start <= 4 {
            shared.extend((start..end).filter(|&i| other.contains(&lines[i])));
        } else {
            let present: HashSet<_> = other.iter().copied().collect();
            shared.extend((start..end).filter(|&i| present.contains(lines[i])));
        }
        shared.extend(end..lines.len());
        shared
    }

    /// Row `d`, column `k` gives the furthest offset in `left` reached with
    /// `k` deletions and `d - k` insertions. When `reverse` is set, offsets
    /// count from the end. Returns `None` if the edit or comparison budget
    /// runs out.
    fn frontiers(
        base: &[&[u8]],
        other: &[&[u8]],
        left: &[usize],
        right: &[usize],
        reverse: bool,
    ) -> Option<Vec<Vec<usize>>> {
        let index = |i, n| if reverse { n - 1 - i } else { i };
        let mut rows: Vec<Vec<usize>> = Vec::new();
        let mut budget = 16_000_000_usize;
        for d in 0..=2048 {
            let mut row = Vec::with_capacity(d + 1);
            let mut done = false;
            for k in 0..=d {
                let mut x = if k > 0 { rows[d - 1][k - 1] + 1 } else { 0 };
                if k < d {
                    x = x.max(rows[d - 1][k]);
                }
                let mut y = x + (d - k) - k;
                while x < left.len()
                    && y < right.len()
                    && base[left[index(x, left.len())]] == other[right[index(y, right.len())]]
                {
                    budget = budget.checked_sub(1)?;
                    x += 1;
                    y += 1;
                }
                row.push(x);
                done |= x == left.len() && y == right.len();
            }
            rows.push(row);
            if done {
                return Some(rows);
            }
        }
        None
    }

    /// Visits possible starts of a run of `delete` deletions and `insert`
    /// insertions in a shortest diff of the filtered sequences. The callback
    /// receives offsets into `self.base` and the counts of earlier deletions
    /// and insertions. With both lengths zero, visits all positions,
    /// including `self.base.len()`.
    /// Returns `true` as soon as the callback accepts a range.
    fn any_span(
        &self,
        delete: usize,
        insert: usize,
        mut visit: impl FnMut(Range<usize>, usize, usize) -> bool,
    ) -> bool {
        let n = self.base.len();
        let edits = self.forward.len() - 1;
        let deletions = (n + edits - self.other.len()) / 2;
        if deletions < delete || edits - deletions < insert {
            return false;
        }
        let remaining = edits - delete - insert;
        for d in 0..=remaining {
            let back = &self.backward[remaining - d];
            for (k, &end) in self.forward[d]
                .iter()
                .take(deletions - delete + 1)
                .enumerate()
            {
                let Some(&suffix) = back.get(deletions - delete - k) else {
                    continue;
                };
                let start = n.saturating_sub(suffix + delete).max(k);
                let limit = end.min(n - deletions + k);
                if start <= limit && visit(start..limit + 1, k, d - k) {
                    return true;
                }
            }
        }
        false
    }

    fn can_drop(&self, range: Range<usize>) -> bool {
        let start = self.base.partition_point(|&i| i < range.start);
        let end = self.base.partition_point(|&i| i < range.end);
        start == end || self.any_span(end - start, 0, |span, _, _| span.contains(&start))
    }

    /// Marks each line of `base` that at least one shortest diff to `other`
    /// can delete. Returns `None` if the edit or comparison budget runs out.
    fn deletions(base: &[&[u8]], other: &[&[u8]]) -> Option<Vec<bool>> {
        Self::deletion_positions(base, other, true)
    }

    /// Marks possible removals. For counts, marks just one set of positions
    /// when every shortest diff removes the same multiset of lines.
    fn deletion_positions(
        base: &[&[u8]],
        other: &[&[u8]],
        all_positions: bool,
    ) -> Option<Vec<bool>> {
        let right = Self::shared(other, base);
        let mut forward = 0..base.len();
        let mut earliest = Vec::with_capacity(right.len());
        for &j in &right {
            let Some(i) = forward.find(|&i| base[i] == other[j]) else {
                return Some(Self::align(base, other, right)?.removals(base.len()));
            };
            earliest.push(i);
        }
        let mut removed = vec![true; base.len()];
        let mut backward = (0..base.len()).rev();
        for (i, j) in earliest.into_iter().zip(right).rev() {
            if !all_positions || backward.find(|&k| base[k] == other[j])? == i {
                removed[i] = false;
            }
        }
        Some(removed)
    }

    fn removals(&self, len: usize) -> Vec<bool> {
        let mut ends = vec![0; self.base.len()];
        self.any_span(1, 0, |span, _, _| {
            ends[span.start] = ends[span.start].max(span.end);
            false
        });
        let mut removed = vec![true; len];
        let mut through = 0;
        for (i, end) in ends.into_iter().enumerate() {
            through = through.max(end);
            removed[self.base[i]] = i < through;
        }
        removed
    }

    /// Takes `shared` and `selected` in ascending order of original line
    /// number. Row zero marks gaps in `shared` containing a selected line
    /// that was filtered out. Row one marks selected entries of `shared`.
    fn positions(shared: &[usize], selected: impl Iterator<Item = usize>) -> [Vec<bool>; 2] {
        let mut positions = [vec![false; shared.len() + 1], vec![false; shared.len()]];
        let mut index = 0;
        for line in selected {
            while shared.get(index).is_some_and(|&i| i < line) {
                index += 1;
            }
            positions[usize::from(shared.get(index) == Some(&line))][index] = true;
        }
        positions
    }

    /// Returns whether a shortest diff can replace a removed base line
    /// with a line in the moved range of the draft.
    fn replaces(&self, removed: &[bool], range: Range<usize>) -> bool {
        let left = Self::positions(&self.base, (0..removed.len()).filter(|&i| removed[i]));
        let right = Self::positions(&self.other, range);
        left.iter().enumerate().any(|(delete, old)| {
            let Some(first) = old.iter().position(|&b| b) else {
                return false;
            };
            let end = old.iter().rposition(|&b| b).unwrap_or(first) + 1;
            right.iter().enumerate().any(|(insert, new)| {
                self.any_span(delete, insert, |span, deletions, insertions| {
                    (span.start.max(first)..span.end.min(end))
                        .any(|x| old[x] && new[x + insertions - deletions])
                })
            })
        })
    }

    /// Does the range of possible source positions for the moved draft
    /// lines include a removed base line?
    fn could_replace(
        base: &[&[u8]],
        removed: &[bool],
        draft: &[&[u8]],
        range: Range<usize>,
    ) -> bool {
        if !removed.contains(&true) {
            return false;
        }
        let last: HashMap<_, _> = draft.iter().copied().zip(0..).collect();
        let mut lines = draft.iter();
        let mut common = 0;
        for (&line, &deleted) in base.iter().zip(removed) {
            if !deleted
                && last
                    .get(line)
                    .is_some_and(|&i| i >= draft.len() - lines.len())
                && lines.any(|&next| next == line)
            {
                common += 1;
            }
        }
        let first = range.start.saturating_sub(draft.len() - common);
        let end = (range.end + base.len() - common).min(base.len());
        removed[first..end].contains(&true)
    }

    fn for_each_match(&self, left: &[&[u8]], right: &[&[u8]], mut visit: impl FnMut(usize, usize)) {
        self.any_match(left, right, |i, j| {
            visit(i, j);
            false
        });
    }

    fn any_match(
        &self,
        left: &[&[u8]],
        right: &[&[u8]],
        mut visit: impl FnMut(usize, usize) -> bool,
    ) -> bool {
        self.any_span(0, 0, |mut span, deletions, insertions| {
            span.any(|x| {
                self.base
                    .get(x)
                    .zip(self.other.get(x + insertions - deletions))
                    .is_some_and(|(&i, &j)| left[i] == right[j] && visit(i, j))
            })
        })
    }

    fn pending_removal(
        base: &[&[u8]],
        removed: &[bool],
        source: &[&[u8]],
        range: Range<usize>,
        [rest, before, after, initial]: [&[&[u8]]; 4],
    ) -> Option<bool> {
        let deleted: HashSet<_> = base
            .iter()
            .zip(removed)
            .filter_map(|(&line, &absent)| absent.then_some(line))
            .collect();
        let carried = after.iter().any(|line| deleted.contains(line));
        let mark = |lines: &HashSet<&[u8]>| {
            initial
                .iter()
                .map(|line| lines.contains(line))
                .collect::<Vec<_>>()
        };
        if !carried && !Self::could_replace(initial, &mark(&deleted), source, range.clone()) {
            return Some(false);
        }
        let absent = Self::deletions(base, rest)?;
        let shared: HashSet<_> = base
            .iter()
            .enumerate()
            .filter_map(|(i, &line)| (removed[i] && absent[i]).then_some(line))
            .collect();
        if shared.is_empty() {
            return Some(false);
        }
        if carried && after.iter().any(|line| shared.contains(line)) {
            let added = Self::deletions(after, before)?;
            if after
                .iter()
                .zip(added)
                .any(|(line, added)| added && shared.contains(line))
            {
                return Some(true);
            }
        }
        let original = mark(&shared);
        if (carried || shared.len() != deleted.len())
            && !Self::could_replace(initial, &original, source, range.clone())
        {
            return Some(false);
        }
        Some(Self::new(initial, source)?.replaces(&original, range))
    }

    fn disputed(
        base: &[&[u8]],
        changed: &[&[u8]],
        source: &[&[u8]],
        range: Range<usize>,
        draft: bool,
        pending: Option<[&[&[u8]]; 4]>,
    ) -> Option<bool> {
        if base.len() <= changed.len() {
            let mut lines = changed.iter();
            if base.iter().all(|line| lines.any(|next| next == line)) {
                return Some(false);
            }
        }
        if !draft {
            return Some(Self::new(base, changed)?.can_drop(range));
        }
        let removed = Self::deletions(base, changed)?;
        if !removed.contains(&true) {
            return Some(false);
        }
        if let Some(files) = pending
            && Self::pending_removal(base, &removed, source, range.clone(), files)?
        {
            return Some(true);
        }
        let moved: HashSet<_> = source[range.clone()].iter().copied().collect();
        let same_text = Self::removes_any(base, &removed, &moved);
        if !same_text && !Self::could_replace(base, &removed, source, range.clone()) {
            return Some(false);
        }
        let original = Self::new(base, source)?;
        if original.replaces(&removed, range.clone()) {
            return Some(true);
        }
        if !same_text {
            return Some(false);
        }
        let draft_removed = original.removals(base.len());
        let mut region = 1;
        let mut regions = vec![0; base.len()];
        for i in 0..base.len() {
            if removed[i] && draft_removed[i] {
                regions[i] = region;
            } else {
                region += 1;
            }
        }
        let mut fixed = vec![true; base.len()];
        let mut retained = vec![false; base.len()];
        let mut in_draft = vec![0; source.len()];
        if original.any_match(base, source, |i, j| {
            fixed[i] &= !retained[i] && !range.contains(&j);
            retained[i] = true;
            in_draft[j] = in_draft[j].max(regions[i]);
            removed[i] && range.contains(&j)
        }) {
            return Some(true);
        }
        let mut unmatched = vec![false; base.len()];
        for &i in &original.base {
            unmatched[i] = !retained[i];
        }
        drop(original);
        let rest = [&source[..range.start], &source[range.end..]].concat();
        let absent = Self::deletions(base, &rest)?;
        let mut shared = HashSet::new();
        let mut ambiguous = Vec::new();
        for (i, &line) in base.iter().enumerate() {
            if removed[i] && absent[i] && moved.contains(line) {
                if !draft_removed[i] {
                    return Some(true);
                }
                if retained[i] {
                    ambiguous.push(i);
                }
                shared.insert(line);
            }
        }
        if shared.is_empty() {
            return Some(false);
        }
        let remaining = pending.map_or(rest.as_slice(), |files| files[0]);
        let rebased = remaining != rest;
        let shifted = |after: &[bool], require_match: bool| {
            let mut disputed = false;
            let mut anchored = false;
            for i in 0..base.len() {
                if !draft_removed[i] {
                    if fixed[i] {
                        disputed = false;
                        anchored = false;
                    }
                    continue;
                }
                disputed |= removed[i] && absent[i] && after[i] && moved.contains(base[i]);
                anchored |= !after[i] && (!require_match || retained[i]);
                if disputed && anchored {
                    return true;
                }
            }
            false
        };
        if shifted(&absent, false) || (rebased && shifted(&Self::deletions(base, remaining)?, true))
        {
            return Some(true);
        }
        if unmatched.contains(&true) {
            let mut from_draft = vec![!rebased; remaining.len()];
            if rebased {
                Self::new(&rest, remaining)?.any_match(&rest, remaining, |_, j| {
                    from_draft[j] = true;
                    false
                });
            }
            if Self::new(base, remaining)?
                .any_match(base, remaining, |i, j| unmatched[i] && from_draft[j])
            {
                return Some(true);
            }
        }
        if !ambiguous.is_empty() && source != changed {
            let mut in_target = vec![0; changed.len()];
            Self::new(base, changed)?.any_match(base, changed, |i, j| {
                retained[i] = false;
                in_target[j] = in_target[j].max(regions[i]);
                false
            });
            let survives = |&(line, region): &(&&[u8], usize)| region != 0 && shared.contains(line);
            if ambiguous.into_iter().any(|i| retained[i])
                || source
                    .iter()
                    .zip(in_draft)
                    .filter(survives)
                    .ne(changed.iter().zip(in_target).filter(survives))
            {
                return Some(true);
            }
        }
        let inserted = Self::deletions(source, base)?;
        Some(
            range
                .into_iter()
                .any(|i| inserted[i] && shared.contains(source[i])),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Alignment, RepoPath};

    #[test]
    fn both_destinations_survive_a_duplicate_in_the_staging_file() {
        let a = Some((RepoPath::new("a").expect("path"), 1));
        let b = Some((RepoPath::new("b").expect("path"), 2));
        let later = [((1, 1), a.clone()), ((2, 1), b.clone())]
            .into_iter()
            .collect();
        let earlier = Alignment::rewind(&[b"call", b"call"], &[b"call"], &later);
        let earlier = earlier.expect("within the alignment budget");
        assert_eq!(earlier, [((1, 1), a), ((1, 1), b)].into_iter().collect());
    }
}
