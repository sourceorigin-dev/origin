//! Merging snapshots whose lines or file names moved.
//!
//! A recipe says which lines a change moved and where they ended up. To merge
//! two changes, each side's moves are applied to the other side and to the
//! common base first. All three snapshots then have one layout, so the ordinary
//! three-way merge compares each moved line with its own earlier version. A
//! move that has no single place on the other side is left out, and its
//! destination conflicts.

mod files;
mod follow;
mod landed;
mod layout;
mod text;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use origin_os::Platform;
use origin_shared::access::PathAccess;
use origin_shared::object::work::{Paths, Recipe, Step, Transfer, Work};
use origin_shared::{EncodedObject, ObjectId, RepoPath, Revision, TreeId};

use super::{FileChange, Snapshots};
use crate::conflict::Conflicts;
use crate::store::{Store, StoreError};

/// Files that changed path, by their old path and by their new one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Renames {
    to: BTreeMap<RepoPath, RepoPath>,
    from: BTreeMap<RepoPath, RepoPath>,
}

impl Renames {
    /// Adds a rename, forgetting earlier ones from or to the same paths.
    fn insert(&mut self, from: RepoPath, to: RepoPath) {
        if let Some(old) = self.to.remove(&from) {
            self.from.remove(&old);
        }
        if let Some(replaced) = self.from.insert(to.clone(), from.clone()) {
            self.to.remove(&replaced);
        }
        self.to.insert(from, to);
    }
}

/// The files renamed and the lines moved between two snapshots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Moves {
    renames: Renames,
    blocks: Vec<Transfer>,
}

impl From<&Recipe> for Moves {
    fn from(recipe: &Recipe) -> Self {
        let mut moves = Self::default();
        for step in &recipe.steps {
            match step {
                Step::Rename(p) | Step::WriteFrom(p) => {
                    moves.renames.insert(p.from.clone(), p.to.clone());
                }
                Step::Move(t) => moves.blocks.push(t.clone()),
                Step::Write(_) | Step::Delete(_) | Step::Resolve(_) => {}
            }
        }
        moves
    }
}

impl From<Transfer> for Moves {
    fn from(block: Transfer) -> Self {
        Self {
            blocks: vec![block],
            ..Self::default()
        }
    }
}

impl From<Paths> for Moves {
    fn from(paths: Paths) -> Self {
        let mut moves = Self::default();
        moves.renames.insert(paths.from, paths.to);
        moves
    }
}

impl Moves {
    /// Whether nothing moved.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.renames.to.is_empty() && self.blocks.is_empty()
    }

    /// Finds the files that `changes` moved to another path with the same
    /// content, even if their kind changed. A file counts if no other change
    /// has its content and its old path is gone or holds another file moved
    /// this way.
    #[must_use]
    pub fn renamed<'c>(changes: impl Iterator<Item = &'c FileChange>) -> Self {
        let mut contents: HashMap<ObjectId, [Vec<&FileChange>; 2]> = HashMap::new();
        for change in changes {
            for (side, entry) in [change.old, change.new].into_iter().enumerate() {
                if let Some(entry) = entry.filter(|e| !e.kind.is_tree())
                    && change.old.map(|e| e.id) != change.new.map(|e| e.id)
                {
                    contents.entry(entry.id).or_default()[side].push(change);
                }
            }
        }
        let mut found: BTreeMap<_, _> = contents
            .values()
            .filter_map(|[old, new]| match (&old[..], &new[..]) {
                ([from], [to]) => Some((&from.path, (from.new.is_none(), &to.path))),
                _ => None,
            })
            .collect();
        let mut filled: BTreeSet<_> = found.values().map(|(_, to)| *to).collect();
        for change in contents.values().flat_map(|[old, _]| old) {
            let mut path = &change.path;
            while let Some(&(gone, to)) = found.get(path)
                && !gone
                && !filled.contains(path)
            {
                found.remove(path);
                filled.remove(to);
                path = to;
            }
        }
        let mut moves = Self::default();
        for (from, (_, to)) in found {
            moves.renames.insert(from.clone(), to.clone());
        }
        moves
    }

    /// Adds what `other` moved between the same snapshots.
    fn with(mut self, other: Self) -> Self {
        for (from, to) in other.renames.to {
            self.renames.insert(from, to);
        }
        self.blocks.extend(other.blocks);
        self
    }

    /// Extends each block to the marked `conflicts` it overlaps.
    #[must_use]
    pub fn widened(mut self, conflicts: &Conflicts) -> Self {
        for block in &mut self.blocks {
            let hunks = conflicts.at(&block.paths.to).iter();
            for marked in hunks.filter_map(|hunk| hunk.marked) {
                let start = marked.start.saturating_sub(1);
                let marked = start..start.saturating_add(marked.count);
                if let Some(output) = block.output.lines()
                    && marked.start < output.end
                    && output.start < marked.end
                {
                    let lines = output.start.min(marked.start)..output.end.max(marked.end);
                    block.output = lines.into();
                }
            }
        }
        self
    }

    /// Returns the moves that undo these.
    #[must_use]
    pub fn inverse(self) -> Self {
        Self {
            renames: Renames {
                to: self.renames.from,
                from: self.renames.to,
            },
            blocks: self
                .blocks
                .into_iter()
                .map(|t| Transfer {
                    paths: Paths {
                        from: t.paths.to,
                        to: t.paths.from,
                    },
                    source: t.output,
                    output: t.source,
                })
                .collect(),
        }
    }

    /// Returns a path these moves name that `paths` doesn't let the caller
    /// write, unless `earlier` has the move too. If the caller may write its
    /// destination, that can differ and fewer lines can move.
    pub(crate) fn forbidden(&self, earlier: &Self, paths: &PathAccess) -> Option<RepoPath> {
        self.ends().find_map(|ends| {
            let (path, _) = ends.iter().find(|(path, _)| !paths.writes(path))?;
            let [(from, lines), (to, _)] = &ends;
            let kept = earlier.ends().any(|earlier| {
                let [(old, all), (old_to, _)] = &earlier;
                let narrowed = from == old && all.start <= lines.start && lines.end <= all.end;
                ends == earlier || narrowed && paths.writes(to) && paths.writes(old_to)
            });
            (!kept).then(|| (*path).clone())
        })
    }

    /// The source and destination of each move, with their lines.
    fn ends(&self) -> impl Iterator<Item = [(&RepoPath, Range<usize>); 2]> {
        let files = self.renames.to.iter();
        let files = files.map(|(from, to)| [from, to].map(|path| (path, 0..usize::MAX)));
        let blocks = self.blocks.iter().filter_map(|block| {
            let Paths { from, to } = &block.paths;
            Some([(from, block.source.lines()?), (to, block.output.lines()?)])
        });
        files.chain(blocks)
    }

    /// Where the file at `path` went, or `None` if another took its place.
    fn name<'p>(&'p self, path: &'p RepoPath) -> Option<&'p RepoPath> {
        let stayed = || (!self.renames.from.contains_key(path)).then_some(path);
        self.renames.to.get(path).or_else(stayed)
    }

    /// Where the file now at `path` was, or `None` if the one that was there
    /// went elsewhere and no other took its place.
    fn origin<'p>(&'p self, path: &'p RepoPath) -> Option<&'p RepoPath> {
        let stayed = || (!self.renames.to.contains_key(path)).then_some(path);
        self.renames.from.get(path).or_else(stayed)
    }
}

impl<P: Platform> Store<P> {
    fn reads_moves(&self) -> bool {
        self.read_access().is_none_or(PathAccess::reads_all)
    }

    /// Returns what `revision` moved since `base`, its base's snapshot. Empty
    /// if it recorded no moves, its recipe starts from another snapshot or this
    /// repository withholds paths.
    #[must_use]
    pub fn moves_of(&self, revision: &Revision, base: TreeId) -> Moves {
        match &revision.work {
            Work::Plan(recipe) if recipe.input == base && self.reads_moves() => {
                Moves::from(&**recipe)
            }
            _ => Moves::default(),
        }
    }

    /// Returns the recipe from `input` to `output`, named by `digest`: `moves`,
    /// then a write or delete for each changed file they don't touch. `made`
    /// holds the objects of `output` not stored yet.
    ///
    /// # Errors
    ///
    /// Fails if a tree that differs cannot be read.
    pub fn recipe(
        &self,
        [input, output]: [TreeId; 2],
        made: &[EncodedObject],
        moves: &Moves,
        digest: origin_shared::Digest,
    ) -> Result<Recipe, StoreError> {
        let mut snapshots = Snapshots::new(self);
        snapshots.include(made)?;
        let mut steps = Vec::new();
        let mut covered = BTreeSet::new();
        for (from, to) in &moves.renames.to {
            let paths = Paths {
                from: from.clone(),
                to: to.clone(),
            };
            let same = snapshots.entry_at(input, from)? == snapshots.entry_at(output, to)?;
            steps.push(if same {
                Step::Rename(paths)
            } else {
                Step::WriteFrom(paths)
            });
            covered.extend([from, to]);
        }
        for block in &moves.blocks {
            covered.extend([&block.paths.from, &block.paths.to]);
            steps.push(Step::Move(block.clone()));
        }
        for change in snapshots.diff_at(&RepoPath::root(), Some(input), Some(output))? {
            if !covered.contains(&change.path) {
                steps.push(Step::change(change.path, change.new));
            }
        }
        Ok(Recipe {
            input,
            digest,
            steps,
        })
    }
}

#[cfg(test)]
mod tests;
