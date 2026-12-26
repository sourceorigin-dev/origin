//! Replay checked transfers on a newer target.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use origin_shared::object::work::{Recipe, Step, Transfer, Work};
use origin_shared::{
    Acceptance, AcceptanceBody, AcceptanceId, Digest, ObjectId, Revision, RevisionId, Source,
};

use super::removal::RecordedMove;
use super::{
    Conflicted, Conflicts, EncodedObject, EntryKind, FileChange, HashMap, Merge, Platform,
    RepoPath, Snapshots, Store, StoreError, Tree, TreeEntry, TreeId,
};

struct MoveSnapshot {
    id: AcceptanceId,
    tree: TreeId,
    same_paths: Option<TreeId>,
    renames: HashMap<Digest, Digest>,
}

impl MoveSnapshot {
    fn new(id: AcceptanceId, tree: TreeId) -> Self {
        Self {
            id,
            tree,
            same_paths: None,
            renames: HashMap::new(),
        }
    }

    /// Records explicit rename pairs and returns whether the plan moved lines.
    fn record(&mut self, recipe: &Recipe) -> bool {
        let mut moved = false;
        for step in &recipe.steps {
            match step {
                Step::Rename(paths) => {
                    self.renames.insert(paths.from, paths.to);
                }
                Step::Move(_) => moved = true,
                _ => {}
            }
        }
        moved
    }

    /// Follows exact renames back one landing. For identical files, a recorded
    /// rename picks the destination. Otherwise retain all possible matches.
    fn follow_back(
        &self,
        pairs: &[(Digest, Digest)],
        names: &mut Rc<HashMap<Digest, HashSet<Digest>>>,
    ) {
        if pairs.is_empty() {
            return;
        }
        let map = Rc::make_mut(names);
        for &(to, from) in pairs {
            if self.renames.get(&from).is_none_or(|&known| known == to) {
                let keys = map[&to].clone();
                map.entry(from).or_default().extend(keys);
            }
        }
        for (to, _) in pairs {
            map.remove(to);
        }
    }
}

enum Replay {
    Install(TreeEntry),
    CheckRemoval,
    Merge,
}

struct Movement<'a> {
    source: &'a FileChange,
    destination: &'a FileChange,
    destination_input: Option<TreeEntry>,
}

impl Movement<'_> {
    fn indent(line: &[u8]) -> &[u8] {
        &line[..line.len() - line.trim_ascii_start().len()]
    }

    fn transplant(
        &self,
        transfer: &Transfer,
        original: &[u8],
        range: std::ops::Range<usize>,
        dest: &[u8],
        current: &[u8],
    ) -> Option<Vec<u8>> {
        let std::ops::Range { start, end } = range;
        let gap = FileChange::offset(dest, transfer.before)?;
        let (prefix, suffix) = (&original[..start], &original[end..]);
        let moved = current.strip_prefix(prefix)?.strip_suffix(suffix)?;
        if moved.is_empty()
            || [current, dest].iter().any(|b| b.contains(&0))
            || (!suffix.is_empty() || gap < dest.len()) && !moved.ends_with(b"\n")
        {
            return None;
        }
        let block = &original[start..end];
        if moved != block {
            let mut original = block.split_inclusive(|&b| b == b'\n');
            let mut updated = moved.split_inclusive(|&b| b == b'\n');
            if updated.clone().count() != usize::try_from(transfer.count).ok()? {
                return None;
            }
            if transfer.count > 1 {
                let first = original.next()?;
                let last = original.next_back()?;
                if updated.next()? != first
                    || updated.next_back()? != last
                    || updated.zip(original).any(|(line, old)| {
                        Self::indent(line) != Self::indent(old)
                            || line.trim_ascii() == first.trim_ascii()
                            || line.trim_ascii() == last.trim_ascii()
                    })
                {
                    return None;
                }
            }
        }
        let insert = |bytes: &[u8]| [&dest[..gap], bytes, &dest[gap..]].concat();
        if self.destination.new?.id != EncodedObject::blob(&insert(block)).id() {
            return None;
        }
        Some(insert(moved))
    }

    fn replay<P: Platform>(
        &self,
        store: &Store<P>,
        transfer: Option<&Transfer>,
        current: Option<TreeEntry>,
        same_destination: bool,
        merge: &mut Merge,
    ) -> Result<Replay, StoreError> {
        let (Some(old), Some(result)) = (self.source.old, self.destination.new) else {
            return Ok(Replay::Merge);
        };
        if !matches!(old.kind, EntryKind::File | EntryKind::Executable) {
            return Ok(Replay::Merge);
        }
        let Some(t) = transfer else {
            if self.source.new.is_some() || self.destination.old.is_some() || old != result {
                return Ok(Replay::Merge);
            }
            return Ok(match current {
                Some(entry) if same_destination && entry.kind == old.kind => Replay::Install(entry),
                None => Replay::CheckRemoval,
                _ => Replay::Merge,
            });
        };
        if self.source.new.is_none_or(|e| e.kind != old.kind)
            || !matches!(result.kind, EntryKind::File | EntryKind::Executable)
            || self.destination.old.map_or(EntryKind::File, |e| e.kind) != result.kind
        {
            return Ok(Replay::Merge);
        }
        let Some(before) = store.try_blob(old.id)? else {
            return Ok(Replay::Merge);
        };
        let Some((range, true)) = self.source.removal(t, &before) else {
            return Ok(Replay::Merge);
        };
        let Some(current) = current.filter(|entry| entry.kind == old.kind && same_destination)
        else {
            return Ok(Replay::CheckRemoval);
        };
        let dest = match self.destination_input {
            None => Vec::new(),
            Some(entry) => {
                let Some(bytes) = store.try_blob(entry.id)? else {
                    return Ok(Replay::Merge);
                };
                bytes
            }
        };
        let Some(now) = store.try_blob(current.id)? else {
            return Ok(Replay::Merge);
        };
        Ok(self
            .transplant(t, &before, range, &dest, &now)
            .map_or(Replay::CheckRemoval, |bytes| {
                Replay::Install(merge.blob(result.kind, &bytes))
            }))
    }
}

impl<P: Platform> Store<P> {
    fn transfer_plan<'a>(&self, work: &'a Work) -> Option<&'a Recipe> {
        let Work::Plan(recipe) = work else {
            return None;
        };
        (recipe.has_transfers() && self.read_access().is_none_or(super::PathAccess::reads_all))
            .then_some(recipe)
    }

    /// Returns moves with either path still different from `onto` after a clean
    /// rebase, renames that changed both paths, and the remaining writes.
    /// Follows exact renames in `merge`, keeping positions relative to
    /// the original input. Returns [`Work::Snapshot`] if no transfers remain or the
    /// caller lacks full read access.
    ///
    /// # Errors
    ///
    /// Fails if a required tree cannot be read or decoded or an object's
    /// kind cannot be decoded.
    pub fn rebased_work(
        &self,
        work: &Work,
        onto: TreeId,
        merge: &Merge,
    ) -> Result<Work, StoreError> {
        let Some(recipe) = self.transfer_plan(work) else {
            return Ok(Work::Snapshot);
        };
        let mut snapshots = Snapshots::new(self);
        snapshots.include(&merge.objects)?;
        let changed: HashSet<_> = snapshots
            .diff_at(&RepoPath::root(), Some(onto), Some(merge.tree))?
            .into_iter()
            .map(|change| Recipe::key(&change.path))
            .collect();
        let mut plan = Box::new(recipe.clone());
        plan.steps.retain_mut(|step| match step {
            Step::Move(t) => {
                let original = t.paths.clone();
                for key in [&mut t.paths.from, &mut t.paths.to] {
                    if let Some(path) = merge.renamed.get(key) {
                        *key = Recipe::key(path);
                    }
                }
                if t.paths != original {
                    t.original.get_or_insert(original);
                }
                changed.contains(&t.paths.to) || changed.contains(&t.paths.from)
            }
            Step::Rename(paths) => changed.contains(&paths.from) && changed.contains(&paths.to),
            Step::Write(path) => changed.contains(path),
            Step::Resolve(_) => false,
        });
        Ok(if plan.has_transfers() {
            Work::Plan(plan)
        } else {
            Work::Snapshot
        })
    }

    /// Pairs old and new names for destinations renamed without changing their contents.
    fn destination_renames(
        &self,
        before: TreeId,
        after: TreeId,
        names: &HashMap<Digest, HashSet<Digest>>,
    ) -> Result<Vec<(Digest, Digest)>, StoreError> {
        let changes = self.diff(before, after)?;
        let mut removed = HashMap::new();
        for file in &changes {
            if let (Some(old), None) = (file.old, file.new)
                && let key = Recipe::key(&file.path)
                && names.contains_key(&key)
            {
                removed.entry(old.id).or_insert_with(Vec::new).push(key);
            }
        }
        let mut renamed = Vec::new();
        for file in changes {
            if let (None, Some(new)) = (file.old, file.new)
                && let Some(keys) = removed.get(&new.id)
            {
                let name = Recipe::key(&file.path);
                renamed.extend(keys.iter().map(|&key| (key, name)));
            }
        }
        Ok(renamed)
    }

    /// Visits moves into pending destinations since the base, including
    /// exact renames and moves merged from other targets. Skips inherited plans.
    /// Use `fetch` for missing records and `need` for intermediate snapshots.
    /// The visitor gets each revision, matching parents and possible destinations.
    /// Return the input tree if a comparison proved its paths unchanged.
    /// In a lazy clone, fetch the bases and plan inputs and return `None`.
    ///
    /// # Errors
    ///
    /// Fails if a history record cannot be fetched or read, or the visitor fails.
    pub fn competing_moves<E: From<StoreError>>(
        &self,
        revision: &Revision,
        tip: AcceptanceId,
        [base_tree, onto]: [TreeId; 2],
        mut fetch: impl FnMut(ObjectId) -> Result<(), E>,
        mut need: impl FnMut(AcceptanceId) -> Result<(), E>,
        mut visit: impl FnMut(
            RevisionId,
            Revision,
            &[&Revision],
            &HashMap<Digest, HashSet<Digest>>,
        ) -> Result<Option<TreeId>, E>,
    ) -> Result<(), E> {
        let Some(plan) = self.transfer_plan(&revision.work) else {
            return Ok(());
        };
        let mut destinations: HashMap<_, _> = plan
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Move(t) => Some((t.paths.to, HashSet::from([t.paths.to]))),
                _ => None,
            })
            .collect();
        if destinations.is_empty() {
            return Ok(());
        }
        for (old, name) in self.destination_renames(base_tree, onto, &destinations)? {
            destinations.remove(&old);
            destinations.insert(name, HashSet::from([name]));
        }
        let mut inherited = HashSet::new();
        let mut parents = Vec::new();
        let base = self.follow_base(revision.base, &mut fetch, |parent| {
            if let Work::Plan(plan) = &parent.work {
                inherited.insert((parent.change, plan.input, plan.digest));
                if plan.steps.iter().any(|s| matches!(s, Step::Move(_))) {
                    parents.push(parent.clone());
                }
            }
        })?;
        let mut trail = vec![MoveSnapshot::new(tip, onto)];
        let mut next = vec![(tip, 1, 1, Rc::new(destinations))];
        let mut seen = HashSet::new();
        let mut through = HashMap::from([(base.body().target, Some(base.body().seq))]);
        while let Some((id, depth, mut checked, mut names)) = next.pop() {
            if !seen.insert(id) {
                continue;
            }
            let acceptance = self.get_or_fetch(id, &mut fetch)?;
            let body = acceptance.body();
            let cutoff = match through.entry(body.target) {
                Entry::Occupied(e) => *e.get(),
                Entry::Vacant(e) => {
                    *e.insert(self.merged_through(&base, &acceptance, &mut fetch)?)
                }
            };
            if cutoff.is_some_and(|seq| body.seq <= seq) {
                continue;
            }
            trail.truncate(depth);
            if trail[depth - 1].id != id || trail[depth - 1].tree != body.state {
                trail.push(MoveSnapshot::new(id, body.state));
            }
            if let [Source::Revision(id)] = body.landed[..]
                && let other = self.get_or_fetch(id, &mut fetch)?
                && other.snapshot == body.state
                && let Work::Plan(recipe) = &other.work
            {
                let index = trail.len() - 1;
                if trail[index].record(recipe)
                    && !inherited.contains(&(other.change, recipe.input, recipe.digest))
                {
                    for [newer, older] in trail[checked - 1..].array_windows() {
                        if newer.tree == older.tree || newer.same_paths == Some(older.tree) {
                            continue;
                        }
                        need(older.id)?;
                        let pairs = self.destination_renames(newer.tree, older.tree, &names)?;
                        newer.follow_back(&pairs, &mut names);
                    }
                    checked = trail.len();
                    if recipe.steps.iter().any(
                        |step| matches!(step, Step::Move(t) if names.contains_key(&t.paths.to)),
                    ) {
                        let matching: Vec<_> = parents
                        .iter()
                        .filter(|parent| {
                            matches!(&parent.work, Work::Plan(plan) if recipe.steps.iter().any(|s|
                            matches!(s, Step::Move(_)) && plan.steps.contains(s)))
                        })
                        .collect();
                        trail[index].same_paths = visit(id, other, &matching, &names)?;
                    }
                }
            }
            next.extend(
                Self::move_parents(body).map(|id| (id, trail.len(), checked, Rc::clone(&names))),
            );
        }
        Ok(())
    }

    fn move_parents(body: &AcceptanceBody) -> impl Iterator<Item = AcceptanceId> + '_ {
        body.prev
            .into_iter()
            .chain(body.landed.iter().filter_map(|s| match s {
                Source::Target(id) => Some(*id),
                Source::Revision(_) => None,
            }))
    }

    /// Returns the newest sequence on the incoming target already included
    /// in the base. A direct landing includes that target's entire prefix.
    /// Walk back on the incoming target too so a recent fork can rule out
    /// the base's older history. Fails if a required record cannot be read.
    fn merged_through<E: From<StoreError>>(
        &self,
        base: &Acceptance,
        incoming: &Acceptance,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
    ) -> Result<Option<u64>, E> {
        let target = incoming.body().target;
        let mut fork = Some(incoming.clone());
        let mut origin = None;
        let mut next = vec![base.clone()];
        let mut seen = HashSet::new();
        let mut through = None;
        while let Some(acceptance) = next.pop() {
            let body = acceptance.body();
            if let Some(head) = fork.take() {
                if let Some(id) = head.body().prev {
                    fork = Some(self.get_or_fetch(id, fetch)?);
                } else if let [Source::Target(id)] = head.body().landed[..] {
                    let from = self.get_or_fetch(id, fetch)?;
                    origin = Some((from.body().target, from.body().seq));
                }
            }
            if origin.is_some_and(|(source, seq)| body.target == source && body.seq <= seq) {
                continue;
            }
            if let [Source::Target(id)] = body.landed[..] {
                let landed = self.get_or_fetch(id, fetch)?;
                if landed.body().target == target {
                    through = through.max(Some(landed.body().seq));
                    continue;
                }
                if seen.insert(id) {
                    next.push(landed);
                }
            }
            if let Some(id) = body.prev
                && seen.insert(id)
            {
                next.push(self.get_or_fetch(id, fetch)?);
            }
        }
        Ok(through)
    }

    /// Groups the competing moves and their inputs by destination path.
    fn accepted_moves(
        &self,
        tip: Option<AcceptanceId>,
        revision: &Revision,
        trees: [TreeId; 2],
    ) -> Result<HashMap<Digest, Vec<RecordedMove>>, StoreError> {
        let mut moves = HashMap::new();
        let Some(tip) = tip else {
            return Ok(moves);
        };
        self.competing_moves(
            revision,
            tip,
            trees,
            |id| Err(StoreError::NotFound(id)),
            |_| Ok(()),
            |_, other, parents, names| self.record_moves(other, parents, names, &mut moves),
        )?;
        Ok(moves)
    }

    /// Adds the peer's moves except those a parent made from the same
    /// source and destination contents. Other files in the plans may differ.
    /// Returns the input if no file was added, removed or renamed.
    fn record_moves(
        &self,
        other: Revision,
        parents: &[&Revision],
        names: &HashMap<Digest, HashSet<Digest>>,
        moves: &mut HashMap<Digest, Vec<RecordedMove>>,
    ) -> Result<Option<TreeId>, StoreError> {
        let Work::Plan(mut plan) = other.work else {
            return Ok(None);
        };
        for parent in parents {
            let Work::Plan(prior) = &parent.work else {
                continue;
            };
            let mut changed = HashSet::new();
            for (a, b) in [
                (prior.input, plan.input),
                (
                    self.base_snapshot(parent.base)?,
                    self.base_snapshot(other.base)?,
                ),
            ] {
                if a != b {
                    changed.extend(self.diff(a, b)?.iter().map(|file| Recipe::key(&file.path)));
                }
            }
            plan.steps.retain(|step| {
                let Step::Move(t) = step else { return true };
                let input = t.original.as_ref().unwrap_or(&t.paths);
                changed.contains(&input.from)
                    || changed.contains(&input.to)
                    || !prior.steps.contains(step)
            });
            if !plan.steps.iter().any(|s| matches!(s, Step::Move(_))) {
                return Ok(None);
            }
        }
        let mut files = self.transfer_inputs(other.snapshot, &plan)?;
        let same_paths = files.values().all(|f| f.old.is_some() && f.new.is_some())
            && !plan
                .steps
                .iter()
                .any(|s| matches!(s, Step::Move(t) if t.original.is_some()));
        if plan
            .steps
            .iter()
            .any(|step| matches!(step, Step::Move(t) if !files.contains_key(&t.paths.from)))
        {
            let base = self.base_snapshot(other.base)?;
            for change in self.diff(other.snapshot, base)? {
                files
                    .entry(Recipe::key(&change.path))
                    .or_insert_with(|| change.unchanged());
            }
        }
        for step in plan.steps {
            if let Step::Move(t) = step
                && let Some(file) = files.remove(&t.paths.from)
                && file.new.is_some()
            {
                let Some(destinations) = names.get(&t.paths.to) else {
                    continue;
                };
                let recorded = RecordedMove {
                    source: file,
                    destination: files.remove(&t.paths.to),
                    transfer: t,
                    base: other.base,
                    snapshot: other.snapshot,
                };
                for &destination in destinations {
                    moves.entry(destination).or_default().push(recorded.clone());
                }
            }
        }
        Ok(same_paths.then_some(plan.input))
    }

    /// Replays a revision's recorded moves and renames from `base` onto
    /// `onto`. Pass the acceptance that supplied `onto` as `tip` when known.
    /// A matching move since the base can share the source removal.
    /// Uses `fallback` to merge the snapshots if the plan cannot be replayed.
    /// Reports a conflict if a merge restores a transfer at its destination
    /// while leaving the target's removal at the source unchanged.
    ///
    /// # Errors
    ///
    /// Fails if a required tree or file cannot be read or the fallback fails.
    pub fn replay_transfers(
        &self,
        base: TreeId,
        revision: &Revision,
        onto: TreeId,
        tip: Option<AcceptanceId>,
        fallback: impl FnOnce() -> Result<Merge, StoreError>,
    ) -> Result<Merge, StoreError> {
        let Some(recipe) = self.transfer_plan(&revision.work) else {
            return fallback();
        };
        if base == revision.snapshot {
            return fallback();
        }
        let mut changes: HashMap<_, _> = self
            .diff(base, revision.snapshot)?
            .into_iter()
            .map(|c| (Recipe::key(&c.path), c))
            .collect();
        let mut drafts = HashMap::new();
        let mut accepted = HashMap::new();
        let mut originals = BTreeMap::new();
        if recipe.steps.iter().any(|s| matches!(s, Step::Move(_))) {
            drafts = self.transfer_inputs(base, recipe)?;
            if tip.is_some() && self.may_share_move(onto, recipe, &changes, &drafts)? {
                accepted = self.accepted_moves(tip, revision, [base, onto])?;
            }
            if !drafts.is_empty()
                && let Some((_, prior)) = self.plan_input(revision, recipe)?
            {
                originals = self.edited_sources(&prior, revision, recipe)?;
            }
        }
        let mut snapshots = Snapshots::new(self);
        let mut edits = BTreeMap::new();
        let mut merge = Merge::clean(onto);
        let mut removals = Vec::new();
        let mut concurrent = Vec::new();
        let mut unchanged_sources = HashMap::new();
        let mut dirs = HashSet::new();
        let mut check_renames = |path: &RepoPath| {
            dirs.insert(path.ancestors().nth(1).unwrap_or_default());
        };
        let mut complete = true;
        for step in &recipe.steps {
            let (paths, transfer) = match step {
                Step::Rename(paths) => (paths, None),
                Step::Move(t) => (&t.paths, Some(t)),
                Step::Write(_) => continue,
                Step::Resolve(_) => return fallback(),
            };
            let Some(destination) = changes.remove(&paths.to).or_else(|| {
                transfer.and_then(|_| drafts.get(&paths.to).map(FileChange::unchanged))
            }) else {
                complete = false;
                continue;
            };
            let dest = snapshots.entry_at(onto, &destination.path)?;
            if destination.old == destination.new && dest.is_none() {
                check_renames(&destination.path);
            }
            let Some(source) = changes.remove(&paths.from) else {
                if let Some(t) = transfer
                    && dest != destination.new
                {
                    unchanged_sources.insert(paths.from, (t, destination.path));
                }
                complete = false;
                continue;
            };
            let current = snapshots.entry_at(onto, &source.path)?;
            let original = drafts.get(&paths.from).map_or(source.old, |file| file.new);
            let mut others = accepted.remove(&paths.to).unwrap_or_default();
            let recorded = !others.is_empty();
            if let Some(t) = transfer {
                for i in (0..others.len()).rev() {
                    let other = &others[i];
                    if other.matches(self, t, original)? {
                        let tree = self.base_snapshot(other.base)?;
                        if other.base == revision.base
                            || (snapshots.entry_at(tree, &source.path)? == source.old
                                && snapshots.entry_at(tree, &destination.path)? == destination.old)
                        {
                            others.swap_remove(i);
                        }
                    }
                }
            }
            let replaced = if let Some(t) = transfer {
                current != source.old
                    && if dest == destination.new && recorded {
                        !others.is_empty()
                    } else {
                        destination.replaces_lines(
                            self,
                            &source,
                            [paths.from, paths.to].map(|key| drafts.get(&key)),
                            t,
                        )?
                    }
            } else {
                false
            };
            if let Some(t) = transfer
                && current != source.new
                && (dest != destination.old || drafts.contains_key(&paths.to))
            {
                concurrent.push((t, source.clone(), destination.clone(), others));
            }
            if let Some(t) = transfer
                && let Some(draft) = drafts.get(&paths.from)
            {
                complete = false;
                if current != draft.old
                    && (dest != destination.new || replaced)
                    && self.removes_lines(
                        draft.new,
                        draft.old,
                        current,
                        t,
                        Some((&source, &destination, originals.remove(&paths.from))),
                    )?
                {
                    removals.push((paths.clone(), None, destination.path, replaced));
                }
                continue;
            }
            let movement = Movement {
                source: &source,
                destination: &destination,
                destination_input: drafts
                    .get(&paths.to)
                    .map_or(destination.old, |file| file.new),
            };
            let same_destination = dest == destination.old;
            match movement.replay(self, transfer, current, same_destination, &mut merge)? {
                Replay::Install(target) => {
                    edits.insert(source.path, source.new);
                    edits.insert(destination.path, Some(target));
                }
                Replay::CheckRemoval => {
                    if current == source.new && dest == destination.old {
                        edits.insert(destination.path.clone(), destination.new);
                    } else if current != source.new || dest != destination.new {
                        complete = false;
                    }
                    if current != source.old && (dest != destination.new || replaced) {
                        removals.push((
                            paths.clone(),
                            Some((source.path, current)),
                            destination.path,
                            replaced,
                        ));
                    }
                }
                Replay::Merge => {
                    complete = false;
                    if current == source.old || (dest == destination.new && !replaced) {
                        continue;
                    }
                    let removed = match transfer {
                        Some(t) => {
                            current == source.new
                                || self.removes_lines(
                                    source.old,
                                    source.old,
                                    current,
                                    t,
                                    Some((&source, &destination, None)),
                                )?
                        }
                        None => current.is_none_or(|entry| {
                            !matches!(entry.kind, EntryKind::File | EntryKind::Executable)
                        }),
                    };
                    if removed {
                        removals.push((paths.clone(), None, destination.path, replaced));
                    }
                }
            }
        }
        if complete {
            for change in changes.into_values() {
                let now = snapshots.entry_at(onto, &change.path)?;
                if now != change.old && now != change.new {
                    complete = false;
                    break;
                }
                edits.insert(change.path, change.new);
            }
        }
        let replayed = if complete {
            merge.finish(self, edits)?
        } else {
            None
        };
        let installed = replayed.is_some();
        let mut result = match replayed {
            Some(merged) => merged,
            None => fallback()?,
        };
        if !unchanged_sources.is_empty() {
            for change in self.diff(base, onto)? {
                let key = Recipe::key(&change.path);
                if let Some((t, to)) = unchanged_sources.remove(&key) {
                    if change.new.is_none() {
                        check_renames(&change.path);
                    }
                    let input = drafts.get(&key).map_or(change.old, |file| file.new);
                    if self.removes_lines(input, change.old, change.new, t, None)? {
                        removals.push((t.paths.clone(), None, to, false));
                    }
                }
            }
        }
        for dir in dirs {
            let mut read = |tree| -> Result<Tree, StoreError> {
                match snapshots.entry_at(tree, &dir)?.and_then(TreeEntry::subtree) {
                    Some(id) => self.get(id),
                    None => Ok(Tree::default()),
                }
            };
            let (old, target, pending) = (read(base)?, read(onto)?, read(revision.snapshot)?);
            for (from, to, _) in Self::exact_renames(&old, &target, &pending, PartialEq::eq) {
                result
                    .renamed
                    .insert(Recipe::key(&dir.join(from)), dir.join(to));
            }
        }
        if removals.is_empty() && concurrent.is_empty() {
            return Ok(result);
        }
        snapshots.include(&result.objects)?;
        let mut disputed = Vec::new();
        for (transfer, source, mut destination, mut others) in concurrent {
            if let Some(to) = result.renamed.get(&transfer.paths.to) {
                destination.path.clone_from(to);
                if let Some(moved) = accepted.remove(&Recipe::key(to)) {
                    others.extend(moved);
                }
            }
            let path = result
                .renamed
                .get(&transfer.paths.from)
                .unwrap_or(&source.path);
            let current = snapshots.entry_at(onto, path)?;
            let target = snapshots.entry_at(onto, &destination.path)?;
            let Some(file) = snapshots.entry_at(result.tree, path)? else {
                continue;
            };
            if Some(file) == current {
                continue;
            }
            let inputs = [transfer.paths.from, transfer.paths.to].map(|key| drafts.get(&key));
            let overlap = RecordedMove::overlaps(
                &others,
                &mut snapshots,
                &result,
                transfer,
                [
                    inputs[0].map_or(source.old, |file| file.new),
                    inputs[1].map_or(destination.old, |file| file.new),
                    target,
                ],
                [&source, &destination],
            )?;
            let disputed_move = if overlap {
                true
            } else if installed && current != source.old && target == destination.old {
                if let Some(draft) = inputs[1] {
                    snapshots.competing_replacement([base, onto], transfer, &source, draft)?
                } else {
                    false
                }
            } else {
                result.move_needs_review(
                    &mut snapshots,
                    transfer,
                    inputs,
                    [&source, &destination],
                    [base, onto],
                    [current, Some(file), target],
                )?
            };
            if disputed_move {
                disputed.push(Conflicted {
                    path: path.clone(),
                    written: Some(file.id),
                    hunks: Vec::new(),
                });
            }
        }
        for (paths, source, to, replaced) in removals {
            if result.renamed.contains_key(&paths.from) {
                continue;
            }
            let to = result.renamed.get(&paths.to).unwrap_or(&to);
            let dest = snapshots.entry_at(onto, to)?;
            if let Some((from, current)) = source
                && snapshots.entry_at(result.tree, &from)? != current
            {
                continue;
            }
            if let Some(file) = snapshots.entry_at(result.tree, to)?
                && (replaced || Some(file) != dest)
            {
                disputed.push(Conflicted {
                    path: to.clone(),
                    written: Some(file.id),
                    hunks: Vec::new(),
                });
            }
        }
        result.conflicts = Conflicts::new(disputed).with(result.conflicts);
        Ok(result)
    }
}
