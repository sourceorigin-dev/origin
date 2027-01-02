//! Three-way merges of lines, including their original line endings.

use std::cell::LazyCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use similar::{Algorithm, DiffTag, capture_diff_slices};

use super::Conflicts;

/// One side's replacement of a base range, possibly empty on either side.
struct Edit {
    side: usize,
    base: Range<usize>,
    new: Range<usize>,
}

impl Edit {
    fn shifts(&self) -> bool {
        self.base.len() != self.new.len()
    }

    fn between(base: &[&[u8]], sides: [&[&[u8]]; 2]) -> Vec<Self> {
        let mut edits = Vec::new();
        for (side, lines) in sides.into_iter().enumerate() {
            let ops = capture_diff_slices(Algorithm::Myers, base, lines);
            for (i, op) in ops.iter().enumerate() {
                if op.tag() == DiffTag::Equal {
                    continue;
                }
                let old = op.old_range();
                let new = op.new_range();
                let gap = ops
                    .get(i + 1)
                    .filter(|next| next.tag() == DiffTag::Equal)
                    .map_or(0, |next| next.old_range().len());
                let shift = (0..gap)
                    .take_while(|&n| base[old.start + n] == lines[new.start + n])
                    .count();
                edits.push(Self {
                    side,
                    base: old.start + shift..old.end + shift,
                    new: new.start + shift..new.end + shift,
                });
            }
        }
        edits.sort_unstable_by_key(|edit| (edit.base.start, edit.base.end, edit.side));
        edits
    }
}

#[derive(Default)]
struct Occurrences {
    shared: bool,
    independent: bool,
}

#[derive(Default)]
struct LineChange {
    delta: [isize; 2],
    removed: Occurrences,
    added: Occurrences,
    shifted: bool,
}

impl LineChange {
    fn record(&mut self, edit: &Edit, delta: isize, shared: bool) {
        self.delta[edit.side] += delta;
        self.shifted |= edit.shifts();
        let occurrences = if delta < 0 {
            &mut self.removed
        } else {
            &mut self.added
        };
        occurrences.shared |= shared;
        occurrences.independent |= !shared;
    }

    fn competing(&self) -> bool {
        (self.removed.shared && self.added.independent)
            || (self.added.shared && self.removed.independent)
    }
}

impl Conflicts {
    /// Merges independent edits and reports any conflict. At overlaps, keeps
    /// our lines or marks both sides when given labels.
    pub(crate) fn merge_text(inputs: [&[u8]; 3], labels: Option<[&str; 2]>) -> (Vec<u8>, bool) {
        if let Some(chosen) = Self::agree(inputs) {
            return (chosen.to_vec(), false);
        }
        let [base, left, right] = inputs.map(|bytes| {
            bytes
                .split_inclusive(|&byte| byte == b'\n')
                .collect::<Vec<_>>()
        });
        let base = base.as_slice();
        let sides = [left.as_slice(), right.as_slice()];
        let mut conflicted = false;
        let edits = Edit::between(base, sides);
        let mut changes = HashMap::<_, LineChange>::new();
        let chunks = |edit: &Edit| {
            [
                &base[edit.base.clone()],
                &sides[edit.side][edit.new.clone()],
            ]
        };
        let mut independent = [false; 2];
        for group in edits.chunk_by(|a, b| a.base == b.base && chunks(a)[1] == chunks(b)[1]) {
            let shared = group.len() == 2;
            for edit in group {
                independent[edit.side] |= !shared;
                let [removed, added] = chunks(edit);
                for &line in removed {
                    changes.entry(line).or_default().record(edit, -1, shared);
                }
                for &line in added {
                    changes.entry(line).or_default().record(edit, 1, shared);
                }
            }
        }
        let reordered = [0, 1].map(|side| changes.values().all(|change| change.delta[side] == 0));
        let moves = [0, 1].map(|side| {
            let mut shifts = edits
                .iter()
                .filter(|edit| edit.side == side && edit.shifts());
            let first = shifts.next()?;
            let last = shifts.next()?;
            let nonblank = [first, last]
                .into_iter()
                .flat_map(chunks)
                .flatten()
                .any(|line| !line.trim_ascii().is_empty());
            (shifts.next().is_none() && reordered[side] && nonblank)
                .then_some(first.base.start..last.base.end)
        });
        let repeated = LazyCell::new(|| {
            let mut repeated = HashSet::new();
            let mut seen = HashSet::new();
            for &line in base {
                if line.trim_ascii().is_empty() || !seen.insert(line) {
                    repeated.insert(line);
                }
            }
            repeated
        });
        let ambiguous = changes.iter().any(|(line, change)| {
            change.competing()
                && (reordered.contains(&true)
                    || (!line.trim_ascii().is_empty()
                        && (change.delta == [0, 0] || !repeated.contains(line))))
        });
        let competing_block = edits
            .iter()
            .filter(|edit| edit.base.is_empty() || edit.new.is_empty() || independent == [true; 2])
            .flat_map(chunks)
            .any(|chunk| {
                let mut lines = chunk
                    .iter()
                    .filter(|line| !line.trim_ascii().is_empty())
                    .peekable();
                lines.peek().is_some()
                    && lines.all(|line| {
                        let change = &changes[line];
                        change.shifted && change.competing()
                    })
            });
        if ambiguous || competing_block {
            let draft = labels
                .and_then(|labels| Self::mark(inputs[1], inputs[2], labels))
                .unwrap_or_else(|| inputs[1].to_vec());
            return (draft, true);
        }
        let has_move = moves.iter().any(Option::is_some);
        let mut edits = edits.into_iter().peekable();
        let mut content = Vec::new();

        let mut cursor = 0;
        let mut positions = [0; 2];

        while let Some(edit) = edits.next() {
            let mut range = edit.base.clone();
            let gap = range.start - cursor;
            Self::append(&mut content, &base[cursor..range.start]);
            let starts = positions.map(|at| at + gap);
            let mut last = [None, None];
            let side = edit.side;
            last[side] = Some(edit);
            while let Some(next) = edits.next_if(|op| {
                op.base.start <= range.end
                    || moves
                        .iter()
                        .flatten()
                        .any(|span| span.start <= range.end && op.base.start <= span.end)
                    || base[range.end..op.base.start].iter().all(|line| {
                        changes.contains_key(line) || (has_move && repeated.contains(line))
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
            let [ours, theirs] = [0, 1].map(|i| &sides[i][starts[i]..positions[i]]);
            let original = &base[range];
            if let Some(chosen) = Self::agree([original, ours, theirs]) {
                Self::append(&mut content, chosen);
            } else {
                conflicted = true;
                if let Some(labels) = labels {
                    Self::write_markers(&mut content, &ours.concat(), &theirs.concat(), labels);
                } else {
                    Self::append(&mut content, ours);
                }
            }
        }
        Self::append(&mut content, &base[cursor..]);
        (content, conflicted)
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
