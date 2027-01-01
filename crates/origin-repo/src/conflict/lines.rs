//! Three-way merges of lines, including their original line endings.

use std::collections::HashSet;
use std::ops::Range;

use origin_shared::landing::{ConflictHunk, LineRange, Projection};
use similar::{Algorithm, DiffTag, capture_diff_slices};

use super::{Conflicts, identity::Origin};

/// One side's replacement of a base range, possibly empty on either side.
pub(crate) struct Edit {
    side: usize,
    base: Range<usize>,
    new: Range<usize>,
}

impl Edit {
    /// Returns the index in `side` of each base line, or of the line that
    /// replaced it. `None` if the line was deleted, its replacement has another
    /// number of lines, or it could be the deleted one of several identical
    /// lines.
    pub(crate) fn positions(base: &[&[u8]], side: &[&[u8]]) -> Vec<Option<usize>> {
        let matches = |base: &[&[u8]], side: &[&[u8]]| {
            let mut positions = vec![None; base.len()];
            for op in capture_diff_slices(Algorithm::Myers, base, side) {
                if op.old_range().len() == op.new_range().len() {
                    for (old, new) in op.old_range().zip(op.new_range()) {
                        positions[old] = Some(new);
                    }
                }
            }
            positions
        };
        let [old, new] = [base, side].map(|lines| lines.iter().rev().copied().collect::<Vec<_>>());
        let backward = matches(&old, &new);
        matches(base, side)
            .into_iter()
            .zip(backward.into_iter().rev())
            .map(|(first, last)| first.filter(|i| last == Some(side.len() - 1 - i)))
            .collect()
    }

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

    fn competes(
        &self,
        next: &Self,
        base: &[&[u8]],
        first: Option<&[u8]>,
        unterminated: bool,
    ) -> bool {
        self.base.end == next.base.start
            && ((next.base.start == base.len() && unterminated)
                || next.new.len() > next.base.len()
                    && (self.new.len() > self.base.len()
                        || self.new.len() < self.base.len()
                            && next.base.is_empty()
                            && Some(base[self.base.end - 1]) == first))
    }
}

pub(crate) struct LineEdits<'a> {
    base: Vec<&'a [u8]>,
    edits: Vec<(Edit, Vec<u8>)>,
}

impl<'a> LineEdits<'a> {
    pub(crate) fn new(base: &'a [u8]) -> Self {
        Self {
            base: Conflicts::lines(base).collect(),
            edits: Vec::new(),
        }
    }

    pub(crate) fn add(&mut self, version: &[u8]) {
        let lines: Vec<_> = Conflicts::lines(version).collect();
        for edit in Edit::between(&self.base, [&lines]) {
            let replacement = lines[edit.new.clone()].concat();
            self.edits.push((edit, replacement));
        }
    }

    pub(crate) fn finish(mut self) -> Option<Vec<u8>> {
        self.edits
            .sort_unstable_by_key(|(e, _)| (e.base.start, e.base.end));
        self.edits
            .dedup_by(|(a, x), (b, y)| a.base == b.base && x == y);
        let mut content = Vec::new();
        let mut cursor = 0;
        let mut previous = None;
        for (edit, text) in self.edits {
            if edit.base.start < cursor
                || previous.is_some_and(|prev: Edit| {
                    prev.competes(
                        &edit,
                        &self.base,
                        Conflicts::lines(&text).next(),
                        !content.is_empty() && !content.ends_with(b"\n"),
                    )
                })
            {
                return None;
            }
            TextMerge::append(&mut content, &self.base[cursor..edit.base.start]);
            content.extend_from_slice(&text);
            cursor = edit.base.end;
            previous = Some(edit);
        }
        TextMerge::append(&mut content, &self.base[cursor..]);
        Some(content)
    }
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
    Markers([&'a str; 2]),
    Project(Projection),
}

/// The merged bytes, when available, and any unresolved overlaps.
pub(crate) struct TextMerge {
    pub content: Option<Vec<u8>>,
    pub hunks: Vec<ConflictHunk>,
}

impl TextMerge {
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
                        prev.competes(
                            op,
                            base,
                            sides[op.side].get(op.new.start).copied(),
                            prev.new.end == other.len()
                                && other.last().is_some_and(|line| !line.ends_with(b"\n")),
                        )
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
                let id = origin.id(hunks.len());
                let start = || line + Conflicts::lines(&content[offset..]).count();
                let mut projection = None;
                let marked = match render {
                    Render::None => None,
                    Render::Project(pending) => {
                        let start = start();
                        projection = Some(Projection {
                            span: Some(LineRange {
                                start,
                                count: ours.count,
                            }),
                            ..pending
                        });
                        Self::append(content, &sides[0][parts[1].clone()]);
                        line = start + ours.count;
                        offset = content.len();
                        None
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
            } else if chunks.iter().all(|chunk| chunk.len() == chunks[0].len()) {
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
        Self {
            content: (hunks.is_empty() || !matches!(render, Render::None)).then_some(content),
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
