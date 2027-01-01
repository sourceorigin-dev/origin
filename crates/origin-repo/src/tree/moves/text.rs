//! Comparing the lines of two texts, and patching them.

use std::ops::Range;

use origin_shared::{EntryKind, TreeEntry};

use crate::conflict::{Conflicts, Edit};

/// A file's lines, empty if there is no file.
pub(super) struct Text {
    pub(super) entry: Option<TreeEntry>,
    pub(super) bytes: Vec<u8>,
    /// Where each line starts, then the length.
    pub(super) starts: Vec<usize>,
}

impl Text {
    pub(super) fn parse(entry: Option<TreeEntry>, bytes: Vec<u8>) -> Self {
        let mut starts = vec![0];
        starts.extend(Conflicts::lines(&bytes).scan(0, |end, line| {
            *end += line.len();
            Some(*end)
        }));
        Self {
            entry,
            bytes,
            starts,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.starts.len() - 1
    }

    pub(super) fn slice(&self, lines: Range<usize>) -> &[u8] {
        &self.bytes[self.starts[lines.start]..self.starts[lines.end]]
    }

    pub(super) fn lines(&self, mut keep: impl FnMut(usize) -> bool) -> (Vec<usize>, Vec<&[u8]>) {
        (0..self.len())
            .filter(|&i| keep(i))
            .map(|i| (i, self.slice(i..i + 1)))
            .unzip()
    }

    /// Drops the lines at either end of `block`, in `new`, that this text has in
    /// `held`, in the same order, up to those of `kept`. Keeps the block whole if
    /// nothing would be left.
    pub(super) fn trim(
        &self,
        mut held: Range<usize>,
        new: &Self,
        block: Range<usize>,
        kept: Option<Range<usize>>,
    ) -> Range<usize> {
        let same = |a: usize, b: usize| self.slice(a..a + 1) == new.slice(b..b + 1);
        let kept = kept.unwrap_or(block.end..block.start);
        let mut lines = block.clone();
        while lines.start < lines.end.min(kept.start)
            && let Some(at) = held.clone().find(|&at| same(at, lines.start))
        {
            (held.start, lines.start) = (at + 1, lines.start + 1);
        }
        while lines.end > lines.start.max(kept.end)
            && let Some(at) = held.clone().rfind(|&at| same(at, lines.end - 1))
        {
            (held.end, lines.end) = (at, lines.end - 1);
        }
        if lines.is_empty() { block } else { lines }
    }

    /// Returns the text without the lines of `cuts` and with `pastes` inserted,
    /// and sets where each starts. Adds a newline to a line that is no longer
    /// the last.
    pub(super) fn patched(&self, patch: &mut Patch) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bytes.len());
        let mut push = |piece: &[u8]| {
            if !piece.is_empty() && !out.is_empty() && !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(piece);
        };
        patch.cuts.sort_unstable_by_key(|cut| cut.start);
        patch.pastes.sort_by_key(|paste| paste.at);
        let mut cuts = patch.cuts.iter().peekable();
        let mut pastes = patch.pastes.iter_mut().peekable();
        let mut lines = 0;
        for line in 0..=self.len() {
            while let Some(paste) = pastes.next_if(|paste| paste.at[0] == line) {
                push(&paste.bytes);
                paste.start = lines;
                lines += Conflicts::lines(&paste.bytes).count();
            }
            while cuts.next_if(|cut| cut.end <= line).is_some() {}
            if line < self.len() && cuts.peek().is_none_or(|cut| !cut.contains(&line)) {
                push(self.slice(line..line + 1));
                lines += 1;
            }
        }
        out
    }
}

/// What to remove from a file and insert into it.
#[derive(Default)]
pub(super) struct Patch {
    pub(super) cuts: Vec<Range<usize>>,
    pub(super) pastes: Vec<Paste>,
}

pub(super) struct Paste {
    /// The gap in this file, the gap in the base, then the line in the
    /// mover's file, which orders blocks sharing a gap.
    pub(super) at: [usize; 3],
    pub(super) bytes: Vec<u8>,
    /// The kind of a file the paste creates.
    pub(super) kind: EntryKind,
    /// The index in [`Layout::placed`] of the block it moves.
    pub(super) placed: usize,
    /// The first of its lines in the patched file.
    pub(super) start: usize,
}

/// Where each line of one text is in another.
#[derive(Default)]
pub(super) struct Shift {
    pub(super) lines: Vec<Option<usize>>,
    pub(super) len: usize,
    /// Which lines left the first text and which reached the second from
    /// elsewhere. Empty if none did.
    pub(super) moved: [Vec<bool>; 2],
}

impl Shift {
    /// Matches the lines outside `cuts`, which left `old`, with those outside
    /// `pastes`, which reached `new` from elsewhere.
    pub(super) fn new(
        old: &Text,
        new: &Text,
        cuts: &[Range<usize>],
        pastes: &[Range<usize>],
    ) -> Self {
        let moved = [(old, cuts), (new, pastes)].map(|(text, ranges)| {
            let mut moved = vec![false; text.len()];
            for range in ranges {
                moved[range.clone()].fill(true);
            }
            moved
        });
        let (kept, before) = old.lines(|i| !moved[0][i]);
        let (stayed, after) = new.lines(|i| !moved[1][i]);
        let mut lines = vec![None; old.len()];
        for (at, position) in kept.into_iter().zip(Edit::positions(&before, &after)) {
            lines[at] = position.map(|i| stayed[i]);
        }
        Self {
            lines,
            len: new.len(),
            moved,
        }
    }

    /// Matches one block with its later version, counting lines from the start
    /// of each.
    pub(super) fn within(old: (&Text, &Range<usize>), new: (&Text, &Range<usize>)) -> Self {
        let lines = |(text, block): (&Text, &Range<usize>)| {
            Text::parse(None, text.slice(block.clone()).to_vec())
        };
        Self::new(&lines(old), &lines(new), &[], &[])
    }

    /// Matches a text with the result of replacing `lines` in it.
    pub(super) fn replaced(old: &Text, new: &Text, lines: &Range<usize>) -> Self {
        let end = new.len() - (old.len() - lines.end);
        let inner = Self::within((old, lines), (new, &(lines.start..end)));
        let inner = inner.lines.iter().map(|i| i.map(|i| lines.start + i));
        Self {
            lines: (0..lines.start)
                .map(Some)
                .chain(inner)
                .chain((end..new.len()).map(Some))
                .collect(),
            len: new.len(),
            moved: Default::default(),
        }
    }

    pub(super) fn inverse(&self) -> Self {
        let mut lines = vec![None; self.len];
        for (at, line) in self.lines.iter().enumerate() {
            if let Some(line) = *line {
                lines[line] = Some(at);
            }
        }
        Self {
            lines,
            len: self.lines.len(),
            moved: [self.moved[1].clone(), self.moved[0].clone()],
        }
    }

    /// The position just past the line before `gap`, or `None` if that line is
    /// gone.
    fn after(&self, gap: usize) -> Option<usize> {
        match gap.checked_sub(1) {
            Some(line) => Some((*self.lines.get(line)?)? + 1),
            None => Some(0),
        }
    }

    /// The position of the line after `gap`, or `None` if that line is gone.
    fn before(&self, gap: usize) -> Option<usize> {
        if gap == self.lines.len() {
            Some(self.len)
        } else {
            *self.lines.get(gap)?
        }
    }

    /// The position of a block starting at `gap`. Leaves out lines that moved
    /// there before the block. Returns `None` if the lines on both sides of it
    /// are gone, or lines moved in between those that replaced them.
    fn start(&self, mut gap: usize) -> Option<usize> {
        let moved = |side: usize, line: usize| self.moved[side].get(line) == Some(&true);
        self.before(gap).or_else(|| {
            let block = gap;
            while gap > 0 && moved(0, gap - 1) {
                gap -= 1;
            }
            let start = self.after(gap)?;
            let last = self.next(block).1;
            let mut end = last;
            while end > start && moved(1, end - 1) {
                end -= 1;
            }
            if start == end {
                return Some(last);
            }
            match (start..end).rev().find(|&line| moved(1, line)) {
                Some(line) if !(start..line).all(|line| moved(1, line)) => None,
                found => Some(found.map_or(start, |line| line + 1)),
            }
        })
    }

    /// The position of the end of a block ending at `gap`, like
    /// [`Shift::start`].
    fn end(&self, mut gap: usize) -> Option<usize> {
        let moved = |side: usize, line: usize| self.moved[side].get(line) == Some(&true);
        self.after(gap).or_else(|| {
            let block = gap;
            while moved(0, gap) {
                gap += 1;
            }
            let end = self.before(gap)?;
            let first = self.previous(block).1;
            let mut start = first;
            while start < end && moved(1, start) {
                start += 1;
            }
            if start == end {
                return Some(first);
            }
            match (start..end).find(|&line| moved(1, line)) {
                Some(line) if !(line..end).all(|line| moved(1, line)) => None,
                found => Some(found.unwrap_or(end)),
            }
        })
    }

    /// Finds a block, with the edits inside it. Returns `None` if nothing is
    /// left of it or an edit crosses its boundary.
    pub(super) fn span(&self, block: &Range<usize>) -> Option<Range<usize>> {
        let (start, end) = (self.start(block.start)?, self.end(block.end)?);
        (start < end).then_some(start..end)
    }

    /// Finds a block like [`Shift::span`]. Returns `None` if lines moved into
    /// it, or more lines replaced its first or last ones, as some may be new
    /// lines next to it.
    pub(super) fn whole(&self, block: &Range<usize>) -> Option<Range<usize>> {
        let found = self.span(block)?;
        let (first, last) = (self.next(block.start), self.previous(block.end));
        let grew = first.1 - found.start > first.0 - block.start
            || found.end - last.1 > block.end - last.0;
        let mut moved = self.moved[1].iter().take(found.end).skip(found.start);
        (!grew && !moved.any(|moved| *moved)).then_some(found)
    }

    /// Drops the lines at either end of `lines` that keep one of `shifts` from
    /// finding that end. Each shift counts lines from its number.
    pub(super) fn trim(mut lines: Range<usize>, shifts: [(&Self, usize); 2]) -> Range<usize> {
        while !lines.is_empty()
            && shifts
                .iter()
                .any(|(s, first)| s.start(lines.start - first).is_none())
        {
            lines.start += 1;
        }
        while !lines.is_empty()
            && shifts
                .iter()
                .any(|(s, first)| s.end(lines.end - first).is_none())
        {
            lines.end -= 1;
        }
        lines
    }

    /// Finds a block in the text both shifts lead to, by the lines around its
    /// edges that either still has. Returns `None` like [`Shift::span`].
    pub(super) fn either([(a, x), (b, y)]: [(&Self, &Range<usize>); 2]) -> Option<Range<usize>> {
        let start = (a.before(x.start).or_else(|| b.before(y.start)))
            .or_else(|| a.start(x.start).or_else(|| b.start(y.start)))?;
        let end = (a.after(x.end).or_else(|| b.after(y.end)))
            .or_else(|| a.end(x.end).or_else(|| b.end(y.end)))?;
        (start < end).then_some(start..end)
    }

    /// Finds `lines` like [`Shift::span`] when this shift counts from `old`
    /// and to `new`.
    pub(super) fn span_from(
        &self,
        lines: &Range<usize>,
        old: usize,
        new: usize,
    ) -> Option<Range<usize>> {
        let found = self.span(&(lines.start - old..lines.end - old))?;
        Some(found.start + new..found.end + new)
    }

    /// Finds a gap between two lines. Returns `None` if neither line is left or
    /// more lines were added there than removed.
    pub(super) fn gap(&self, gap: usize) -> Option<usize> {
        match (self.after(gap), self.before(gap)) {
            (Some(a), Some(b)) => (a == b).then_some(a),
            (Some(a), None) => {
                let (old, new) = self.next(gap);
                (new - a <= old - gap).then_some(a)
            }
            (None, Some(b)) => {
                let (old, new) = self.previous(gap);
                (b - new <= gap - old).then_some(b)
            }
            (None, None) => None,
        }
    }

    /// For each gap, the positions between the last matching line before it and
    /// the next one, and whether any line since the last didn't move there.
    pub(super) fn gaps(&self) -> Vec<(Range<usize>, bool)> {
        let mut last = (0, false);
        let mut gaps = vec![(0..self.len, false)];
        for (line, moved) in self.lines.iter().zip(&self.moved[0]) {
            last = match line {
                Some(line) => (line + 1, false),
                None => (last.0, last.1 || !moved),
            };
            gaps.push((last.0..self.len, last.1));
        }
        let mut next = self.len;
        for (line, (gap, _)) in self.lines.iter().zip(&mut gaps).rev() {
            next = line.unwrap_or(next);
            gap.end = next;
        }
        gaps
    }

    /// The first matching line at or after `gap`, or the ends.
    pub(super) fn next(&self, gap: usize) -> (usize, usize) {
        (gap..self.lines.len())
            .find_map(|i| Some((i, self.lines[i]?)))
            .unwrap_or((self.lines.len(), self.len))
    }

    /// The positions past the last matching line before `gap`, or the starts.
    fn previous(&self, gap: usize) -> (usize, usize) {
        (0..gap.min(self.lines.len()))
            .rev()
            .find_map(|i| Some((i + 1, self.lines[i]? + 1)))
            .unwrap_or_default()
    }
}
