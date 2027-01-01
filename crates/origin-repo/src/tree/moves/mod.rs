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
use std::mem;
use std::ops::Range;

use origin_os::Platform;
use origin_shared::access::PathAccess;
use origin_shared::object::work::{Paths, Recipe, Span, Step, Transfer, Work};
use origin_shared::{
    Digest, EncodedObject, ObjectId, ObjectKind, RecipeId, Record, RepoPath, Revision, TreeId,
};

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

    /// Adds what `other` moved between the same snapshots. Joins blocks that share
    /// lines and go to the same place, and keeps both if they go to different
    /// places. Replaces renames from or to the same paths. [`Moves::disputed`]
    /// returns the files where the two disagree.
    #[must_use]
    pub fn with(mut self, other: Self) -> Self {
        for (from, to) in other.renames.to {
            self.renames.insert(from, to);
        }
        for mut block in other.blocks {
            let mut known = None;
            while known != Some(self.blocks.len()) {
                known = Some(self.blocks.len());
                self.blocks.retain(|own| {
                    let lines = Self::joined(own, &block);
                    if let Some([source, output]) = lines {
                        (block.source, block.output) = (source, output);
                    }
                    lines.is_none()
                });
            }
            self.blocks.push(block);
        }
        self
    }

    /// Returns the files that these moves and `other`, between the same snapshots,
    /// take to different places, whole or in part, and those that they rename to one
    /// path from different ones. A block inside one of the
    /// other side isn't disputed if that side also takes its lines to the same
    /// place.
    pub fn disputed<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a RepoPath> {
        let renames = other.renames.to.iter().flat_map(|(from, to)| {
            let elsewhere = self.renames.to.get(from).filter(|own| *own != to);
            let replaced = self.renames.from.get(to).filter(|own| *own != from);
            let own = elsewhere.or(replaced).map(|_| from);
            own.into_iter().chain(replaced)
        });
        let holds = |moves: &Self, inner: &Transfer| {
            let mut joined = moves
                .blocks
                .iter()
                .map(|own| (own, Self::joined(own, inner)));
            joined.any(|(own, lines)| lines.is_some_and(|[source, _]| source == own.source))
        };
        let blocks = self.blocks.iter().filter(move |own| {
            other.blocks.iter().any(|block| {
                let shared = Self::union(own.source, block.source);
                let shared = shared.filter(|_| own.paths.from == block.paths.from);
                shared.is_some_and(|lines| {
                    Self::joined(own, block).is_none()
                        && !(lines == own.source && holds(self, block))
                        && !(lines == block.source && holds(other, own))
                })
            })
        });
        renames.chain(blocks.map(|block| &block.paths.from))
    }

    /// Returns the source and output of both blocks together if they share lines
    /// and go to the same place.
    fn joined(a: &Transfer, b: &Transfer) -> Option<[Span; 2]> {
        let source = Self::union(a.source, b.source).filter(|_| a.paths == b.paths)?;
        Some([source, Self::union(a.output, b.output)?])
    }

    /// Returns the lines of both spans if they share any.
    fn union(a: Span, b: Span) -> Option<Span> {
        let (a, b) = (a.lines()?, b.lines()?);
        let lines = a.start.min(b.start)..a.end.max(b.end);
        (a.start < b.end && b.start < a.end).then(|| lines.into())
    }

    /// Returns the recipe of these moves alone, from `input`, named by `digest`.
    #[must_use]
    pub fn recipe(&self, input: TreeId, digest: Digest) -> Recipe {
        let renames = self.renames.to.iter().map(|(from, to)| {
            let (from, to) = (from.clone(), to.clone());
            Step::WriteFrom(Paths { from, to })
        });
        let blocks = self.blocks.iter().cloned().map(Step::Move);
        Recipe {
            input,
            digest,
            steps: renames.chain(blocks).collect(),
        }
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

    /// Returns these moves without the renames that `before`, their first step, has
    /// too, and without those to a path that `known` renames a file to.
    #[must_use]
    pub fn unexplained(mut self, before: &Self, known: &Self) -> Self {
        for (from, to) in mem::take(&mut self.renames).to {
            let first = before.renames.to.get(&from) == Some(&to);
            if !first && !known.renames.from.contains_key(&to) {
                self.renames.insert(from, to);
            }
        }
        self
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

    /// Returns `moves` from `base`, a merge of merge bases, without the renames of
    /// files `base` doesn't know.
    ///
    /// # Errors
    ///
    /// Fails if a tree cannot be read.
    pub fn known_moves(&self, base: TreeId, mut moves: Moves) -> Result<Moves, StoreError> {
        let mut snapshots = Snapshots::new(self);
        for (from, to) in mem::take(&mut moves.renames).to {
            if !snapshots.unknown(base, &from)? {
                moves.renames.insert(from, to);
            }
        }
        Ok(moves)
    }

    /// Returns `base`, a merge of merge bases, with an unknown entry at each of
    /// `disputed` and at each path that `undone`, from `base` to the bases it merges,
    /// and `steps`, from those on, moved unknown content to. Content is unknown if
    /// its file is unknown in `base` or marked by this call. Leaves out files that
    /// `undone` renames to a path `base` has. Writes the trees it makes.
    ///
    /// # Errors
    ///
    /// Fails if a tree cannot be read or written.
    pub fn forget_moved(
        &self,
        base: TreeId,
        mut disputed: BTreeSet<RepoPath>,
        [undone, steps]: [&[Moves]; 2],
    ) -> Result<TreeId, StoreError> {
        let mut snapshots = Snapshots::new(self);
        let mut ends = Vec::new();
        for (from, to) in undone.iter().flat_map(|moves| &moves.renames.to) {
            if snapshots.entry_at(base, to)?.is_none() {
                ends.push((from, to));
            }
        }
        ends.extend(steps.iter().flat_map(|moves| &moves.renames.to));
        let blocks = undone.iter().chain(steps).flat_map(|moves| &moves.blocks);
        ends.extend(blocks.map(|block| (&block.paths.from, &block.paths.to)));
        let mut known = None;
        while known != Some(disputed.len()) {
            known = Some(disputed.len());
            for (from, to) in &ends {
                if from.ancestors().any(|path| disputed.contains(&path))
                    || snapshots.unknown(base, from)?
                {
                    disputed.insert((*to).clone());
                }
            }
        }
        if disputed.is_empty() {
            return Ok(base);
        }
        self.forget(base, &disputed.into_iter().collect::<Vec<_>>())
    }

    /// Returns the operations recorded with `revision`, if any. `None` too if the
    /// store lacks them, as a remote withholds those that name a path the user
    /// can't read.
    ///
    /// # Errors
    ///
    /// Fails if they cannot be read.
    pub fn recipe_of(&self, revision: &Revision) -> Result<Option<Recipe>, StoreError> {
        match revision.work {
            Work::Plan(id) => Ok(self.try_recipe(id)?.map(|(_, recipe)| recipe)),
            Work::Snapshot => Ok(None),
        }
    }

    /// Returns the recipe `id`, encoded and decoded, or `None` if the store has no
    /// recipe by that ID.
    ///
    /// # Errors
    ///
    /// Fails if it cannot be read.
    pub fn try_recipe(&self, id: RecipeId) -> Result<Option<(EncodedObject, Recipe)>, StoreError> {
        let object = self.try_read(id.into())?;
        let Some(object) = object.filter(|object| object.kind() == Ok(ObjectKind::Recipe)) else {
            return Ok(None);
        };
        let recipe = object.decode_as().map_err(|source| StoreError::Decode {
            id: id.into(),
            source,
        })?;
        Ok(Some((object, recipe)))
    }

    /// Returns the work of `revision` for a later revision with the same files and
    /// base: [`Work::Snapshot`] if the store lacks its recipe.
    ///
    /// # Errors
    ///
    /// Fails if its recipe cannot be read.
    pub fn work_of(&self, revision: &Revision) -> Result<Work, StoreError> {
        let recipe = self.recipe_of(revision)?;
        Ok(recipe.map_or(Work::Snapshot, |_| revision.work))
    }

    /// Returns what `revision` moved since `base`, its base's snapshot. Empty
    /// if it recorded no moves, the store lacks its recipe, its recipe starts
    /// from another snapshot or this repository withholds paths.
    ///
    /// # Errors
    ///
    /// Fails if its recipe cannot be read.
    pub fn moves_of(&self, revision: &Revision, base: TreeId) -> Result<Moves, StoreError> {
        if !self.reads_moves() {
            return Ok(Moves::default());
        }
        let recipe = self.recipe_of(revision)?;
        let recipe = recipe.filter(|recipe| recipe.input == base);
        Ok(recipe.as_ref().map_or_default(Moves::from))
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
        digest: Digest,
    ) -> Result<Recipe, StoreError> {
        let mut snapshots = Snapshots::new(self);
        snapshots.include(made)?;
        let mut recipe = moves.recipe(input, digest);
        for step in &mut recipe.steps {
            if let Step::WriteFrom(paths) = step
                && snapshots.entry_at(input, &paths.from)?
                    == snapshots.entry_at(output, &paths.to)?
            {
                *step = Step::Rename(paths.clone());
            }
        }
        let covered: BTreeSet<_> = moves.ends().flatten().map(|(path, _)| path).collect();
        for change in snapshots.diff_at(&RepoPath::root(), Some(input), Some(output))? {
            if !covered.contains(&change.path) {
                recipe.steps.push(Step::change(change.path, change.new));
            }
        }
        Ok(recipe)
    }

    /// Returns a revision's work: the recipe [`Store::recipe`] returns for the
    /// same arguments, which it writes, or [`Work::Snapshot`] if `moves` is empty.
    ///
    /// # Errors
    ///
    /// Fails if a tree that differs cannot be read, or the recipe written.
    pub fn work(
        &self,
        trees: [TreeId; 2],
        made: &[EncodedObject],
        moves: &Moves,
        digest: Digest,
    ) -> Result<Work, StoreError> {
        if moves.is_empty() {
            return Ok(Work::Snapshot);
        }
        let recipe = self.recipe(trees, made, moves, digest)?.encode();
        let id = recipe.id().into();
        self.write_all(&[recipe])?;
        Ok(Work::Plan(id))
    }
}

#[cfg(test)]
mod tests;
