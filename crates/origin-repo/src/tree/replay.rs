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

type Destinations = HashMap<Digest, HashSet<Digest>>;

#[derive(Default)]
struct RenameIndex {
    known: HashMap<Digest, RepoPath>,
    moved: HashSet<Digest>,
    tree: Option<TreeId>,
    paths: HashMap<ObjectId, HashSet<Digest>>,
}

impl RenameIndex {
    /// Skips building the index if every tracked destination has different
    /// contents from the changed files in the older snapshot.
    fn may_match<P: Platform>(
        &self,
        store: &Store<P>,
        tree: TreeId,
        names: &Destinations,
        older: &HashSet<ObjectId>,
    ) -> Result<bool, StoreError> {
        if self.tree.is_some() {
            return Ok(true);
        }
        let mut snapshots = Snapshots::new(store);
        for key in names.keys() {
            let Some(path) = self.known.get(key) else {
                if self.moved.contains(key) && !names[key].contains(key) {
                    continue;
                }
                return Ok(true);
            };
            if snapshots
                .entry_at(tree, path)?
                .is_some_and(|entry| older.contains(&entry.id))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Indexes file names by content on the first inferred rename. On
    /// subsequent lookups only the differences between snapshots matter.
    fn update<P: Platform>(&mut self, store: &Store<P>, tree: TreeId) -> Result<(), StoreError> {
        for file in store.diff_at(&RepoPath::root(), self.tree, Some(tree))? {
            let path = Recipe::key(&file.path);
            if let Some(old) = file.old
                && let Entry::Occupied(mut set) = self.paths.entry(old.id)
            {
                set.get_mut().remove(&path);
                if set.get().is_empty() {
                    set.remove();
                }
            }
            if let Some(new) = file.new {
                self.paths.entry(new.id).or_default().insert(path);
            }
        }
        self.tree = Some(tree);
        Ok(())
    }
}

struct MoveSnapshot {
    tree: TreeId,
    parents: Vec<AcceptanceId>,
    moved: Option<(RevisionId, Revision)>,
    renames: HashMap<Digest, Digest>,
    names: Rc<Destinations>,
}

impl MoveSnapshot {
    /// Collects destination names from every path to this landing.
    fn include(&mut self, names: Rc<Destinations>) {
        if self.names.is_empty() {
            self.names = names;
        } else if !Rc::ptr_eq(&self.names, &names) {
            let map = Rc::make_mut(&mut self.names);
            for (&name, keys) in names.iter() {
                map.entry(name).or_default().extend(keys);
            }
        }
    }

    /// Records explicit rename pairs and returns whether the plan moved lines.
    fn record(&mut self, recipe: &Recipe, index: &mut RenameIndex) -> bool {
        let mut moved = false;
        for step in &recipe.steps {
            match step {
                Step::Rename(paths) => {
                    self.renames.insert(paths.to, paths.from);
                }
                Step::Move(t) => {
                    index.moved.insert(t.paths.to);
                    moved = true;
                }
                _ => {}
            }
        }
        moved
    }

    /// Follows exact renames back one landing. For identical files, a recorded
    /// rename picks the destination. Otherwise retain all possible matches.
    fn follow_back(
        renames: &HashMap<Digest, Digest>,
        mut pairs: Vec<(Digest, Digest)>,
        names: &mut Rc<Destinations>,
    ) {
        pairs.extend(
            renames
                .iter()
                .filter_map(|(&to, &from)| names.contains_key(&to).then_some((to, from))),
        );
        if pairs.is_empty() {
            return;
        }
        let sources: HashSet<_> = renames.values().copied().collect();
        let map = Rc::make_mut(names);
        let mut previous = Destinations::new();
        for &(to, from) in &pairs {
            if to == from || !sources.contains(&from) || renames.get(&to) == Some(&from) {
                previous.entry(from).or_default().extend(&map[&to]);
            }
        }
        for (to, _) in pairs {
            map.remove(&to);
        }
        for (name, keys) in previous {
            map.entry(name).or_default().extend(keys);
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

    /// Pairs exact renames between snapshots. Walking backwards, trust a
    /// recorded pair only if the landing removed the source and carried its
    /// contents to the destination. An edited rename can have several origins.
    fn destination_renames(
        &self,
        before: TreeId,
        after: TreeId,
        names: &Destinations,
        index: &mut RenameIndex,
        history: Option<&mut HashMap<Digest, Digest>>,
    ) -> Result<Vec<(Digest, Digest)>, StoreError> {
        let changes = self.diff(before, after)?;
        let mut pairs = Vec::new();
        if index.tree.is_none() {
            for file in &changes {
                let key = Recipe::key(&file.path);
                if names.contains_key(&key) {
                    index.known.insert(key, file.path.clone());
                }
            }
        }
        let Some(renames) = history else {
            let mut removed = HashMap::new();
            for file in &changes {
                if let Some(old) = file.old
                    && file.new.is_none()
                    && let key = Recipe::key(&file.path)
                    && names.contains_key(&key)
                {
                    removed.entry(old.id).or_insert_with(Vec::new).push(key);
                }
            }
            for file in changes {
                if let Some(new) = file.new
                    && file.old.is_none()
                {
                    let name = Recipe::key(&file.path);
                    if let Some(keys) = removed.get(&new.id) {
                        index.known.insert(name, file.path);
                        pairs.extend(keys.iter().map(|&key| (key, name)));
                    }
                }
            }
            return Ok(pairs);
        };
        if !renames.is_empty() {
            let by_path: HashMap<_, _> = changes
                .iter()
                .map(|file| (Recipe::key(&file.path), file))
                .collect();
            renames.retain(|&to, from| {
                let Some(source) = by_path.get(from).filter(|file| file.old.is_none()) else {
                    return false;
                };
                let destination = by_path.get(&to);
                if destination.is_some_and(|file| file.old == source.new) {
                    if names.get(&to).is_some_and(|keys| !keys.contains(&to))
                        && index.moved.contains(&to)
                    {
                        pairs.push((to, to));
                    }
                    return true;
                }
                if names.contains_key(&to) {
                    pairs.push((to, *from));
                    if destination.is_none_or(|file| file.new.is_some()) {
                        pairs.push((to, to));
                    }
                }
                false
            });
        }
        let older: HashSet<_> = changes
            .iter()
            .filter_map(|file| file.new.map(|e| e.id))
            .collect();
        let mut displaced = Vec::new();
        for file in &changes {
            if let Some(entry) = file.old
                && let key = Recipe::key(&file.path)
                && names.contains_key(&key)
                && !renames.contains_key(&key)
                && (file.new.is_some() || !older.contains(&entry.id))
                && index.moved.iter().any(|&path| path != key)
            {
                displaced.push(key);
                pairs.push((key, key));
                pairs.extend(index.moved.iter().map(|&path| (key, path)));
            }
        }
        if !displaced.is_empty() {
            for file in &changes {
                if file.old.is_none() {
                    let path = Recipe::key(&file.path);
                    index.known.insert(path, file.path.clone());
                    pairs.extend(displaced.iter().map(|&key| (key, path)));
                }
            }
        }
        if older.is_empty() || !index.may_match(self, before, names, &older)? {
            return Ok(pairs);
        }
        index.update(self, after)?;
        let mut touched = HashSet::new();
        for file in &changes {
            let key = Recipe::key(&file.path);
            touched.insert(key);
            if let Some(entry) = file.old
                && names.contains_key(&key)
                && !renames.contains_key(&key)
                && let Some(paths) = index.paths.get(&entry.id)
            {
                if file.new.is_some() {
                    pairs.push((key, key));
                }
                pairs.extend(paths.iter().map(|&path| (key, path)));
            }
        }
        for id in older {
            let paths = &index.paths[&id];
            if paths.len() > 1 {
                for &key in paths {
                    if names.contains_key(&key)
                        && !renames.contains_key(&key)
                        && !touched.contains(&key)
                    {
                        pairs.extend(paths.iter().map(|&path| (key, path)));
                    }
                }
            }
        }
        Ok(pairs)
    }

    /// Collects paths to earlier moves in postorder, then follows names from
    /// the tip so each shared ancestor sees the names from every branch.
    /// Visits moves into pending destinations since the base, including
    /// exact renames and moves merged from other targets. Skips inherited plans.
    /// Use `fetch` for missing records and `need` for intermediate snapshots.
    /// The visitor gets each revision, matching parents and possible destinations.
    /// Return the input tree if a comparison ruled out exact renames.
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
            &Destinations,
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
        let mut index = RenameIndex::default();
        for (old, name) in
            self.destination_renames(base_tree, onto, &destinations, &mut index, None)?
        {
            destinations.remove(&old);
            destinations.insert(name, HashSet::from([name]));
        }
        if destinations
            .keys()
            .any(|key| !index.known.contains_key(key))
        {
            for file in self.diff(plan.input, revision.snapshot)? {
                let key = Recipe::key(&file.path);
                if destinations.contains_key(&key) {
                    index.known.insert(key, file.path);
                }
            }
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
        let mut history = Vec::new();
        let mut positions = HashMap::new();
        let mut next = vec![(tip, None::<MoveSnapshot>)];
        let mut seen = HashSet::new();
        let mut through = HashMap::from([(base.body().target, Some(base.body().seq))]);
        let empty = Rc::new(Destinations::new());
        while let Some((id, exit)) = next.pop() {
            if let Some(mut node) = exit {
                node.parents.retain(|p| positions.contains_key(p));
                if node.moved.is_some() || !node.parents.is_empty() {
                    positions.insert(id, history.len());
                    history.push(node);
                }
                continue;
            }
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
            let mut node = MoveSnapshot {
                tree: body.state,
                parents: Self::move_parents(body).collect(),
                moved: None,
                renames: HashMap::new(),
                names: Rc::clone(&empty),
            };
            if let [Source::Revision(r)] = body.landed[..]
                && let other = self.get_or_fetch(r, &mut fetch)?
                && other.snapshot == body.state
                && let Work::Plan(recipe) = &other.work
                && node.record(recipe, &mut index)
                && !inherited.contains(&(other.change, recipe.input, recipe.digest))
            {
                node.moved = Some((r, other));
            }
            next.push((id, Some(node)));
            next.extend(Self::move_parents(body).map(|p| (p, None)));
        }
        let Some(head) = history.last_mut() else {
            return Ok(());
        };
        let mut names = Rc::new(destinations);
        if head.tree != onto {
            need(tip)?;
            let mut inferred = HashMap::new();
            let pairs =
                self.destination_renames(onto, head.tree, &names, &mut index, Some(&mut inferred))?;
            MoveSnapshot::follow_back(&inferred, pairs, &mut names);
        }
        head.include(names);
        while let Some(node) = history.pop() {
            let names = node.names;
            let mut unchanged_paths = None;
            if let Some((r, other)) = node.moved
                && let Work::Plan(recipe) = &other.work
                && recipe
                    .steps
                    .iter()
                    .any(|step| matches!(step, Step::Move(t) if names.contains_key(&t.paths.to)))
            {
                let matching: Vec<_> = parents
                    .iter()
                    .filter(|parent| {
                        matches!(&parent.work, Work::Plan(plan) if recipe.steps.iter().any(|s|
                        matches!(s, Step::Move(_)) && plan.steps.contains(s)))
                    })
                    .collect();
                unchanged_paths = visit(r, other, &matching, &names)?;
            }
            for parent in node.parents {
                let older = &mut history[positions[&parent]];
                let mut branch = Rc::clone(&names);
                if node.tree != older.tree
                    && (unchanged_paths != Some(older.tree) || index.moved.len() != 1)
                {
                    need(parent)?;
                    let mut renames = node.renames.clone();
                    let pairs = self.destination_renames(
                        node.tree,
                        older.tree,
                        &branch,
                        &mut index,
                        Some(&mut renames),
                    )?;
                    MoveSnapshot::follow_back(&renames, pairs, &mut branch);
                }
                older.include(branch);
            }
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
    /// Returns the input if every tracked path changed without taking another’s contents.
    fn record_moves(
        &self,
        other: Revision,
        parents: &[&Revision],
        names: &Destinations,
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
        let inputs: HashSet<_> = files.values().filter_map(|f| f.new.map(|e| e.id)).collect();
        let unchanged_paths = names.keys().all(|name| {
            files
                .get(name)
                .is_some_and(|file| file.old.is_some_and(|e| !inputs.contains(&e.id)))
        }) && !plan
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
                    transfer: t,
                    base: other.base,
                };
                for &destination in destinations {
                    moves.entry(destination).or_default().push(recorded.clone());
                }
            }
        }
        Ok(unchanged_paths.then_some(plan.input))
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
            accepted = self.accepted_moves(tip, revision, [base, onto])?;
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
            let disputed_move = if !others.is_empty() {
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
