//! Check recorded moves against competing deletions, including ambiguous matches.

mod recorded;

pub(super) use recorded::RecordedMove;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use origin_shared::object::work::{Recipe, Step, Transfer, Work};
use origin_shared::{Digest, RepoPath, Revision, RevisionId, TreeId};

use super::{
    EncodedObject, EntryKind, FileChange, Merge, Origin, Platform, Render, Snapshots, Store,
    StoreError, TreeEntry,
};

impl<P: Platform> Store<P> {
    /// Finds the predecessor whose snapshot supplied the plan input, following
    /// revisions that kept the same plan. Returns `None` if the chain breaks.
    ///
    /// # Errors
    ///
    /// Fails if a predecessor cannot be read.
    pub fn plan_input(
        &self,
        revision: &Revision,
        recipe: &Recipe,
    ) -> Result<Option<(RevisionId, Revision)>, StoreError> {
        let [mut parent] = revision.predecessors[..] else {
            return Ok(None);
        };
        loop {
            let prior = self.get(parent)?;
            if prior.snapshot == recipe.input {
                return Ok(Some((parent, prior)));
            }
            if !matches!(&prior.work, Work::Plan(plan)
                if plan.digest == recipe.digest && plan.input == recipe.input)
            {
                return Ok(None);
            }
            let [next] = prior.predecessors[..] else {
                return Ok(None);
            };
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
    ) -> Result<BTreeMap<Digest, TreeEntry>, StoreError> {
        let mut originals = BTreeMap::new();
        if prior.base == revision.base {
            return Ok(originals);
        }
        let paths: HashMap<_, _> = recipe
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Move(t) => Some((t.original.as_ref().unwrap_or(&t.paths).from, t.paths.from)),
                _ => None,
            })
            .collect();
        if !paths.is_empty() {
            for file in self.diff(self.base_snapshot(prior.base)?, recipe.input)? {
                if let Some(&key) = paths.get(&Recipe::key(&file.path))
                    && let Some(entry) = file.old
                {
                    originals.insert(key, entry);
                }
            }
        }
        Ok(originals)
    }

    /// Returns differences from `base` to `recipe.input`, keyed by path digest.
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
    ) -> Result<HashMap<Digest, FileChange>, StoreError> {
        let mut changes: HashMap<_, _> = self
            .diff(base, recipe.input)?
            .into_iter()
            .map(|c| (Recipe::key(&c.path), c))
            .collect();
        let mut renamed = Vec::new();
        for step in &recipe.steps {
            if let Step::Move(t) = step
                && let Some(input) = &t.original
            {
                for (before, now) in [(input.from, t.paths.from), (input.to, t.paths.to)] {
                    if before != now {
                        renamed.push((before, now));
                    }
                }
            }
        }
        if renamed.is_empty() {
            return Ok(changes);
        }
        let missing: HashSet<_> = renamed
            .iter()
            .flat_map(|&(before, now)| [before, now])
            .filter(|key| !changes.contains_key(key))
            .collect();
        if !missing.is_empty() {
            for mut file in self.diff_at(&RepoPath::root(), None, Some(recipe.input))? {
                let key = Recipe::key(&file.path);
                if missing.contains(&key) {
                    file.old = file.new;
                    changes.insert(key, file);
                }
            }
        }
        let inputs: Vec<_> = renamed
            .into_iter()
            .map(|(before, now)| (now, changes.get(&before).and_then(|c| c.new)))
            .collect();
        for (now, input) in inputs {
            if let Some(file) = changes.get_mut(&now) {
                file.new = input;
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
        let Some(rest) = self.text(store, from)? else {
            return Ok(true);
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
            && restored.0 == base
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
        let moved = FileChange::lines(block).collect::<Vec<_>>();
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
        let target_lines = FileChange::lines(target).collect::<Vec<_>>();
        if Alignment::new(&after, &target_lines).is_some_and(|diff| diff.can_drop(span))
            && Alignment::deletions(&target_lines, &after).is_some_and(|removed| {
                !Alignment::removes_any(&target_lines, &removed, &moved.iter().copied().collect())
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
        let mut lines: HashSet<_> = Self::lines(block).map(<[u8]>::trim_ascii_start).collect();
        if lines.len() > 1 {
            lines.remove(b"".as_slice());
        }
        let content = |line: &&[u8]| !line.iter().all(u8::is_ascii_punctuation);
        if lines.iter().any(content) {
            lines.retain(content);
        }
        lines
    }

    fn normalized(text: &[u8]) -> Vec<&[u8]> {
        Self::lines(text).map(<[u8]>::trim_ascii_start).collect()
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
        Some((range, self.new?.id == EncodedObject::blob(&remaining).id()))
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
        let mapped = Self::move_bounds(prior, pending, block, before)?;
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
    ) -> Option<Range<usize>> {
        let gap = Self::offset(prior, before)?;
        let (prefix, suffix) = prior.split_at(gap);
        if pending
            .strip_prefix(prefix)
            .and_then(|tail| tail.strip_suffix(suffix))
            == Some(block)
        {
            let start = usize::try_from(before).ok()? - 1;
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

    fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
        bytes
            .split_inclusive(|&b| b == b'\n')
            .map(|line| match line {
                [body @ .., b'\r', b'\n'] | [body @ .., b'\n'] => body,
                _ => line,
            })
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
