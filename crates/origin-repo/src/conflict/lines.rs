//! Three-way merges of lines, including their original line endings.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::ops::Range;

use origin_shared::landing::{ConflictHunk, LineRange};
use similar::{Algorithm, DiffTag, capture_diff_slices};

use super::{Conflicts, identity::Origin};

/// One side's replacement of a base range, possibly empty on either side.
struct Edit {
    side: usize,
    base: Range<usize>,
    new: Range<usize>,
}

impl Edit {
    fn between<const N: usize>(base: &[&[u8]], sides: [&[&[u8]]; N]) -> Vec<Self> {
        let mut edits: Vec<Self> = Vec::new();
        for (side, lines) in sides.into_iter().enumerate() {
            let first = edits.len();
            let ops = capture_diff_slices(Algorithm::Myers, base, lines);
            let mut at = 0;
            while let Some(op) = ops.get(at) {
                at += 1;
                if op.tag() == DiffTag::Equal {
                    continue;
                }
                let mut edit = Self {
                    side,
                    base: op.old_range(),
                    new: op.new_range(),
                };
                let mut matches = 0;
                while let [equal, next, ..] = &ops[at..] {
                    let gap = equal.old_range();
                    if equal.tag() != DiffTag::Equal
                        || !(Self::repeated(base, gap.clone())
                            || Self::repeated(lines, equal.new_range()))
                    {
                        break;
                    }
                    matches += gap.len();
                    edit.base.end = next.old_range().end;
                    edit.new.end = next.new_range().end;
                    at += 2;
                }
                if matches > 0 && edit.base.len().abs_diff(edit.new.len()) <= 1 {
                    edit.position(base, lines, matches, &mut edits);
                } else {
                    edits.push(edit);
                }
            }
            let mut before = 0;
            for i in first..edits.len() {
                let after = edits.get(i + 1).map_or(base.len(), |next| next.base.start);
                edits[i].align(base, lines, before..after);
                before = edits[i].base.end;
            }
        }
        edits.dedup_by(|next, prev| {
            if next.side != prev.side || prev.base.end != next.base.start {
                return false;
            }
            prev.base.end = next.base.end;
            prev.new.end = next.new.end;
            true
        });
        edits.sort_unstable_by_key(|edit| (edit.base.start, edit.base.end, edit.side));
        edits
    }

    /// Whether the unchanged run lies entirely inside a sequence of
    /// identical lines and could match a different copy.
    fn repeated(base: &[&[u8]], gap: Range<usize>) -> bool {
        let line = base[gap.start];
        (gap.start > 0 && base[gap.start - 1] == line || base.get(gap.end) == Some(&line))
            && base[gap].iter().all(|&other| other == line)
    }

    /// Emits edits around repeated lines, matching from the end that keeps
    /// more lines in place. Keeps ambiguous length changes together.
    fn position(self, base: &[&[u8]], lines: &[&[u8]], matches: usize, edits: &mut Vec<Self>) {
        let old = &base[self.base.clone()];
        let new = &lines[self.new.clone()];
        let count = old.len().min(new.len());
        let score = |a: &[&[u8]], b: &[&[u8]]| a.iter().zip(b).filter(|(l, r)| l == r).count();
        let prefix = score(old, new);
        let suffix = score(&old[old.len() - count..], &new[new.len() - count..]);
        if prefix.max(suffix) < matches || (old.len() != new.len() && prefix == suffix) {
            edits.push(self);
            return;
        }
        let offset = |span: &Range<usize>| {
            if prefix >= suffix {
                span.start
            } else {
                span.end - count
            }
        };
        let (a, b) = (offset(&self.base), offset(&self.new));
        let mut start = (self.base.start, self.new.start);
        for (i, j) in (a..a + count)
            .zip(b..b + count)
            .filter(|&(i, j)| base[i] == lines[j])
            .chain(std::iter::once((self.base.end, self.new.end)))
        {
            if start != (i, j) {
                edits.push(Self {
                    side: self.side,
                    base: start.0..i,
                    new: start.1..j,
                });
            }
            start = (i + 1, j + 1);
        }
    }

    /// Aligns insertions and deletions of identical lines at the end of
    /// the run. Extends other length changes over repeated lines, keeping
    /// the start of a pure insertion at its original gap.
    fn align(&mut self, base: &[&[u8]], lines: &[&[u8]], bounds: Range<usize>) {
        if self.base.len() == self.new.len() {
            return;
        }
        let old = &base[self.base.clone()];
        let new = &lines[self.new.clone()];
        let after = &base[self.base.end..bounds.end];
        if old.is_empty() || new.is_empty() {
            let changed = if old.is_empty() { new } else { old };
            if changed.iter().all(|&line| line == changed[0]) {
                let shift = after.iter().take_while(|&&line| line == changed[0]).count();
                self.base = self.base.start + shift..self.base.end + shift;
                self.new = self.new.start + shift..self.new.end + shift;
                return;
            }
        }
        let changed: HashSet<_> = old.iter().chain(new).copied().collect();
        let back = if old.is_empty() {
            0
        } else {
            base[bounds.start..self.base.start]
                .iter()
                .rev()
                .take_while(|&&line| changed.contains(line))
                .count()
        };
        let forward = after
            .iter()
            .take_while(|&&line| changed.contains(line))
            .count();
        self.base = self.base.start - back..self.base.end + forward;
        self.new = self.new.start - back..self.new.end + forward;
    }

    /// Whether adjacent edits compete for the same gap or an insertion
    /// starts with the last line the other edit deletes.
    fn shares_gap(&self, next: &Self, base: &[&[u8]], lines: &[&[u8]]) -> bool {
        self.base.end == next.base.start
            && next.new.len() > next.base.len()
            && (self.new.len() > self.base.len()
                || self.new.len() < self.base.len()
                    && next.base.is_empty()
                    && base[self.base.end - 1] == lines[next.new.start])
    }
}

/// A combined conflict's current extent and the blocks that contributed to it.
#[derive(Default)]
struct Expansion {
    span: Option<Range<usize>>,
    sources: Vec<origin_shared::Digest>,
}

/// Lines for comparison, with each recorded block occupying one slot.
struct Lines<'a> {
    units: Vec<&'a [u8]>,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn new(bytes: &'a [u8], recorded: &[ConflictHunk]) -> Self {
        let mut units: Vec<_> = Conflicts::lines(bytes).collect();
        let mut starts = Vec::new();
        if !recorded.is_empty() {
            let mut blocks = recorded.iter().filter_map(|hunk| hunk.marked).peekable();
            let (mut line, mut offset) = (0, 0);
            while line < units.len() {
                starts.push(line);
                let mut end = line + 1;
                while let Some(block) = blocks.next_if(|block| block.start <= end) {
                    if block.start > line {
                        let start = block.start - 1;
                        if block.count <= units.len() - start {
                            end = end.max(start + block.count);
                        }
                    }
                }
                let start = offset;
                offset += units[line..end]
                    .iter()
                    .map(|unit| unit.len())
                    .sum::<usize>();
                units[starts.len() - 1] = &bytes[start..offset];
                line = end;
            }
            units.truncate(starts.len());
            starts.push(line);
        }
        Self { units, starts }
    }

    fn is_block(unit: &&[u8]) -> bool {
        Conflicts::lines(unit).nth(1).is_some()
    }

    /// Map an incoming range through edits, including edits inside the range.
    /// Corresponding lines keep their positions in equal-sized replacements.
    /// A gap includes insertions there or the replacement spanning it.
    fn projector(&self, input: &Self) -> impl Fn(LineRange) -> Option<Range<usize>> + use<> {
        let original = input.units.len();
        let edits = Edit::between(&input.units, [&self.units]);
        let boundary = move |at, right| {
            let i = edits.partition_point(|edit| {
                edit.base.end < at || edit.base.end == at && (right || !edit.base.is_empty())
            });
            if let Some(edit) = edits.get(i)
                && edit.base.start < at
            {
                if edit.base.len() == edit.new.len() {
                    return edit.new.start + (at - edit.base.start);
                }
                return if right { edit.new.start } else { edit.new.end };
            }
            if i == 0 {
                at
            } else {
                let prior = &edits[i - 1];
                prior.new.end + (at - prior.base.end)
            }
        };
        move |lines| {
            let start = lines.start.checked_sub(1)?;
            let end = start.checked_add(lines.count)?;
            if end > original {
                return None;
            }
            let a = boundary(start, start != end);
            let b = boundary(end, start == end);
            Some(a.min(b)..a.max(b))
        }
    }

    fn block<'h>(
        &self,
        span: &Range<usize>,
        recorded: &'h [ConflictHunk],
    ) -> Option<&'h ConflictHunk> {
        if recorded.is_empty() || span.len() != 1 {
            return None;
        }
        let range = self.range(span);
        recorded.iter().find(|h| h.marked == Some(range))
    }

    /// Recover the disputed lines in a peer's input. A peer that has
    /// not pulled the incoming lines can still have the original block.
    fn incoming(
        &self,
        span: Range<usize>,
        recorded: &[ConflictHunk],
        prior: &[&[u8]],
        mut region: Range<usize>,
    ) -> Option<Vec<u8>> {
        let first = recorded
            .partition_point(|h| h.marked.is_none_or(|r| r.start <= self.starts[span.start]));
        let mut bytes = Vec::new();
        for (index, unit) in span.enumerate() {
            let at = first + index;
            let block = self.block(&(unit..unit + 1), recorded.get(at..=at)?)?;
            let lines = Conflicts::lines(self.units[unit]).collect::<Vec<_>>();
            let last = lines.len().checked_sub(1)?;
            let incoming = &lines[last.checked_sub(block.theirs.count)?..last];
            let start = block.base.start.checked_sub(1)?;
            let end = start.checked_add(block.base.count)?;
            let at = if start >= region.start && end <= region.end {
                start..end
            } else {
                if incoming.is_empty() {
                    return None;
                }
                let offset = prior[region.clone()]
                    .windows(incoming.len())
                    .position(|lines| lines == incoming)?;
                let start = region.start + offset;
                start..start + incoming.len()
            };
            region.start = at.end;
            TextMerge::append(&mut bytes, &prior[at]);
        }
        Some(bytes)
    }

    /// Keep a recorded block when the peer repeats a choice in the same dispute.
    fn repeats(
        &self,
        span: &Range<usize>,
        recorded: &[ConflictHunk],
        base: &[&[u8]],
        peer: &[&[u8]],
        disputed: bool,
    ) -> bool {
        let Some(hunk) = self.block(span, recorded) else {
            return false;
        };
        let lines: Vec<_> = Conflicts::lines(self.units[span.start]).collect();
        if hunk
            .ours
            .count
            .checked_add(hunk.theirs.count)
            .and_then(|n| n.checked_add(3))
            != Some(lines.len())
        {
            return false;
        }
        let ours = &lines[1..=hunk.ours.count];
        let theirs = &lines[2 + hunk.ours.count..lines.len() - 1];
        (ours == peer && (disputed || theirs == base))
            || (theirs == peer && (disputed || ours == base))
    }

    fn range(&self, span: &Range<usize>) -> LineRange {
        if self.starts.is_empty() {
            span.clone().into()
        } else {
            (self.starts[span.start]..self.starts[span.end]).into()
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Render<'a> {
    None,
    KeepLines,
    Markers([&'a str; 2]),
    Preserve(&'a [ConflictHunk], &'a [&'a [u8]]),
    Project(origin_shared::landing::Projection),
}

/// The merged bytes, when available, and any unresolved overlaps.
pub(crate) struct TextMerge {
    pub content: Option<Vec<u8>>,
    pub hunks: Vec<ConflictHunk>,
}

/// One branch's decisions at a pull, with the original answer when
/// the branch has since resolved another block in the same file.
pub(crate) struct BlockChoice<'a> {
    pub side: usize,
    pub incoming: Vec<u8>,
    pub marked: Option<Vec<u8>>,
    pub earlier: Option<Vec<u8>>,
    pub hunks: &'a [ConflictHunk],
    /// Checked byte ranges in the original resolution.
    pub checked: Option<&'a [origin_shared::object::work::Choice]>,
    /// Original resolution when a later pull changed the file.
    pub saved: Option<Vec<u8>>,
    /// Current snapshot when edits followed the last pull.
    pub latest: Option<Vec<u8>>,
}

/// Checked answer boundaries in one workspace, indexed by incoming line.
#[derive(Clone, Default)]
struct AnswerBounds {
    starts: BTreeMap<usize, usize>,
    ends: BTreeMap<usize, usize>,
}

impl AnswerBounds {
    /// Bound each gap by all earlier ends and all later starts. A deletion
    /// can project several answers onto the same lines.
    fn limits(&self) -> Self {
        let mut limits = self.clone();
        let mut left = 0;
        for end in limits.ends.values_mut() {
            left = left.max(*end);
            *end = left;
        }
        let mut right = usize::MAX;
        for start in limits.starts.values_mut().rev() {
            right = right.min(*start);
            *start = right;
        }
        limits
    }

    /// Keep replay between the other answers, excluding a gap's own endpoints.
    fn permits(&self, span: &Range<usize>, place: &Range<usize>) -> bool {
        let edge = if span.is_empty() { Excluded } else { Included };
        let left = self.ends.range((Unbounded, edge(span.start))).next_back();
        let right = self.starts.range((edge(span.end), Unbounded)).next();
        left.is_none_or(|(_, &end)| end <= place.start)
            && right.is_none_or(|(_, &start)| place.end <= start)
    }
}

impl BlockChoice<'_> {
    /// Locate checked answers in the saved file, including empty replacements.
    fn replacements(
        &self,
        answer: &Lines<'_>,
        bytes: &[u8],
    ) -> HashMap<origin_shared::Digest, Range<usize>> {
        let saved = self
            .saved
            .as_deref()
            .filter(|text| *text != bytes)
            .map(|text| Lines::new(text, &[]));
        let project = saved.as_ref().map(|old| answer.projector(old));
        let bytes = self.saved.as_deref().unwrap_or(bytes);
        let locate = |at: Range<usize>| {
            if let (Some(saved), Some(project)) = (&saved, &project) {
                let mapped = project(at.clone().into())?;
                return (saved.units[at] == answer.units[mapped.clone()]).then_some(mapped);
            }
            Some(at)
        };
        let mut offset = 0;
        let mut line = 0;
        let mut ranges: HashMap<_, _> = self
            .checked
            .unwrap_or_default()
            .iter()
            .filter_map(|choice| {
                let start = usize::try_from(choice.offset).ok()?;
                let end = start.checked_add(usize::try_from(choice.length).ok()?)?;
                let boundary =
                    |at| at == 0 || at == bytes.len() || bytes.get(at - 1) == Some(&b'\n');
                if !boundary(start) || !boundary(end) {
                    return None;
                }
                let first = line + Conflicts::lines(bytes.get(offset..start)?).count();
                line = first + Conflicts::lines(bytes.get(start..end)?).count();
                offset = end;
                Some((choice.id, locate(first..line)?))
            })
            .collect();
        if let Some(marked) = &self.marked
            && self.checked.is_some_and(<[_]>::is_empty)
        {
            let marked = Lines::new(marked, &[]);
            let original = saved.as_ref().unwrap_or(answer);
            let resolved = original.projector(&marked);
            for hunk in self.hunks {
                if let Some(mapped) = hunk.marked.and_then(&resolved).and_then(&locate) {
                    ranges.insert(hunk.id, mapped);
                }
            }
        }
        ranges
    }
}

impl TextMerge {
    /// Return the incoming choices a branch made before it pulled.
    pub(crate) fn matched(
        local: &[u8],
        prior: &[u8],
        source: &[u8],
        hunks: &[ConflictHunk],
        origin: Origin<'_>,
    ) -> Vec<ConflictHunk> {
        let input = Lines::new(source, &[]);
        let old = Lines::new(prior, &[]);
        let ours = Lines::new(local, &[]);
        let before = old.projector(&input);
        let after = ours.projector(&old);
        let mut edges = None;
        hunks
            .iter()
            .filter_map(|h| {
                let from = before(h.theirs)?;
                let to = after(old.range(&from))?;
                let start = h.theirs.start - 1;
                let chosen = &input.units[start..start + h.theirs.count];
                if from.is_empty() && to.is_empty() && !chosen.is_empty() {
                    let edits =
                        edges.get_or_insert_with(|| Edit::between(&old.units, [&ours.units]));
                    let first = edits.partition_point(|edit| edit.base.end < from.start);
                    return edits[first..]
                        .iter()
                        .take_while(|edit| edit.base.start <= from.start)
                        .any(|edit| {
                            let lines = &ours.units[edit.new.clone()];
                            edit.new.len() == edit.base.len() + chosen.len()
                                && (edit.base.start == from.start && lines.starts_with(chosen)
                                    || edit.base.end == from.start && lines.ends_with(chosen))
                        })
                        .then_some(*h);
                }
                let prior = &old.units[from];
                let local = &ours.units[to];
                if prior == chosen || prior == local {
                    return None;
                }
                if local != chosen {
                    let incoming = chosen.concat();
                    let merged = Self::merge(
                        &prior.concat(),
                        &local.concat(),
                        &incoming,
                        Render::None,
                        [&[]; 3],
                        origin,
                    );
                    if merged.content? != incoming {
                        return None;
                    }
                }
                Some(*h)
            })
            .collect()
    }

    fn replace<'a>(
        lines: &[&[u8]],
        changes: impl IntoIterator<Item = (Range<usize>, &'a [u8])>,
    ) -> Vec<u8> {
        let mut result = Vec::new();
        let mut cursor = 0;
        for (at, replacement) in changes {
            if at.start >= cursor {
                Self::append(&mut result, &lines[cursor..at.start]);
                result.extend_from_slice(replacement);
                cursor = at.end;
            }
        }
        Self::append(&mut result, &lines[cursor..]);
        result
    }

    /// Map a block to a peer's file and optionally check whether the
    /// mapped range projects back to just that block.
    pub(crate) fn project_base(
        source: &[u8],
        prior: &[u8],
        check: bool,
    ) -> impl Fn(LineRange) -> Option<(Range<usize>, bool)> + use<> {
        let source = Lines::new(source, &[]);
        let prior = Lines::new(prior, &[]);
        let project = prior.projector(&source);
        let reverse = check.then(|| source.projector(&prior));
        move |range| {
            let at = project(range)?;
            let exact = reverse
                .as_ref()
                .is_none_or(|back| back(at.clone().into()).map(LineRange::from) == Some(range));
            Some((at, exact))
        }
    }

    /// Leave a branch's own edits in place of unresolved choices from its peers.
    pub(crate) fn keep_edits(
        [before, local, incoming]: [&[u8]; 3],
        mut blocks: Vec<ConflictHunk>,
    ) -> Option<Vec<u8>> {
        super::Locations::new(incoming).carry(&mut blocks);
        if blocks.is_empty() {
            return None;
        }
        let prior = Lines::new(before, &[]);
        let ours = Lines::new(local, &[]);
        let theirs = Lines::new(incoming, &blocks);
        let edited = ours.projector(&prior);
        let mut changes = Vec::new();
        let mut overlaps = false;
        for edit in Edit::between(&theirs.units, [&prior.units]) {
            let units = &theirs.units[edit.base.clone()];
            let Some(last) = units.iter().rposition(Lines::is_block) else {
                continue;
            };
            let current = edited(edit.new.clone().into())?;
            overlaps |= prior.units[edit.new.clone()] != ours.units[current]
                || !edited((edit.new.start..edit.new.start).into())?.is_empty()
                || !edited((edit.new.end..edit.new.end).into())?.is_empty();
            let mut cursor = 0;
            for run in units.chunk_by(|a, b| Lines::is_block(a) == Lines::is_block(b)) {
                let start = cursor;
                cursor += run.len();
                if Lines::is_block(&run[0]) {
                    let before = edit.new.start + start.min(edit.new.len());
                    let end = if cursor > last {
                        edit.new
                            .end
                            .saturating_sub(units.len() - cursor)
                            .max(before)
                    } else {
                        edit.new.start + cursor.min(edit.new.len())
                    };
                    let from = edit.base.start + start..edit.base.start + cursor;
                    let bytes = theirs
                        .incoming(from.clone(), &blocks, &prior.units, edit.new.clone())
                        .unwrap_or_else(|| prior.units[before..end].concat());
                    changes.push((from, bytes));
                }
            }
        }
        overlaps.then(|| {
            Self::replace(
                &theirs.units,
                changes
                    .iter()
                    .map(|(at, bytes)| (at.clone(), bytes.as_slice())),
            )
        })
    }

    /// Mark regions disputed on multiple branches, including a clean
    /// choice that already matched the incoming edit before pulling.
    /// Key matching answers by the opening marker line in the result.
    /// Report contributing blocks and any expanded target range through `expanded`.
    /// Return the workspace and target with only missing answers filled in.
    pub(crate) fn overlay(
        text: &[u8],
        target: Option<&[u8]>,
        marked: &mut Vec<u8>,
        (recorded, mut expanded): (
            &mut Vec<ConflictHunk>,
            impl FnMut(origin_shared::Digest, Option<LineRange>, &[origin_shared::Digest]),
        ),
        sources: &[BlockChoice<'_>],
        answers: &mut [Vec<u8>],
        agreements: &mut HashMap<usize, Vec<u8>>,
    ) -> Vec<(usize, Vec<u8>, Vec<u8>)> {
        let mut missing = HashMap::new();
        let base = Lines::new(text, recorded);
        let mut blocks = Vec::new();
        let mut deletions = HashMap::new();
        let mut bounds = vec![AnswerBounds::default(); answers.len()];
        for (i, source) in sources.iter().enumerate() {
            let input = Lines::new(&source.incoming, &[]);
            let project = base.projector(&input);
            let earlier = source.earlier.as_deref().zip(source.marked.as_deref()).map(
                |(resolved, marked)| Lines::new(resolved, &[]).projector(&Lines::new(marked, &[])),
            );
            let prior = source
                .saved
                .as_ref()
                .or(source.earlier.as_ref())
                .map(|bytes| {
                    let old = Lines::new(bytes, &[]);
                    let project = Lines::new(&answers[source.side], &[]).projector(&old);
                    (source.replacements(&old, bytes), project)
                });
            let removed: HashSet<_> = source
                .checked
                .unwrap_or_default()
                .iter()
                .filter(|choice| choice.length == 0)
                .map(|choice| choice.id)
                .collect();
            for &h in source.hunks {
                let Some(span) = project(h.theirs) else {
                    continue;
                };
                if removed.contains(&h.id)
                    || earlier
                        .as_ref()
                        .zip(h.marked)
                        .and_then(|(locate, range)| locate(range))
                        .is_some_and(|at| at.is_empty())
                {
                    deletions.insert((source.side, span.clone()), i);
                }
                if let Some((ranges, project)) = &prior
                    && let Some(at) = ranges.get(&h.id)
                    && let Some(current) = project(at.clone().into())
                {
                    bounds[source.side]
                        .starts
                        .entry(span.start)
                        .and_modify(|start: &mut usize| *start = (*start).min(current.start))
                        .or_insert(current.start);
                    bounds[source.side]
                        .ends
                        .entry(span.end)
                        .and_modify(|end: &mut usize| *end = (*end).max(current.end))
                        .or_insert(current.end);
                }
                blocks.push((span, h, i));
            }
        }
        blocks.sort_by_key(|(span, ..)| (span.start, std::cmp::Reverse(span.end)));
        let mut extra = Vec::new();
        let mut widened = HashMap::new();
        let mut blocks = blocks.into_iter().peekable();
        while let Some((mut span, mut hunk, branch)) = blocks.next() {
            let mut joined = span.len() != hunk.theirs.count;
            let mut ids = vec![hunk.id];
            let mut votes = HashMap::from([(
                sources[branch].side,
                vec![(branch, hunk, span.clone(), false)],
            )]);
            while let Some((other, other_hunk, head)) =
                blocks.next_if(|(other, ..)| other.start < span.end || other.start == span.start)
            {
                ids.push(other_hunk.id);
                joined |= other != span || other.len() != other_hunk.theirs.count;
                if !joined && sources[branch].side == sources[head].side {
                    hunk = other_hunk;
                }
                span.end = span.end.max(other.end);
                let parts = votes.entry(sources[head].side).or_default();
                if let Some((index, vote, covered, merged)) = parts.last_mut()
                    && (other.start < covered.end || other.start == covered.start)
                {
                    if head < *index {
                        *index = head;
                        *vote = other_hunk;
                    }
                    *merged = true;
                    covered.end = covered.end.max(other.end);
                } else {
                    parts.push((head, other_hunk, other, false));
                }
            }
            if votes.len() > 1 {
                let region = base.range(&span);
                extra.push((region, LineRange::from(span), hunk, votes, joined, ids));
            }
        }
        if extra.is_empty() {
            return Vec::new();
        }
        let limits: Vec<_> = bounds.iter().map(AnswerBounds::limits).collect();
        let lines = Conflicts::lines(text).collect::<Vec<_>>();
        let mut edited = vec![false; base.units.len()];
        let mut common = HashMap::new();
        for (i, bytes) in answers
            .iter()
            .map(Vec::as_slice)
            .chain(sources.iter().filter_map(|s| s.latest.as_deref()))
            .enumerate()
        {
            let latest = Lines::new(bytes, &[]);
            for edit in Edit::between(&base.units, [&latest.units]) {
                if i < answers.len() && !edit.new.is_empty() {
                    let replacement = latest.units[edit.new].concat();
                    if i == 0 {
                        common.insert(edit.base.clone(), (replacement, 1));
                    } else if let Some((bytes, count)) = common.get_mut(&edit.base)
                        && *bytes == replacement
                    {
                        *count += 1;
                    }
                }
                edited[edit.base].fill(true);
            }
        }
        let mut disputes = Vec::new();
        let mut spans = HashMap::new();
        let mut projections = HashMap::new();
        let mut baseline = HashMap::new();
        let mut old = std::mem::take(recorded).into_iter().peekable();
        let mut cursor = 0;
        let mut written = 0;
        for (region, block, mut hunk, votes, joined, mut ids) in extra {
            let start = region.start - 1;
            while let Some(mut prior) = old.next_if(|h| h.marked.is_none_or(|r| r.start <= start)) {
                if let Some(at) = &mut prior.marked {
                    at.start = written + (at.start - cursor);
                }
                recorded.push(prior);
            }
            Self::append(marked, &lines[cursor..start]);
            let position = written + (start - cursor) + 1;
            cursor = start + region.count;
            let offset = marked.len();
            let existing = old.next_if(|h| h.marked == Some(region));
            let mut incoming = Vec::new();
            if let Some(prior) = existing {
                hunk = prior;
                Self::append(marked, &lines[start..cursor]);
            } else {
                let mut at = start;
                while let Some(prior) = old.next_if(|h| h.marked.is_some_and(|r| r.start <= cursor))
                {
                    if let Some(range) = prior.marked {
                        let end = range.start - 1 + range.count;
                        Self::append(&mut incoming, &lines[at..range.start - 1]);
                        Self::append(&mut incoming, &lines[end - 1 - prior.theirs.count..end - 1]);
                        at = end;
                    }
                }
                Self::append(&mut incoming, &lines[at..cursor]);
                Conflicts::write_markers(marked, b"", &incoming, ["draft", "target"], hunk.id);
            }
            let original = Lines::new(&incoming, &[]);
            let width = existing.map_or(original.units.len(), |prior| prior.theirs.count);
            if existing.is_none() {
                hunk.theirs.count = width;
                hunk.projection = None;
            }
            let count = Conflicts::lines(&marked[offset..]).count();
            written = position - 1 + count;
            let mut agreed = None;
            let mut whole = Vec::new();
            let start = block.start - 1;
            let span = start..start + block.count;
            let partial = votes
                .values()
                .flatten()
                .any(|(_, _, covered, _)| *covered != span);
            let mut exact = !partial;
            let mut repeated = HashSet::new();
            ids.sort_unstable();
            ids.dedup();
            if joined || ids.as_slice() != [hunk.id] {
                widened.insert(
                    hunk.id,
                    Expansion {
                        span: joined.then(|| span.clone()),
                        sources: ids,
                    },
                );
            }
            spans.insert(position, span.clone());
            let mut ranges = HashMap::new();
            let mut supplied = HashMap::<_, HashSet<_>>::new();
            for &(index, vote, ref covered, merged) in votes.values().flatten() {
                let side = sources[index].side;
                let saved = sources[index].earlier.as_deref();
                let (answer, project, original, current, checked) =
                    projections.entry(index).or_insert_with(|| {
                        let bytes = saved.unwrap_or(&answers[side]);
                        let answer = Lines::new(bytes, &[]);
                        let project = answer.projector(&base);
                        let original = sources[index].marked.as_deref().map(|bytes| {
                            let marked = Lines::new(bytes, &[]);
                            answer.projector(&marked)
                        });
                        let current = saved.map(|_| {
                            let latest = Lines::new(&answers[side], &[]);
                            (
                                latest.projector(&answer),
                                latest.projector(&base),
                                answer.projector(&latest),
                            )
                        });
                        let checked = sources[index].replacements(&answer, bytes);
                        (answer, project, original, current, checked)
                    });
                let Some(mut at) = project(covered.clone().into()) else {
                    exact = false;
                    continue;
                };
                let range = vote.marked.or_else(|| vote.projection?.span);
                let replacement = checked.get(&vote.id);
                let merged = merged
                    || if *covered == span {
                        width
                    } else {
                        covered.len()
                    } != vote.theirs.count;
                if merged {
                    let first = bounds[side].starts.get(&covered.start);
                    let last = bounds[side].ends.get(&covered.end);
                    if first.is_some() || last.is_some() {
                        let mut outer = current
                            .as_ref()
                            .and_then(|(_, direct, _)| direct(covered.clone().into()))
                            .unwrap_or_else(|| at.clone());
                        if let Some(&first) = first {
                            outer.start = first;
                        }
                        if let Some(&last) = last {
                            outer.end = last;
                        }
                        if outer.start <= outer.end {
                            at = if let Some((_, _, prior)) = current {
                                prior(outer.into()).unwrap_or(at)
                            } else {
                                outer
                            };
                        }
                    }
                    if let Some(replacement) = replacement {
                        at.start = at.start.min(replacement.start);
                        at.end = at.end.max(replacement.end);
                    }
                    if at.end < at.start {
                        exact = false;
                        continue;
                    }
                } else if let Some(replacement) = replacement {
                    at = replacement.clone();
                }
                let from_markers = || {
                    let found = original.as_ref()?(range?)?;
                    (at.start <= found.start && found.end <= at.end).then_some(found)
                };
                if let Some(replacement) = merged
                    .then(|| at.clone())
                    .or_else(|| replacement.cloned())
                    .or_else(from_markers)
                {
                    repeated.extend(answer.units[replacement.clone()].iter().copied());
                    at = replacement;
                }
                if *covered != span {
                    supplied
                        .entry(side)
                        .or_default()
                        .extend(answer.units[at.clone()].iter().copied());
                    ranges.insert((index, vote.id), at);
                    continue;
                }
                let choice = answer.units[at.clone()].concat();
                if partial {
                    whole.push(choice.clone());
                }
                if existing.is_none()
                    && let Some((current, direct, prior)) = current
                    && let Some(place) = current(at.clone().into())
                    && let Some(place) = direct(block)
                        .filter(|p| p.len() < place.len())
                        .into_iter()
                        .chain([place])
                        .find(|p| {
                            limits[side].permits(&span, p)
                                && prior(p.clone().into()).as_ref() == Some(&at)
                        })
                {
                    baseline.entry(side).or_insert_with(Vec::new).push((
                        place,
                        choice.clone(),
                        Some(position),
                    ));
                }
                if agreed.as_ref().is_some_and(|other| *other != choice) {
                    exact = false;
                    agreed = Some(marked[offset..].to_vec());
                } else {
                    agreed = Some(choice);
                }
            }
            if !whole.is_empty()
                && original.units.len() == span.len()
                && whole.iter().all(|other| other == &whole[0])
            {
                let choice = Lines::new(&whole[0], &[]);
                let project = choice.projector(&original);
                exact = votes.len() == answers.len();
                let mut gaps = Vec::new();
                for (&side, parts) in &votes {
                    if parts[0].2 == span {
                        continue;
                    }
                    let mut fill = |part: Range<usize>, left, right| {
                        if part.is_empty() {
                            return left == right;
                        }
                        let Some(at) = project((part.start - start..part.end - start).into())
                        else {
                            return false;
                        };
                        if at.start < left || at.end > right {
                            return false;
                        }
                        gaps.push((side, part, left..right, at));
                        true
                    };
                    let end = choice.units.len();
                    let mut cursor = start;
                    let mut previous = 0;
                    for (index, vote, covered, _) in parts {
                        let local = &projections[index].0;
                        let Some(voted) =
                            project((covered.start - start..covered.end - start).into())
                        else {
                            exact = false;
                            break;
                        };
                        let at = ranges.get(&(*index, vote.id)).cloned();
                        let deleted = at.as_ref().is_some_and(Range::is_empty)
                            && (covered.start == start || covered.end == span.end)
                            && votes.iter().filter(|(_, other)| other[0].2 == span).all(
                                |(&peer, other)| {
                                    deletions
                                        .get(&(peer, covered.clone()))
                                        .is_some_and(|&prior| prior > other[0].0)
                                },
                            );
                        let voted = if deleted && covered.start == start {
                            0..0
                        } else if deleted {
                            end..end
                        } else {
                            voted
                        };
                        exact &= at.as_ref().is_some_and(|range| {
                            local.units[range.clone()] == choice.units[voted.clone()]
                        });
                        exact &= fill(cursor..covered.start, previous, voted.start);
                        cursor = covered.end;
                        previous = voted.end;
                    }
                    exact &= fill(cursor..span.end, previous, end);
                }
                if exact || whole.len() > 1 {
                    for (side, part, gap, interior) in gaps {
                        if !exact
                            && (interior.len() > part.len()
                                || supplied.get(&side).is_some_and(|lines| {
                                    choice.units[interior.clone()]
                                        .iter()
                                        .any(|line| lines.contains(line))
                                }))
                        {
                            continue;
                        }
                        let at = if exact { gap } else { interior };
                        missing.entry(side).or_insert_with(Vec::new).push((
                            part.into(),
                            choice.units[at].concat(),
                            position,
                        ));
                    }
                }
            }
            if let Some(answer) = agreed {
                for side in 0..answers.len() {
                    if existing.is_none() && !votes.contains_key(&side) {
                        missing.entry(side).or_insert_with(Vec::new).push((
                            block,
                            answer.clone(),
                            position,
                        ));
                    }
                }
                if exact && (existing.is_none() || votes.len() == answers.len()) {
                    agreements.insert(position, answer);
                }
            }
            if !exact {
                disputes.push((position, span, repeated));
            }
            hunk.marked = Some(LineRange {
                start: position,
                count,
            });
            recorded.push(hunk);
        }
        for mut prior in old {
            if let Some(at) = &mut prior.marked {
                at.start = written + (at.start - cursor);
            }
            recorded.push(prior);
        }
        Self::append(marked, &lines[cursor..]);
        let mut resolved = HashMap::new();
        let mut gaps = HashMap::new();
        let shared = common.iter().filter_map(|(span, (bytes, count))| {
            (*count == answers.len()).then_some((span, None, bytes.as_slice()))
        });
        let agreed = agreements
            .iter()
            .map(|(&position, bytes)| (&spans[&position], Some(position), bytes.as_slice()));
        for (span, position, bytes) in shared.chain(agreed) {
            if span.is_empty() {
                gaps.insert(span.start, (position, bytes));
            } else {
                resolved.insert(span.start, bytes);
                resolved.insert(span.end - 1, bytes);
            }
        }
        let mut neighbors = HashSet::new();
        let mut ambiguous = HashSet::new();
        for (position, span, repeated) in disputes {
            let repeats =
                |bytes: &[u8]| Conflicts::lines(bytes).any(|line| repeated.contains(line));
            for (edge, backwards) in [(span.start, true), (span.end, false)] {
                let mut gap = edge;
                let mut limit = edge;
                loop {
                    if let Some(&(other, bytes)) = gaps.get(&gap)
                        && repeats(bytes)
                    {
                        ambiguous.extend(other);
                        ambiguous.insert(position);
                        limit = gap;
                    }
                    let (i, next) = if backwards {
                        let Some(i) = gap.checked_sub(1) else { break };
                        (i, i)
                    } else {
                        (gap, gap + 1)
                    };
                    let Some(line) = base.units.get(i) else { break };
                    if repeated.contains(line)
                        || resolved.get(&i).is_some_and(|bytes| repeats(bytes))
                    {
                        limit = next;
                    } else if !edited[i] {
                        break;
                    }
                    gap = next;
                }
                if edge != limit {
                    ambiguous.insert(position);
                    neighbors.extend(edge.min(limit)..edge.max(limit));
                }
            }
        }
        for (&position, span) in &spans {
            if span.clone().any(|i| neighbors.contains(&i))
                || (span.is_empty()
                    && (neighbors.contains(&span.start)
                        || span
                            .start
                            .checked_sub(1)
                            .is_some_and(|i| neighbors.contains(&i))))
            {
                ambiguous.insert(position);
            }
        }
        agreements.retain(|position, _| !ambiguous.contains(position));
        let mut filled = Vec::new();
        for (side, changes) in missing {
            let local = Lines::new(&answers[side], &[]);
            let project = local.projector(&base);
            let mut applied = Vec::new();
            let answer = Self::replace(
                &local.units,
                changes.iter().filter_map(|(region, bytes, position)| {
                    let start = region.start - 1;
                    let Some(at) = project(*region).filter(|at| {
                        local.units[at.clone()] == base.units[start..start + region.count]
                    }) else {
                        agreements.remove(position);
                        return None;
                    };
                    baseline
                        .entry(side)
                        .or_default()
                        .push((at.clone(), bytes.clone(), None));
                    applied.push((*region, bytes.as_slice()));
                    Some((at, bytes.as_slice()))
                }),
            );
            if answer != answers[side]
                && let Some(target) = target
            {
                let incoming = Lines::new(target, &[]);
                let onto = incoming.projector(&base);
                let changes = applied
                    .into_iter()
                    .filter_map(|(region, bytes)| Some((onto(region)?, bytes)));
                filled.push((side, answer, Self::replace(&incoming.units, changes)));
            }
        }
        for (side, mut changes) in baseline {
            let local = Lines::new(&answers[side], &[]);
            changes.sort_by_key(|(at, ..)| (at.start, at.end));
            answers[side] = Self::replace(
                &local.units,
                changes
                    .iter()
                    .filter(|(_, _, position)| position.is_none_or(|p| agreements.contains_key(&p)))
                    .map(|(at, bytes, _)| (at.clone(), bytes.as_slice())),
            );
        }
        if !neighbors.is_empty() {
            Self::include_neighbors(
                marked,
                recorded,
                &spans,
                agreements,
                &neighbors,
                &mut widened,
            );
        }
        if !widened.is_empty()
            && let Some(target) = target
        {
            let project = Lines::new(target, &[]).projector(&base);
            for hunk in recorded {
                if let Some(block) = widened.remove(&hunk.id) {
                    let range = block
                        .span
                        .and_then(|span| project(span.into()))
                        .map(LineRange::from);
                    if let Some(at) = range {
                        hunk.base = at;
                    }
                    expanded(hunk.id, range, &block.sources);
                }
            }
        }
        filled
    }

    /// Move repeated neighbors inside the target markers in `marked`
    /// and expand the corresponding ranges in `recorded`.
    fn include_neighbors(
        marked: &mut Vec<u8>,
        recorded: &mut [ConflictHunk],
        spans: &HashMap<usize, Range<usize>>,
        agreements: &HashMap<usize, Vec<u8>>,
        neighbors: &HashSet<usize>,
        widened: &mut HashMap<origin_shared::Digest, Expansion>,
    ) {
        let mut lines = Conflicts::lines(marked).collect::<Vec<_>>();
        let mut blocks = recorded
            .iter_mut()
            .filter(|h| h.marked.is_some())
            .peekable();
        let mut limit = 0;
        while let Some(hunk) = blocks.next() {
            let Some(range) = &mut hunk.marked else {
                continue;
            };
            let start = range.start - 1;
            let end = start + range.count;
            let available = start.saturating_sub(limit);
            limit = end;
            let Some(span) = spans
                .get(&range.start)
                .filter(|_| !agreements.contains_key(&range.start))
            else {
                continue;
            };
            let next = blocks
                .peek()
                .and_then(|h| h.marked)
                .map_or(lines.len(), |r| r.start - 1);
            let before = (0..span.start)
                .rev()
                .take(available)
                .take_while(|i| neighbors.contains(i))
                .count();
            let after = (span.end..)
                .take(next.saturating_sub(end))
                .take_while(|i| neighbors.contains(i))
                .count();
            let first = end - 1 - hunk.theirs.count;
            lines[start - before..first].rotate_left(before);
            lines[end - 1..end + after].rotate_left(1);
            range.start -= before;
            range.count += before + after;
            hunk.theirs.count += before + after;
            if before + after > 0 {
                widened.entry(hunk.id).or_default().span =
                    Some(span.start - before..span.end + after);
            }
            limit += after;
        }
        *marked = lines.concat();
    }

    /// Apply matching whole-block answers even when a neighboring edit
    /// spans more lines on one side. Identical edits outside a disputed
    /// block can also be shared, but replay cannot resolve the block.
    pub(crate) fn common(
        marked: &[u8],
        recorded: &[ConflictHunk],
        choices: [&[u8]; 2],
        agreements: &HashMap<usize, Vec<u8>>,
    ) -> Vec<u8> {
        let mut base = Lines::new(marked, recorded);
        let sides = choices.map(|text| Lines::new(text, &[]));
        if !agreements.is_empty() {
            let mut units = Vec::with_capacity(base.units.len());
            for (unit, start) in base.units.into_iter().zip(&base.starts) {
                match agreements.get(&(start + 1)) {
                    Some(answer) => units.extend(Conflicts::lines(answer)),
                    _ => units.push(unit),
                }
            }
            base.units = units;
        }
        let edits = Edit::between(&base.units, sides.each_ref().map(|s| s.units.as_slice()));
        let mut content = Vec::new();
        let mut cursor = 0;
        for pair in edits.windows(2) {
            let (left, right) = (&pair[0], &pair[1]);
            let replacement = &sides[left.side].units[left.new.clone()];
            if left.side != right.side
                && left.base == right.base
                && replacement == &sides[right.side].units[right.new.clone()]
                && !base.units[left.base.clone()].iter().any(Lines::is_block)
            {
                Self::append(&mut content, &base.units[cursor..left.base.start]);
                Self::append(&mut content, replacement);
                cursor = left.base.end;
            }
        }
        Self::append(&mut content, &base.units[cursor..]);
        content
    }

    /// Merges `ours` and `theirs` against `base` by line. Treats each block
    /// in `recorded` as one unit, in the order base, ours and theirs.
    /// Returns unresolved ranges and renders them as requested.
    pub fn merge(
        base: &[u8],
        ours: &[u8],
        theirs: &[u8],
        render: Render<'_>,
        recorded: [&[ConflictHunk]; 3],
        origin: Origin<'_>,
    ) -> Self {
        let texts = [0, 1, 2].map(|i| Lines::new([base, ours, theirs][i], recorded[i]));
        let [base, ours, theirs] = texts.each_ref().map(|text| text.units.as_slice());
        let sides = [ours, theirs];
        let mut edits = Edit::between(base, sides).into_iter().peekable();
        let mut content = Vec::new();
        let mut hunks = Vec::new();
        let mut overlaps = 0;
        let mut cursor = 0;
        let mut positions = [0; 2];
        let (mut line, mut offset) = (1, 0);
        while let Some(edit) = edits.next() {
            let mut range = edit.base.clone();
            let gap = range.start - cursor;
            Self::append(&mut content, &base[cursor..range.start]);
            let starts = positions.map(|at| at + gap);
            let mut last = [None, None];
            let side = edit.side;
            last[side] = Some(edit);
            while let Some(next) = edits.next_if(|op| {
                op.base.start < range.end
                    || last[1 - op.side].as_ref().is_some_and(|prev| {
                        let other = &sides[prev.side];
                        prev.shares_gap(op, base, sides[op.side])
                            || (op.base.start == base.len()
                                && prev.base.end == base.len()
                                && prev.new.end == other.len()
                                && other.last().is_some_and(|line| !line.ends_with(b"\n")))
                    })
            }) {
                range.end = range.end.max(next.base.end);
                let side = next.side;
                last[side] = Some(next);
            }
            positions = [0, 1].map(|i| match &last[i] {
                Some(edit) => edit.new.end + (range.end - edit.base.end),
                None => starts[i] + range.len(),
            });
            cursor = range.end;
            let [ours, theirs] = [0, 1].map(|i| starts[i]..positions[i]);
            let spans = [range, ours, theirs];
            let inputs = [base, sides[0], sides[1]];
            let chunks = [0, 1, 2].map(|i| &inputs[i][spans[i].clone()]);
            let mut conflict = |content: &mut Vec<u8>, parts: [Range<usize>; 3]| {
                let [base, ours, theirs] = [0, 1, 2].map(|i| texts[i].range(&parts[i]));
                let id = origin.id(overlaps);
                overlaps += 1;
                let mut projection = None;
                let start = || line + Conflicts::lines(&content[offset..]).count();
                let marked = match render {
                    Render::None => None,
                    Render::KeepLines => {
                        Self::append(content, &sides[0][parts[1].clone()]);
                        None
                    }
                    Render::Project(mut pending) => {
                        let start = start();
                        pending.span = Some(LineRange {
                            start,
                            count: ours.count,
                        });
                        projection = Some(pending);
                        Self::append(content, &sides[0][parts[1].clone()]);
                        line = start + ours.count;
                        offset = content.len();
                        None
                    }
                    Render::Preserve(previous, lines) => {
                        let Some(mut retained) = previous
                            .get(hunks.len())
                            .copied()
                            .filter(|h| h.id == id && h.ours == ours && h.theirs == theirs)
                        else {
                            return;
                        };
                        let Some(span) = retained
                            .marked
                            .as_mut()
                            .or_else(|| retained.projection.as_mut()?.span.as_mut())
                        else {
                            return;
                        };
                        let Some(first) = span.start.checked_sub(1) else {
                            return;
                        };
                        let Some(block) = lines.get(first..first.saturating_add(span.count)) else {
                            return;
                        };
                        let at = start();
                        Self::append(content, block);
                        span.start = at;
                        line = at + span.count;
                        offset = content.len();
                        hunks.push(retained);
                        return;
                    }
                    Render::Markers(labels) => {
                        let start = start();
                        let count = ours.count + theirs.count + 3;
                        Conflicts::write_markers(
                            content,
                            &sides[0][parts[1].clone()].concat(),
                            &sides[1][parts[2].clone()].concat(),
                            labels,
                            id,
                        );
                        line = start + count;
                        offset = content.len();
                        Some(LineRange { start, count })
                    }
                };
                hunks.push(ConflictHunk {
                    id,
                    projection,
                    base,
                    ours,
                    theirs,
                    marked,
                });
            };
            if let Some(chosen) = Self::agree(chunks).or_else(|| Self::extension(chunks)) {
                Self::append(&mut content, chosen);
            } else if matches!(render, Render::Markers(_))
                && let Some(side) = [1, 2].into_iter().find(|&side| {
                    texts[side].repeats(
                        &spans[side],
                        recorded[side],
                        chunks[0],
                        chunks[3 - side],
                        texts[0].block(&spans[0], recorded[0]).is_some(),
                    )
                })
            {
                Self::append(&mut content, chunks[side]);
            } else if (0..3).all(|i| {
                spans[i].len() == spans[0].len()
                    && texts[i].range(&spans[i]).count == spans[0].len()
            }) {
                let clean = |i: usize| Self::agree(chunks.map(|chunk| chunk[i]));
                let mut i = 0;
                while i < chunks[0].len() {
                    if let Some(bytes) = clean(i) {
                        content.extend_from_slice(bytes);
                        i += 1;
                    } else {
                        let end = (i + 1..chunks[0].len())
                            .find(|&j| clean(j).is_some())
                            .unwrap_or(chunks[0].len());
                        let parts = spans
                            .each_ref()
                            .map(|span| span.start + i..span.start + end);
                        conflict(&mut content, parts);
                        i = end;
                    }
                }
            } else {
                conflict(&mut content, spans);
            }
        }
        Self::append(&mut content, &base[cursor..]);
        let complete = match render {
            Render::None => hunks.is_empty(),
            Render::Preserve(previous, _) => previous.len() == overlaps && overlaps == hunks.len(),
            _ => true,
        };
        Self {
            content: complete.then_some(content),
            hunks,
        }
    }

    /// Returns the side that changed the base between shared insertions
    /// when the other side kept the entire base.
    fn extension<T: Eq>([base, left, right]: [&[T]; 3]) -> Option<&[T]> {
        if left.len() != right.len() || left.len() <= base.len() {
            return None;
        }
        let same = left.iter().zip(right);
        let prefix = same.clone().take_while(|(a, b)| a == b).count();
        let suffix = same.rev().take_while(|(a, b)| a == b).count();
        if prefix + suffix + base.len() != left.len() {
            return None;
        }
        let unchanged = |side: &[T]| side[prefix..prefix + base.len()] == *base;
        match (unchanged(left), unchanged(right)) {
            (true, false) => Some(right),
            (false, true) => Some(left),
            _ => None,
        }
    }

    fn agree<T: Eq>([base, ours, theirs]: [T; 3]) -> Option<T> {
        if ours == theirs || theirs == base {
            Some(ours)
        } else if ours == base {
            Some(theirs)
        } else {
            None
        }
    }

    fn append(content: &mut Vec<u8>, lines: &[&[u8]]) {
        for line in lines {
            content.extend_from_slice(line);
        }
    }
}
