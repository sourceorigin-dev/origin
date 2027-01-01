//! Giving the three snapshots of a merge one layout, then merging them.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::mem;
use std::ops::Range;

use origin_os::Platform;
use origin_shared::object::work::{Paths, Transfer};
use origin_shared::{EncodedObject, EntryKind, RepoPath, Tree, TreeEntry, TreeId};

use super::Moves;
use super::files::{Block, Files, Side};
use super::text::{Paste, Patch, Shift};
use crate::conflict::Conflicted;
use crate::store::{Store, StoreError};
use crate::tree::{Merge, OnConflict, Snapshots};

/// A block of one side found in the other side's snapshot.
struct Placed {
    /// The index in [`Side::blocks`].
    block: usize,
    lines: Range<usize>,
    /// The first of its lines in the patched snapshot, if it was applied.
    start: Option<usize>,
}

/// How the three snapshots of a merge are changed to share one layout.
struct Layout {
    trees: [TreeId; 3],
    /// What to patch in each snapshot, at its own paths.
    patches: [BTreeMap<RepoPath, Patch>; 3],
    /// What to rename in each snapshot, after patching.
    renames: [BTreeMap<RepoPath, RepoPath>; 3],
    /// The destinations of the moves left out.
    disputed: BTreeSet<RepoPath>,
    /// The files with conflicts. Moves from or to them are kept, not applied.
    marked: BTreeSet<RepoPath>,
    /// The renames of each side that were kept.
    kept: [BTreeMap<RepoPath, RepoPath>; 2],
    /// Which blocks of each side were applied to the other or kept.
    placed: [Vec<Placed>; 2],
    /// Every path [`Layout::build`] changed.
    changed: BTreeSet<RepoPath>,
}

impl Layout {
    fn new<P: Platform>(
        files: &mut Files<'_, P>,
        sides: &mut [Side<'_>; 2],
        marked: BTreeSet<RepoPath>,
    ) -> Result<Self, StoreError> {
        let mut layout = Self {
            trees: [sides[0].base, sides[0].tree, sides[1].tree],
            patches: Default::default(),
            renames: Default::default(),
            disputed: BTreeSet::new(),
            marked,
            kept: Default::default(),
            placed: Default::default(),
            changed: BTreeSet::new(),
        };
        let mut next: Vec<_> = layout.marked.iter().cloned().collect();
        while let Some(path) = next.pop() {
            for renames in sides.iter().map(|side| &side.moves.renames) {
                let ends = [renames.to.get(&path), renames.from.get(&path)];
                for end in ends.into_iter().flatten() {
                    if layout.marked.insert(end.clone()) {
                        next.push(end.clone());
                    }
                }
            }
        }
        for i in 0..2 {
            layout.rename(files, sides, i)?;
        }
        for i in 0..2 {
            layout.place(files, sides, i)?;
        }
        Ok(layout)
    }

    /// Adds the renames of `sides[i]` to make in the base and the other side,
    /// leaving out those of a file the base doesn't know.
    /// Disputes those whose file the other side deleted or renamed elsewhere,
    /// or whose new path it uses. Those of files with conflicts are disputed if
    /// the other side changed either path.
    fn rename<P: Platform>(
        &mut self,
        files: &mut Files<'_, P>,
        sides: &[Side<'_>; 2],
        i: usize,
    ) -> Result<(), StoreError> {
        let (own, other) = (&sides[i], &sides[1 - i]);
        let mut names = BTreeMap::new();
        for (from, to) in &own.moves.renames.to {
            let mut entry = |tree, path| files.snapshots.entry_at(tree, path);
            let old =
                entry(own.base, from)?.filter(|e| !e.kind.is_tree() && *e != Store::<P>::UNKNOWN);
            let new = entry(own.tree, to)?.filter(|e| !e.kind.is_tree());
            if old.is_none() || new.is_none() {
                continue;
            }
            let there = entry(other.tree, to)?;
            let gone = there.is_none()
                && [own, other]
                    .iter()
                    .any(|side| side.moves.renames.to.contains_key(to));
            let taken =
                there != entry(own.base, to)? && !gone || other.moves.renames.from.contains_key(to);
            let kept = other.moves.name(from) == Some(from) && entry(other.tree, from)?.is_some();
            let same = other.moves.renames.to.get(from) == Some(to);
            if self.marked.contains(to) {
                let changed = entry(other.tree, from)? != old || there != entry(own.base, to)?;
                if changed && !same {
                    self.disputed.insert(to.clone());
                }
                if kept {
                    self.kept[i].insert(from.clone(), to.clone());
                }
            } else if same {
                self.renames[0].insert(from.clone(), to.clone());
            } else if !kept {
                self.disputed.insert(to.clone());
            } else {
                names.insert(from.clone(), (to.clone(), taken));
            }
        }
        let sources: BTreeMap<_, _> = names
            .iter()
            .map(|(a, (b, _))| (b.clone(), a.clone()))
            .collect();
        for to in sources.keys() {
            let mut path = to;
            while let Some(from) = sources.get(path)
                && names.get(from).is_some_and(|(_, taken)| *taken)
                && !names.contains_key(path)
            {
                names.remove(from);
                self.disputed.insert(path.clone());
                self.kept[i].insert(from.clone(), path.clone());
                path = from;
            }
        }
        for (from, (to, _)) in names {
            self.renames[0].insert(from.clone(), to.clone());
            self.renames[2 - i].insert(from, to);
        }
        Ok(())
    }

    /// Adds the patches that move the blocks of `sides[i]` in the base and the
    /// other side. Disputes those with no single place there and those that
    /// compete with a move of the other side. Those of files with conflicts are
    /// disputed if the other side changed their lines, or the file if they
    /// stay in it.
    fn place<P: Platform>(
        &mut self,
        files: &mut Files<'_, P>,
        sides: &mut [Side<'_>; 2],
        i: usize,
    ) -> Result<(), StoreError> {
        let [first, second] = sides;
        let (own, other) = if i == 0 {
            (first, second)
        } else {
            (second, first)
        };
        let source = |block: &Block| (block.from.clone(), block.source.clone());
        let mine = own.gaps();
        let taken = other.gaps().into_iter().map(|(gap, theirs)| {
            let theirs = theirs.into_iter().map(source);
            let mine = mine
                .get(&gap)
                .into_iter()
                .flatten()
                .map(|block| source(block));
            (gap, theirs.eq(mine))
        });
        let taken: HashMap<_, _> = taken.collect();
        let rivals = own.blocks.iter().map(|block| {
            let overlaps = |peer: &Block| {
                peer.from == block.from
                    && peer.source.start < block.source.end
                    && block.source.start < peer.source.end
            };
            let taken = taken.get(&(&block.to, block.gap)).copied();
            taken.or_else(|| other.blocks.iter().any(overlaps).then_some(false))
        });
        let rivals: Vec<_> = rivals.collect();
        for ((index, block), same) in own.blocks.iter().enumerate().zip(rivals) {
            let shared = same == Some(true);
            if shared && i == 1 {
                continue;
            }
            let (mut span, mut gap) = (None, None);
            if !shared {
                let from = files.shift(other, &block.from)?;
                let to = files.shift(other, &block.to)?.filter(|_| same.is_none());
                span = from.and_then(|shift| shift.whole(&block.source));
                gap = to.and_then(|shift| shift.gap(block.gap));
            }
            let marked = self.marked.contains(&block.from) || self.marked.contains(&block.path);
            let intact = if !marked {
                true
            } else if shared {
                let there = files
                    .snapshots
                    .entry_at(other.tree, other.name(&block.to))?;
                there == files.snapshots.entry_at(own.tree, &block.path)?
            } else if block.from == block.to {
                let there = files
                    .snapshots
                    .entry_at(other.tree, other.name(&block.from))?;
                there == files.snapshots.entry_at(own.base, &block.from)?
            } else {
                let old = files.text(own.base, &block.from)?;
                let texts = old.zip(files.text(other.tree, other.name(&block.from))?);
                texts.zip(span.clone()).is_some_and(|((old, new), span)| {
                    old.slice(block.source.clone()) == new.slice(span)
                })
            };
            let place = span.clone().zip(gap);
            if !intact || !shared && place.is_none() {
                self.disputed.insert(self.destination(block).clone());
            }
            self.placed[i].extend(span.map(|lines| Placed {
                block: index,
                lines,
                start: None,
            }));
            if marked || !shared && place.is_none() {
                continue;
            }
            let base = (own.base, block.source.clone(), block.gap);
            let mut targets = vec![(0, base, [&block.from, &block.to])];
            if let Some((span, gap)) = place {
                let names = [&block.from, &block.to].map(|path| other.name(path));
                targets.push((2 - i, (other.tree, span, gap), names));
            }
            let kind = files
                .text(own.tree, &block.path)?
                .and_then(|text| text.entry)
                .filter(|_| !shared)
                .map_or(EntryKind::File, |entry| entry.kind);
            for (at, (tree, lines, gap), [from, to]) in targets {
                let Some(text) = files.text(tree, from)? else {
                    continue;
                };
                let paste = Paste {
                    at: [gap, block.gap, block.output.start],
                    bytes: text.slice(lines.clone()).to_vec(),
                    kind,
                    placed: self.placed[i].len().saturating_sub(1),
                    start: 0,
                };
                let patches = &mut self.patches[at];
                patches.entry(from.clone()).or_default().cuts.push(lines);
                patches.entry(to.clone()).or_default().pastes.push(paste);
            }
        }
        Ok(())
    }

    /// Returns where the merge puts the lines `block` moved.
    fn destination<'a>(&'a self, block: &'a Block) -> &'a RepoPath {
        self.renames[0].get(&block.to).unwrap_or(&block.path)
    }

    /// Returns what `sides[i]` moved between the other side's snapshot, which
    /// is `patched` once its moves are applied, and `merged`.
    fn moved<P: Platform>(
        &self,
        files: &mut Files<'_, P>,
        sides: &[Side<'_>; 2],
        i: usize,
        [patched, merged]: [TreeId; 2],
    ) -> Result<Moves, StoreError> {
        let (own, other) = (&sides[i], &sides[1 - i]);
        let mut moves = Moves::default();
        for (from, to) in self.renames[2 - i].iter().chain(&self.kept[i]) {
            if files.snapshots.entry_at(merged, to)?.is_some() {
                moves.renames.insert(from.clone(), to.clone());
            }
        }
        let mut shifts = HashMap::new();
        for Placed {
            block,
            lines,
            start,
        } in &self.placed[i]
        {
            let block = &own.blocks[*block];
            let to = self.destination(block);
            let [mine, theirs] = match shifts.entry(&block.path) {
                Entry::Occupied(shifts) => shifts.into_mut(),
                Entry::Vacant(vacant) => {
                    let new = files.text(merged, to)?;
                    let mut shift = |tree, path| {
                        let texts = files.text(tree, path)?.zip(new.clone());
                        Ok::<_, StoreError>(texts.map_or_else(Shift::default, |(old, new)| {
                            Shift::new(&old, &new, &[], &[])
                        }))
                    };
                    vacant.insert([shift(own.tree, &block.path)?, shift(patched, to)?])
                }
            };
            let output = match *start {
                Some(start) => {
                    let pasted = start..start + lines.len();
                    Shift::either([(mine, &block.output), (theirs, &pasted)])
                }
                None => mine.span(&block.output),
            };
            if let Some(output) = output {
                moves.blocks.push(Transfer {
                    paths: Paths {
                        from: other.name(&block.from).clone(),
                        to: to.clone(),
                    },
                    source: lines.clone().into(),
                    output: output.into(),
                });
            }
        }
        Ok(moves)
    }

    /// Makes the changed snapshots and returns their ids, or the changed paths
    /// that would be both a file and a directory.
    fn build<P: Platform>(
        &mut self,
        files: &mut Files<'_, P>,
    ) -> Result<Result<[TreeId; 3], BTreeSet<RepoPath>>, StoreError> {
        let mut trees = self.trees;
        for (i, tree) in trees.iter_mut().enumerate() {
            let mut edits = BTreeMap::new();
            for (path, mut patch) in mem::take(&mut self.patches[i]) {
                let Some(text) = files.text(*tree, &path)? else {
                    continue;
                };
                let blob = EncodedObject::blob(&text.patched(&mut patch));
                if let Some(placed) = 2_usize.checked_sub(i).filter(|_| i > 0) {
                    for paste in &patch.pastes {
                        self.placed[placed][paste.placed].start = Some(paste.start);
                    }
                }
                let kind = match (text.entry, patch.pastes.first()) {
                    (Some(entry), _) => entry.kind,
                    (None, Some(paste)) => paste.kind,
                    (None, None) => continue,
                };
                let id = blob.id();
                files.made.insert(id, blob);
                edits.insert(path, Some(TreeEntry { kind, id }));
            }
            let mut renamed = Vec::new();
            for (from, to) in &self.renames[i] {
                let entry = match edits.insert(from.clone(), None) {
                    Some(entry) => entry,
                    None => files.snapshots.entry_at(*tree, from)?,
                };
                renamed.push((to.clone(), entry));
            }
            edits.extend(renamed);
            if edits.is_empty() {
                continue;
            }
            self.changed.extend(edits.keys().cloned());
            let Some(merge) = Merge::clean(*tree).finish(files.store, edits.clone())? else {
                let mut collide = BTreeSet::new();
                for path in edits.keys() {
                    let mut entry = |path: &RepoPath| files.snapshots.entry_at(*tree, path);
                    let mut inside = false;
                    for above in path.ancestors().skip(1) {
                        inside |= edits.contains_key(&above)
                            || entry(&above)?.is_some_and(|e| !e.kind.is_tree());
                    }
                    if inside || entry(path)?.is_some_and(|e| e.kind.is_tree()) {
                        collide.insert(path.clone());
                    }
                }
                return Ok(Err(collide));
            };
            files.include(&merge.objects)?;
            *tree = merge.tree;
        }
        Ok(Ok(trees))
    }
}

impl Merge {
    /// Makes each of `paths` conflict as a whole file.
    fn dispute<P: Platform>(
        &mut self,
        store: &Store<P>,
        paths: BTreeSet<RepoPath>,
    ) -> Result<(), StoreError> {
        let mut snapshots = Snapshots::new(store);
        snapshots.include(&self.objects)?;
        self.conflicts.forget_lines(&paths);
        let known = self.conflicts.paths();
        for path in paths {
            if !known.contains(&path) {
                let written = snapshots.entry_at(self.tree, &path)?.map(|entry| entry.id);
                self.conflicts.push_unsorted(Conflicted {
                    path,
                    written,
                    hunks: Vec::new(),
                });
            }
        }
        self.conflicts.sort_paths();
        Ok(())
    }

    /// Keeps the objects the merged snapshot holds, including those made for
    /// its inputs.
    fn keep_reachable(&mut self) -> Result<(), StoreError> {
        let mut made = mem::take(&mut self.inputs);
        made.extend(self.objects.drain(..).map(|object| (object.id(), object)));
        let mut next = vec![(self.tree.into(), true)];
        while let Some((id, is_tree)) = next.pop() {
            let Some(object) = made.remove(&id) else {
                continue;
            };
            if is_tree {
                let tree: Tree = object
                    .decode_as()
                    .map_err(|source| StoreError::Decode { id, source })?;
                next.extend(tree.iter().map(|(_, e)| (e.id, e.kind.is_tree())));
            }
            self.objects.push(object);
        }
        self.objects.sort_unstable_by_key(EncodedObject::id);
        Ok(())
    }
}

impl<P: Platform> Store<P> {
    /// Merges `ours` and `theirs` against `base`, with `moves` holding what
    /// each moved since. A line edited on one side and moved on the other ends
    /// up edited at its destination. A move with no single place on the other
    /// side is left out and its destination conflicts. A move from or to a file
    /// with conflicts in `mode` is kept, but no edit follows it: its
    /// destination conflicts if the other side changed what it moved. Ignores
    /// `moves` without a base or if this repository withholds paths.
    ///
    /// # Errors
    ///
    /// Fails if a tree or blob cannot be read or decoded.
    pub fn merge_moved(
        &self,
        base: Option<TreeId>,
        [ours, theirs]: [TreeId; 2],
        moves: [&Moves; 2],
        mode: OnConflict<'_>,
    ) -> Result<Merge, StoreError> {
        let Some(base) = base.filter(|_| self.reads_moves()) else {
            return self.merge_with(base, ours, theirs, mode, HashMap::new());
        };
        if moves.iter().all(|moves| moves.is_empty()) {
            return self.merge_with(Some(base), ours, theirs, mode, HashMap::new());
        }
        if ours == base || theirs == base {
            let mut merge = self.merge_with(Some(base), ours, theirs, mode, HashMap::new())?;
            let changed = usize::from(ours == base);
            merge.moves[changed] = moves[changed].clone();
            return Ok(merge);
        }
        let mut files = Files::new(self);
        let mut sides = [
            files.side(base, ours, moves[0])?,
            files.side(base, theirs, moves[1])?,
        ];
        let mut unmoved = match mode {
            OnConflict::Mark(_, sides) => sides.iter().flat_map(|side| side.paths()).collect(),
            _ => BTreeSet::new(),
        };
        let (layout, [from, left, right]) = loop {
            let mut layout = Layout::new(&mut files, &mut sides, unmoved.clone())?;
            match layout.build(&mut files)? {
                Ok(trees) => break (layout, trees),
                Err(paths) => unmoved.extend(paths),
            }
        };
        let mut merge = self.merge_with(Some(from), left, right, mode, files.made.clone())?;
        merge.keep_reachable()?;
        if !matches!(mode, OnConflict::Mark(..)) {
            merge.conflicts.forget_lines(&layout.changed);
        }
        files.include(&merge.objects)?;
        for (i, patched) in [right, left].into_iter().enumerate() {
            let trees = [patched, merge.tree];
            let moves = layout.moved(&mut files, &sides, i, trees)?;
            merge.moves[i] = moves.widened(&merge.conflicts);
        }
        merge.dispute(self, layout.disputed)?;
        Ok(merge)
    }
}
