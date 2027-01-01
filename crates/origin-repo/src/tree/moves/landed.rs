//! What moved on a target since a base, and rebasing past it.

use std::collections::HashSet;
use std::mem;

use origin_os::Platform;
use origin_shared::object::work::{Recipe, Work};
use origin_shared::{AcceptanceId, Base, ObjectId, RecordId, Revision, RevisionId, Source, TreeId};

use super::Moves;
use crate::store::{Store, StoreError};
use crate::tree::{Merge, OnConflict};

/// A revision that an acceptance lists as landed.
struct Landed {
    /// The acceptance that leads to `at`: the one before it on its target, or the
    /// one of another target that it landed.
    before: AcceptanceId,
    /// The acceptance that lists it.
    at: AcceptanceId,
    revision: RevisionId,
}

impl<P: Platform> Store<P> {
    /// Returns what moved between `base` and `tip`. That is what the landings
    /// between them moved, on the target of `tip` and on any target landed on it
    /// that leads to `base`. If `base` is a revision, what it and the revisions
    /// below it moved is undone first. Leaves out changes whose recipe doesn't
    /// start from the snapshot of the acceptance before them. Calls `fetch` for
    /// records the store lacks, and `need` with those whose snapshots it is about
    /// to read. Empty if `base` is not in the history of `tip`, a record is still
    /// missing after `fetch`, or this repository withholds paths.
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
        for (i, landed) in history.iter().enumerate() {
            let (before, at) = (landed.before, landed.at);
            let rest = || history[i..].iter().map(|landed| landed.revision.into());
            let fetch = &mut |_: &[_]| fetch(&rest().collect::<Vec<_>>());
            let Some(revision) = self.try_fetch(landed.revision, fetch)? else {
                return Ok(Moves::default());
            };
            if revision.base != Base::Acceptance(before) {
                continue;
            }
            let mut stack = below.iter().enumerate().skip(top);
            if let Some((i, (_, own))) = stack.find(|(_, (_, r))| r.change == revision.change) {
                let moves = self.moves_of(&revision, own.snapshot)?;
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
            if let Some(recipe) = self.recipe_of(&revision)? {
                let own = Moves::from(&recipe);
                if !own.is_empty() {
                    landings.push((before, at, recipe.input, own));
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
            let own = self.moves_of(revision, start)?;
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

    /// Returns each revision listed by the acceptances after `base`, up to `tip`,
    /// newest first. Follows the target of `tip` down to `base` if `base` is on
    /// it, else goes through the targets landed on it. A target landing lists its
    /// merge once per tip, and only the one based on [`Landed::before`] belongs to
    /// this path. `None` if no path reaches `base` without an acceptance older
    /// than `base` or one still missing after `fetch`.
    fn landings<E: From<StoreError>>(
        &self,
        base: AcceptanceId,
        tip: AcceptanceId,
        fetch: &mut impl FnMut(&[ObjectId]) -> Result<(), E>,
    ) -> Result<Option<Vec<Landed>>, E> {
        let Some(oldest) = self.try_fetch(base, fetch)? else {
            return Ok(None);
        };
        let mut way = Vec::new();
        let mut steps = Vec::new();
        let mut seen = HashSet::new();
        let mut at = tip;
        while at != base {
            if seen.insert(at)
                && let Some(acceptance) = self.try_fetch(at, fetch)?
            {
                let body = acceptance.body();
                let mut step = |to| steps.push((way.len(), [to, at], body.landed.clone()));
                if body.landed.contains(&Source::Target(base)) {
                    step(base);
                } else if body.timestamp >= oldest.body().timestamp {
                    for source in &body.landed {
                        if let Source::Target(landed) = *source {
                            step(landed);
                        }
                    }
                    body.prev.into_iter().for_each(step);
                }
            }
            let Some((len, step, landed)) = steps.pop() else {
                return Ok(None);
            };
            way.truncate(len);
            way.push((step, landed));
            [at, _] = step;
        }
        let landed = way.into_iter().flat_map(|([before, at], landed)| {
            landed.into_iter().filter_map(move |source| match source {
                Source::Revision(revision) => Some(Landed {
                    before,
                    at,
                    revision,
                }),
                Source::Target(_) => None,
            })
        });
        Ok(Some(landed.collect()))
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
        let ours = self.moves_of(revision, base)?;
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
        let recipe = self.recipe_of(revision)?;
        if let Some(recipe) = &recipe
            && moves.is_empty()
            && recipe.input != self.base_snapshot(revision.base)?
            && self.holds(recipe.input)?
        {
            input = recipe.input;
            let trees = [input, revision.snapshot, merge.tree];
            let own = self.moves_of(revision, input)?;
            let both = [&own, &merge.moves[1]];
            moves = self.follow(trees, both, false, &merge.objects, None)?;
            moves = moves.widened(&merge.conflicts);
        }
        if moves.is_empty() {
            return Ok(Work::Snapshot);
        }
        let named = Recipe::snapshot_digest(revision.snapshot);
        let digest = recipe.map(|recipe| recipe.digest);
        let digest = digest.filter(|digest| *digest != named);
        let digest = digest.unwrap_or_else(|| Recipe::snapshot_digest(merge.tree));
        self.work([input, merge.tree], &merge.objects, &moves, digest)
    }
}
