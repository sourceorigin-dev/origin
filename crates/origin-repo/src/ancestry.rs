//! Finds merge bases in a history of records that each have parents and a
//! snapshot. The records are either the acceptances of a target, whose
//! parents are the acceptance before and the acceptances it landed, or the
//! revisions of a change, whose parents are their predecessors.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use origin_os::Platform;
use origin_shared::TreeId;

use crate::store::{Store, StoreError};

/// The merge base of a set of tips in a possibly truncated history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeBase {
    /// The merge base snapshot, or `None` if the tips share no ancestor.
    Exact(Option<TreeId>),
    /// A truncated node outside the found base may hide a newer common
    /// ancestor.
    Incomplete,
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
        let groups: Vec<_> = tips.iter().map(std::slice::from_ref).collect();
        match self.merge_base_of(store, &groups, &HashSet::new(), &mut need)? {
            MergeBase::Exact(tree) => Ok(tree),
            MergeBase::Incomplete => Ok(None),
        }
    }

    /// Like [`Ancestry::merge_base`], but returns [`MergeBase::Incomplete`]
    /// when a record in `truncated` (whose walk skipped a parent) sits outside
    /// the found base and neither side already dominates the other.
    ///
    /// # Errors
    ///
    /// Fails if a tree cannot be read or written.
    pub fn merge_base_checked<P: Platform>(
        &self,
        store: &Store<P>,
        tips: &[I],
        truncated: &HashSet<I>,
    ) -> Result<MergeBase, StoreError> {
        let groups: Vec<_> = tips.iter().map(std::slice::from_ref).collect();
        self.merge_base_of(store, &groups, truncated, &mut |_| Ok::<_, StoreError>(()))
    }

    /// Like [`Self::merge_base`], but for groups of records: each group stands
    /// for a merge of all its records.
    fn merge_base_of<P: Platform, E: From<StoreError>>(
        &self,
        store: &Store<P>,
        groups: &[&[I]],
        truncated: &HashSet<I>,
        need: &mut impl FnMut(I) -> Result<(), E>,
    ) -> Result<MergeBase, E> {
        let bases = self.best_common(groups);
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
            return Ok(MergeBase::Exact(None));
        };
        let mut merged = vec![first];
        let mut tree = self.snapshot(first, need)?;
        for &other in others {
            let MergeBase::Exact(base) =
                self.merge_base_of(store, &[&merged, &[other]], truncated, need)?
            else {
                return Ok(MergeBase::Incomplete);
            };
            let merge = store.merge_bases(base, tree, self.snapshot(other, need)?)?;
            store.write_all(&merge.objects)?;
            tree = merge.tree;
            merged.push(other);
        }
        Ok(MergeBase::Exact(Some(tree)))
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
    #[must_use]
    pub fn reachable(&self, from: impl IntoIterator<Item = I>) -> HashSet<I> {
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

    /// Calls `need` with `id`, then returns its snapshot.
    fn snapshot<E>(&self, id: I, need: &mut impl FnMut(I) -> Result<(), E>) -> Result<TreeId, E> {
        need(id)?;
        Ok(self.records[&id].1)
    }
}

#[cfg(test)]
mod tests;
