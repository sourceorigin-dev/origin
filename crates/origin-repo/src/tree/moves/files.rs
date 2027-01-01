//! Reading snapshots and locating moved lines in them.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use origin_os::Platform;
use origin_shared::object::work::{Paths, Transfer};
use origin_shared::{EncodedObject, ObjectId, RepoPath, TreeId};

use super::Moves;
use super::text::{Shift, Text};
use crate::store::{Store, StoreError};
use crate::tree::Snapshots;

/// Moved lines, located on both ends of the move.
pub(super) struct Block {
    pub(super) from: RepoPath,
    pub(super) source: Range<usize>,
    /// The destination's path in the base, whether or not the file exists.
    pub(super) to: RepoPath,
    /// The gap in the base where the lines went.
    pub(super) gap: usize,
    /// The destination's path after the move.
    pub(super) path: RepoPath,
    pub(super) output: Range<usize>,
}

/// One snapshot and what moved in it since a base.
pub(super) struct Side<'m> {
    pub(super) base: TreeId,
    pub(super) tree: TreeId,
    pub(super) moves: &'m Moves,
    pub(super) blocks: Vec<Block>,
    pub(super) shifts: HashMap<RepoPath, Option<Rc<Shift>>>,
}

impl Side<'_> {
    /// Where the file at `path` is in this snapshot, or would be.
    pub(super) fn name<'p>(&'p self, path: &'p RepoPath) -> &'p RepoPath {
        self.moves.name(path).unwrap_or(path)
    }

    /// The moves to each gap in the base, in order.
    pub(super) fn gaps(&self) -> HashMap<(&RepoPath, usize), Vec<&Block>> {
        let mut blocks: Vec<_> = self.blocks.iter().collect();
        blocks.sort_by_key(|block| block.output.start);
        let mut gaps = HashMap::<_, Vec<_>>::new();
        for block in blocks {
            let gap = (&block.to, block.gap);
            gaps.entry(gap).or_default().push(block);
        }
        gaps
    }

    pub(super) fn transfers(self) -> Vec<Transfer> {
        self.blocks
            .into_iter()
            .map(|block| Transfer {
                paths: Paths {
                    from: block.from,
                    to: block.path,
                },
                source: block.source.into(),
                output: block.output.into(),
            })
            .collect()
    }
}

/// Reads the texts of several snapshots, each once.
pub(super) struct Files<'a, P> {
    pub(super) store: &'a Store<P>,
    pub(super) snapshots: Snapshots<'a, P>,
    pub(super) texts: HashMap<(TreeId, RepoPath), Option<Rc<Text>>>,
    /// Objects not stored yet.
    pub(super) made: HashMap<ObjectId, EncodedObject>,
}

impl<'a, P: Platform> Files<'a, P> {
    pub(super) fn new(store: &'a Store<P>) -> Self {
        Self {
            store,
            snapshots: Snapshots::new(store),
            texts: HashMap::new(),
            made: HashMap::new(),
        }
    }

    pub(super) fn include(&mut self, objects: &[EncodedObject]) -> Result<(), StoreError> {
        self.snapshots.include(objects)?;
        self.made
            .extend(objects.iter().map(|object| (object.id(), object.clone())));
        Ok(())
    }

    /// Returns the text at `path`, empty if nothing is there, or `None` for
    /// anything but a text file.
    pub(super) fn text(
        &mut self,
        tree: TreeId,
        path: &RepoPath,
    ) -> Result<Option<Rc<Text>>, StoreError> {
        let key = (tree, path.clone());
        if let Some(text) = self.texts.get(&key) {
            return Ok(text.clone());
        }
        let entry = self.snapshots.entry_at(tree, path)?;
        let text = self
            .store
            .text_inputs([entry], &self.made)?
            .map(|[bytes]| Rc::new(Text::parse(entry, bytes)));
        self.texts.insert(key, text.clone());
        Ok(text)
    }

    /// Locates `moves` between `base` and `tree`. Leaves out those that name
    /// lines either lacks and those that changed nothing.
    pub(super) fn side<'m>(
        &mut self,
        base: TreeId,
        tree: TreeId,
        moves: &'m Moves,
    ) -> Result<Side<'m>, StoreError> {
        let mut side = Side {
            base,
            tree,
            moves,
            blocks: Vec::new(),
            shifts: HashMap::new(),
        };
        for block in &moves.blocks {
            let Paths { from, to: path } = &block.paths;
            if let Some(source) = block.source.lines()
                && let Some(output) = block.output.lines()
                && let Some(to) = moves.origin(path)
                && self
                    .text(base, from)?
                    .is_some_and(|text| source.end <= text.len())
                && self
                    .text(tree, path)?
                    .is_some_and(|text| output.end <= text.len())
            {
                side.blocks.push(Block {
                    from: from.clone(),
                    source,
                    to: to.clone(),
                    gap: 0,
                    path: path.clone(),
                    output,
                });
            }
        }
        while self.locate(&mut side)? {}
        Ok(side)
    }

    /// Sets the gap in the base of each block of `side`. Then drops those that
    /// changed nothing, and lines at either end of a block that were already at
    /// its gap and not among those it moved unchanged. Returns whether it
    /// dropped any, which can change where the others are.
    fn locate(&mut self, side: &mut Side<'_>) -> Result<bool, StoreError> {
        side.shifts.clear();
        let mut gaps = HashMap::new();
        let mut trimmed = false;
        for i in 0..side.blocks.len() {
            let to = side.blocks[i].to.clone();
            if !gaps.contains_key(&to) {
                let shift = self.shift(side, &to)?;
                gaps.insert(to.clone(), shift.map(|shift| shift.inverse().gaps()));
            }
            if let Some(Some(gaps)) = gaps.get(&to) {
                let block = &mut side.blocks[i];
                let (before, added) = &gaps[block.output.start];
                let held = before.start..gaps[block.output.end].0.end;
                block.gap = if *added { held.end } else { held.start };
                if let Some(old) = self.text(side.base, &to)?
                    && let Some(new) = self.text(side.tree, &block.path)?
                {
                    let output = block.output.clone();
                    let mut lines = old.trim(held.clone(), &new, output.clone(), None);
                    if lines != output
                        && let Some(from) = self.text(side.base, &block.from)?
                    {
                        let own = Shift::within((&from, &block.source), (&new, &output));
                        let mut moved = own.lines.iter().enumerate().filter_map(|(at, line)| {
                            let (at, line) = (block.source.start + at, output.start + (*line)?);
                            let same = from.slice(at..at + 1) == new.slice(line..line + 1);
                            same.then_some(line)
                        });
                        if let Some(first) = moved.next() {
                            let kept = first..moved.next_back().unwrap_or(first) + 1;
                            lines = old.trim(held, &new, output, Some(kept));
                        }
                    }
                    trimmed |= lines != block.output;
                    block.output = lines;
                }
            }
        }
        let found = side.blocks.len();
        side.blocks
            .retain(|b| b.from != b.to || b.gap < b.source.start || b.gap > b.source.end);
        Ok(trimmed || side.blocks.len() < found)
    }

    /// Returns where the lines of the base's file at `path` are in the side's
    /// version, or `None` if the side deleted the file or either isn't text.
    pub(super) fn shift(
        &mut self,
        side: &mut Side<'_>,
        path: &RepoPath,
    ) -> Result<Option<Rc<Shift>>, StoreError> {
        if let Some(shift) = side.shifts.get(path) {
            return Ok(shift.clone());
        }
        let old = self.text(side.base, path)?;
        let new = match side.moves.name(path) {
            Some(name) => self.text(side.tree, name)?,
            None => None,
        };
        let shift = old
            .zip(new)
            .filter(|(old, new)| old.entry.is_none() || new.entry.is_some())
            .map(|(old, new)| {
                let cuts: Vec<_> = side
                    .blocks
                    .iter()
                    .filter(|b| b.from == *path)
                    .map(|b| b.source.clone())
                    .collect();
                let pastes: Vec<_> = side
                    .blocks
                    .iter()
                    .filter(|b| b.to == *path)
                    .map(|b| b.output.clone())
                    .collect();
                Rc::new(Shift::new(&old, &new, &cuts, &pastes))
            });
        side.shifts.insert(path.clone(), shift.clone());
        Ok(shift)
    }

    /// Matches a located block with its later version. Matches nothing if
    /// either isn't text.
    pub(super) fn within(
        &mut self,
        old: (TreeId, &RepoPath, &Range<usize>),
        new: (TreeId, &RepoPath, &Range<usize>),
    ) -> Result<Shift, StoreError> {
        let (before, after) = (self.text(old.0, old.1)?, self.text(new.0, new.1)?);
        Ok(before
            .zip(after)
            .map_or_else(Shift::default, |(before, after)| {
                Shift::within((&before, old.2), (&after, new.2))
            }))
    }
}
