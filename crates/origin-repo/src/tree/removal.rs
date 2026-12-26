//! Check recorded moves against competing deletions, including ambiguous matches.

use std::collections::{BTreeMap, HashMap};

use origin_shared::object::work::{Recipe, Step, Work};
use origin_shared::{RepoPath, Revision, RevisionId, TreeId};

use super::{FileChange, Platform, Snapshots, Store, StoreError, TreeEntry};

impl<P: Platform> Store<P> {
    /// Finds the predecessor whose snapshot supplied the plan input, following
    /// revisions that kept the same plan. Returns `None` if the chain breaks.
    ///
    /// # Errors
    ///
    /// Fails if a predecessor cannot be read.
    pub fn plan_input(
        &self,
        revision: &Revision,
        recipe: &Recipe,
    ) -> Result<Option<(RevisionId, Revision)>, StoreError> {
        let [mut parent] = revision.predecessors[..] else {
            return Ok(None);
        };
        loop {
            let prior = self.get(parent)?;
            if prior.snapshot == recipe.input {
                return Ok(Some((parent, prior)));
            }
            if !matches!(&prior.work, Work::Plan(plan)
                if plan.digest == recipe.digest && plan.input == recipe.input)
            {
                return Ok(None);
            }
            let [next] = prior.predecessors[..] else {
                return Ok(None);
            };
            parent = next;
        }
    }

    /// Returns the base entries of files edited before a move and then
    /// rebased, keyed by their current source paths. Pass the revision
    /// returned by [`Self::plan_input`] as `prior`.
    ///
    /// # Errors
    ///
    /// Fails if the original base or a required tree cannot be read.
    pub fn edited_sources(
        &self,
        prior: &Revision,
        revision: &Revision,
        recipe: &Recipe,
    ) -> Result<BTreeMap<RepoPath, TreeEntry>, StoreError> {
        let mut originals = BTreeMap::new();
        if prior.base == revision.base {
            return Ok(originals);
        }
        let paths: HashMap<_, _> = recipe
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Move(t) => Some((t.input_paths().from.clone(), t.paths.from.clone())),
                _ => None,
            })
            .collect();
        if !paths.is_empty() {
            for file in self.diff(self.base_snapshot(prior.base)?, recipe.input)? {
                if let Some(key) = paths.get(&file.path).cloned()
                    && let Some(entry) = file.old
                {
                    originals.insert(key, entry);
                }
            }
        }
        Ok(originals)
    }

    /// Returns differences from `base` to `recipe.input`, keyed by path.
    /// For each renamed source or destination of a move, compares its current
    /// path in `base` with its original path in `recipe.input`.
    ///
    /// # Errors
    ///
    /// Fails if a required tree cannot be read.
    pub fn transfer_inputs(
        &self,
        base: TreeId,
        recipe: &Recipe,
    ) -> Result<HashMap<RepoPath, FileChange>, StoreError> {
        let mut changes: HashMap<_, _> = self
            .diff(base, recipe.input)?
            .into_iter()
            .map(|c| (c.path.clone(), c))
            .collect();
        let mut snapshots = Snapshots::new(self);
        let visible = |path| self.read_access().is_none_or(|a| a.reads(path));
        for step in &recipe.steps {
            let Step::Move(t) = step else { continue };
            let Some(input) = &t.original else { continue };
            for (before, now) in [(&input.from, &t.paths.from), (&input.to, &t.paths.to)] {
                if before == now || !visible(now) {
                    continue;
                }
                let old = snapshots.entry_at(base, now)?.and_then(TreeEntry::file);
                if old.is_none()
                    && snapshots
                        .entry_at(recipe.input, now)?
                        .and_then(TreeEntry::file)
                        .is_none()
                {
                    continue;
                }
                let new = if visible(before) {
                    snapshots
                        .entry_at(recipe.input, before)?
                        .and_then(TreeEntry::file)
                } else {
                    None
                };
                changes.insert(
                    now.clone(),
                    FileChange {
                        path: now.clone(),
                        old,
                        new,
                    },
                );
            }
        }
        changes.retain(|_, file| file.old != file.new);
        Ok(changes)
    }
}
