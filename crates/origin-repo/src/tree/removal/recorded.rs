//! Compare recorded moves in their own snapshots before projecting them into a merge.

use std::ops::Range;

use super::{
    Alignment, Digest, FileChange, HashMap, HashSet, Merge, Platform, Recipe, Snapshots, Step,
    Store, StoreError, Transfer, TreeEntry, TreeId,
};

impl<P: Platform> Store<P> {
    /// Returns whether any move in `recipe` might share lines with one accepted
    /// on `onto`. Fails if a tree or blob cannot be read.
    pub(in super::super) fn may_share_move(
        &self,
        onto: TreeId,
        recipe: &Recipe,
        changes: &HashMap<Digest, FileChange>,
        drafts: &HashMap<Digest, FileChange>,
    ) -> Result<bool, StoreError> {
        let mut snapshots = Snapshots::new(self);
        for step in &recipe.steps {
            let Step::Move(t) = step else { continue };
            let Some(source) = changes.get(&t.paths.from) else {
                return Ok(true);
            };
            let Some(destination) = changes.get(&t.paths.to) else {
                return Ok(true);
            };
            if drafts.contains_key(&t.paths.from)
                || drafts.contains_key(&t.paths.to)
                || snapshots.entry_at(onto, &source.path)? != source.old
            {
                return Ok(true);
            }
            let target = snapshots.entry_at(onto, &destination.path)?;
            if target.is_none() && destination.old.is_some() {
                return Ok(true);
            }
            let Some([input, text]) = self.text_inputs([source.old, target])? else {
                return Ok(true);
            };
            let Some(span) = FileChange::block(t, &input) else {
                return Ok(true);
            };
            let lines = FileChange::significant(&input[span]);
            if FileChange::lines(&text).any(|line| lines.contains(line.trim_ascii_start())) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// A move accepted since the pending base. File changes run from the
/// accepted snapshot back to the original plan input.
#[derive(Clone)]
pub struct RecordedMove {
    pub transfer: Transfer,
    pub base: origin_shared::Base,
    pub snapshot: TreeId,
    pub source: FileChange,
    pub destination: Option<FileChange>,
}

impl RecordedMove {
    /// Returns whether `t` applied to `input` selects the same source occurrence and
    /// insertion point on the same paths. Fails if a source blob cannot be read.
    pub fn matches<P: Platform>(
        &self,
        store: &Store<P>,
        t: &Transfer,
        input: Option<TreeEntry>,
    ) -> Result<bool, StoreError> {
        let other = &self.transfer;
        if t.paths != other.paths
            || t.original != other.original
            || t.count != other.count
            || t.before != other.before
        {
            return Ok(false);
        }
        if input == self.source.new {
            return Ok(t.start == other.start);
        }
        let Some([ours, theirs]) = store.text_inputs([input, self.source.new])? else {
            return Ok(false);
        };
        let [left, right] =
            [&ours, &theirs].map(|bytes| FileChange::lines(bytes).collect::<Vec<_>>());
        let Some(range) = FileChange::line_range(t, left.len()) else {
            return Ok(false);
        };
        Ok(Alignment::relocate(&left, &right, range)
            .is_some_and(|span| Some(span) == FileChange::line_range(other, right.len())))
    }

    /// Returns whether any move in `others` might claim the same lines of the merged
    /// destination. Fails if the recorded base, a tree or a blob cannot be read.
    pub fn overlaps<P: Platform>(
        others: &[Self],
        snapshots: &mut Snapshots<'_, P>,
        result: &Merge,
        transfer: &Transfer,
        [input, prior, current]: [Option<TreeEntry>; 3],
        [source, destination]: [&FileChange; 2],
    ) -> Result<bool, StoreError> {
        if others.is_empty() {
            return Ok(false);
        }
        let store = snapshots.store;
        let Some([ours]) = store.text_inputs([input])? else {
            return Ok(true);
        };
        let merged = snapshots.entry_at(result.tree, &destination.path)?;
        let text = result.text(store, merged)?;
        let mut pending = None;
        let span = |t: &Transfer,
                    input: &[u8],
                    entries,
                    source,
                    lines: &[&[u8]],
                    pending: Option<&[usize]>|
         -> Result<_, StoreError> {
            let Some([destination, written]) = store.text_inputs(entries)? else {
                return Ok(None);
            };
            let locate =
                |block: &[u8]| FileChange::move_bounds(&destination, &written, block, t.before);
            let mut range = FileChange::block(t, input).and_then(|block| locate(&input[block]));
            if range.is_none()
                && let Some([prior, rest]) = store.text_inputs(source)?
                && let Some(block) = FileChange::carried_range(&prior, &rest, t.count)
            {
                range = locate(&prior[block]);
            }
            Ok(range.and_then(|range| Alignment::project(&written, lines, range, pending)))
        };
        for other in others {
            let base = store.base_snapshot(other.base)?;
            let old = snapshots.entry_at(base, &other.source.path)?;
            let Some([theirs]) = store.text_inputs([other.source.new])? else {
                return Ok(true);
            };
            let target = match &other.destination {
                Some(file) => file.old,
                None => snapshots.entry_at(other.snapshot, &destination.path)?,
            };
            if target == current
                && input == source.old
                && old == other.source.new
                && let Some(left) = FileChange::block(transfer, &ours)
                && let Some(right) = FileChange::block(&other.transfer, &theirs)
                && FileChange::significant(&ours[left])
                    .is_disjoint(&FileChange::significant(&theirs[right]))
            {
                continue;
            }
            let (lines, a, existing) = if let Some(pair) = &pending {
                pair
            } else {
                let Some(text) = &text else { return Ok(true) };
                let lines = FileChange::normalized(text);
                let Some((range, ambiguous)) = span(
                    transfer,
                    &ours,
                    [prior, destination.new],
                    [source.old, source.new],
                    &lines,
                    None,
                )?
                else {
                    return Ok(true);
                };
                let existing = if current != merged
                    && let Some(block) = FileChange::block(transfer, &ours)
                    && FileChange::normalized(&ours[block]) == lines[range.clone()]
                    && let Some([target]) = store.text_inputs([current])?
                {
                    let Some(matches) = Alignment::target_matches(&target, &lines, range.clone())
                    else {
                        return Ok(false);
                    };
                    matches
                } else {
                    range.clone().collect()
                };
                if ambiguous {
                    return Ok(true);
                }
                pending.insert((lines, range, existing))
            };
            let before = other.destination.as_ref().map_or(target, |file| file.new);
            let Some((b, ambiguous)) = span(
                &other.transfer,
                &theirs,
                [before, target],
                [old, other.source.old],
                lines,
                Some(existing.as_slice()),
            )?
            else {
                return Ok(true);
            };
            if ambiguous || b.is_empty() || (a.start < b.end && b.start < a.end) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Alignment {
    /// Returns pending positions that can match the target in a shortest diff.
    /// Returns `None` if setting the insertion aside preserves all earlier
    /// copies. Adjacent identical lines may exchange positions.
    fn target_matches(target: &[u8], lines: &[&[u8]], span: Range<usize>) -> Option<Vec<usize>> {
        let target = FileChange::normalized(target);
        let rest = [&lines[..span.start], &lines[span.end..]].concat();
        if rest == target {
            return None;
        }
        let Some(diff) = Self::new(&target, lines) else {
            return Some(span.collect());
        };
        let mut matched = vec![false; span.len()];
        diff.any_match(&target, lines, |_, j| {
            if span.contains(&j) {
                matched[j - span.start] = true;
            }
            false
        });
        let existing: Vec<_> = span.clone().filter(|&j| matched[j - span.start]).collect();
        let moved = lines[span.clone()].iter().copied().collect();
        if existing.iter().all(|&j| {
            (j == span.start && j > 0 && lines[j - 1] == lines[j])
                || (j + 1 == span.end && lines.get(j + 1) == Some(&lines[j]))
        }) && Self::deletions(&target, &rest)
            .is_some_and(|removed| !Self::removes_any(&target, &removed, &moved))
        {
            return None;
        }
        Some(existing)
    }

    /// Returns the range in `right` covering all possible matches of `left[span]`
    /// when `left` is a subsequence of `right`. Returns `None` if no such match
    /// exists or `span` is empty or out of bounds.
    fn subsequence_bounds(
        left: &[&[u8]],
        right: &[&[u8]],
        span: Range<usize>,
    ) -> Option<Range<usize>> {
        if left.len() > right.len() || span.is_empty() || span.end > left.len() {
            return None;
        }
        let mut forward = 0..right.len();
        let mut start = 0;
        for (i, &line) in left.iter().enumerate() {
            let j = forward.find(|&j| right[j] == line)?;
            if i == span.start {
                start = j;
            }
        }
        let mut backward = (0..right.len()).rev();
        for &line in left[span.end..].iter().rev() {
            backward.find(|&j| right[j] == line)?;
        }
        let last = backward.find(|&j| right[j] == left[span.end - 1])?;
        Some(start..last + 1)
    }

    /// Returns the range in `right` that may contain the insertion at `span` in
    /// `written` and whether changes around it make the position ambiguous.
    /// Returns `None` if the range cannot be determined.
    fn project(
        written: &[u8],
        right: &[&[u8]],
        span: Range<usize>,
        pending: Option<&[usize]>,
    ) -> Option<(Range<usize>, bool)> {
        let left = FileChange::normalized(written);
        if let Some(bounds) = Self::subsequence_bounds(&left, right, span.clone()) {
            return Some((bounds, false));
        }
        let diff = Self::new(&left, right)?;
        let removed = diff.removals(left.len());
        let edited = removed.get(span.clone())?.contains(&true);
        let ambiguous = diff.displaced(&left, right, span.clone(), &removed);
        if !edited {
            return Some((diff.matches_in(&left, right, span)?, ambiguous));
        }
        if let Some(existing) = pending
            && let added = Self::deletions(right, &left)?
            && existing.iter().any(|&j| added[j])
        {
            return None;
        }
        let before = removed[..span.start].iter().rposition(|&gone| !gone);
        let after = (span.end..left.len()).find(|&i| !removed[i]);
        let mut start = before.map_or(0, |_| right.len());
        let mut end = after.map_or(right.len(), |_| 0);
        diff.any_match(&left, right, |i, j| {
            if Some(i) == before {
                start = start.min(j + 1);
            }
            if Some(i) == after {
                end = end.max(j);
            }
            false
        });
        (start <= end).then_some((start..end, ambiguous))
    }

    /// Checks for lost context or a reinserted line. Bound the search by lines
    /// unique on both sides that every shortest diff keeps in place.
    fn displaced(
        &self,
        left: &[&[u8]],
        right: &[&[u8]],
        span: Range<usize>,
        removed: &[bool],
    ) -> bool {
        let mut counts = HashMap::new();
        for line in left.iter().chain(right) {
            *counts.entry(*line).or_insert(0_usize) += 1;
        }
        let anchor = |&i: &usize| !removed[i] && counts[left[i]] == 2;
        let start = (0..span.start).rfind(anchor).map_or(0, |i| i + 1);
        let end = (span.end..left.len()).find(anchor).unwrap_or(left.len());
        if removed[start..span.start].contains(&true) || removed[span.end..end].contains(&true) {
            let moved: HashSet<_> = left[span.clone()].iter().copied().collect();
            let mut first = 0;
            for last in (0..left.len()).filter(anchor).chain([left.len()]) {
                if (last < start || first > end)
                    && removed[first..last].contains(&true)
                    && left[first..last].iter().any(|line| moved.contains(line))
                {
                    return true;
                }
                first = last + 1;
            }
            if removed[span.clone()].contains(&true) {
                return true;
            }
            let Some(found) = self.matches_in(left, right, span.clone()) else {
                return true;
            };
            let before = span.start > 0
                && anchor(&(span.start - 1))
                && found.start > 0
                && left[span.start - 1] == right[found.start - 1];
            let after = span.end < left.len()
                && anchor(&span.end)
                && right.get(found.end) == left.get(span.end);
            if !before && !after {
                return true;
            }
        }
        let lost = (start..end)
            .filter(|&i| removed[i])
            .map(|i| left[i])
            .collect();
        self.may_insert(right, &lost)
    }

    /// Returns whether a shortest diff can insert a line missing from the
    /// moved block or its surroundings. Copies matched in place do not count.
    fn may_insert(&self, right: &[&[u8]], lost: &HashSet<&[u8]>) -> bool {
        let candidates: Vec<_> = self
            .other
            .iter()
            .enumerate()
            .filter_map(|(j, &i)| lost.contains(right[i]).then_some(j))
            .collect();
        !candidates.is_empty()
            && self.any_span(0, 1, |span, deletions, insertions| {
                let start = span.start + insertions - deletions;
                let i = candidates.partition_point(|&j| j < start);
                candidates.get(i).is_some_and(|&j| j < start + span.len())
            })
    }
}
