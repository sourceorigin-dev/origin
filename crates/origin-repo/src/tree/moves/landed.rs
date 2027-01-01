//! What moved on a target since a base, and rebasing past it.

use std::mem;

use origin_os::Platform;
use origin_shared::object::work::{Recipe, Work};
use origin_shared::{AcceptanceId, Base, ObjectId, RecordId, Revision, RevisionId, Source, TreeId};

use super::Moves;
use crate::store::{Store, StoreError};
use crate::tree::{Merge, OnConflict};

impl<P: Platform> Store<P> {
    /// Returns what moved between `base` and `tip`: what the changes landed on
    /// the target since moved, and what the revisions below `base` moved, undone.
    /// Leaves out landings of another target and changes whose recipe doesn't
    /// start from the target's previous snapshot. Calls `fetch` for records the
    /// store lacks, and `need` with those whose snapshots it is about to read.
    /// Empty if this repository withholds paths.
    ///
    /// # Errors
    ///
    /// Fails if a record, tree or blob cannot be fetched or read.
    pub fn landed_moves<E: From<StoreError>>(
        &self,
        mut base: Base,
        tip: AcceptanceId,
        fetch: &mut impl FnMut(&[ObjectId]) -> Result<(), E>,
        need: &mut impl FnMut(&[RecordId]) -> Result<(), E>,
    ) -> Result<Moves, E> {
        if !self.reads_moves() {
            return Ok(Moves::default());
        }
        let mut below = Vec::new();
        let landed = loop {
            match base {
                Base::Acceptance(id) => break id,
                Base::Revision(id) => {
                    let Some(revision) = self.try_fetch(id, fetch)? else {
                        return Ok(Moves::default());
                    };
                    if revision.snapshot == self.get(tip)?.body().state {
                        return self.moves_above(&below, tip, Moves::default(), need);
                    }
                    base = revision.base;
                    below.push((id, revision));
                }
            }
        };
        let Some(history) = self.landings(landed, tip, fetch)? else {
            return Ok(Moves::default());
        };
        let state = |id: AcceptanceId| self.get(id).map(|acceptance| acceptance.body().state);
        let mut legs = Vec::new();
        let (mut top, mut end, mut landings) = (0, tip, Vec::new());
        let mut drafted = Moves::default();
        let mut first = None;
        for (i, &(at, id)) in history.iter().enumerate() {
            let rest = || history[i..].iter().map(|&(_, id)| id.into());
            let fetch = &mut |_: &[_]| fetch(&rest().collect::<Vec<_>>());
            let Some(revision) = self.try_fetch(id, fetch)? else {
                return Ok(Moves::default());
            };
            let mut stack = below.iter().enumerate().skip(top);
            if let Some((i, (_, own))) = stack.find(|(_, (_, r))| r.change == revision.change) {
                let moves = self.moves_of(&revision, own.snapshot);
                let met = own.snapshot == state(at)?;
                let direct = !moves.is_empty();
                if met || direct || !landings.is_empty() {
                    legs.push((top, end, mem::take(&mut landings), drafted));
                    (top, end, drafted) = (i, at, moves);
                }
                if met {
                    first = Some((RecordId::Revision(below[i].0), own.snapshot));
                    break;
                }
                if direct {
                    continue;
                }
            }
            if let Work::Plan(recipe) = &revision.work
                && let Some(prev) = self.get(at)?.body().prev
            {
                let own = Moves::from(&**recipe);
                if !own.is_empty() {
                    landings.push((prev, at, recipe.input, own));
                }
            }
        }
        let (mut from, mut start) = if let Some(first) = first {
            first
        } else {
            legs.push((top, end, landings, drafted));
            (top, end) = (below.len(), landed);
            (RecordId::Acceptance(landed), state(landed)?)
        };
        let mut moves = Moves::default();
        for (next, to, landings, drafted) in legs.into_iter().rev() {
            let passed = self.join_landings([end, to], landings, need)?;
            if !(moves.is_empty() && passed.is_empty()) {
                need(&[from, RecordId::Acceptance(end), RecordId::Acceptance(to)])?;
                moves = self.follow_moves([start, state(end)?, state(to)?], &moves, &passed)?;
            }
            moves = self.moves_above(&below[next..top], to, moves, need)?;
            moves = moves.with(drafted);
            (top, end) = (next, to);
            if let Some((id, revision)) = below.get(next) {
                (from, start) = (RecordId::Revision(*id), revision.snapshot);
            }
        }
        Ok(moves)
    }

    /// Returns what moved between the first of `stack`, revisions each based on
    /// the next, and `tip`, given the `moves` from the base of the last to `tip`.
    fn moves_above<E: From<StoreError>>(
        &self,
        stack: &[(RevisionId, Revision)],
        tip: AcceptanceId,
        mut moves: Moves,
        need: &mut impl FnMut(&[RecordId]) -> Result<(), E>,
    ) -> Result<Moves, E> {
        for (id, revision) in stack.iter().rev() {
            let start = self.base_snapshot(revision.base)?;
            let own = self.moves_of(revision, start);
            if own.is_empty() && moves.is_empty() {
                continue;
            }
            need(&[
                revision.base.into(),
                RecordId::Revision(*id),
                RecordId::Acceptance(tip),
            ])?;
            let trees = [revision.snapshot, start, self.get(tip)?.body().state];
            moves = self.follow_moves(trees, &own.inverse(), &moves)?;
        }
        Ok(moves)
    }

    /// Returns each revision landed after `base`, up to `tip`, newest first, with
    /// the acceptance that landed it. `None` if `base` is not in the history of
    /// `tip`, which is walked no further than the time of `base`, or a record is
    /// still missing after `fetch`.
    fn landings<E: From<StoreError>>(
        &self,
        base: AcceptanceId,
        tip: AcceptanceId,
        fetch: &mut impl FnMut(&[ObjectId]) -> Result<(), E>,
    ) -> Result<Option<Vec<(AcceptanceId, RevisionId)>>, E> {
        let Some(oldest) = self.try_fetch(base, fetch)? else {
            return Ok(None);
        };
        let mut history = Vec::new();
        let mut next = tip;
        while next != base {
            let Some(acceptance) = self.try_fetch(next, fetch)? else {
                return Ok(None);
            };
            let body = acceptance.body();
            if body.landed.contains(&Source::Target(base)) {
                break;
            }
            if body.timestamp < oldest.body().timestamp {
                return Ok(None);
            }
            let id = next;
            next = match (body.prev, &body.landed[..]) {
                (Some(prev), _) => prev,
                (None, [Source::Target(id)]) => *id,
                (None, _) => return Ok(None),
            };
            let landed = body.landed.iter().filter_map(|source| match *source {
                Source::Revision(revision) => Some((id, revision)),
                Source::Target(_) => None,
            });
            history.extend(landed);
        }
        Ok(Some(history))
    }

    /// Returns what `landings`, newest first, moved between two acceptances. Each
    /// holds the acceptance before it, its own, its recipe's input and its moves.
    fn join_landings<E: From<StoreError>>(
        &self,
        [base, tip]: [AcceptanceId; 2],
        landings: Vec<(AcceptanceId, AcceptanceId, TreeId, Moves)>,
        need: &mut impl FnMut(&[RecordId]) -> Result<(), E>,
    ) -> Result<Moves, E> {
        if landings.is_empty() {
            return Ok(Moves::default());
        }
        let state = |id: AcceptanceId| self.get(id).map(|acceptance| acceptance.body().state);
        let mut records = [base, tip].map(RecordId::Acceptance).to_vec();
        let mut parts = Vec::new();
        let mut at = state(base)?;
        for (before, after, input, own) in landings.into_iter().rev() {
            if state(before)? == input {
                records.extend([before, after].map(RecordId::Acceptance));
                parts.push(([at, input], Moves::default()));
                at = state(after)?;
                parts.push(([input, at], own));
            }
        }
        if parts.is_empty() {
            return Ok(Moves::default());
        }
        need(&records)?;
        parts.push(([at, state(tip)?], Moves::default()));
        Ok(self.join_moves(parts)?)
    }

    /// Combines `parts`, which each hold what moved between two snapshots and
    /// start where the one before ends, like [`Store::follow_moves`].
    pub(super) fn join_moves(
        &self,
        mut parts: Vec<([TreeId; 2], Moves)>,
    ) -> Result<Moves, StoreError> {
        while parts.len() > 1 {
            let mut pairs = mem::take(&mut parts).into_iter();
            while let Some(([start, middle], first)) = pairs.next() {
                parts.push(match pairs.next() {
                    Some(([_, end], then)) => {
                        let moves = self.follow_moves([start, middle, end], &first, &then)?;
                        ([start, end], moves)
                    }
                    None => ([start, middle], first),
                });
            }
        }
        Ok(parts.pop().map_or_else(Moves::default, |(_, moves)| moves))
    }

    /// Merges `revision` onto the target whose tip is `tip`, following the
    /// moves recorded on both sides. See [`Store::landed_moves`] for `fetch`
    /// and `need`, and [`Store::merge_moved`] for the result.
    ///
    /// # Errors
    ///
    /// Fails if a record, tree or blob cannot be fetched or read.
    pub fn rebase<E: From<StoreError>>(
        &self,
        revision: &Revision,
        tip: AcceptanceId,
        mode: OnConflict<'_>,
        mut fetch: impl FnMut(&[ObjectId]) -> Result<(), E>,
        mut need: impl FnMut(&[RecordId]) -> Result<(), E>,
    ) -> Result<Merge, E> {
        let base = self.base_snapshot(revision.base)?;
        let state = self.get(tip)?.body().state;
        let sides = [revision.snapshot, state];
        let ours = self.moves_of(revision, base);
        let theirs = self.landed_moves(revision.base, tip, &mut fetch, &mut need)?;
        Ok(self.merge_moved(Some(base), sides, [&ours, &theirs], mode)?)
    }

    /// Returns the work of a revision that `merge` made by rebasing
    /// `revision` onto `state`, with the moves that are still its own. If
    /// `revision` recorded them from a draft this store holds, so does the result.
    ///
    /// # Errors
    ///
    /// Fails if a tree that differs cannot be read.
    pub fn rebased_work(
        &self,
        revision: &Revision,
        state: TreeId,
        merge: &Merge,
    ) -> Result<Work, StoreError> {
        let mut input = state;
        let mut moves = merge.moves[0].clone();
        if let Work::Plan(recipe) = &revision.work
            && moves.is_empty()
            && recipe.input != self.base_snapshot(revision.base)?
            && self.holds(recipe.input)?
        {
            input = recipe.input;
            let trees = [input, revision.snapshot, merge.tree];
            let own = self.moves_of(revision, input);
            let both = [&own, &merge.moves[1]];
            moves = self.follow(trees, both, false, &merge.objects, None)?;
            moves = moves.widened(&merge.conflicts);
        }
        if moves.is_empty() {
            return Ok(Work::Snapshot);
        }
        let digest = match &revision.work {
            Work::Plan(recipe) if recipe.digest != Recipe::snapshot_digest(revision.snapshot) => {
                recipe.digest
            }
            _ => Recipe::snapshot_digest(merge.tree),
        };
        let recipe = self.recipe([input, merge.tree], &merge.objects, &moves, digest)?;
        Ok(Work::Plan(Box::new(recipe)))
    }
}
