//! Finds merge bases in a history of records that each have parents and a
//! snapshot. The records are either the acceptances of a target, whose
//! parents are the acceptance before and the acceptances it landed, or the
//! revisions of a change, whose parents are their predecessors.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::Hash;

use origin_os::Platform;
use origin_shared::TreeId;

use crate::store::{Store, StoreError};
use crate::tree::Moves;

/// The merge base of a set of tips in a possibly truncated history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeBase {
    /// The merge base snapshot, or `None` if the tips share no ancestor, and what
    /// moved from it to each tip.
    Exact(Option<TreeId>, Vec<Moves>),
    /// A truncated node outside the found base may hide a newer common
    /// ancestor.
    Incomplete,
}

/// A record, or the merge of several.
struct Merged<I> {
    tree: TreeId,
    /// The records it merges, each with what moved from `tree` to it.
    records: Vec<(I, Moves)>,
}

/// A history, as far as it was walked: the parents and the snapshot of
/// each record in it.
#[derive(Debug)]
pub struct Ancestry<I> {
    records: HashMap<I, (Vec<I>, TreeId)>,
}

impl<I: Copy + Eq + Hash + Ord> Ancestry<I> {
    /// Walks every record `tips` descend from, `tips` included, calling
    /// `read` once per record for its parents and snapshot.
    ///
    /// # Errors
    ///
    /// Fails if `read` fails.
    pub fn walk<E>(
        tips: &[I],
        mut read: impl FnMut(I) -> Result<(Vec<I>, TreeId), E>,
    ) -> Result<Self, E> {
        let mut records = HashMap::new();
        let mut next = tips.to_vec();
        while let Some(id) = next.pop() {
            if records.contains_key(&id) {
                continue;
            }
            let record = read(id)?;
            next.extend(&record.0);
            records.insert(id, record);
        }
        Ok(Self { records })
    }

    /// Returns the snapshot to merge `tips` from: the snapshot of their best
    /// common ancestor, or `None` if they share no ancestor. When there are
    /// several best common ancestors, as after criss-cross merges, it first
    /// merges them into one, like git's recursive strategy. Where they
    /// conflict, the result holds what [`Store::merge_bases`] leaves, so a
    /// merge from it conflicts there too unless both sides agree. Writes the
    /// blobs and trees this creates. Calls `need` with each record before
    /// reading its snapshot, so a lazy clone can fetch it.
    ///
    /// # Errors
    ///
    /// Fails if `need` fails or a tree or blob cannot be read or written.
    pub fn merge_base<P: Platform, E: From<StoreError>>(
        &self,
        store: &Store<P>,
        tips: &[I],
        mut need: impl FnMut(I) -> Result<(), E>,
    ) -> Result<Option<TreeId>, E> {
        let moved = &mut |_, _| Ok(Moves::default());
        let tips = self.tips(tips);
        match self.merge_base_of(store, &tips, &HashSet::new(), &mut need, moved)? {
            MergeBase::Exact(tree, _) => Ok(tree),
            MergeBase::Incomplete => Ok(None),
        }
    }

    /// Like [`Ancestry::merge_base`], but returns [`MergeBase::Incomplete`]
    /// when a record in `truncated` (whose walk skipped a parent) sits outside
    /// the found base and neither side already dominates the other. Follows what
    /// `moved` returns: what moved between a record and one that descends from it.
    ///
    /// # Errors
    ///
    /// Fails if `moved` fails or a tree cannot be read or written.
    pub fn merge_base_checked<P: Platform>(
        &self,
        store: &Store<P>,
        tips: &[I],
        truncated: &HashSet<I>,
        mut moved: impl FnMut(I, I) -> Result<Moves, StoreError>,
    ) -> Result<MergeBase, StoreError> {
        let need = &mut |_| Ok(());
        self.merge_base_of(store, &self.tips(tips), truncated, need, &mut moved)
    }

    fn tips(&self, tips: &[I]) -> Vec<Merged<I>> {
        tips.iter().map(|&id| self.record(id)).collect()
    }

    fn record(&self, id: I) -> Merged<I> {
        Merged {
            tree: self.records[&id].1,
            records: vec![(id, Moves::default())],
        }
    }

    /// Like [`Self::merge_base_checked`], but also for merges of several records.
    fn merge_base_of<P: Platform, E: From<StoreError>>(
        &self,
        store: &Store<P>,
        tips: &[Merged<I>],
        truncated: &HashSet<I>,
        need: &mut impl FnMut(I) -> Result<(), E>,
        moved: &mut impl FnMut(I, I) -> Result<Moves, E>,
    ) -> Result<MergeBase, E> {
        let groups: Vec<Vec<I>> = tips
            .iter()
            .map(|tip| tip.records.iter().map(|&(id, _)| id).collect())
            .collect();
        let bases = self.best_common(&groups.iter().map(Vec::as_slice).collect::<Vec<_>>());
        if !truncated.is_empty() {
            let covered = self.reachable(bases.iter().copied());
            let exact = groups
                .iter()
                .any(|group| group.iter().all(|id| covered.contains(id)));
            if !exact
                && groups.iter().any(|group| {
                    self.reachable(group.iter().copied())
                        .into_iter()
                        .any(|id| !covered.contains(&id) && truncated.contains(&id))
                })
            {
                return Ok(MergeBase::Incomplete);
            }
        }
        let Some((&first, others)) = bases.split_first() else {
            return Ok(MergeBase::Exact(None, vec![Moves::default(); tips.len()]));
        };
        need(first)?;
        let mut base = self.record(first);
        for &other in others {
            need(other)?;
            let sides = [base, self.record(other)];
            let MergeBase::Exact(below, since) =
                self.merge_base_of(store, &sides, truncated, need, moved)?
            else {
                return Ok(MergeBase::Incomplete);
            };
            let trees = [sides[0].tree, sides[1].tree];
            let merge = store.merge_bases(below, trees, [&since[0], &since[1]])?;
            base = Merged {
                tree: merge.tree,
                records: Vec::new(),
            };
            let [ours, theirs] = merge.moves;
            for (side, passed) in sides.into_iter().zip([theirs, ours]) {
                let undone = passed.inverse();
                for (id, own) in side.records {
                    let trees = [merge.tree, side.tree, self.records[&id].1];
                    let own = store.follow_moves(trees, &undone, &own)?;
                    base.records.push((id, own));
                }
            }
        }
        let mut since = Vec::new();
        let mut disputed = BTreeSet::new();
        let mut steps = Vec::new();
        for tip in tips {
            let mut all = Moves::default();
            let mut followed = Vec::new();
            for (id, own) in &tip.records {
                let tree = self.records[id].1;
                for (shared, before) in &base.records {
                    if self.descends(*id, *shared) {
                        let trees = [base.tree, self.records[shared].1, tree];
                        let (then, undone) = (moved(*shared, *id)?, own.clone().inverse());
                        let passed = store.follow_moves(trees, before, &then)?;
                        let trees = [base.tree, tree, tip.tree];
                        let passed = store.follow_moves(trees, &passed, &undone)?;
                        let known = store.known_moves(base.tree, passed.clone())?;
                        disputed.extend(all.disputed(&known).cloned());
                        all = all.with(known);
                        steps.extend([then, undone]);
                        followed.push((passed, before));
                    }
                }
            }
            for (passed, before) in followed {
                steps.push(passed.unexplained(before, &all));
            }
            since.push(all);
        }
        let undone: Vec<_> = base.records.into_iter().map(|(_, before)| before).collect();
        let base = store.forget_moved(base.tree, disputed, [&undone, &steps])?;
        Ok(MergeBase::Exact(Some(base), since))
    }

    /// Returns the best common ancestors of `groups`, sorted: the records
    /// that are, or are ancestors of, a record in every group, and that no
    /// other such record descends from.
    #[must_use]
    pub fn best_common(&self, groups: &[&[I]]) -> Vec<I> {
        let Some((first, others)) = groups.split_first() else {
            return Vec::new();
        };
        let mut common = self.reachable(first.iter().copied());
        for group in others {
            let reachable = self.reachable(group.iter().copied());
            common.retain(|id| reachable.contains(id));
        }
        let parents = common.iter().flat_map(|&id| self.parents(id));
        let below = self.reachable(parents.copied());
        let mut bases: Vec<_> = common.difference(&below).copied().collect();
        bases.sort_unstable();
        bases
    }

    /// Returns the records in `from` and every record they descend from.
    fn reachable(&self, from: impl IntoIterator<Item = I>) -> HashSet<I> {
        let mut reached = HashSet::new();
        let mut next: Vec<_> = from.into_iter().collect();
        while let Some(id) = next.pop() {
            if reached.insert(id) {
                next.extend(self.parents(id));
            }
        }
        reached
    }

    /// Whether `id` is `ancestor` or descends from it, within the records the
    /// walk read.
    #[must_use]
    pub fn descends(&self, id: I, ancestor: I) -> bool {
        self.reachable([id]).contains(&ancestor)
    }

    fn parents(&self, id: I) -> &[I] {
        self.records.get(&id).map_or(&[], |(parents, _)| parents)
    }
}

#[cfg(test)]
mod tests;
