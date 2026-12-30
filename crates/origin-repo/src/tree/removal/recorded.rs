//! Compare recorded moves in their own snapshots before projecting them into a merge.

use std::ops::Range;

use super::{
    Alignment, FileChange, HashMap, HashSet, Merge, Platform, Recipe, RepoPath, Snapshots, Step,
    Store, StoreError, Transfer, TreeEntry, TreeId,
};
use crate::tree::replay::{DestinationVersion, MovePath};

impl<P: Platform> Store<P> {
    /// Returns whether any move in `recipe` might share lines with one accepted
    /// on `onto`. Fails if a tree or blob cannot be read.
    pub(in super::super) fn may_share_move(
        &self,
        onto: TreeId,
        recipe: &Recipe,
        changes: &HashMap<RepoPath, FileChange>,
        drafts: &HashMap<RepoPath, FileChange>,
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
            if t.original
                .as_ref()
                .is_some_and(|paths| paths.to != t.paths.to)
                || drafts.contains_key(&t.paths.from)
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
    pub path: MovePath,
    pub transfer: Transfer,
    pub base: origin_shared::Base,
    pub snapshot: TreeId,
    pub intermediate: Option<usize>,
    pub source: FileChange,
    pub destination: Option<FileChange>,
    /// Destination from the pending input to the accepted input, if different.
    pub inputs: Option<FileChange>,
}

impl RecordedMove {
    /// Does an earlier move claim the same destination gap or replace any of the same lines?
    pub fn competes<P: Platform>(
        &self,
        store: &Store<P>,
        t: &Transfer,
        onto: TreeId,
    ) -> Result<bool, StoreError> {
        let mut pending;
        let t = if t.replaced > 0
            && let Some(inputs) = &self.inputs
            && inputs.old.is_some()
            && inputs.new.is_some()
        {
            pending = t.clone();
            if !inputs.translate_move(store, &mut pending, false)? {
                return Ok(true);
            }
            &pending
        } else {
            t
        };
        let mut prior = self.transfer.clone();
        if prior.replaced == 0
            && prior.before != t.before
            && let Some(dst) = &self.destination
            && let Some(span) =
                FileChange::replacement_gap(store, [dst.new, dst.old], self.source.new, &prior)?
        {
            prior.before = span.end as u64 + 1;
            prior.replaced = span.len() as u64;
        }
        if prior.replaced == 0
            && t.replaced > 0
            && prior.paths.from != t.paths.from
            && prior.before >= t.before.saturating_sub(t.replaced)
            && prior.before < t.before
            && let Some(dst) = &self.destination
        {
            let later = FileChange {
                path: dst.path.clone(),
                old: dst.old,
                new: Snapshots::new(store).entry_at(onto, &dst.path)?,
            };
            if later.new == dst.new
                || later
                    .collapsed_replacement(store, [dst.new, dst.new], &prior, true)?
                    .is_some()
            {
                return Ok(true);
            }
        }
        let overlaps = prior.replaced > 0
            && t.replaced > 0
            && prior.before.saturating_sub(prior.replaced) < t.before
            && t.before.saturating_sub(t.replaced) < prior.before;
        Ok(prior != *t && (prior.before == t.before || overlaps))
    }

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
            || t.replaced != other.replaced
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

    /// Match a move recorded before or after a rename shared by both sides.
    pub fn matches_rename(
        &self,
        t: &Transfer,
        [from, to]: [Option<TreeEntry>; 2],
        [source, destination]: [Option<TreeEntry>; 2],
    ) -> bool {
        let Some(input) = &t.original else {
            return false;
        };
        if from.is_none() && to.is_none()
            || input.from != t.paths.from && from.is_none()
            || input.to != t.paths.to && to.is_none()
            || self.source.new != from.or(source)
            || self.destination.as_ref().and_then(|f| f.new) != to.or(destination)
        {
            return false;
        }
        let mut other = self.transfer.clone();
        if from.is_some() && other.paths.from == input.from {
            other.paths.from = t.paths.from.clone();
        }
        if to.is_some() && other.paths.to == input.to {
            other.paths.to = t.paths.to.clone();
        }
        if other.original.is_none() {
            other.original.clone_from(&t.original);
        }
        other == *t
    }

    /// Returns whether any move in `others` might claim the same lines of the merged
    /// destination. Fails if the recorded base, a tree or a blob cannot be read.
    pub fn overlaps<P: Platform>(
        others: &[Self],
        (versions, pending_base): (&[DestinationVersion], TreeId),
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
        let current_text = if current == merged {
            None
        } else {
            store.text_inputs([current])?
        };
        let current_lines = current_text
            .as_ref()
            .map(|[bytes]| FileChange::normalized(bytes));
        let mut pending = None;
        let span = |t: &Transfer, input: &[u8], entries, source| -> Result<_, StoreError> {
            let Some([destination, written]) = store.text_inputs(entries)? else {
                return Ok(None);
            };
            let locate =
                |block: &[u8]| FileChange::move_bounds(&destination, &written, block, t.before, 0);
            let mut range = FileChange::block(t, input).and_then(|block| locate(&input[block]));
            if range.is_none()
                && let Some([prior, rest]) = store.text_inputs(source)?
                && let Some(block) = FileChange::carried_range(&prior, &rest, t.count)
            {
                range = locate(&prior[block]);
            }
            Ok(range.map(|range| (range, written, destination)))
        };
        let call_lines = |lines: &[&[u8]]| {
            FileChange::content_lines(lines.iter().copied())
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect::<HashSet<_>>()
        };
        let path = destination.path.clone();
        for other in others {
            let versions = &versions[..other.intermediate.unwrap_or_default()];
            let history = DestinationVersion::history(
                versions,
                other.transfer.paths.to.clone(),
                [transfer.paths.to.clone(), path.clone()],
            );
            let base = store.base_snapshot(other.base)?;
            let old = snapshots.entry_at(base, &other.source.path)?;
            let Some([theirs]) = store.text_inputs([other.source.new])? else {
                return Ok(true);
            };
            let target = match &other.destination {
                Some(file) => file.old,
                None => snapshots.entry_at(other.snapshot, &destination.path)?,
            };
            if other.path != MovePath::Exact
                && let Some(file) = &other.destination
                && file.path != destination.path
                && destination.old.is_some()
                && target != destination.old
                && let previous = snapshots.entry_at(base, &file.path)?
                && previous != destination.old
                && let Some([left, right]) = store.text_inputs([target, current])?
            {
                let latest = DestinationVersion::latest_path(versions, &file.path);
                let remaining = match latest {
                    Some(path) if path != &destination.path => {
                        snapshots.entry_at(result.tree, path)?
                    }
                    _ => None,
                };
                let lines = FileChange::significant(&right);
                let accepted = FileChange::significant(&left);
                let separate = previous.is_some() || remaining.is_some();
                let Some([base, draft]) = store.text_inputs([destination.old, file.new])? else {
                    return Ok(true);
                };
                let original = FileChange::significant(&base);
                let Some(block) = FileChange::block(&other.transfer, &theirs) else {
                    return Ok(true);
                };
                let moved = FileChange::significant(&theirs[block.clone()]);
                let written = FileChange::normalized(&left);
                let range = FileChange::move_bounds(
                    &draft,
                    &left,
                    &theirs[block],
                    other.transfer.before,
                    0,
                );
                let retained = remaining == target
                    || result.text(store, remaining)?.is_some_and(|bytes| {
                        let current = FileChange::normalized(&bytes);
                        range.clone().is_some_and(|span| {
                            Alignment::relocate(&written, &current, span).is_some()
                        })
                    });
                let independent =
                    retained && snapshots.entry_at(pending_base, &file.path)? == previous;
                if history
                    .clone()
                    .any(|(_, kind, _)| kind != MovePath::Possible)
                {
                    let Some(after) = text.as_deref() else {
                        return Ok(true);
                    };
                    let before = FileChange::normalized(&right);
                    let initial = FileChange::normalized(&base);
                    let Some(gone) = Alignment::deletions(&before, &FileChange::normalized(after))
                    else {
                        return Ok(true);
                    };
                    let headers = (!retained).then(|| FileChange::headers(&right));
                    let mut spellings = HashSet::new();
                    for (earlier, kind, entry) in history.clone() {
                        if !earlier && kind == MovePath::Possible {
                            continue;
                        }
                        let Some([bytes]) = store.text_inputs([Some(entry)])? else {
                            return Ok(true);
                        };
                        let version = FileChange::normalized(&bytes);
                        if earlier {
                            let Some((updated, _)) = range.clone().and_then(|span| {
                                Alignment::project(&written, &version, span, None)
                            }) else {
                                return Ok(true);
                            };
                            spellings.extend(
                                call_lines(&version[updated])
                                    .into_iter()
                                    .filter(|line| !moved.contains(line.as_slice())),
                            );
                            if kind == MovePath::Possible {
                                continue;
                            }
                        }
                        let present = FileChange::significant(&bytes);
                        let displaced = kind == MovePath::Exact
                            && Alignment::displaced_sites(
                                &before,
                                &version,
                                &gone,
                                headers.as_deref(),
                                &bytes,
                            );
                        if displaced && !retained {
                            return Ok(true);
                        }
                        let whole = moved.is_subset(&present);
                        if whole
                            && (!independent || !original.is_subset(&present))
                            && accepted
                                .difference(&original)
                                .any(|line| present.contains(line))
                        {
                            return Ok(true);
                        }
                        if !whole && independent && !displaced && spellings.is_empty() {
                            continue;
                        }
                        let Some(added) = Alignment::deletions(&version, &initial) else {
                            return Ok(true);
                        };
                        if version.iter().zip(added).any(|(&line, new)| {
                            new && (spellings.contains(line)
                                || (whole || !independent || displaced) && moved.contains(line))
                        }) {
                            return Ok(true);
                        }
                    }
                }
                if independent
                    && (!moved.is_subset(&lines)
                        || moved.is_subset(&original)
                            && text.as_deref().is_some_and(|after| {
                                let initial = FileChange::normalized(&base);
                                [&right[..], after].into_iter().all(|bytes| {
                                    Alignment::same_occurrences(
                                        &initial,
                                        &FileChange::normalized(bytes),
                                        &moved,
                                    )
                                })
                            }))
                {
                    continue;
                }
                if separate && accepted.is_disjoint(&lines) {
                    continue;
                }
                let context = text
                    .as_deref()
                    .map_or_else(Default::default, FileChange::significant);
                let distinct = original
                    .intersection(&lines)
                    .any(|line| !accepted.contains(line) && context.contains(line));
                if distinct
                    && (separate || other.path == MovePath::Possible)
                    && moved
                        .difference(&original)
                        .all(|line| !lines.contains(line))
                    && (draft.is_empty() || !FileChange::significant(&draft).is_subset(&lines))
                {
                    continue;
                }
                if lines
                    .difference(&original)
                    .any(|line| accepted.contains(line))
                {
                    return Ok(true);
                }
                if retained && (distinct || independent) {
                    continue;
                }
            }
            if target == current
                && prior == destination.old
                && input == source.old
                && old == other.source.new
                && let Some(left) = FileChange::block(transfer, &ours)
                && let Some(right) = FileChange::block(&other.transfer, &theirs)
                && FileChange::significant(&ours[left])
                    .is_disjoint(&FileChange::significant(&theirs[right]))
            {
                continue;
            }
            let (lines, a, existing, copies, pending_text) = if let Some(pair) = &pending {
                pair
            } else {
                let Some(text) = &text else { return Ok(true) };
                let lines = FileChange::normalized(text);
                let Some((range, written, draft)) = span(
                    transfer,
                    &ours,
                    [prior, destination.new],
                    [source.old, source.new],
                )?
                else {
                    return Ok(true);
                };
                let Some((range, ambiguous)) =
                    Alignment::project(&FileChange::normalized(&written), &lines, range, None)
                else {
                    return Ok(true);
                };
                let (existing, copies) = if let Some(target) = &current_lines
                    && let Some(block) = FileChange::block(transfer, &ours)
                    && FileChange::normalized(&ours[block]) == lines[range.clone()]
                {
                    match Alignment::target_matches(target, &lines, range.clone(), &draft) {
                        Insertion::Separate => return Ok(false),
                        Insertion::Ambiguous => return Ok(true),
                        Insertion::Matches(matches) => (matches, None),
                        Insertion::Copies(matches, copies) => (matches, Some(copies)),
                    }
                } else if let Some(target) = &current_lines {
                    let present: HashSet<_> = target.iter().copied().collect();
                    (
                        range
                            .clone()
                            .filter(|&j| present.contains(lines[j]))
                            .collect(),
                        None,
                    )
                } else {
                    (range.clone().collect(), None)
                };
                if ambiguous {
                    return Ok(true);
                }
                pending.insert((lines, range, existing, copies, written))
            };
            let before = other.destination.as_ref().map_or(target, |file| file.new);
            let Some((range, written, _)) = span(
                &other.transfer,
                &theirs,
                [before, target],
                [old, other.source.old],
            )?
            else {
                return Ok(true);
            };
            let original_text = written;
            let written = FileChange::normalized(&original_text);
            if other.intermediate.is_some() {
                let target = current_lines.as_deref().unwrap_or(lines);
                let Some((section, mut anchors)) =
                    Alignment::separate_sections(&written, target, lines, &range, a)
                else {
                    return Ok(true);
                };
                let survives = Alignment::relocate(&written, target, range.clone()).is_some()
                    && Alignment::relocate(&written, lines, range.clone()).is_some();
                let mut intact = survives;
                let bounds = if survives {
                    section.start.saturating_sub(1)..(section.end + 1).min(written.len())
                } else {
                    FileChange::enclosing_lines(&original_text, &section)
                };
                let headers = FileChange::headers(&original_text);
                let mut calls = call_lines(&written[range.clone()]);
                calls.extend(call_lines(&written[section.clone()]));
                for (_, _, entry) in history {
                    let Some([bytes]) = store.text_inputs([Some(entry)])? else {
                        return Ok(true);
                    };
                    let version = FileChange::normalized(&bytes);
                    let Some(diff) = Alignment::new(&written, &version) else {
                        return Ok(true);
                    };
                    let removed = diff.removals(written.len());
                    let kept = |span: &Range<usize>| {
                        if removed[span.clone()].contains(&true) {
                            return None;
                        }
                        diff.matches_in(&written, &version, span.clone())
                    };
                    intact = intact && kept(&range).is_some_and(|found| found.len() == range.len());
                    anchors.retain(|&i| !removed[i]);
                    if !intact
                        && diff.crossed(
                            &written,
                            &version,
                            range.start < section.start,
                            &calls,
                            &anchors,
                        )
                    {
                        return Ok(true);
                    }
                    if removed[range.clone()].contains(&true) {
                        let Some(span) = diff.replacement(&written, &version, &removed, &range)
                        else {
                            return Ok(true);
                        };
                        calls.extend(call_lines(&version[span]));
                    }
                    if !survives && !section.is_empty() {
                        let mut parent = headers[section.start];
                        while let Some(i) = parent {
                            if removed[i]
                                && (target.contains(&written[i])
                                    || diff
                                        .replacement(&written, &version, &removed, &(i..i + 1))
                                        .is_none_or(|span| {
                                            span.len() != 1
                                                || !FileChange::same_header(
                                                    (&written, i),
                                                    (&version, span.start),
                                                )
                                        }))
                            {
                                return Ok(true);
                            }
                            parent = headers[i];
                        }
                    }
                    let end = if !survives && removed[bounds.start] {
                        written.len()
                    } else {
                        bounds.end
                    };
                    let mut site = section.clone();
                    while site.start > bounds.start && !removed[site.start - 1] {
                        site.start -= 1;
                    }
                    while site.end < end && !removed[site.end] {
                        site.end += 1;
                    }
                    if site == section
                        || !survives
                            && site.start > bounds.start
                            && diff.split_site(
                                &written,
                                &version,
                                &removed,
                                &(bounds.start..section.end),
                            )
                    {
                        return Ok(true);
                    }
                    let Some(found) = kept(&site) else {
                        return Ok(true);
                    };
                    if found.len() != site.len()
                        && (survives || Alignment::bounds(&version, target, found).is_none())
                    {
                        return Ok(true);
                    }
                }
                if anchors.len() < 2 && !intact {
                    return Ok(true);
                }
                continue;
            }
            if existing.is_empty()
                && copies.is_none()
                && let Some(target) = current_lines.as_deref()
                && Alignment::separate_edit(&written, target, lines, &range, a, pending_text)
            {
                continue;
            }
            let Some((b, false)) = Alignment::project_move(
                &written,
                lines,
                range,
                current_lines.as_deref(),
                a,
                existing,
                copies.as_deref(),
            ) else {
                return Ok(true);
            };
            if b.is_empty() || (a.start < b.end && b.start < a.end) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl FileChange {
    /// Links each line to the closest enclosing line of lesser indentation.
    fn headers(text: &[u8]) -> Vec<Option<usize>> {
        let mut parents = Vec::new();
        Self::lines(text)
            .enumerate()
            .map(|(i, line)| {
                let depth = line.len() - line.trim_ascii_start().len();
                if depth == line.len() {
                    return None;
                }
                while parents.last().is_some_and(|&(indent, _)| indent >= depth) {
                    parents.pop();
                }
                let parent = parents.last().map(|&(_, index)| index);
                parents.push((depth, i));
                parent
            })
            .collect()
    }

    /// Return the unique prefix before the parameter list, including for a header
    /// whose closing parenthesis starts a separate line.
    fn signature<'a>(
        lines: &[&'a [u8]],
        parents: &[Option<usize>],
        header: usize,
    ) -> Option<&'a [u8]> {
        let line = if lines[header].starts_with(b")") {
            lines[..header]
                .iter()
                .rev()
                .copied()
                .take_while(|line| !line.contains(&b'{') && !line.contains(&b'}'))
                .find(|line| line.ends_with(b"("))?
        } else {
            lines[header]
        };
        let start = if line.trim_ascii_start().starts_with(b"pub(") {
            line.iter().position(|&b| b == b')')? + 1
        } else {
            0
        };
        let open = start + line[start..].iter().position(|&b| b == b'(')?;
        let name = &line[..open];
        (!name.is_empty()
            && lines
                .iter()
                .enumerate()
                .filter(|&(i, l)| {
                    parents[i] == parents[header]
                        && l.strip_prefix(name)
                            .is_some_and(|rest| rest.starts_with(b"("))
                })
                .take(2)
                .count()
                == 1)
            .then_some(name)
    }

    /// Match a qualifier change or a single header edit in otherwise aligned text.
    fn same_header((before, a): (&[&[u8]], usize), (after, b): (&[&[u8]], usize)) -> bool {
        if a == b && before[..a] == after[..b] && before[a + 1..].starts_with(&after[b + 1..]) {
            return true;
        }
        let (left, right) = (before[a], after[b]);
        let (short, long) = if left.len() <= right.len() {
            (left, right)
        } else {
            (right, left)
        };
        long.strip_suffix(short)
            .is_some_and(|prefix| prefix.last().is_none_or(u8::is_ascii_whitespace))
    }

    /// Include the enclosing block headers and stop before the next peer.
    fn enclosing_lines(text: &[u8], section: &Range<usize>) -> Range<usize> {
        let lines: Vec<_> = Self::lines(text).collect();
        let indent = |line: &[u8]| line.len() - line.trim_ascii_start().len();
        let depth = lines[section.clone()]
            .iter()
            .filter(|line| !line.trim_ascii().is_empty())
            .map(|line| indent(line))
            .min()
            .unwrap_or(0);
        let outer = |line: &&[u8]| !line.trim_ascii().is_empty() && indent(line) < depth;
        let start = lines[..section.start]
            .iter()
            .rposition(|line| outer(line) && indent(line) == 0)
            .unwrap_or(0);
        let end = lines[section.end..]
            .iter()
            .position(outer)
            .map_or(lines.len(), |i| section.end + i);
        start..end
    }
}

/// How a pending insertion relates to the target file.
enum Insertion {
    Separate,
    Ambiguous,
    Matches(Vec<usize>),
    Copies(Vec<usize>, Vec<bool>),
}

impl Alignment {
    /// Did any line the pending edit removes disappear, switch enclosing
    /// blocks, or gain an adjacent insertion in an intermediate version?
    fn displaced_sites(
        before: &[&[u8]],
        version: &[&[u8]],
        gone: &[bool],
        headers: Option<&[Option<usize>]>,
        bytes: &[u8],
    ) -> bool {
        let Some(diff) = Self::new(before, version) else {
            return true;
        };
        let missing = diff.removals(before.len());
        if missing.iter().zip(gone).any(|(&a, &b)| a && b) {
            return true;
        }
        let Some(current) = headers else { return false };
        let earlier = FileChange::headers(bytes);
        let Some(added) = Self::deletions(version, before) else {
            return true;
        };
        diff.any_match(before, version, |i, j| {
            if !gone[i] {
                return false;
            }
            let changed = |left: usize, right: usize| {
                before.get(left) != version.get(right)
                    && (!missing[left] || added.get(right) == Some(&true))
            };
            let (mut left, mut right) = (current[i], earlier[j]);
            while let (Some(a), Some(b)) = (left, right) {
                if before[a] != version[b] {
                    if !missing[a] || !added[b] || version.contains(&before[a]) {
                        return true;
                    }
                    let same_site = before[a + 1..i] == version[b + 1..j]
                        && FileChange::signature(before, current, a).is_some_and(|name| {
                            FileChange::signature(version, &earlier, b) == Some(name)
                        });
                    let same_body = || {
                        let end = (i + 1..before.len())
                            .find(|&k| current[k].is_none_or(|p| p < a))
                            .unwrap_or(before.len());
                        a == b
                            && before[..a] == version[..b]
                            && before[a + 1..(end + 2).min(before.len())]
                                == version[b + 1..(end + 2).min(version.len())]
                    };
                    if !same_site
                        && (!(FileChange::same_header((before, a), (version, b)) || same_body())
                            || diff.replacement(before, version, &missing, &(a..a + 1))
                                != Some(b..b + 1))
                    {
                        return true;
                    }
                }
                (left, right) = (current[a], earlier[b]);
            }
            left.is_some() != right.is_some()
                || i > 0 && (j == 0 || changed(i - 1, j - 1))
                || i + 1 < before.len() && changed(i + 1, j + 1)
        })
    }

    /// Did an edit introduce more lines between the enclosing header
    /// and the pending site, including when it rewrote the header?
    fn split_site(
        &self,
        before: &[&[u8]],
        version: &[&[u8]],
        missing: &[bool],
        span: &Range<usize>,
    ) -> bool {
        let start = span.clone().find(|&i| !missing[i]);
        let Some(first) = start else { return true };
        let Some(found) = self.matches_in(before, version, first..span.end) else {
            return true;
        };
        found.len() > span.end - first
            || first > span.start
                && self
                    .replacement(before, version, missing, &(span.start..first))
                    .is_none_or(|added| added.len() > first - span.start)
    }

    /// Every occurrence must match in both directions, including duplicate lines.
    fn same_occurrences(left: &[&[u8]], right: &[&[u8]], moved: &HashSet<&[u8]>) -> bool {
        [(left, right), (right, left)]
            .into_iter()
            .all(|(from, to)| {
                Self::deletions(from, to).is_some_and(|lost| !Self::removes_any(from, &lost, moved))
            })
    }

    /// Returns `Separate` for an independent insertion, `Matches` with indices
    /// that could come from the target, or `Copies` with the target lines
    /// that might also appear in the draft. Returns `Ambiguous` if the surrounding
    /// text lost copies or the comparison exceeds its budget. An empty
    /// match list still needs a check if the move replaced text or if
    /// adjacent draft edits could hide a replacement.
    fn target_matches(
        target: &[&[u8]],
        lines: &[&[u8]],
        span: Range<usize>,
        draft: &[u8],
    ) -> Insertion {
        let rest = [&lines[..span.start], &lines[span.end..]].concat();
        if rest == target {
            return Insertion::Separate;
        }
        let Some(diff) = Self::new(target, lines) else {
            return Insertion::Ambiguous;
        };
        let mut matched = vec![false; span.len()];
        diff.for_each_match(target, lines, |_, j| {
            if span.contains(&j) {
                matched[j - span.start] = true;
            }
        });
        let existing: Vec<_> = span.clone().filter(|&j| matched[j - span.start]).collect();
        let moved = lines[span.clone()].iter().copied().collect();
        if !existing.iter().all(|&j| {
            let line = lines[j];
            let before = lines[..span.start]
                .iter()
                .rev()
                .take_while(|&&l| l == line)
                .count();
            let after = lines[span.end..].iter().take_while(|&&l| l == line).count();
            ((j == span.start && before > 0) || (j + 1 == span.end && after > 0))
                && !target
                    .chunk_by(|a, b| a == b)
                    .any(|run| run[0] == line && run.len() > before + after)
        }) || Self::deletions(target, &rest)
            .is_none_or(|removed| Self::removes_any(target, &removed, &moved))
        {
            return Insertion::Matches(existing);
        }
        let removed = diff.removals(target.len());
        let replaces = diff.replaces(&removed, span.clone());
        let shared = |line: &&[u8]| moved.contains(line);
        let shares_lines = target.iter().any(shared);
        if shares_lines {
            let anchors = Self::anchors(target, lines, &removed);
            let mut original = 0..target.len();
            let mut surrounding = 0..rest.len();
            diff.for_each_match(target, lines, |i, j| {
                if anchors[i] {
                    if j < span.start {
                        original.start = original.start.max(i + 1);
                        surrounding.start = surrounding.start.max(j + 1);
                    } else if j >= span.end {
                        original.end = original.end.min(i);
                        surrounding.end = surrounding.end.min(j - span.len());
                    }
                }
            });
            let context = &target[original.clone()];
            let nearby = &rest[surrounding.clone()];
            let (prefix, suffix) = Self::common_ends(context, nearby);
            if existing.is_empty()
                && original.start > 0
                && original.end < target.len()
                && prefix + suffix == context.len()
                && !replaces
            {
                let added: HashSet<_> = nearby[prefix..nearby.len() - suffix]
                    .iter()
                    .copied()
                    .collect();
                if !target
                    .iter()
                    .any(|line| !line.is_empty() && added.contains(line))
                {
                    return Insertion::Separate;
                }
            }
            let (left, right) = nearby.split_at(span.start - surrounding.start);
            let draft = FileChange::normalized(draft);
            let copies: HashSet<_> = draft.iter().copied().filter(shared).collect();
            let in_draft = |line: &&[u8]| copies.contains(line);
            if !existing.is_empty()
                && context.iter().filter(|l| shared(l)).count()
                    > nearby.iter().filter(|l| shared(l)).count()
            {
                return Insertion::Ambiguous;
            }
            let extends = nearby.len() > context.len();
            if target[..original.start].iter().any(in_draft)
                && (extends || !context.starts_with(left))
                || target[original.end..].iter().any(in_draft)
                    && (extends || !context.ends_with(right))
                || context.iter().any(in_draft)
                    && context != nearby
                    && (existing.is_empty()
                        || Self::subsequence_bounds(nearby, context, 0..nearby.len()).is_none())
            {
                let Some(diff) = Self::new(target, &draft) else {
                    return Insertion::Ambiguous;
                };
                let mut possible = vec![false; target.len()];
                diff.for_each_match(target, &draft, |i, _| possible[i] = true);
                return Insertion::Copies(existing, possible);
            }
        }
        let adjacent = !shares_lines
            && !replaces
            && Self::deletions(lines, target).is_none_or(|added| {
                span.start > 0 && added[span.start - 1] || span.end < added.len() && added[span.end]
            });
        if replaces || adjacent {
            Insertion::Matches(existing)
        } else {
            Insertion::Separate
        }
    }

    /// Marks lines unique on both sides that every shortest diff keeps.
    fn anchors(left: &[&[u8]], right: &[&[u8]], removed: &[bool]) -> Vec<bool> {
        let mut counts = HashMap::new();
        for line in left.iter().chain(right) {
            *counts.entry(*line).or_insert(0_usize) += 1;
        }
        left.iter()
            .enumerate()
            .map(|(i, line)| !removed[i] && counts[line] == 2)
            .collect()
    }

    /// Returns the nearest anchors on either side of the span.
    fn surrounding(anchors: &[bool], span: &Range<usize>) -> (Option<usize>, Option<usize>) {
        let before = (0..span.start).rfind(|&i| anchors[i]);
        let after = (span.end..anchors.len()).find(|&i| anchors[i]);
        (before, after)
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

    /// Locates the target section replaced by the pending move in the
    /// earlier snapshot and returns the surviving lines between moves.
    fn separate_sections(
        written: &[&[u8]],
        target: &[&[u8]],
        merged: &[&[u8]],
        prior: &Range<usize>,
        pending: &Range<usize>,
    ) -> Option<(Range<usize>, Vec<usize>)> {
        let added = Self::deletions(merged, target)?;
        let anchors = Self::anchors(merged, target, &added);
        let (left, right) = Self::surrounding(&anchors, pending);
        let original = |i: usize| target.iter().position(|line| *line == merged[i]);
        let start = left.and_then(original).map_or(0, |i| i + 1);
        let end = right.and_then(original).unwrap_or(target.len());
        let section = if start == end {
            let left = usize::from(start > 0);
            let right = usize::from(end < target.len());
            let pair = Self::relocate(target, written, start - left..end + right)?;
            if left == 0 && pair.start != 0 || right == 0 && pair.end != written.len() {
                return None;
            }
            pair.start + left..pair.end - right
        } else {
            Self::relocate(target, written, start..end)?
        };
        if prior.start < section.end && section.start < prior.end {
            return None;
        }
        let kept = Self::anchors(written, merged, &Self::deletions(written, merged)?);
        let between = if prior.end <= section.start {
            prior.end..section.start
        } else {
            section.end..prior.start
        };
        let anchors = between.filter(|&i| kept[i]).collect();
        Some((section, anchors))
    }

    /// Can an intervening edit put the earlier call or a copy of the
    /// replacement site across a separator, on the pending side?
    fn crossed(
        &self,
        written: &[&[u8]],
        version: &[&[u8]],
        before: bool,
        calls: &HashSet<Vec<u8>>,
        anchors: &[usize],
    ) -> bool {
        let edge = if before {
            anchors.first()
        } else {
            anchors.last()
        };
        let Some(boundary) = edge.and_then(|&i| self.matches_in(written, version, i..i + 1)) else {
            return true;
        };
        let side = if before {
            boundary.end..version.len()
        } else {
            0..boundary.start
        };
        self.may_insert(version, |line| calls.contains(line), side)
    }

    /// Checks whether the merge leaves the earlier move's section intact.
    /// Bound it by unique lines that stayed in the common prefix and suffix
    /// of the earlier snapshot and the target and survived the merge.
    /// After multiple edits those lines can disappear and return around a copy.
    fn separate_edit(
        written: &[&[u8]],
        target: &[&[u8]],
        merged: &[&[u8]],
        prior: &Range<usize>,
        pending: &Range<usize>,
        pending_text: &[u8],
    ) -> bool {
        if written == target {
            let draft = FileChange::normalized(pending_text);
            if prior.end <= pending.start
                && merged.starts_with(&target[..prior.end])
                && draft.strip_prefix(&target[..prior.start]) == Some(&merged[prior.end..])
            {
                return true;
            }
            let tail = &target[prior.start..];
            return merged[pending.end..].ends_with(tail)
                && draft.strip_suffix(&target[prior.end..])
                    == Some(&merged[..merged.len() - tail.len()]);
        }
        let (prefix, suffix) = Self::common_ends(written, target);
        let Some(diff) = Self::new(target, merged) else {
            return false;
        };
        let anchors = Self::anchors(target, merged, &diff.removals(target.len()));
        let mut counts = HashMap::new();
        for line in written {
            *counts.entry(*line).or_insert(0_usize) += 1;
        }
        let mut original = 0..target.len();
        let mut result = 0..merged.len();
        let mut stable = vec![false; merged.len()];
        diff.for_each_match(target, merged, |i, j| {
            if anchors[i] && counts.get(target[i]) == Some(&1) {
                if i < prefix.min(prior.start) {
                    stable[j] = true;
                    original.start = original.start.max(i + 1);
                    result.start = result.start.max(j + 1);
                } else if target.len() - i <= suffix.min(written.len() - prior.end) {
                    stable[j] = true;
                    original.end = original.end.min(i);
                    result.end = result.end.min(j);
                }
            }
        });
        if pending.end >= result.start && pending.start <= result.end
            || target[original] != merged[result.clone()]
        {
            return false;
        }
        if prior.end <= prefix || written.len() - prior.start <= suffix {
            return true;
        }
        if result.start > 0
            && result.end < merged.len()
            && let (Some(left), Some(right)) = Self::surrounding(&stable, pending)
            && (right + 1 < result.start || left > result.end)
        {
            return true;
        }
        Self::deletions(written, target)
            .is_some_and(|removed| removed[prior.clone()].contains(&true))
    }

    /// Locates an earlier move in the merge, checking the position through
    /// the current target and ruling out copies in the pending draft.
    fn project_move(
        written: &[&[u8]],
        merged: &[&[u8]],
        range: Range<usize>,
        current: Option<&[&[u8]]>,
        pending: &Range<usize>,
        existing: &[usize],
        copies: Option<&[bool]>,
    ) -> Option<(Range<usize>, bool)> {
        let indices = Some(existing);
        let (mut found, mut ambiguous) = Self::project(written, merged, range.clone(), indices)?;
        if written != merged {
            let added = Self::deletions(merged, written)?;
            let anchors = Self::anchors(merged, written, &added);
            let (before, after) = Self::surrounding(&anchors, &found);
            let start = before.unwrap_or(0);
            let end = after.unwrap_or(merged.len());
            let changed = added[start..end].contains(&true);
            let enclosed = added[start.min(pending.end)..found.start].contains(&true)
                && added[found.end..end.max(pending.start)].contains(&true);
            let (left, right) = Self::surrounding(&anchors, pending);
            let bounded = before.is_some() && after.is_some()
                || right.zip(before).is_some_and(|(r, b)| r < b)
                || left.zip(after).is_some_and(|(l, a)| a < l);
            let gap = if pending.end <= found.start {
                pending.end..found.start
            } else {
                found.end..pending.start
            };
            let overlaps = if existing.is_empty() {
                let draft = current
                    .filter(|target| *target != written)
                    .and_then(|target| Self::deletions(merged, target));
                changed && gap.clone().all(|i| added[i])
                    || gap.into_iter().any(|i| {
                        added[i]
                            && written.contains(&merged[i])
                            && draft.as_ref().is_none_or(|inserted| inserted[i])
                    })
            } else {
                existing.iter().any(|&j| {
                    changed && (start..=end).contains(&j) || added[j] && (changed || !bounded)
                })
            };
            if enclosed || overlaps {
                return None;
            }
            if let Some(target) = current
                && existing.iter().any(|&j| added[j])
                && let inserted = Self::deletions(merged, target)?
                && existing.iter().any(|&j| added[j] && inserted[j])
            {
                let rest = [&merged[..pending.start], &merged[pending.end..]].concat();
                let (prefix, suffix) = Self::common_ends(target, &rest);
                if !bounded
                    || existing.iter().any(|j| (start..=end).contains(j))
                    || prefix + suffix != target.len()
                    || rest[prefix..rest.len() - suffix]
                        .iter()
                        .any(|line| target.contains(line))
                {
                    return None;
                }
            }
        }
        if let Some(target) = current {
            let prior = if written == target {
                range
            } else {
                let (updated, false) = Self::project(written, target, range, None)? else {
                    return None;
                };
                let (via, false) = Self::project(target, merged, updated.clone(), indices)? else {
                    return None;
                };
                if via.start.max(found.start) >= via.end.min(found.end) {
                    return None;
                }
                if ambiguous
                    && existing.is_empty()
                    && via == found
                    && !Self::deletions(target, merged)?[updated.clone()].contains(&true)
                {
                    ambiguous = false;
                }
                found = found.start.min(via.start)..found.end.max(via.end);
                updated
            };
            if copies.is_some_and(|possible| possible[prior].contains(&true)) {
                return None;
            }
        }
        Some((found, ambiguous))
    }

    /// Returns the range in `right` that may contain the insertion at `span` in
    /// `left` and whether changes around it make the position ambiguous.
    /// Returns `None` if the range cannot be determined.
    fn project(
        left: &[&[u8]],
        right: &[&[u8]],
        span: Range<usize>,
        pending: Option<&[usize]>,
    ) -> Option<(Range<usize>, bool)> {
        if let Some(bounds) = Self::subsequence_bounds(left, right, span.clone()) {
            return Some((bounds, false));
        }
        let diff = Self::new(left, right)?;
        let removed = diff.removals(left.len());
        let edited = removed.get(span.clone())?.contains(&true);
        let ambiguous = diff.displaced(left, right, span.clone(), &removed);
        if !edited {
            return Some((diff.matches_in(left, right, span)?, ambiguous));
        }
        if let Some(existing) = pending
            && let added = Self::deletions(right, left)?
            && existing.iter().any(|&j| added[j])
        {
            return None;
        }
        Some((diff.replacement(left, right, &removed, &span)?, ambiguous))
    }

    /// Bounds the edited span by the nearest lines preserved by every shortest diff.
    fn replacement(
        &self,
        left: &[&[u8]],
        right: &[&[u8]],
        removed: &[bool],
        span: &Range<usize>,
    ) -> Option<Range<usize>> {
        let before = removed[..span.start].iter().rposition(|&gone| !gone);
        let after = (span.end..left.len()).find(|&i| !removed[i]);
        let mut start = before.map_or(0, |_| right.len());
        let mut end = after.map_or(right.len(), |_| 0);
        self.for_each_match(left, right, |i, j| {
            if Some(i) == before {
                start = start.min(j + 1);
            }
            if Some(i) == after {
                end = end.max(j);
            }
        });
        (start <= end).then_some(start..end)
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
        let anchors = Self::anchors(left, right, removed);
        let anchor = |&i: &usize| anchors[i];
        let (before, after) = Self::surrounding(&anchors, &span);
        let start = before.map_or(0, |i| i + 1);
        let end = after.unwrap_or(left.len());
        if removed[start..span.start].contains(&true) || removed[span.end..end].contains(&true) {
            let moved: HashSet<_> = left[span.clone()].iter().copied().collect();
            let mut first = 0;
            for last in (0..left.len()).filter(anchor).chain([left.len()]) {
                if (last < start || first > end)
                    && removed[first..last].contains(&true)
                    && moved.is_subset(&left[first..last].iter().copied().collect())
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
        let lost: HashSet<_> = (start..end)
            .filter(|&i| removed[i])
            .map(|i| left[i])
            .collect();
        self.may_insert(right, |line| lost.contains(line), 0..right.len())
    }

    /// Returns whether a shortest diff can insert a selected line in
    /// `within`. Copies matched in place do not count.
    fn may_insert(
        &self,
        right: &[&[u8]],
        selected: impl Fn(&[u8]) -> bool,
        within: Range<usize>,
    ) -> bool {
        let mut candidates = Vec::new();
        for i in within.filter(|&i| selected(right[i])) {
            let Ok(j) = self.other.binary_search(&i) else {
                return true;
            };
            candidates.push(j);
        }
        !candidates.is_empty()
            && self.any_span(0, 1, |span, deletions, insertions| {
                let start = span.start + insertions - deletions;
                let i = candidates.partition_point(|&j| j < start);
                candidates.get(i).is_some_and(|&j| j < start + span.len())
            })
    }
}
