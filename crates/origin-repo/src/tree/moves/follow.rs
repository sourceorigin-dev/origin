//! Following recorded moves through later ones and through edits.

use std::collections::{BTreeSet, HashMap};
use std::mem;
use std::ops::Range;
use std::rc::Rc;

use origin_os::Platform;
use origin_shared::object::work::{Paths, Transfer};
use origin_shared::{EncodedObject, RepoPath, TreeId};

use super::Moves;
use super::files::Files;
use super::text::Shift;
use crate::store::{Store, StoreError};

impl<P: Platform> Store<P> {
    /// Combines what moved from `base` to `middle`, `first`, with what moved
    /// from there to `end`, `then`. Drops files and lines that `base` or `end`
    /// lacks, and lines that no longer have one place. Empty if this
    /// repository withholds paths.
    ///
    /// # Errors
    ///
    /// Fails if a tree or blob cannot be read.
    pub fn follow_moves(
        &self,
        [base, middle, end]: [TreeId; 3],
        first: &Moves,
        then: &Moves,
    ) -> Result<Moves, StoreError> {
        self.follow([base, middle, end], [first, then], true, &[], None)
    }

    /// Like [`Store::follow_moves`], but leaves out files and lines that only
    /// `then` moved.
    ///
    /// # Errors
    ///
    /// Fails if a tree or blob cannot be read.
    pub fn follow_first(
        &self,
        trees: [TreeId; 3],
        first: &Moves,
        then: &Moves,
    ) -> Result<Moves, StoreError> {
        self.follow(trees, [first, then], false, &[], None)
    }

    /// Returns `moves`, made from the first of `trees` to the second, as they
    /// stand in the third, which replaced `lines` of `path` in the second.
    ///
    /// # Errors
    ///
    /// Fails if a tree or blob cannot be read.
    pub fn follow_edit(
        &self,
        trees: [TreeId; 3],
        moves: &Moves,
        path: &RepoPath,
        lines: Range<usize>,
    ) -> Result<Moves, StoreError> {
        let then = Moves::default();
        self.follow(trees, [moves, &then], true, &[], Some((path, lines)))
    }

    pub(super) fn follow(
        &self,
        [base, middle, end]: [TreeId; 3],
        [first, then]: [&Moves; 2],
        all: bool,
        made: &[EncodedObject],
        replaced: Option<(&RepoPath, Range<usize>)>,
    ) -> Result<Moves, StoreError> {
        if !self.reads_moves() {
            return Ok(Moves::default());
        }
        if first.is_empty() && (then.is_empty() || !all) {
            return Ok(Moves::default());
        }
        let mut files = Files::new(self);
        files.include(made)?;
        let sources = then.blocks.iter().map(|block| &block.paths.from);
        let sources = sources.chain(then.renames.to.keys());
        if first.is_empty() && files.snapshots.agree([base, middle], sources)? {
            return Ok(then.clone());
        }
        let outputs = first.blocks.iter().map(|block| &block.paths.to);
        let outputs = outputs.chain(first.renames.to.values());
        if then.is_empty() && files.snapshots.agree([middle, end], outputs)? {
            return Ok(first.clone());
        }
        let mut early = files.side(base, middle, first)?;
        let mut late = files.side(middle, end, then)?;
        if let Some((path, lines)) = replaced
            && let Some(old) = files.text(middle, path)?
            && let Some(new) = files.text(end, path)?
        {
            let shift = Shift::replaced(&old, &new, &lines);
            late.shifts.insert(path.clone(), Some(Rc::new(shift)));
        }
        let mut moves = Moves::default();
        let renamed = then.renames.to.keys().filter(|_| all);
        let renamed = renamed.filter_map(|path| first.origin(path));
        for from in first.renames.to.keys().chain(renamed) {
            if let Some(to) = first.name(from).and_then(|path| then.name(path))
                && from != to
                && files.snapshots.entry_at(base, from)?.is_some()
                && (files.snapshots.entry_at(end, to)?).is_some_and(|e| !e.kind.is_tree())
            {
                moves.renames.insert(from.clone(), to.clone());
            }
        }
        let mut found = Vec::new();
        let mut origins = Vec::new();
        for block in &early.blocks {
            let shift = files.within(
                (base, &block.from, &block.source),
                (middle, &block.path, &block.output),
            )?;
            origins.push(shift.inverse());
        }
        for (block, origin) in early.blocks.iter().zip(&origins) {
            let (Some(shift), Some(path)) =
                (files.shift(&mut late, &block.path)?, then.name(&block.path))
            else {
                continue;
            };
            let taken = late.blocks.iter().map(|next| (&next.from, &next.source));
            let gaps = late.blocks.iter().filter(|next| next.to == block.path);
            let gaps: BTreeSet<_> = gaps.map(|next| next.gap).collect();
            let pieces = Self::pieces(&block.path, &block.output, taken)
                .into_iter()
                .filter(|(_, taken)| taken.is_none())
                .flat_map(|(lines, _)| {
                    let inside = gaps.range(lines.start + 1..lines.end.max(lines.start + 1));
                    let edges = inside.copied().chain([lines.end]);
                    edges.scan(lines.start, |start, end| {
                        Some(mem::replace(start, end)..end)
                    })
                });
            for lines in pieces {
                let known = [(&*shift, 0), (origin, block.output.start)];
                let lines = Shift::trim(lines, known);
                if let Some(source) =
                    origin.span_from(&lines, block.output.start, block.source.start)
                    && let Some(output) = shift.span(&lines)
                {
                    found.push((block.from.clone(), source, path.clone(), output));
                }
            }
        }
        let mut kept = HashMap::new();
        for next in &late.blocks {
            if !kept.contains_key(&next.from)
                && let Some(path) = first.origin(&next.from)
            {
                let shift = files.shift(&mut early, path)?;
                kept.insert(&next.from, shift.map(|shift| (path, shift.inverse())));
            }
        }
        for next in &late.blocks {
            let shift = files.within(
                (middle, &next.from, &next.source),
                (end, &next.path, &next.output),
            )?;
            let reached = early
                .blocks
                .iter()
                .map(|block| (&block.path, &block.output));
            for (lines, moved) in Self::pieces(&next.from, &next.source, reached) {
                let (from, origin, [old, new]) = match (moved, kept.get(&next.from)) {
                    (Some(i), _) => {
                        let block = &early.blocks[i];
                        let starts = [block.output.start, block.source.start];
                        (&block.from, &origins[i], starts)
                    }
                    (None, Some(Some((path, origin)))) if all => (*path, origin, [0, 0]),
                    (None, _) => continue,
                };
                let lines = Shift::trim(lines, [(&shift, next.source.start), (origin, old)]);
                if let Some(source) = origin.span_from(&lines, old, new)
                    && let Some(output) =
                        shift.span_from(&lines, next.source.start, next.output.start)
                {
                    found.push((from.clone(), source, next.path.clone(), output));
                }
            }
        }
        found.sort_by(|a, b| (&a.2, a.3.start).cmp(&(&b.2, b.3.start)));
        found.dedup_by(|next, last| {
            let joined = (&next.0, &next.2) == (&last.0, &last.2)
                && next.1.start == last.1.end
                && next.3.start == last.3.end;
            if joined {
                last.1.end = next.1.end;
                last.3.end = next.3.end;
            }
            joined
        });
        moves.blocks = found
            .into_iter()
            .map(|(from, source, to, output)| Transfer {
                paths: Paths { from, to },
                source: source.into(),
                output: output.into(),
            })
            .collect();
        moves.blocks = files.side(base, end, &moves)?.transfers();
        Ok(moves)
    }

    /// Splits `lines` of the file at `path` at the edges of `blocks`, ignoring
    /// those at other paths. Returns each piece with the index of the block it
    /// is in, if any.
    fn pieces<'r>(
        path: &RepoPath,
        lines: &Range<usize>,
        blocks: impl Iterator<Item = (&'r RepoPath, &'r Range<usize>)>,
    ) -> Vec<(Range<usize>, Option<usize>)> {
        let mut inside: Vec<_> = blocks
            .enumerate()
            .filter(|(_, (at, _))| *at == path)
            .map(|(i, (_, b))| (b.start.max(lines.start)..b.end.min(lines.end), i))
            .filter(|(block, _)| !block.is_empty())
            .collect();
        inside.sort_by_key(|(block, _)| block.start);
        let mut pieces = Vec::new();
        let mut at = lines.start;
        for (block, i) in inside {
            if at < block.start {
                pieces.push((at..block.start, None));
            }
            at = at.max(block.end);
            pieces.push((block, Some(i)));
        }
        if at < lines.end {
            pieces.push((at..lines.end, None));
        }
        pieces
    }
}
