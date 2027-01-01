//! Three-way merges of lines, including their original line endings.

use std::collections::HashSet;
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

impl Conflicts {
    /// Merges independent line edits, rendering overlapping alternatives with
    /// the supplied labels. Returns the bytes and whether any overlap remains.
    pub(crate) fn merge_text(inputs: [&[u8]; 3], labels: [&str; 2]) -> (Vec<u8>, bool) {
        let [base, left, right] = inputs.map(|bytes| {
            bytes
                .split_inclusive(|&byte| byte == b'\n')
                .collect::<Vec<_>>()
        });
        let base = base.as_slice();
        let sides = [left.as_slice(), right.as_slice()];
        let mut conflicted = false;
        let edits = Edit::between(base, sides);
        let changed: HashSet<_> = edits
            .iter()
            .flat_map(|edit| {
                base[edit.base.clone()]
                    .iter()
                    .chain(&sides[edit.side][edit.new.clone()])
                    .copied()
            })
            .collect();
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
                    || base[range.end..op.base.start]
                        .iter()
                        .all(|line| changed.contains(line))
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
            if let Some(chosen) = Self::agree(chunks) {
                Self::append(&mut content, chosen);
            } else {
                conflicted = true;
                Self::write_markers(
                    &mut content,
                    &chunks[1].concat(),
                    &chunks[2].concat(),
                    labels,
                );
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
