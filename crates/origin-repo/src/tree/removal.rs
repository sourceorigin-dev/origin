//! Check recorded moves against competing deletions, including ambiguous matches.

use std::collections::{BTreeMap, HashMap, HashSet};

use origin_shared::object::work::{Recipe, Step, Work};
use origin_shared::{Digest, RepoPath, Revision, RevisionId, TreeId};

use super::{FileChange, Platform, Store, StoreError, TreeEntry};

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
    ) -> Result<BTreeMap<Digest, TreeEntry>, StoreError> {
        let mut originals = BTreeMap::new();
        if prior.base == revision.base {
            return Ok(originals);
        }
        let paths: HashMap<_, _> = recipe
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Move(t) => Some((t.original.as_ref().unwrap_or(&t.paths).from, t.paths.from)),
                _ => None,
            })
            .collect();
        if !paths.is_empty() {
            for file in self.diff(self.base_snapshot(prior.base)?, recipe.input)? {
                if let Some(&key) = paths.get(&Recipe::key(&file.path))
                    && let Some(entry) = file.old
                {
                    originals.insert(key, entry);
                }
            }
        }
        Ok(originals)
    }

    /// Returns differences from `base` to `recipe.input`, keyed by path digest.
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
    ) -> Result<HashMap<Digest, FileChange>, StoreError> {
        let mut changes: HashMap<_, _> = self
            .diff(base, recipe.input)?
            .into_iter()
            .map(|c| (Recipe::key(&c.path), c))
            .collect();
        let mut renamed = Vec::new();
        for step in &recipe.steps {
            if let Step::Move(t) = step
                && let Some(input) = &t.original
            {
                for (before, now) in [(input.from, t.paths.from), (input.to, t.paths.to)] {
                    if before != now {
                        renamed.push((before, now));
                    }
                }
            }
        }
        if renamed.is_empty() {
            return Ok(changes);
        }
        let missing: HashSet<_> = renamed
            .iter()
            .flat_map(|&(before, now)| [before, now])
            .filter(|key| !changes.contains_key(key))
            .collect();
        if !missing.is_empty() {
            for mut file in self.diff_at(&RepoPath::root(), None, Some(recipe.input))? {
                let key = Recipe::key(&file.path);
                if missing.contains(&key) {
                    file.old = file.new;
                    changes.insert(key, file);
                }
            }
        }
        let inputs: Vec<_> = renamed
            .into_iter()
            .map(|(before, now)| (now, changes.get(&before).and_then(|c| c.new)))
            .collect();
        for (now, input) in inputs {
            if let Some(file) = changes.get_mut(&now) {
                file.new = input;
            }
        }
        changes.retain(|_, file| file.old != file.new);
        Ok(changes)
    }
}
