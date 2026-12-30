//! Replay checked transfers on a newer target.

use std::borrow::Cow;
use std::cell::LazyCell;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;

use origin_shared::object::work::{Paths as MovePaths, Recipe, Step, Transfer, Work, Write};
use origin_shared::object::{PathChanges, TreeLayout};
use origin_shared::{
    Acceptance, AcceptanceBody, AcceptanceId, Digest, ObjectId, RecordId, Revision, RevisionId,
    Source,
};

use super::removal::{Insertion, RecordedMove, Restoration, WrittenMove};
use super::{
    Conflicted, Conflicts, EncodedObject, EntryKind, FileChange, HashMap, Merge, OnConflict,
    Platform, RecordedRenames, RepoPath, Snapshots, Store, StoreError, Tree, TreeEntry, TreeId,
};

/// How an earlier move destination could have reached the current file.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MovePath {
    /// An unchanged name, a recorded rename or a match by identical contents.
    Exact,
    /// The earlier file disappeared when the destination changed.
    Removed,
    /// The earlier file could have been copied or overwritten.
    Possible,
}

type MoveGap = (RepoPath, u64);
/// Each input range can reach several later gaps or stay in its file (None).
pub(super) type MoveRanges = BTreeSet<((u64, u64), Option<MoveGap>)>;
type StagedRanges = HashMap<RepoPath, MoveRanges>;
type Paths = HashMap<RepoPath, MovePath>;
type Destinations = HashMap<RepoPath, Paths>;
type Aliases = HashMap<RepoPath, BTreeSet<RepoPath>>;
type RenamePairs = Vec<(RepoPath, RepoPath, MovePath)>;

/// Recorded transfers that can carry a moved line on to another file.
#[derive(Default)]
struct Transfers {
    paths: HashMap<RepoPath, Vec<RepoPath>>,
    renamed: HashMap<RepoPath, RepoPath>,
    ranges: StagedRanges,
    incoming: HashSet<RepoPath>,
    deleted: HashSet<RepoPath>,
    edits: HashMap<RepoPath, Option<FileChange>>,
}

impl Transfers {
    fn record(&mut self, plan: &Recipe) {
        for step in &plan.steps {
            let paths = match step {
                Step::Rename(p) | Step::WriteFrom(p) => {
                    self.renamed.insert(p.from.clone(), p.to.clone());
                    p
                }
                Step::Move(t) => &t.paths,
                _ => continue,
            };
            self.paths
                .entry(paths.from.clone())
                .or_default()
                .push(paths.to.clone());
        }
    }

    /// Fold a simultaneous set of renames into the later history.
    fn rename<P: Platform>(
        &mut self,
        store: &Store<P>,
        node: &MoveSnapshot,
        peer: &HashMap<RepoPath, FileChange>,
    ) -> Result<(), StoreError> {
        for key in &node.deleted {
            self.deleted.insert(key.clone());
            self.renamed.remove(key);
            self.paths.remove(key);
            self.ranges.remove(key);
            self.edits.remove(key);
        }
        for (_, file) in &node.staging {
            let key = file.path.clone();
            if peer.contains_key(&key) && file.drops_lines(store)? {
                self.edits
                    .entry(key.clone())
                    .or_insert_with(|| node.cuts.contains_key(&key).then(|| file.clone()));
            }
        }
        let pairs = node
            .renamed_paths()
            .map(|(from, to)| {
                (
                    from,
                    to.clone(),
                    (!self.deleted.contains(&to))
                        .then(|| self.renamed.get(&to).cloned().unwrap_or(to.clone())),
                    self.ranges.get(&to).cloned(),
                )
            })
            .collect::<Vec<_>>();
        for (from, immediate, to, ranges) in pairs {
            self.incoming.insert(immediate.clone());
            self.paths.entry(from.clone()).or_default().push(immediate);
            if let Some(to) = to {
                self.deleted.remove(&from);
                self.renamed.insert(from.clone(), to);
            } else {
                self.deleted.insert(from.clone());
                self.renamed.remove(&from);
            }
            if let Some(ranges) = ranges {
                self.ranges.insert(from, ranges);
            } else {
                self.ranges.remove(&from);
            }
        }
        Ok(())
    }

    /// Partition a move where a later transfer takes only part of its output.
    /// Each part keeps the input gap of the move that delivers it.
    fn split<P: Platform>(
        &self,
        store: &Store<P>,
        tree: TreeId,
        plan: &mut Recipe,
    ) -> Result<Vec<(Step, Option<MoveGap>)>, StoreError> {
        let mut files = None;
        let mut steps = Vec::with_capacity(plan.steps.len());
        for step in std::mem::take(&mut plan.steps) {
            if let Step::Move(t) = &step
                && let Some(later) = self.ranges.get(&t.paths.to).filter(|r| !r.is_empty())
                && t.start.checked_add(t.count).is_some()
            {
                let changes = match &files {
                    Some(changes) => changes,
                    None => files.insert(
                        store
                            .diff(plan.input, tree)?
                            .into_iter()
                            .map(|file| (file.path.clone(), file))
                            .collect(),
                    ),
                };
                let mapped = FileChange::insertion_ranges(store, changes, t, later)?;
                let later = mapped.as_ref().unwrap_or(later);
                let first = t.before;
                let end = first.saturating_add(t.count);
                let mut cuts = vec![first, end];
                for &((start, count), _) in later {
                    cuts.extend(
                        [start, start.saturating_add(count)]
                            .into_iter()
                            .filter(|&i| first < i && i < end),
                    );
                }
                cuts.sort_unstable();
                cuts.dedup();
                for span in cuts.windows(2) {
                    let mut part = t.clone();
                    part.start += span[0] - first;
                    part.count = span[1] - span[0];
                    let destinations = later
                        .iter()
                        .filter(|&&((start, count), _)| {
                            start <= span[0] && span[1] <= start.saturating_add(count)
                        })
                        .map(|(_, to)| to)
                        .collect::<BTreeSet<_>>();
                    if destinations.is_empty() {
                        steps.push((Step::Move(part), None));
                    } else {
                        steps.extend(
                            destinations
                                .into_iter()
                                .map(|to| (Step::Move(part.clone()), to.clone())),
                        );
                    }
                }
            } else {
                steps.push((step, None));
            }
        }
        Ok(steps)
    }

    /// Trace temporary endpoints to unique paths in the final diff.
    fn project<P: Platform>(
        &mut self,
        store: &Store<P>,
        tree: TreeId,
        plan: &mut Recipe,
        [own, peer]: [&HashMap<RepoPath, FileChange>; 2],
        matching_moves: bool,
        inputs: &mut Vec<Transfer>,
    ) -> Result<bool, StoreError> {
        let mut overlaps = false;
        let mut snapshots = Snapshots::new(store);
        let vacated: HashSet<_> = FileOrigins::rename_pairs(plan)
            .map(|(from, _)| from)
            .collect();
        let mut edges = Vec::new();
        for (step, next_move) in self.split(store, tree, plan)? {
            plan.steps.push(step);
            let Some(Step::Move(t)) = plan.steps.last_mut() else {
                continue;
            };
            let original = t.paths.clone();
            for key in [&mut t.paths.from, &mut t.paths.to] {
                if let Some(next) = self.renamed.get(key).cloned() {
                    let follow = match (own.get(key), own.get(&next)) {
                        (Some(old), Some(new)) if old.new.is_none() && new.old.is_none() => {
                            *key == original.to
                                && (vacated.contains(key)
                                    || new.new != snapshots.entry_at(plan.input, &old.path)?
                                    || new.new == snapshots.entry_at(tree, &old.path)?)
                        }
                        (Some(old), None) => old.new.is_some(),
                        _ => true,
                    };
                    if follow {
                        *key = next;
                    }
                }
                if own.contains_key(key) || self.incoming.contains(key) {
                    continue;
                }
                let next = self.onward(key);
                let mut live = next.into_iter().filter(|k| own.contains_key(k));
                if let (Some(to), None) = (live.next(), live.next()) {
                    *key = to;
                }
            }
            let (to, before) = next_move.clone().unwrap_or((t.paths.to.clone(), t.before));
            let mut input = t.clone();
            input.paths.from = original.from.clone();
            input.paths.to = to.clone();
            input.before = before;
            inputs.push(input);
            edges.push((original.from.clone(), original.to.clone()));
            if own.get(&to).is_some_and(|file| file.new.is_some()) {
                t.paths.to = to;
            }
            if t.paths != original {
                if t.paths.from == t.paths.to
                    || matching_moves
                        && [t.paths.from.clone(), t.paths.to.clone()]
                            .iter()
                            .all(|k| own.get(k) == peer.get(k))
                {
                    t.paths = original;
                } else {
                    let input = t.original.get_or_insert(original);
                    if next_move.is_some() {
                        input.to = t.paths.to.clone();
                        t.replaced = 0;
                    }
                    t.before = before;
                }
            }
            if t.replaced == 0
                && let Some(other) = peer.get(&t.paths.to)
                && let Some(cut) = self.edits.get(&t.paths.to)
            {
                let path = &other.path;
                let later = FileChange {
                    old: snapshots.entry_at(tree, path)?,
                    new: own.get(&t.paths.to).map_or(other.old, |file| file.new),
                    path: path.clone(),
                };
                let base = snapshots.entry_at(plan.input, path)?;
                if let Some(replacement) = later.collapsed_replacement(
                    store,
                    [base, other.new],
                    t,
                    cut.as_ref() != Some(&later),
                )? {
                    *t = replacement;
                }
            }
            overlaps |= t
                .original
                .as_ref()
                .is_some_and(|p| t.replaced > 0 && peer.contains_key(&p.to))
                || peer.contains_key(&t.paths.from)
                || peer.contains_key(&t.paths.to)
                || (!matching_moves && !own.contains_key(&t.paths.to));
        }
        for (from, to) in edges {
            self.incoming.insert(to.clone());
            self.paths.entry(from).or_default().push(to);
        }
        Ok(overlaps)
    }

    fn onward(&self, destination: &RepoPath) -> HashSet<RepoPath> {
        let mut reached = HashSet::new();
        let mut next = vec![destination.clone()];
        while let Some(path) = next.pop() {
            if reached.insert(path.clone())
                && let Some(paths) = self.paths.get(&path)
            {
                next.extend(paths.iter().cloned());
            }
        }
        reached.remove(destination);
        reached
    }
}

impl MovePath {
    /// A chain is only as certain as its weakest link. Keep the strongest
    /// chain to each destination when histories meet.
    fn extend(self, names: &mut Destinations, from: RepoPath, paths: &Paths) {
        let known = names.entry(from).or_default();
        for (name, &path) in paths {
            let chain = self.max(path);
            known
                .entry(name.clone())
                .and_modify(|p| *p = chain.min(*p))
                .or_insert(chain);
        }
    }
}

/// A changed destination on a path back from the target.
pub enum DestinationVersion {
    File {
        name: RepoPath,
        at: RepoPath,
        path: MovePath,
        entry: TreeEntry,
    },
    Renamed(Aliases),
}

impl DestinationVersion {
    /// Follows a moved block to the last known name of its file.
    pub(super) fn latest_path<'a>(
        versions: &'a [Self],
        path: &'a RepoPath,
    ) -> Option<&'a RepoPath> {
        let mut latest = path;
        for version in versions.iter().rev() {
            if let Self::Renamed(pairs) = version
                && let Some(destinations) = pairs.get(latest)
            {
                if destinations.len() != 1 {
                    return None;
                }
                latest = destinations.first()?;
            }
        }
        Some(latest)
    }

    /// Yields edits in landing order, marking which touched the earlier
    /// move's file under the name it had at the time.
    pub(super) fn history(
        versions: &[Self],
        earlier: RepoPath,
        names: [RepoPath; 2],
    ) -> impl Iterator<Item = (bool, MovePath, TreeEntry)> + Clone {
        let mut paths = HashSet::from([earlier]);
        versions.iter().rev().filter_map(move |v| match v {
            Self::Renamed(pairs) => {
                let mut renamed = Vec::new();
                for (from, destinations) in pairs {
                    if paths.remove(from) {
                        renamed.extend(destinations.iter().cloned());
                    }
                }
                paths.extend(renamed);
                None
            }
            Self::File {
                name,
                at,
                path,
                entry,
            } => names
                .contains(name)
                .then_some((paths.contains(at), *path, *entry)),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Pull {
    base: origin_shared::Base,
    onto: origin_shared::Base,
}

/// Saved trees between two pulls, from newest to oldest.
#[derive(Default)]
struct PullEdits {
    saves: Vec<PullSave>,
    /// Later saves on paths carried through another pull, including target edits.
    carried: Vec<SavedChoices>,
}

struct SavedChoices {
    tree: TreeId,
    renamed: Vec<RepoPath>,
    files: Vec<FileChange>,
}

struct PullSave {
    record: Option<RecordId>,
    tree: TreeId,
    renamed: Vec<(RepoPath, RepoPath)>,
}

impl PullEdits {
    fn carried_paths(&self) -> impl Iterator<Item = RepoPath> + '_ {
        self.carried.iter().flat_map(|save| {
            save.files
                .iter()
                .map(|file| file.path.clone())
                .chain(save.renamed.iter().cloned())
        })
    }

    fn remember(&mut self, current: &Revision, parent: &Revision, record: Option<RecordId>) {
        if current.snapshot != parent.snapshot && current.base == parent.base {
            let renamed = match &current.work {
                Work::Plan(plan) if plan.input == parent.snapshot => {
                    FileOrigins::rename_pairs(plan).collect()
                }
                _ => Vec::new(),
            };
            self.saves.push(PullSave {
                record,
                tree: current.snapshot,
                renamed,
            });
        }
    }

    /// Track exact choices across partial saves, including temporary deletions.
    fn changes<P: Platform, E: From<StoreError>>(
        &mut self,
        store: &Store<P>,
        draft: (RevisionId, &Revision),
        (pull, record): (&Revision, Option<RecordId>),
        convergence: Option<&Convergence>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<PullResolution, E> {
        if let Some(record) = record {
            need(pull.base.into(), Vec::new())?;
            need(record, Vec::new())?;
        }
        let mut tree = pull.snapshot;
        let target_tree = store.base_snapshot(pull.base)?;
        let pulled = store.diff(target_tree, tree)?;
        let saves = std::mem::take(&mut self.saves);
        let carried = std::mem::take(&mut self.carried);
        let mut resolution = PullResolution {
            changes: pulled.iter().map(|file| file.path.clone()).collect(),
            ..PullResolution::default()
        };
        if saves.is_empty() && carried.is_empty() {
            return Ok(resolution);
        }
        need(RecordId::Revision(draft.0), Vec::new())?;
        need(draft.1.base.into(), Vec::new())?;
        let before = store.base_snapshot(draft.1.base)?;
        let mut snapshots = Snapshots::new(store);
        let mut pending = HashMap::new();
        for file in &pulled {
            if let Some(target) = file.old
                && let original = snapshots.entry_at(draft.1.snapshot, &file.path)?
                && original != Some(target)
            {
                let key = file.path.clone();
                if file.new == original {
                    resolution.start_draft(key.clone(), 0, original.is_some());
                    if original.is_none() || snapshots.entry_at(before, &file.path)? == Some(target)
                    {
                        resolution.unchanged.insert(key.clone());
                    }
                }
                resolution
                    .versions
                    .insert(key.clone(), [file.old, file.new, original]);
                pending.insert(key, (target, original));
            }
        }
        if !pending.is_empty() {
            for file in &pulled {
                let key = file.path.clone();
                if file.old.is_none()
                    && !convergence.is_some_and(|history| history.after_pull.contains(&key))
                {
                    resolution.added.insert(key);
                }
            }
        }
        let changes = saves.into_iter().rev().map(|save| {
            if let Some(record) = save.record {
                need(record, Vec::new())?;
            }
            let files = store.diff(tree, save.tree)?;
            tree = save.tree;
            let choices = SavedChoices {
                tree: save.tree,
                renamed: save
                    .renamed
                    .iter()
                    .flat_map(|(from, to)| [from.clone(), to.clone()])
                    .collect(),
                files,
            };
            Ok::<_, E>((choices, save.renamed))
        });
        let carried = carried.into_iter().map(|save| Ok((save, Vec::new())));
        for (i, save) in changes.chain(carried).enumerate() {
            let index = i + 1;
            let (mut save, renamed) = save?;
            let inferred = FileOrigins::exchanges(save.files.iter(), renamed.iter().cloned());
            let mut destinations = HashMap::new();
            for (from, to) in renamed.into_iter().chain(inferred) {
                destinations.insert(to, resolution.added.remove(&from));
            }
            for (to, &added) in &destinations {
                if added {
                    resolution.added.insert(to.clone());
                } else {
                    resolution.added.remove(to);
                }
            }
            for key in &save.renamed {
                resolution.end_draft(key, index);
                pending.remove(key);
            }
            for file in &save.files {
                let key = file.path.clone();
                if file.old.is_none()
                    && !destinations.contains_key(&key)
                    && snapshots.entry_at(target_tree, &file.path)?.is_none()
                {
                    resolution.added.insert(key.clone());
                }
                resolution.end_draft(&key, index);
                let Some(&(target, original)) = pending.get(&key) else {
                    if file.new.is_none() {
                        resolution.added.remove(&key);
                    }
                    if !resolution.changes.contains(&key)
                        && let Some(original) = snapshots.entry_at(draft.1.snapshot, &file.path)?
                    {
                        if file.old == Some(original) && !resolution.draft.contains_key(&key) {
                            resolution.start_draft(key.clone(), 0, false);
                            resolution.end_draft(&key, index);
                        }
                        if file.new == Some(original) {
                            resolution.start_draft(key.clone(), index, false);
                        }
                        if let Some(entry) = snapshots.entry_at(pull.snapshot, &file.path)?
                            && snapshots.entry_at(before, &file.path)? == Some(original)
                        {
                            resolution.unchanged.insert(key.clone());
                            if entry != original {
                                resolution.target_edits.insert(key);
                            }
                        }
                    }
                    continue;
                };
                if file.new == Some(target) {
                    resolution.restored.insert(key, index);
                } else {
                    let mut kept = original.is_some();
                    if file.old.is_none() {
                        resolution.kept.remove(&key);
                        resolution.copies.remove(&key);
                        if resolution.restored.remove(&key).is_some() && file.new == original {
                            for source in pulled.iter().filter(|f| f.old == original) {
                                if snapshots.entry_at(save.tree, &source.path)? == original {
                                    kept = false;
                                    resolution.copies.insert(key.clone(), index);
                                    break;
                                }
                            }
                        }
                    } else if file.new == original && file.old != Some(target) {
                        resolution.restored.remove(&key);
                    }
                    if file.new == original {
                        resolution.start_draft(key, index, kept);
                    } else {
                        if file.old.is_none() {
                            resolution.copies.insert(key.clone(), index);
                        }
                        resolution.start_entry(key, index, DraftMatch::Edited(file.new));
                    }
                }
            }
            save.renamed
                .retain(|key| resolution.unchanged.contains(key));
            save.files
                .retain(|file| resolution.unchanged.contains(&file.path));
            if !save.files.is_empty() || !save.renamed.is_empty() {
                self.carried.push(save);
            }
        }
        resolution
            .unchanged
            .retain(|key| resolution.restored.contains_key(key));
        Ok(resolution)
    }
}

#[derive(Default)]
struct PullResolution {
    /// Final names of new files after following renames in each save.
    added: HashSet<RepoPath>,
    /// Draft files whose identity survived the resolution, excluding replacements.
    kept: HashSet<RepoPath>,
    /// Copies and hand-filled vacancies awaiting a complete draft rotation.
    copies: HashMap<RepoPath, usize>,
    unchanged: HashSet<RepoPath>,
    /// Saves that can reach an earlier pull but cannot identify a rename at this pull.
    target_edits: HashSet<RepoPath>,
    changes: HashSet<RepoPath>,
    restored: HashMap<RepoPath, usize>,
    /// Target, pulled and draft entries for each disputed name.
    versions: HashMap<RepoPath, [Option<TreeEntry>; 3]>,
    /// Saves matching the draft or containing an authored edit.
    draft: HashMap<RepoPath, Vec<DraftEntry>>,
}

struct DraftEntry {
    saves: std::ops::Range<usize>,
    content: DraftMatch,
}

enum DraftMatch {
    Exact,
    Edited(Option<TreeEntry>),
}

impl PullResolution {
    fn start_draft(&mut self, key: RepoPath, index: usize, kept: bool) {
        if kept {
            self.kept.insert(key.clone());
        }
        self.start_entry(key, index, DraftMatch::Exact);
    }

    fn start_entry(&mut self, key: RepoPath, index: usize, content: DraftMatch) {
        self.draft.entry(key).or_default().push(DraftEntry {
            saves: index..usize::MAX,
            content,
        });
    }

    fn end_draft(&mut self, key: &RepoPath, index: usize) {
        if let Some(range) = self.draft.get_mut(key).and_then(|ranges| ranges.last_mut()) {
            range.saves.end = range.saves.end.min(index);
        }
    }

    /// Last save to complete the rotation. Two exact draft entries can
    /// establish the rotation alongside hand edits or deletions.
    fn completed(
        &self,
        group: &[RepoPath],
        sources: &HashMap<RepoPath, RepoPath>,
    ) -> Option<usize> {
        let versions = LazyCell::new(|| {
            group
                .iter()
                .filter_map(|key| self.versions.get(key))
                .flatten()
                .flatten()
                .collect::<HashSet<_>>()
        });
        let mut counts = BTreeMap::<_, (i64, i64)>::new();
        let mut required = 0;
        let mut shared = 0;
        for key in group {
            if !self.changes.contains(key)
                && !self.draft.contains_key(key)
                && sources.contains_key(key)
            {
                shared += i64::from(sources.get(key) == Some(key));
                continue;
            }
            required += 1;
            for entry in self.draft.get(key)? {
                if let DraftMatch::Edited(Some(edit)) = entry.content
                    && versions.contains(&edit)
                {
                    continue;
                }
                for (index, delta) in [(entry.saves.start, 1), (entry.saves.end, -1)] {
                    let (present, exact) = counts.entry(index).or_default();
                    *present += delta;
                    if matches!(entry.content, DraftMatch::Exact) {
                        *exact += delta;
                    }
                }
            }
        }
        let (mut present, mut exact) = (0, 0);
        let mut latest = None;
        for (index, (entries, matches)) in counts {
            present += entries;
            exact += matches;
            if present == required && (exact == required || exact + shared >= 2) {
                latest = Some(index);
            }
        }
        latest
    }

    /// A name carried unchanged through a pull can start a new file.
    /// Only a replacement on the target gives it a new inherited identity.
    fn resolve_refills(&mut self, inherited: &InheritedNames) {
        for path in &self.unchanged {
            if !inherited.replaced.contains(path) && !inherited.renamed.contains_key(path) {
                self.restored.remove(path);
            }
        }
    }

    /// Keep copies distinct until a save restores the draft rotation.
    /// A shared move connects the rotation but needs no further translation.
    fn follow_rotation(
        &mut self,
        inherited: &InheritedNames,
        pairs: impl Iterator<Item = (RepoPath, RepoPath)>,
    ) {
        if self.restored.is_empty() && self.copies.is_empty() {
            return;
        }
        let mut sources = HashMap::new();
        let mut rotations = Vec::new();
        for (from, to) in pairs {
            if let Some(source) = inherited.source(from.clone(), &to) {
                sources.insert(to.clone(), source.clone());
                rotations.push((source, to));
            } else if inherited.renamed.get(&from) == Some(&to) {
                sources.insert(to.clone(), to.clone());
                rotations.push((from, to));
            }
        }
        for (_, group) in FileChange::rename_groups(rotations.into_iter()) {
            if let Some(index) = self.completed(&group, &sources) {
                for key in group {
                    if self.copies.get(&key).is_some_and(|&save| save <= index) {
                        self.kept.insert(key.clone());
                    }
                    if self.restored.get(&key).is_some_and(|&save| save < index) {
                        self.restored.remove(&key);
                    }
                }
            }
        }
        let mut pending = self.restored.keys().cloned().collect::<Vec<_>>();
        while let Some(to) = pending.pop() {
            if let Some(from) = sources.get(&to).cloned()
                && (!self.changes.contains(&from) || self.unchanged.contains(&from))
                && self.restored.insert(from.clone(), usize::MAX).is_none()
            {
                pending.push(from);
            }
        }
    }
}

struct DraftPull {
    bases: Pull,
    carried: HashSet<RepoPath>,
    created: HashSet<RepoPath>,
    later: HashMap<RepoPath, RepoPath>,
    resolution: PullResolution,
}

impl DraftPull {
    fn destination(
        names: &HashMap<RepoPath, RepoPath>,
        pulls: &[Self],
        path: RepoPath,
    ) -> RepoPath {
        let path = names.get(&path).cloned().unwrap_or(path);
        pulls.iter().rev().fold(path, |path, pull| {
            pull.later.get(&path).cloned().unwrap_or(path)
        })
    }
}

/// File identities at the new base of a draft.
#[derive(Default)]
struct InheritedNames {
    renamed: HashMap<RepoPath, RepoPath>,
    replaced: HashSet<RepoPath>,
    removed: HashSet<RepoPath>,
}

impl InheritedNames {
    fn source(&self, from: RepoPath, to: &RepoPath) -> Option<RepoPath> {
        let source = self
            .renamed
            .get(&from)
            .cloned()
            .or_else(|| (!self.replaced.contains(&from)).then_some(from))?;
        (source != *to).then_some(source)
    }
}

/// Resolve older pulls before using the names recorded by a later landing.
#[derive(Default)]
struct PulledNames {
    pending: Vec<Pull>,
    known: HashMap<Pull, InheritedNames>,
}

/// Which accepted edits to replay while tracing file names.
enum AcceptedPlans<'a> {
    NamesOnly(&'a mut PulledNames),
    All,
    Except(&'a HashSet<(origin_shared::ChangeId, TreeId, Digest)>),
}

#[derive(Default)]
struct RenameIndex {
    source: Option<FileOrigins>,
    track_sources: bool,
    moved: HashSet<RepoPath>,
    versions: Vec<DestinationVersion>,
    missing: Vec<RepoPath>,
    tree: Option<TreeId>,
    paths: HashMap<ObjectId, HashSet<RepoPath>>,
}

impl RenameIndex {
    /// Links writes to removed or replaced files with identical contents.
    fn renames(
        &mut self,
        changes: &[FileChange],
        tracked: impl Fn(&Self, &RepoPath, &FileChange) -> bool,
    ) -> RenamePairs {
        let mut pairs = Vec::new();
        let mut removed = HashMap::new();
        for file in changes {
            if let Some(old) = file.old
                && let key = file.path.clone()
                && tracked(self, &key, file)
            {
                removed.entry(old.id).or_insert_with(Vec::new).push(key);
            }
        }
        for file in changes {
            if let Some(new) = file.new
                && let Some(keys) = removed.get(&new.id)
            {
                let name = file.path.clone();
                for key in keys.iter().cloned() {
                    if key != name {
                        pairs.push((key, name.clone(), MovePath::Exact));
                    }
                }
            }
        }
        pairs
    }

    /// An earlier move used this name on its way to a different destination.
    fn reused(&self, names: &Destinations, key: &RepoPath) -> bool {
        self.moved.contains(key) && names.get(key).is_some_and(|keys| !keys.contains_key(key))
    }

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
        for path in names.keys() {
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
            let path = file.path.clone();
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

/// Whether all later edits of each file only removed lines.
#[derive(Default)]
struct LineEdits(HashMap<RepoPath, bool>);

impl LineEdits {
    fn record(&mut self, plan: &Recipe, final_path: impl Fn(&RepoPath) -> RepoPath) {
        for step in &plan.steps {
            match step {
                Step::DeleteLines(Write { path: key, .. }) => {
                    self.0.entry(final_path(key)).or_insert(true);
                }
                Step::Write(Write { path: key, .. }) | Step::Delete(key) => {
                    self.0.insert(final_path(key), false);
                }
                Step::Move(t) => {
                    self.0.insert(final_path(&t.paths.from), false);
                    self.0.insert(final_path(&t.paths.to), false);
                }
                Step::WriteFrom(p) => {
                    self.0.insert(final_path(&p.from), false);
                }
                Step::Rename(_) | Step::Resolve(_) => {}
            }
        }
    }

    fn extend(&mut self, other: &Self, path: impl Fn(RepoPath) -> RepoPath) {
        for (key, &cut) in &other.0 {
            *self.0.entry(path(key.clone())).or_insert(true) &= cut;
        }
    }

    fn cut(&self, key: &RepoPath, branch: Option<bool>) -> bool {
        matches!(
            (self.0.get(key), branch),
            (Some(true), None | Some(true)) | (None, Some(true))
        )
    }
}

#[derive(Default)]
struct DraftMoves {
    earlier: Vec<DraftMove>,
    renames: Vec<DraftRenames>,
    /// Number of saves since a pull already folded the earlier renames.
    since_pull: Option<usize>,
    deleted: HashSet<RepoPath>,
    folded: FoldedMoves,
    unmapped: HashSet<RepoPath>,
}

impl DraftMoves {
    /// Identify a single insertion by its recorded input and range before
    /// subsequent edits to the inserted text are folded into the move.
    fn insertion<'a>(&'a self, head: &'a Revision) -> Option<(TreeId, &'a Transfer)> {
        let work = match &self.earlier[..] {
            [] => &head.work,
            [draft] if !matches!(&head.work, Work::Plan(p) if p.has_transfers()) => {
                &draft.revision.work
            }
            _ => return None,
        };
        let Work::Plan(plan) = work else { return None };
        Some((plan.input, DraftMove::insertion(work)?))
    }

    fn remember_plan(
        &mut self,
        id: RevisionId,
        prior: &Revision,
        names: &HashMap<RepoPath, RepoPath>,
        pulls: &[DraftPull],
        edits: &LineEdits,
    ) {
        let later = |key: RepoPath| {
            let path = DraftPull::destination(names, pulls, key.clone());
            (key != path).then_some(path)
        };
        self.remember_move(id, prior, later, |key| {
            edits.cut(&later(key.clone()).unwrap_or(key), None)
        });
    }

    fn remember_move(
        &mut self,
        id: RevisionId,
        prior: &Revision,
        later: impl Fn(RepoPath) -> Option<RepoPath>,
        cut: impl Fn(RepoPath) -> bool,
    ) {
        if let Work::Plan(p) = &prior.work {
            let later_saves = self.renames.len();
            if !p.steps.iter().any(|s| matches!(s, Step::Resolve(_))) {
                self.renames.push(DraftRenames {
                    id,
                    snapshot: prior.snapshot,
                    input: p.input,
                    pairs: FileOrigins::rename_pairs(p).collect(),
                    writes: p
                        .steps
                        .iter()
                        .flat_map(|s| match s {
                            Step::Write(Write { path: key, .. })
                            | Step::DeleteLines(Write { path: key, .. })
                            | Step::Delete(key) => [Some(key.clone()), None],
                            Step::WriteFrom(p) => [Some(p.to.clone()), None],
                            Step::Move(t) => [Some(t.paths.from.clone()), Some(t.paths.to.clone())],
                            _ => [None, None],
                        })
                        .flatten()
                        .collect(),
                });
            }
            let mut earlier = None;
            for step in &p.steps {
                let Step::Move(t) = step else { continue };
                let draft = earlier.get_or_insert_with(|| DraftMove {
                    later_saves,
                    id,
                    revision: prior.clone(),
                    renamed: FileOrigins::rename_pairs(p)
                        .filter_map(|(_, key)| Some((key.clone(), later(key)?)))
                        .collect(),
                    cuts: HashSet::new(),
                });
                for key in [t.paths.from.clone(), t.paths.to.clone()] {
                    if let Some(to) = later(key.clone()) {
                        draft.renamed.insert(key, to);
                    }
                }
                if cut(t.paths.to.clone()) {
                    draft.cuts.insert(t.paths.to.clone());
                }
            }
            self.earlier.extend(earlier);
        }
    }

    fn converge(
        &mut self,
        history: &Convergence,
        names: &HashMap<RepoPath, RepoPath>,
        pulls: &[DraftPull],
        edits: &mut LineEdits,
        inputs: &mut HashMap<TreeId, RecordId>,
    ) {
        self.folded.restored.extend(
            history
                .restored
                .iter()
                .filter(|key| !names.contains_key(*key))
                .cloned(),
        );
        self.folded.created.extend(
            history
                .created
                .iter()
                .map(|k| names.get(k).cloned().unwrap_or(k.clone())),
        );
        if history.moves.is_empty() && history.edits.0.is_empty() {
            return;
        }
        let surviving: HashMap<_, _> = history.pairs.iter().cloned().collect();
        let final_path = |key| {
            let path = surviving.get(&key).cloned().unwrap_or(key);
            DraftPull::destination(names, pulls, path)
        };
        for BranchMove {
            id,
            save,
            origins,
            later_edits,
        } in history.moves.iter().rev()
        {
            inputs.insert(save.snapshot, RecordId::Revision(*id));
            if let Work::Plan(plan) = &save.work
                && let [parent] = save.predecessors[..]
            {
                inputs.insert(plan.input, RecordId::Revision(parent));
            }
            let origin = |key| origins.get(&key).cloned().unwrap_or(key);
            let later = |key: RepoPath| {
                let path = final_path(origin(key.clone()));
                (path != key).then_some(path)
            };
            self.remember_move(*id, save, later, |key| {
                let from = origin(key);
                edits.cut(&final_path(from.clone()), later_edits.0.get(&from).copied())
            });
        }
        edits.extend(&history.edits, final_path);
    }

    fn remember_deletions(
        &mut self,
        changes: &[FileChange],
        names: &HashMap<RepoPath, RepoPath>,
        replaced: &HashSet<RepoPath>,
    ) {
        self.deleted.extend(
            changes
                .iter()
                .filter(|file| file.new.is_none())
                .map(|file| file.path.clone())
                .filter(|key| !names.contains_key(key) && !replaced.contains(key)),
        );
    }

    fn needs_history(&self) -> bool {
        !self.unmapped.is_empty()
            || !self.folded.renames.is_empty()
            || !self.folded.created.is_empty()
            || !self.folded.restored.is_empty()
    }
}

/// Evidence from earlier plans that does not fit in the final transfer.
#[derive(Default)]
struct FoldedMoves {
    /// Record supplying the common input after remapping earlier moves.
    input: Option<RecordId>,
    /// Recorded destinations whose origins cannot be inferred from the final tree.
    renames: HashMap<RepoPath, RepoPath>,
    /// Manual restorations with the same name and entry as the base.
    restored: HashSet<RepoPath>,
    created: HashSet<RepoPath>,
    replacements: Vec<(TreeId, Transfer)>,
    /// Original destination by move order. Folding can change paths and line numbers.
    written: Vec<Option<WrittenMove>>,
    /// Manual destinations reached on the way to each final name.
    manual: HashMap<RepoPath, Vec<RepoPath>>,
}

impl FoldedMoves {
    /// Rebuild exact renames that survived resolution outside the last plan.
    fn resolved_renames(
        &self,
        changes: &HashMap<RepoPath, FileChange>,
        planned: &HashSet<RepoPath>,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        let mut sources = HashSet::new();
        for (to, from) in &self.renames {
            if let Some(source) = changes.get(from)
                && source.new.is_none()
                && let Some(file) = changes.get(to)
                && file.old.is_none()
                && file.new == source.old
                && !self.created.contains(to)
            {
                if !sources.insert(from) {
                    return Vec::new();
                }
                if !planned.contains(from) && !planned.contains(to) {
                    steps.push(Step::Rename(MovePaths {
                        from: from.clone(),
                        to: to.clone(),
                    }));
                }
            }
        }
        steps
    }

    fn remember_origin(&mut self, to: RepoPath, origin: FileOrigin) {
        if let FileOrigin::Original(from) = origin {
            self.renames.insert(to, from);
        } else {
            self.created.insert(to);
        }
    }
}

struct DraftRenames {
    id: RevisionId,
    snapshot: TreeId,
    input: TreeId,
    pairs: Vec<(RepoPath, RepoPath)>,
    writes: Vec<RepoPath>,
}

/// An ordinary save, or the shared revision and net renames of divergent heads.
struct ReplayParent {
    id: RevisionId,
    converged: Option<Convergence>,
}

/// File identities and recorded transfers that survived a fork.
#[derive(Default)]
struct Convergence {
    pairs: Vec<(RepoPath, RepoPath)>,
    created: HashSet<RepoPath>,
    restored: HashSet<RepoPath>,
    moves: Vec<BranchMove>,
    edits: LineEdits,
    after_pull: HashSet<RepoPath>,
}

/// Names at the fork for the paths written by a move on one branch.
struct BranchMove {
    id: RevisionId,
    save: Revision,
    origins: HashMap<RepoPath, RepoPath>,
    later_edits: LineEdits,
}

impl Convergence {
    /// Trace edits from each head back to the moves on its branch.
    /// A move before a fork sees the edits of every descendant.
    fn trace_edits(
        &mut self,
        base: RevisionId,
        order: Vec<(RevisionId, &[RevisionId], LineEdits)>,
    ) {
        let mut pending = HashMap::<_, LineEdits>::new();
        let mut moves = self.moves.iter_mut().rev().peekable();
        for (id, parents, changes) in order.into_iter().rev() {
            let mut later = pending.remove(&id).unwrap_or_default();
            if let Some(moved) = moves.next_if(|m| m.id == id) {
                for from in moved.origins.values().cloned() {
                    if let Some(cut) = later.0.get(&from).copied() {
                        moved.later_edits.0.insert(from, cut);
                    }
                }
            }
            later.extend(&changes, std::convert::identity);
            if let [parent] = parents
                && let Entry::Vacant(slot) = pending.entry(*parent)
            {
                slot.insert(later);
            } else {
                for &parent in parents {
                    pending
                        .entry(parent)
                        .or_default()
                        .extend(&later, std::convert::identity);
                }
            }
        }
        self.edits = pending.remove(&base).unwrap_or_default();
    }

    /// Keep a rename only when the original has one surviving destination.
    fn finish(&mut self, merged: &FileOrigins) {
        self.created.extend(merged.created_paths());
        self.restored.retain(|key| self.created.contains(key));
        let after_pull = std::mem::take(&mut self.after_pull);
        let mut paths: Vec<_> = merged.surviving_paths().collect();
        paths.sort_unstable();
        for group in paths.chunk_by(|a, b| a.0 == b.0) {
            if let [(from, to)] = group {
                if from != to {
                    self.pairs.push((from.clone(), to.clone()));
                    if after_pull.contains(to) {
                        self.after_pull.insert(to.clone());
                    }
                }
            } else {
                self.created.extend(group.iter().map(|(_, to)| to.clone()));
            }
        }
    }
}

impl DraftRenames {
    fn snapshot(
        id: RevisionId,
        input: TreeId,
        snapshot: TreeId,
        changes: &[FileChange],
        converged: Option<Vec<(RepoPath, RepoPath)>>,
    ) -> Self {
        let pairs =
            converged.unwrap_or_else(|| FileOrigins::exchanges(changes.iter(), std::iter::empty()));
        let renamed: HashSet<_> = pairs.iter().map(|(_, to)| to).collect();
        let writes = changes
            .iter()
            .filter(|file| file.new.is_some())
            .map(|file| file.path.clone())
            .filter(|key| !renamed.contains(key))
            .collect();
        Self {
            id,
            snapshot,
            input,
            pairs,
            writes,
        }
    }

    /// Follow a destination forward through newer saves and yield each written version.
    fn versions(history: &[Self], mut key: RepoPath) -> impl Iterator<Item = (&Self, RepoPath)> {
        history.iter().rev().filter_map(move |save| {
            if let Some((_, to)) = save.pairs.iter().find(|(from, _)| *from == key) {
                key = to.clone();
            }
            save.writes.contains(&key).then_some((save, key.clone()))
        })
    }

    /// Trace a contiguous run of rename plans back to its input, preserving
    /// simultaneous swaps. Moves read original sources and write final paths.
    fn fold(history: &mut &[Self], replay: &mut Cow<'_, Revision>, stop: Option<TreeId>) {
        let Work::Plan(recipe) = &replay.work else {
            return;
        };
        let mut input = recipe.input;
        let mut chain = Vec::new();
        let mut consumed = 0;
        for (i, prior) in history.iter().enumerate() {
            if Some(input) == stop {
                break;
            }
            if prior.snapshot == input {
                chain.push(prior);
                input = prior.input;
                consumed = i + 1;
            }
        }
        if chain.iter().all(|plan| plan.pairs.is_empty()) {
            return;
        }
        *history = &history[consumed..];
        let mut files = FileOrigins::default();
        let mut edited = HashSet::new();
        for prior in chain.into_iter().rev() {
            files.apply(prior.pairs.iter().cloned());
            for key in &prior.writes {
                edited.insert(match files.paths.get(key) {
                    Some(FileOrigin::Original(from)) => from.clone(),
                    _ => key.clone(),
                });
            }
        }
        let mut origins: BTreeMap<_, _> = files
            .into_pairs()
            .into_iter()
            .filter(|(to, from)| to != from)
            .collect();
        let mut plan = recipe.clone();
        let shifted = recipe.steps.iter().any(|step| {
            let Step::Move(t) = step else { return false };
            let paths = t.original.as_ref().unwrap_or(&t.paths);
            [paths.from.clone(), paths.to.clone()]
                .iter()
                .any(|key| edited.contains(origins.get(key).unwrap_or(key)))
        });
        if !shifted {
            plan.input = input;
        }
        for step in &mut plan.steps {
            if let Step::Move(t) = step {
                let mut original = t.original.clone().unwrap_or_else(|| t.paths.clone());
                if let Some(from) = origins.get(&original.from).cloned() {
                    t.paths.from = from.clone();
                    if !shifted {
                        original.from = from;
                    }
                }
                if !shifted && let Some(to) = origins.get(&original.to).cloned() {
                    original.to = to;
                }
                t.original = (t.paths != original).then_some(original);
            }
        }
        plan.steps.retain_mut(|step| {
            if let Step::Rename(paths) | Step::WriteFrom(paths) = step
                && let Some(from) = origins.remove(&paths.from)
            {
                paths.from = from.clone();
                return from != paths.to;
            }
            true
        });
        for step in &recipe.steps {
            if let Step::Rename(p) | Step::WriteFrom(p) = step {
                origins.remove(&p.to);
            }
        }
        plan.steps.extend(origins.into_iter().map(|(to, from)| {
            let paths = MovePaths {
                from: from.clone(),
                to,
            };
            if edited.contains(&from) {
                Step::WriteFrom(paths)
            } else {
                Step::Rename(paths)
            }
        }));
        replay.to_mut().work = Work::Plan(plan);
    }
}

struct DraftMove {
    later_saves: usize,
    id: RevisionId,
    revision: Revision,
    renamed: BTreeMap<RepoPath, RepoPath>,
    cuts: HashSet<RepoPath>,
}

impl DraftMove {
    /// Return a plan's only move if it inserts lines without replacing any.
    fn insertion(work: &Work) -> Option<&Transfer> {
        let Work::Plan(plan) = work else {
            return None;
        };
        let mut transfers = plan
            .steps
            .iter()
            .filter(|s| !matches!(s, Step::Write(_) | Step::Delete(_) | Step::DeleteLines(_)));
        let Step::Move(t) = transfers.next()? else {
            return None;
        };
        (transfers.next().is_none() && t.replaced == 0 && t.original.is_none()).then_some(t)
    }
}

struct MoveSnapshot {
    revision: Option<RevisionId>,
    path_changes: PathChanges,
    /// Input tree when renames account for the entire edit.
    rename_input: Option<TreeId>,
    id: AcceptanceId,
    unmapped: HashSet<RepoPath>,
    tree: TreeId,
    parents: Vec<AcceptanceId>,
    /// Changes from the only parent, limited to two paths per plan step.
    changes: Option<Vec<FileChange>>,
    moved: Option<(RevisionId, Revision)>,
    input_origins: HashMap<RepoPath, RepoPath>,
    cuts: HashMap<RepoPath, TreeId>,
    writes: Vec<(RepoPath, RepoPath)>,
    folded: FoldedMoves,
    draft_names: Vec<(RepoPath, RepoPath)>,
    staging: Vec<(AcceptanceId, FileChange)>,
    deleted: Vec<RepoPath>,
    renames: HashMap<RepoPath, RepoPath>,
    names: Rc<Destinations>,
    edits: u8,
}

#[derive(PartialEq, Eq)]
enum MoveEndpoint {
    Path(RepoPath),
    Temporary(usize),
}

impl MoveSnapshot {
    /// Trace a later move back to each parent in that parent's line numbers.
    fn rewind<P: Platform>(
        &self,
        store: &Store<P>,
        mut ranges: StagedRanges,
        inputs: &[Transfer],
        pending: &mut HashMap<AcceptanceId, StagedRanges>,
    ) -> Result<(), StoreError> {
        for (i, parent) in self.parents.iter().enumerate() {
            let mut prior = if i + 1 == self.parents.len() {
                std::mem::take(&mut ranges)
            } else {
                ranges.clone()
            };
            for (id, file) in &self.staging {
                if id == parent
                    && let Some(ranges) = prior.get_mut(&file.path)
                {
                    file.rewind_ranges(store, ranges)?;
                }
            }
            let mut moved = StagedRanges::new();
            for t in inputs {
                moved
                    .entry(t.paths.from.clone())
                    .or_default()
                    .insert(((t.start, t.count), Some((t.paths.to.clone(), t.before))));
            }
            if !moved.is_empty()
                && let Some((Work::Plan(plan), _)) = self.move_plan()
            {
                for (to, from) in self.draft_names.iter().cloned() {
                    if let Some(lines) = moved.get(&to) {
                        prior.entry(from).or_default().extend(lines.iter().cloned());
                    }
                }
                for file in store.diff(store.get(*parent)?.body().state, plan.input)? {
                    if let Some(lines) = moved.get_mut(&file.path) {
                        file.rewind_ranges(store, lines)?;
                    }
                }
            }
            for (key, lines) in moved {
                prior.entry(key).or_default().extend(lines);
            }
            match pending.entry(*parent) {
                Entry::Vacant(slot) => {
                    slot.insert(prior);
                }
                Entry::Occupied(mut slot) => {
                    for (key, ranges) in prior {
                        slot.get_mut().entry(key).or_default().extend(ranges);
                    }
                }
            }
        }
        Ok(())
    }

    /// Identify each input by its original name. For a temporary destination
    /// absent from both final diffs, use the index of its first insertion.
    fn moves<'a>(
        nodes: &'a [Self],
        changes: &'a HashMap<RepoPath, FileChange>,
        peer: &'a HashMap<RepoPath, FileChange>,
    ) -> impl Iterator<Item = (MoveEndpoint, MoveEndpoint, u64, u64, u64, u64)> + 'a {
        let mut names = FileOrigins::default();
        let mut temporary = HashMap::new();
        nodes.iter().flat_map(move |node| {
            let mut moves = Vec::new();
            if let Some((Work::Plan(plan), _)) = node.move_plan() {
                for step in &plan.steps {
                    if let Step::Move(t) = step {
                        let from = names.origin(t.paths.from.clone());
                        let to = names.origin(t.paths.to.clone());
                        let source = temporary
                            .get(&from)
                            .copied()
                            .map_or(MoveEndpoint::Path(from), MoveEndpoint::Temporary);
                        let destination = if changes.contains_key(&to) || peer.contains_key(&to) {
                            MoveEndpoint::Path(to)
                        } else {
                            let index = temporary.len();
                            MoveEndpoint::Temporary(*temporary.entry(to).or_insert(index))
                        };
                        moves.push((source, destination, t.start, t.count, t.before, t.replaced));
                    }
                }
            }
            names.apply(node.renamed_paths());
            moves
        })
    }

    /// Return the only move plan if the whole history is accounted for.
    fn single_plan(nodes: &[Self]) -> Option<(&Self, &Recipe)> {
        if nodes.iter().any(|n| !n.unmapped.is_empty()) {
            return None;
        }
        let mut moves = nodes.iter().filter(|n| n.moved.is_some());
        let node = moves.next()?;
        let (Work::Plan(plan), _) = node.move_plan()? else {
            return None;
        };
        moves.next().is_none().then_some((node, plan))
    }

    fn move_plan(&self) -> Option<(&Work, TreeId)> {
        self.moved
            .as_ref()
            .map(|(_, revision)| (&revision.work, self.tree))
    }

    /// Collects destination names from every path to this landing.
    fn include(&mut self, names: Rc<Destinations>) {
        if self.names.is_empty() {
            self.names = names;
        } else if !Rc::ptr_eq(&self.names, &names) {
            let map = Rc::make_mut(&mut self.names);
            for (name, keys) in names.iter() {
                MovePath::Exact.extend(map, name.clone(), keys);
            }
        }
    }

    /// Records explicit rename pairs and returns whether the plan moved lines.
    fn record(&mut self, recipe: &Recipe, mut index: Option<&mut RenameIndex>) -> bool {
        let mut moved = false;
        for step in &recipe.steps {
            match step {
                Step::DeleteLines(Write { path: key, .. }) => {
                    self.cuts.insert(key.clone(), recipe.input);
                }
                Step::WriteFrom(p) => {
                    self.writes.push((p.to.clone(), p.from.clone()));
                }
                Step::Rename(paths) => {
                    self.renames
                        .entry(paths.to.clone())
                        .or_insert(paths.from.clone());
                }
                Step::Move(t) => {
                    let Some(index) = &mut index else { continue };
                    index.moved.insert(t.paths.to.clone());
                    if index.track_sources {
                        index.moved.insert(t.paths.from.clone());
                    }
                    moved = true;
                }
                _ => {}
            }
        }
        self.writes.retain(|(to, _)| !self.renames.contains_key(to));
        moved
    }

    /// Returns recorded name changes in the direction of the original edit.
    fn renamed_paths(&self) -> impl Iterator<Item = (RepoPath, RepoPath)> + Clone + '_ {
        self.renames
            .iter()
            .map(|(to, from)| (from.clone(), to.clone()))
            .chain(self.writes.iter().cloned().map(|(to, from)| (from, to)))
            .filter(|(_, to)| !self.folded.created.contains(to))
    }

    /// A single hand rename records the removal and destination as two writes.
    fn only_renames(&self, recipe: &Recipe) -> bool {
        !self.renames.is_empty() && self.renames.len() == recipe.steps.len()
            || matches!(&recipe.steps[..], [Step::Delete(key), Step::WriteFrom(paths)]
                if *key == paths.from && recipe.digest == Recipe::snapshot_digest(self.tree))
    }

    /// Can this landing extend a run of changes in `direction` across edits?
    fn continues(&self, previous: &Self, direction: PathChanges) -> bool {
        let plain = |node: &Self| {
            node.moved.is_none()
                && node.renames.is_empty()
                && node.writes.is_empty()
                && node.unmapped.is_empty()
        };
        self.parents == [previous.id]
            && matches!(direction, PathChanges::Added | PathChanges::Removed)
            && (self.path_changes == direction || self.path_changes == PathChanges::Stable)
            && plain(previous)
            && plain(self)
    }

    fn rename_source(&self, path: &RepoPath) -> Option<RepoPath> {
        self.renames.get(path).cloned().or_else(|| {
            self.writes
                .iter()
                .find_map(|(to, from)| (to == path).then(|| from.clone()))
        })
    }

    /// Follows exact renames back one landing. For identical files, a recorded
    /// rename picks the destination. Otherwise retain all possible matches.
    fn follow_back(
        renames: &HashMap<RepoPath, RepoPath>,
        mut pairs: RenamePairs,
        names: &mut Rc<Destinations>,
    ) {
        pairs.extend(renames.iter().filter_map(|(to, from)| {
            names
                .contains_key(to)
                .then_some((to.clone(), from.clone(), MovePath::Exact))
        }));
        if pairs.is_empty() {
            return;
        }
        let sources: HashSet<_> = renames.values().cloned().collect();
        let map = Rc::make_mut(names);
        let mut previous = Destinations::new();
        for (to, from, evidence) in pairs.iter().cloned() {
            if to == from || !sources.contains(&from) || renames.get(&to) == Some(&from) {
                evidence.extend(&mut previous, from, &map[&to]);
            }
        }
        for (to, _, _) in pairs {
            map.remove(&to);
        }
        for (name, keys) in previous {
            MovePath::Exact.extend(map, name, &keys);
        }
    }
}

#[derive(Clone, Copy)]
struct TargetReplay<'a> {
    tree: TreeId,
    transfers: &'a Transfers,
    peer: &'a HashMap<RepoPath, FileChange>,
}

#[derive(Clone, Copy)]
enum TransferPeer<'a> {
    Accepted(AcceptanceId),
    Draft(RevisionId, &'a Revision),
}

#[derive(Default)]
struct TransferHistory {
    identical: bool,
    replacement_conflicts: Vec<RepoPath>,
    origins: HashMap<RepoPath, RepoPath>,
    versions: Vec<DestinationVersion>,
}

impl TransferHistory {
    /// Return the unique new path of a file removed from the peer's tree.
    fn renamed<'a>(
        origins: &HashMap<RepoPath, RepoPath>,
        old: &RepoPath,
        peer: &'a HashMap<RepoPath, FileChange>,
    ) -> Option<(RepoPath, &'a FileChange)> {
        let mut names = origins
            .iter()
            .filter(|(to, from)| **from == *old && **to != *old);
        let (to, _) = names.next()?;
        let file = peer.get(to)?;
        (names.next().is_none() && file.old.is_none()).then_some((to.clone(), file))
    }
}

#[derive(Clone, PartialEq, Eq)]
enum FileOrigin {
    Original(RepoPath),
    Vacant,
    Created,
}

/// Last recorded change at each path, in topological order.
#[derive(Clone, Default)]
struct FileOrigins {
    paths: HashMap<RepoPath, FileOrigin>,
    exchanged: HashSet<RepoPath>,
    recorded: HashSet<RepoPath>,
    displaced: HashSet<RepoPath>,
}

/// A draft's outstanding renames between two pulls, traced from newest to oldest.
struct BeforePull {
    resolution: PullResolution,
    bases: Pull,
    paths: HashSet<RepoPath>,
    superseded: HashSet<RepoPath>,
    names: FileOrigins,
}

impl BeforePull {
    /// Trace only paths that still refer to the same file on the new base.
    fn apply<P: Platform, E: From<StoreError>>(
        &mut self,
        store: &Store<P>,
        later: &mut FileOrigins,
        pulls: Option<&mut PulledNames>,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<(), E> {
        let pairs = self.names.surviving_paths();
        let mut local = PulledNames::default();
        let inherited = if let Some(pulls) = pulls {
            let Some(known) = pulls.known.get(&self.bases) else {
                pulls.pending.push(self.bases);
                self.paths.clear();
                return Ok(());
            };
            known
        } else {
            store.inherited_names(self.bases, &mut local, fetch, need)?
        };
        self.resolution.resolve_refills(inherited);
        self.resolution
            .follow_rotation(inherited, pairs.clone().map(|(to, from)| (from, to)));
        let pairs = pairs
            .filter(|(to, _)| !self.resolution.restored.contains_key(to))
            .filter_map(|(to, from)| {
                let name = inherited.source(from.clone(), &to)?;
                if self.superseded.contains(&from) || inherited.removed.contains(&name) {
                    return None;
                }
                if name != from && !self.paths.contains(&name) {
                    later.displaced.insert(name.clone());
                }
                Some((to, name))
            })
            .collect::<Vec<_>>();
        later.apply(pairs.into_iter());
        self.superseded.extend(inherited.replaced.iter().cloned());
        self.superseded.extend(inherited.removed.iter().cloned());
        self.superseded.extend(inherited.renamed.keys().cloned());
        self.paths
            .extend(self.resolution.target_edits.iter().cloned());
        self.paths.retain(|p| !self.superseded.contains(p));
        Ok(())
    }
}

impl FileChange {
    /// Groups connected paths and reports whether each group has multiple renames.
    pub fn rename_groups(
        pairs: impl Iterator<Item = (RepoPath, RepoPath)>,
    ) -> impl Iterator<Item = (bool, Vec<RepoPath>)> {
        let mut links = BTreeMap::<_, Vec<_>>::new();
        for (from, to) in pairs {
            links.entry(from.clone()).or_default().push(to.clone());
            links.entry(to).or_default().push(from);
        }
        std::iter::from_fn(move || {
            let (key, mut next) = links.pop_first()?;
            let mut chain = next.len() > 1;
            let mut group = vec![key];
            while let Some(name) = next.pop() {
                if let Some(neighbors) = links.remove(&name) {
                    chain |= neighbors.len() > 1;
                    next.extend(neighbors);
                    group.push(name);
                }
            }
            Some((chain, group))
        })
    }

    /// Map exact manual rename destinations to their original paths.
    #[must_use]
    pub fn manual_renames<'a>(
        changes: impl Iterator<Item = &'a Self> + Clone,
    ) -> BTreeMap<RepoPath, RepoPath> {
        FileOrigins::exchanges(changes, std::iter::empty())
            .into_iter()
            .map(|(from, to)| (to, from))
            .collect()
    }
}

impl FileOrigins {
    fn rename_pairs(recipe: &Recipe) -> impl Iterator<Item = (RepoPath, RepoPath)> + Clone + '_ {
        recipe.steps.iter().filter_map(|s| match s {
            Step::WriteFrom(p) | Step::Rename(p) => Some((p.from.clone(), p.to.clone())),
            _ => None,
        })
    }

    /// Complete recorded chains with unique matches between unclaimed inputs
    /// and outputs of one diff.
    fn exchanges<'a>(
        changes: impl Iterator<Item = &'a FileChange> + Clone,
        recorded: impl Iterator<Item = (RepoPath, RepoPath)>,
    ) -> Vec<(RepoPath, RepoPath)> {
        if changes.size_hint().1.is_some_and(|count| count < 2) {
            return Vec::new();
        }
        let mut recorded: HashMap<_, _> = recorded.collect();
        if !recorded.is_empty() {
            let inputs: HashSet<_> = changes
                .clone()
                .filter(|file| file.old.is_some())
                .map(|file| file.path.clone())
                .collect();
            recorded.retain(|from, _| inputs.contains(from));
        }
        let destinations: HashSet<_> = recorded.values().cloned().collect();
        let mut deleted = Vec::new();
        let mut before = HashMap::new();
        let mut after = HashMap::new();
        for file in changes {
            let key = file.path.clone();
            if file.new.is_none() {
                deleted.push(key.clone());
            }
            for (entry, paths, reserved) in [
                (file.old, &mut before, recorded.contains_key(&key)),
                (file.new, &mut after, destinations.contains(&key)),
            ] {
                if let Some(entry) = entry.filter(|_| !reserved) {
                    paths
                        .entry(entry)
                        .and_modify(|p| *p = None)
                        .or_insert(Some(key.clone()));
                }
            }
        }
        let mut pairs = before
            .into_iter()
            .filter_map(|(entry, from)| Some((from?, after.get(&entry)?.clone()?)))
            .collect::<HashMap<_, _>>();
        pairs.extend(recorded.iter().map(|(from, to)| (from.clone(), to.clone())));
        let mut swaps = Vec::new();
        for (start, chain) in deleted
            .into_iter()
            .map(|k| (k, true))
            .chain(after.values().flatten().map(|k| (k.clone(), false)))
        {
            let first = swaps.len();
            let mut key = start.clone();
            while let Some(to) = pairs.remove(&key) {
                swaps.push((key, to.clone()));
                key = to;
            }
            if key != start && !chain {
                swaps.truncate(first);
            }
        }
        swaps.retain(|(from, _)| !recorded.contains_key(from));
        swaps
    }

    fn mixed_return(&self, path: &RepoPath) -> bool {
        self.displaced.contains(path)
            && self.exchanged.contains(path)
            && self.recorded.contains(path)
    }

    /// The original name of a file at this point in its history.
    fn origin(&self, path: RepoPath) -> RepoPath {
        match self.paths.get(&path) {
            Some(FileOrigin::Original(name)) => name.clone(),
            _ => path,
        }
    }

    fn created_paths(&self) -> impl Iterator<Item = RepoPath> + '_ {
        self.paths
            .iter()
            .filter(|(_, origin)| **origin == FileOrigin::Created)
            .map(|(key, _)| key.clone())
    }

    /// Pair each surviving original with the name it now has.
    fn surviving_paths(&self) -> impl Iterator<Item = (RepoPath, RepoPath)> + Clone {
        self.paths.iter().filter_map(|(path, origin)| match origin {
            FileOrigin::Original(from) => Some((from.clone(), path.clone())),
            _ => None,
        })
    }

    /// Remember ambiguous additions even if a later landing edits one copy.
    fn remember_copies(&mut self, changes: &[FileChange]) {
        if changes.len() < 3 || !changes.iter().any(|file| file.new.is_none()) {
            return;
        }
        let mut additions = HashMap::new();
        for file in changes {
            if let (None, Some(entry)) = (file.old, file.new) {
                let key = file.path.clone();
                if let Some(previous) = additions.insert(entry, key.clone()) {
                    self.paths.entry(previous).or_insert(FileOrigin::Created);
                    self.paths.entry(key).or_insert(FileOrigin::Created);
                }
            }
        }
    }

    /// Apply simultaneous renames using the names before this landing.
    fn apply(&mut self, renames: impl Iterator<Item = (RepoPath, RepoPath)> + Clone) {
        let pairs = renames
            .clone()
            .map(|(from, to)| {
                let origin = match self.paths.get(&from) {
                    Some(FileOrigin::Vacant) => FileOrigin::Created,
                    Some(origin) => origin.clone(),
                    None => FileOrigin::Original(from),
                };
                (to, origin)
            })
            .collect::<Vec<_>>();
        for (from, _) in renames {
            self.paths.insert(from, FileOrigin::Vacant);
        }
        self.paths.extend(pairs);
    }

    /// Find the most recent landing reachable from every parent.
    fn fork(parents: &[AcceptanceId], history: &[MoveSnapshot]) -> Option<AcceptanceId> {
        let mut branches = parents
            .iter()
            .map(|&id| HashSet::from([id]))
            .collect::<Vec<_>>();
        history
            .iter()
            .rev()
            .find(|node| {
                if branches.iter().all(|side| side.contains(&node.id)) {
                    return true;
                }
                for side in &mut branches {
                    if side.remove(&node.id) {
                        side.extend(&node.parents);
                    }
                }
                false
            })
            .map(|node| node.id)
    }

    /// A round trip on either branch leaves the other branch's new origin in effect.
    fn join(&mut self, other: Self, base: Option<&Self>) {
        self.exchanged.extend(other.exchanged);
        self.recorded.extend(other.recorded);
        self.displaced.extend(other.displaced);
        for (path, origin) in other.paths {
            let old = self.paths.entry(path.clone()).or_insert(origin.clone());
            let shared = base
                .and_then(|m| m.paths.get(&path))
                .cloned()
                .unwrap_or(FileOrigin::Original(path));
            if *old == shared {
                *old = origin;
            } else if origin != shared && *old != origin {
                *old = FileOrigin::Created;
            }
        }
    }

    /// Match destination files to the editor's names through their common ancestor.
    /// Return the editor's names for files replaced on the destination.
    fn relative_to(&mut self, source: &Self) -> HashSet<RepoPath> {
        let mut names = HashMap::new();
        for (path, origin) in &source.paths {
            if let FileOrigin::Original(from) = origin {
                names.insert(from.clone(), path.clone());
            }
            self.paths
                .entry(path.clone())
                .or_insert_with(|| FileOrigin::Original(path.clone()));
        }
        for origin in self.paths.values_mut() {
            if let FileOrigin::Original(from) = origin {
                if let Some(path) = names.remove(from) {
                    *from = path;
                } else if source.paths.contains_key(from) {
                    *origin = FileOrigin::Created;
                }
            }
        }
        names
            .into_iter()
            .filter_map(|(from, to)| {
                (self.paths.get(&from) == Some(&FileOrigin::Created)).then_some(to)
            })
            .collect()
    }

    /// Map renamed files to their base paths and replacements to themselves.
    fn into_pairs(self) -> HashMap<RepoPath, RepoPath> {
        self.paths
            .into_iter()
            .filter_map(|(to, origin)| match origin {
                FileOrigin::Original(from) if from != to => Some((to, from)),
                FileOrigin::Created | FileOrigin::Vacant => Some((to.clone(), to)),
                FileOrigin::Original(_) => None,
            })
            .collect()
    }
}

impl<P: Platform> Snapshots<'_, P> {
    /// Load the tree and, if absent locally, the historical file at this path.
    fn historical_entry<E: From<StoreError>>(
        &mut self,
        record: RecordId,
        tree: TreeId,
        path: &RepoPath,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<Option<TreeEntry>, E> {
        need(record, Vec::new())?;
        let entry = self.entry_at(tree, path)?;
        if let Some(file) = entry
            && !file.kind.is_tree()
            && !self.store.contains(file.id)?
        {
            need(record, vec![path.clone()])?;
        }
        Ok(entry)
    }

    /// Check the moved block at its name in an intermediate draft or landing.
    fn rewrote_move<E: From<StoreError>>(
        &mut self,
        (id, prior, tree): (RecordId, TreeId, TreeId),
        (name, path): (RepoPath, &RepoPath),
        [old, input, source]: [Option<TreeEntry>; 3],
        t: &Transfer,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<bool, E> {
        if &name != path {
            need(id, Vec::new())?;
            if self.entry_at(prior, &name)? == self.entry_at(tree, &name)? {
                return Ok(false);
            }
        }
        let path = name;
        let new = self.historical_entry(id, tree, &path, need)?;
        let file = FileChange { path, old, new };
        Ok(file.may_change_block(self.store, t)?
            && file
                .insertion_state(self.store, input, source, t)?
                .rewritten())
    }

    /// Report a whole-file conflict at each disputed path.
    fn path_conflicts(
        &mut self,
        tree: TreeId,
        paths: Vec<RepoPath>,
    ) -> Result<Vec<Conflicted>, StoreError> {
        paths
            .into_iter()
            .map(|path| {
                Ok(Conflicted {
                    written: self.entry_at(tree, &path)?.map(|e| e.id),
                    path,
                    hunks: Vec::new(),
                })
            })
            .collect()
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
    fn readable_plan<'a>(&self, work: &'a Work) -> Option<&'a Recipe> {
        let Work::Plan(recipe) = work else {
            return None;
        };
        self.read_access()
            .is_none_or(super::PathAccess::reads_all)
            .then_some(recipe)
    }

    /// Returns outstanding moves, renames and writes after a clean rebase.
    /// Follows exact renames in `merge`, preserving input positions and write
    /// origins. Keeps the last plan's steps for moves with different inputs,
    /// and the folded plan's outstanding steps when history is needed. Returns
    /// [`Work::Snapshot`] without full read access or when nothing remains.
    ///
    /// # Errors
    ///
    /// Fails if a required tree cannot be read or decoded or an object's
    /// kind cannot be decoded.
    pub fn rebased_work(
        &self,
        revision: &Revision,
        [base, onto]: [TreeId; 2],
        merge: &Merge,
    ) -> Result<Work, StoreError> {
        if self.read_access().is_some_and(|access| !access.reads_all()) {
            return Ok(Work::Snapshot);
        }
        let mut drafts = DraftMoves::default();
        let replay = self.pending_moves(revision, None, &mut drafts)?;
        let keep_chain = drafts.needs_history();
        let recipe = match self.readable_plan(&replay.work) {
            Some(plan) if plan.has_transfers() || keep_chain => plan,
            _ => return Ok(Work::Snapshot),
        };
        let mut snapshots = Snapshots::new(self);
        snapshots.include(&merge.objects)?;
        let changed: HashSet<_> = snapshots
            .diff_at(&RepoPath::root(), Some(onto), Some(merge.tree))?
            .into_iter()
            .map(|change| change.path.clone())
            .collect();
        let mut outstanding = HashSet::new();
        let mut absorbed = None;
        for (chain, group) in FileChange::rename_groups(FileOrigins::rename_pairs(recipe)) {
            if !keep_chain && (!chain || changed.is_empty())
                || !chain && group.iter().any(|key| merge.absorbed.contains(key))
            {
                continue;
            }
            if !group.iter().any(|key| changed.contains(key)) {
                let touched = match &absorbed {
                    Some(paths) => paths,
                    None => absorbed.insert(
                        self.diff(base, onto)?
                            .into_iter()
                            .map(|file| file.path.clone())
                            .collect::<HashSet<_>>(),
                    ),
                };
                if group
                    .iter()
                    .any(|key| touched.contains(key) || merge.absorbed.contains(key))
                {
                    continue;
                }
            }
            outstanding.extend(group);
        }
        let mut plan = Box::new(Recipe {
            input: recipe.input,
            digest: recipe.digest,
            steps: Vec::with_capacity(recipe.steps.len()),
        });
        for mut step in recipe.steps.iter().cloned() {
            let path = match &mut step {
                Step::Move(t) => {
                    let original = t.paths.clone();
                    for path in [&mut t.paths.from, &mut t.paths.to] {
                        if let Some(new) = merge.renamed.get(path) {
                            path.clone_from(new);
                        }
                    }
                    if t.paths != original {
                        t.original.get_or_insert(original);
                    }
                    if changed.contains(&t.paths.to) || changed.contains(&t.paths.from) {
                        plan.steps.push(step);
                    }
                    continue;
                }
                Step::WriteFrom(p)
                    if merge.absorbed.contains(&p.to) && !outstanding.contains(&p.from) =>
                {
                    p.to.clone()
                }
                Step::Rename(p) => {
                    if outstanding.contains(&p.from)
                        || changed.contains(&p.from) && changed.contains(&p.to)
                    {
                        plan.steps.push(step);
                    }
                    continue;
                }
                Step::WriteFrom(p) => {
                    if let Some(new) = merge.renamed.get(&p.to) {
                        p.to.clone_from(new);
                    }
                    if outstanding.contains(&p.from)
                        || changed.contains(&p.to)
                        || changed.contains(&p.from)
                    {
                        plan.steps.push(step);
                    }
                    continue;
                }
                Step::Write(w) | Step::DeleteLines(w) => w.path.clone(),
                Step::Delete(path) => path.clone(),
                Step::Resolve(_) => continue,
            };
            if keep_chain || changed.contains(&path) {
                let entry = snapshots
                    .entry_at(merge.tree, &path)?
                    .and_then(TreeEntry::file);
                match (entry, &mut step) {
                    (Some(entry), Step::DeleteLines(w) | Step::Write(w)) => w.entry = entry,
                    (entry, _) => step = Step::change(path, entry),
                }
                plan.steps.push(step);
            }
        }
        Ok(if !keep_chain && plan.steps.is_empty() {
            Work::Snapshot
        } else {
            Work::Plan(plan)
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
        history: Option<(&mut HashMap<RepoPath, RepoPath>, &mut u8)>,
    ) -> Result<RenamePairs, StoreError> {
        let changes = self.diff(before, after)?;
        let mut pairs = RenamePairs::default();
        let Some((renames, edits)) = history else {
            return Ok(index.renames(&changes, |_, key, file| {
                file.new.is_none() && names.contains_key(key)
            }));
        };
        if !renames.is_empty() {
            let by_path: HashMap<_, _> = changes
                .iter()
                .map(|file| (file.path.clone(), file))
                .collect();
            renames.retain(|to, from| {
                let Some(source) = by_path.get(from).filter(|file| file.old.is_none()) else {
                    return false;
                };
                let destination = by_path.get(to);
                if destination.is_some_and(|file| file.old == source.new) {
                    if index.reused(names, to) {
                        pairs.push((to.clone(), to.clone(), MovePath::Possible));
                    }
                    return true;
                }
                if names.contains_key(to) {
                    pairs.push((to.clone(), from.clone(), MovePath::Exact));
                    if destination.is_none_or(|file| file.new.is_some()) {
                        pairs.push((to.clone(), to.clone(), MovePath::Exact));
                    }
                }
                false
            });
        }
        let older: HashSet<_> = changes
            .iter()
            .filter_map(|file| file.new.map(|e| e.id))
            .collect();
        let mut edited = false;
        let mut displaced = Vec::new();
        for file in &changes {
            if let Some(entry) = file.old
                && let key = file.path.clone()
                && names.contains_key(&key)
                && !renames.contains_key(&key)
                && (file.new.is_some() || !older.contains(&entry.id))
            {
                edited = true;
                if *edits > 0 {
                    if !self.contains(entry.id)? {
                        index.missing.push(file.path.clone());
                    }
                    index
                        .versions
                        .extend(
                            names[&key]
                                .iter()
                                .map(|(name, &path)| DestinationVersion::File {
                                    name: name.clone(),
                                    at: key.clone(),
                                    path,
                                    entry,
                                }),
                        );
                }
                if index.moved.iter().any(|path| *path != key) {
                    displaced.push(key.clone());
                    pairs.push((key.clone(), key.clone(), MovePath::Exact));
                    pairs.extend(
                        index
                            .moved
                            .iter()
                            .map(|path| (key.clone(), path.clone(), MovePath::Possible)),
                    );
                }
            }
        }
        if edited {
            *edits = edits.saturating_add(1);
        }
        if !displaced.is_empty() {
            for file in &changes {
                let path = file.path.clone();
                let evidence = if file.old.is_none() {
                    MovePath::Removed
                } else if index.moved.contains(&path)
                    && file.old.is_some_and(|e| older.contains(&e.id))
                {
                    MovePath::Exact
                } else {
                    continue;
                };
                pairs.extend(
                    displaced
                        .iter()
                        .filter(|&key| *key != path)
                        .map(|key| (key.clone(), path.clone(), evidence)),
                );
            }
        }
        if older.is_empty() || !index.may_match(self, before, names, &older)? {
            return Ok(pairs);
        }
        index.update(self, after)?;
        let mut touched = HashSet::new();
        for file in &changes {
            let key = file.path.clone();
            touched.insert(key.clone());
            if let Some(entry) = file.old
                && names.contains_key(&key)
                && !renames.contains_key(&key)
                && let Some(paths) = index.paths.get(&entry.id)
            {
                if file.new.is_some() {
                    pairs.push((key.clone(), key.clone(), MovePath::Exact));
                } else if index.reused(names, &key) {
                    pairs.push((key.clone(), key.clone(), MovePath::Possible));
                }
                pairs.extend(
                    paths
                        .iter()
                        .map(|path| (key.clone(), path.clone(), MovePath::Exact)),
                );
            }
        }
        for id in older {
            let paths = &index.paths[&id];
            if paths.len() > 1 {
                for key in paths {
                    if names.contains_key(key)
                        && !renames.contains_key(key)
                        && !touched.contains(key)
                    {
                        pairs.extend(
                            paths
                                .iter()
                                .map(|path| (key.clone(), path.clone(), MovePath::Exact)),
                        );
                    }
                }
            }
        }
        Ok(pairs)
    }

    /// Visits competing moves since the base, following renames and target
    /// merges. For multiple edits the visitor gets an end offset into the
    /// returned destination versions. Return the input tree when exact
    /// renames are ruled out. In lazy clones fetch inputs and return `None`.
    /// Use `fetch` for records and `need` for trees (empty paths) or files.
    ///
    /// # Errors
    ///
    /// Fails if a history record cannot be fetched or read, or the visitor fails.
    pub fn competing_moves<E: From<StoreError>>(
        &self,
        revision: &Revision,
        tip: AcceptanceId,
        [base_tree, onto]: [TreeId; 2],
        fetch: impl FnMut(ObjectId) -> Result<(), E>,
        need: impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
        visit: impl FnMut(
            RevisionId,
            Revision,
            &[&Revision],
            &Destinations,
            Option<usize>,
        ) -> Result<Option<TreeId>, E>,
    ) -> Result<Vec<DestinationVersion>, E> {
        if revision.base == origin_shared::Base::Acceptance(tip)
            || base_tree == revision.snapshot
            || self.read_access().is_some_and(|access| !access.reads_all())
        {
            return Ok(Vec::new());
        }
        let plan = self.readable_plan(&revision.work);
        Ok(self
            .transfer_history(
                (revision, plan, &[]),
                TransferPeer::Accepted(tip),
                [base_tree, onto],
                fetch,
                need,
                visit,
            )?
            .versions)
    }

    /// Exclude the history already merged into the base on each target.
    fn after_base<E: From<StoreError>>(
        &self,
        base: &Acceptance,
        incoming: &Acceptance,
        through: &mut HashMap<origin_shared::TargetId, Option<u64>>,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
    ) -> Result<bool, E> {
        let body = incoming.body();
        let cutoff = match through.entry(body.target) {
            Entry::Occupied(e) => *e.get(),
            Entry::Vacant(e) if body.target == base.body().target => {
                *e.insert(Some(base.body().seq))
            }
            Entry::Vacant(e) => *e.insert(self.merged_through(base, incoming, fetch)?),
        };
        Ok(cutoff.is_none_or(|seq| body.seq > seq))
    }

    /// Discard renames already inherited on the other branch. Compare both
    /// sides in the names at their shared ancestor, before any swaps at the fork.
    /// Translate the surviving file origins and moves to the newer base.
    /// An inverse swap only changes names if the parents inherited the swap.
    fn exclude_inherited<E: From<StoreError>>(
        &self,
        changes: &mut FileOrigins,
        fork: Option<&FileOrigins>,
        id: AcceptanceId,
        stops: &HashSet<AcceptanceId>,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<HashMap<RepoPath, RepoPath>, E> {
        if changes.paths.is_empty()
            && let incoming = self.get(id)?
            && incoming.body().path_changes != PathChanges::Unknown
            && let Some(parent) = incoming.body().prev.filter(|p| stops.contains(p))
            && let [Source::Revision(r)] = incoming.body().landed[..]
            && let revision = self.get_or_fetch(r, fetch)?
            && match &revision.work {
                Work::Plan(plan) => {
                    plan.input == self.get(parent)?.body().state
                        && FileOrigins::rename_pairs(plan).next().is_none()
                }
                Work::Snapshot => true,
            }
        {
            return Ok(HashMap::new());
        }
        let mut earlier = stops
            .iter()
            .map(|&stop| self.get(stop).map(|a| (a, HashMap::new())))
            .collect::<Result<Vec<_>, _>>()?;
        let mut shared = HashSet::new();
        let (history, _) = self.accepted_transfers(
            id,
            fetch,
            need,
            (None, None),
            |parent, acceptance, fetch| {
                for (base, through) in &mut earlier {
                    if !self.after_base(base, acceptance, through, fetch)? {
                        shared.insert(parent);
                        return Ok(false);
                    }
                }
                Ok(true)
            },
            AcceptedPlans::All,
        )?;
        if shared.is_empty() || shared.contains(&id) {
            return Ok(HashMap::new());
        }
        let renamed = history
            .paths
            .iter()
            .filter_map(|(to, origin)| {
                let FileOrigin::Original(from) = origin else {
                    return None;
                };
                (from != to).then_some((from.clone(), to.clone()))
            })
            .collect::<HashMap<_, _>>();
        if changes.paths.is_empty() && renamed.is_empty() {
            return Ok(HashMap::new());
        }
        let mut forks = Vec::new();
        if !stops.is_disjoint(&shared) {
            forks.push(FileOrigins::default());
        }
        for &start in stops.difference(&shared) {
            let mut through = HashMap::new();
            let base = self.get(id)?;
            let (prior, _) = self.accepted_transfers(
                start,
                fetch,
                need,
                (None, None),
                |_, acceptance, fetch| self.after_base(&base, acceptance, &mut through, fetch),
                AcceptedPlans::All,
            )?;
            forks.push(prior);
        }
        changes.paths.retain(|to, origin| {
            let other = history.paths.get(to);
            if changes.exchanged.contains(to)
                && changes.recorded.contains(to)
                && fork.is_some_and(|base| base.origin(to.clone()) != *to)
            {
                *origin = FileOrigin::Created;
                return true;
            }
            forks.iter().any(|fork| {
                if let FileOrigin::Original(from) = origin
                    && let Some(original) = fork.paths.get(from)
                {
                    return *original == FileOrigin::Created
                        || *original != other.cloned().unwrap_or(FileOrigin::Original(to.clone()));
                }
                *origin == FileOrigin::Created || other != Some(origin)
            })
        });
        let mut names = HashMap::new();
        for fork in forks {
            let mut translated = HashSet::new();
            for (path, origin) in &fork.paths {
                if let FileOrigin::Original(from) = origin
                    && let Some(to) = renamed.get(from).cloned()
                {
                    translated.insert(from);
                    if path != &to {
                        names.insert(path.clone(), to);
                    }
                }
            }
            for (from, to) in &renamed {
                if !translated.contains(from) && !fork.paths.contains_key(from) {
                    names.insert(from.clone(), to.clone());
                }
            }
        }
        for (path, origin) in &mut changes.paths {
            if let FileOrigin::Original(from) = origin
                && (path != from || fork.is_some_and(|base| base.origin(path.clone()) != *path))
                && let Some(to) = names.get(from).cloned()
            {
                *from = to;
            }
        }
        Ok(names)
    }

    /// Compose renames along each parent path before joining the results.
    fn accepted_transfers<E: From<StoreError>, F: FnMut(ObjectId) -> Result<(), E>>(
        &self,
        tip: AcceptanceId,
        fetch: &mut F,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
        (mut index, peer): (Option<&mut RenameIndex>, Option<[TreeId; 2]>),
        mut include: impl FnMut(AcceptanceId, &Acceptance, &mut F) -> Result<bool, E>,
        mut plans: AcceptedPlans<'_>,
    ) -> Result<(FileOrigins, Vec<MoveSnapshot>), E> {
        let mut next = vec![(tip, None::<MoveSnapshot>)];
        let mut visits = HashMap::new();
        let mut cutoffs = HashMap::new();
        let mut ordered = Vec::new();
        let empty = Rc::new(Destinations::new());
        while let Some((id, exit)) = next.pop() {
            if let Some(node) = exit {
                ordered.push(node);
                continue;
            }
            let count = visits.entry(id).or_insert(0usize);
            *count += 1;
            if *count > 1 {
                continue;
            }
            let acceptance = self.get_or_fetch(id, fetch)?;
            let body = acceptance.body();
            if !include(id, &acceptance, fetch)? {
                cutoffs.insert(id, Rc::new(HashSet::from([id])));
                continue;
            }
            let mut node = MoveSnapshot {
                revision: None,
                path_changes: body.path_changes,
                rename_input: None,
                id,
                unmapped: HashSet::new(),
                tree: body.state,
                parents: Self::move_parents(body).collect(),
                changes: None,
                moved: None,
                input_origins: HashMap::new(),
                cuts: HashMap::new(),
                writes: Vec::new(),
                folded: FoldedMoves::default(),
                draft_names: Vec::new(),
                staging: Vec::new(),
                deleted: Vec::new(),
                renames: HashMap::new(),
                names: Rc::clone(&empty),
                edits: 0,
            };
            if let [Source::Revision(r)] = body.landed[..]
                && let other = self.get_or_fetch(r, fetch)?
                && other.snapshot == body.state
            {
                let mut drafts = DraftMoves::default();
                let other = if let AcceptedPlans::NamesOnly(pulls) = &mut plans {
                    let rewound = self.rewind_names((&other, Some(r)), Some(pulls), fetch, need)?;
                    drafts.folded.created.extend(rewound.created_paths());
                    node.renames.extend(rewound.surviving_paths());
                    Cow::Borrowed(&other)
                } else {
                    self.written_moves(&other, (Some(r), None), &mut drafts, None, fetch, need)?
                };
                node.revision = Some(r);
                node.unmapped = drafts.unmapped;
                node.folded = drafts.folded;
                node.renames.extend(node.folded.renames.clone());
                if let Work::Plan(recipe) = &other.work
                    && match plans {
                        AcceptedPlans::NamesOnly(_) => false,
                        AcceptedPlans::All => true,
                        AcceptedPlans::Except(inherited) => {
                            !inherited.contains(&(other.change, recipe.input, recipe.digest))
                        }
                    }
                {
                    if peer.is_some()
                        && recipe.has_transfers()
                        && let [parent] = node.parents[..]
                        && let previous = self.get_or_fetch(parent, fetch)?.body().state
                        && recipe.input != previous
                        && let Some((id, _)) = self.plan_input(&other, recipe)?
                    {
                        need(RecordId::Acceptance(parent), Vec::new())?;
                        need(RecordId::Revision(id), Vec::new())?;
                        if matches!(
                            self.path_changes(previous, recipe.input)?,
                            PathChanges::Removed | PathChanges::Unknown
                        ) {
                            let removed = self.removed_paths(previous, recipe.input)?;
                            for step in &recipe.steps {
                                if let Step::Move(t) = step
                                    && removed
                                        .contains_key(&t.original.as_ref().unwrap_or(&t.paths).to)
                                {
                                    node.folded.created.insert(t.paths.to.clone());
                                }
                            }
                        }
                    }
                    if node.record(recipe, index.as_deref_mut()) {
                        node.moved = Some((r, other.into_owned()));
                    } else if matches!(other, Cow::Borrowed(_)) && node.only_renames(recipe) {
                        node.rename_input = Some(recipe.input);
                    }
                }
            }
            next.push((id, Some(node)));
            next.extend(Self::move_parents(body).map(|p| (p, None)));
        }
        let trace_names = matches!(plans, AcceptedPlans::NamesOnly(_));
        let mut moved = HashSet::new();
        let mut layout = HashMap::new();
        let sources: HashSet<_> = ordered
            .iter()
            .flat_map(MoveSnapshot::renamed_paths)
            .map(|(from, _)| from)
            .collect();
        let mut edited = HashSet::new();
        let mut changes = ordered
            .iter()
            .map(|node| node.path_changes)
            .filter(|&paths| paths != PathChanges::Stable);
        if let Some([base, tree]) = peer
            && let Some(first) = changes.next()
            && changes.any(|paths| paths != first || paths == PathChanges::Unknown)
        {
            let source = index.as_ref().and_then(|index| index.source.as_ref());
            for file in self.diff(base, tree)? {
                if file.old.is_some() {
                    let key = file.path.clone();
                    edited.insert(source.map_or(key.clone(), |names| names.origin(key)));
                }
            }
        }
        let mut snapshots = Snapshots::new(self);
        let mut branches: HashMap<_, FileOrigins> = HashMap::new();
        let mut result = FileOrigins::default();
        let mut run = None;
        for position in 0..ordered.len() {
            let (earlier, rest) = ordered.split_at_mut(position);
            let [node, following @ ..] = rest else { break };
            let id = node.id;
            let follow_moves = node.parents.iter().any(|id| moved.contains(id));
            let mut inherited = node.parents.iter().filter_map(|p| cutoffs.get(p));
            if let Some(first) = inherited.next() {
                let mut all = Rc::clone(first);
                for more in inherited {
                    if !more.is_subset(&all) {
                        Rc::make_mut(&mut all).extend(more.iter().copied());
                    }
                }
                cutoffs.insert(id, all);
            }
            let mut fork = None;
            for parent in &node.parents {
                let prior = if visits[parent] > 1 {
                    branches.get(parent).cloned()
                } else {
                    branches.remove(parent)
                };
                let mut prior = prior.unwrap_or_default();
                let mut common = |history: &[MoveSnapshot]| {
                    let id = fork.get_or_insert_with(|| FileOrigins::fork(&node.parents, history));
                    id.and_then(|id| branches.get(&id))
                };
                if let Some(starts) = cutoffs.get(parent)
                    && node.parents.len() > 1
                    && (!prior.paths.is_empty() || moved.contains(parent))
                {
                    for &other in cutoffs[&id].difference(starts) {
                        let names = self.exclude_inherited(
                            &mut prior,
                            common(earlier),
                            other,
                            starts,
                            fetch,
                            need,
                        )?;
                        if names.is_empty() {
                            continue;
                        }
                        let mut ancestors = HashSet::from([*parent]);
                        for previous in earlier.iter_mut().rev() {
                            if !ancestors.remove(&previous.id) {
                                continue;
                            }
                            ancestors.extend(&previous.parents);
                            for input in previous.input_origins.values_mut() {
                                if let Some(name) = names.get(input).cloned() {
                                    *input = name;
                                }
                            }
                        }
                    }
                }
                if !prior.paths.is_empty() {
                    if result.paths.is_empty() {
                        result = prior;
                    } else {
                        result.join(prior, common(earlier));
                    }
                }
            }
            if let Some((_, revision)) = &node.moved
                && let Work::Plan(plan) = &revision.work
            {
                for step in &plan.steps {
                    if let Step::Move(t) = step {
                        for input in std::iter::once(&t.paths)
                            .chain(&t.original)
                            .flat_map(|paths| [paths.from.clone(), paths.to.clone()])
                        {
                            node.input_origins
                                .insert(input.clone(), result.origin(input));
                        }
                    }
                }
            }
            let mut changes = Vec::new();
            let mut swaps = Vec::new();
            let compare = match node.path_changes {
                PathChanges::Stable => run.is_some(),
                PathChanges::Added => !sources.is_empty() || !result.paths.is_empty(),
                PathChanges::Removed => {
                    trace_names || !edited.is_empty() || !result.paths.is_empty()
                }
                PathChanges::Unknown => true,
            };
            if compare && let [parent] = node.parents[..] {
                let (start, direction) = run.take().unwrap_or((parent, node.path_changes));
                if visits.get(&id) == Some(&1)
                    && following
                        .first()
                        .is_some_and(|next| next.continues(node, direction))
                {
                    run = Some((start, direction));
                } else if let previous = self.get(start)?.body().state
                    && previous != node.tree
                    && node.rename_input != Some(previous)
                {
                    need(RecordId::Acceptance(start), Vec::new())?;
                    need(RecordId::Acceptance(id), Vec::new())?;
                    changes = self.replay_changes(previous, node.tree, &mut layout)?;
                    if start == parent && node.revision.is_none() {
                        swaps = FileOrigins::exchanges(changes.iter(), node.renamed_paths());
                    }
                    for change in &changes {
                        if change.old.is_none()
                            && let key = change.path.clone()
                            && (sources.contains(&key) || result.paths.contains_key(&key))
                        {
                            result.paths.insert(key, FileOrigin::Created);
                        }
                    }
                    for (from, _) in swaps.iter().cloned() {
                        result.exchanged.insert(result.origin(from));
                    }
                }
            }

            if follow_moves || node.moved.is_some() {
                moved.insert(id);
            }
            let mut disputed = Vec::new();
            for (from, to) in node.renamed_paths() {
                let origin = result.origin(from);
                if let Some(names) = node.folded.manual.get(&to) {
                    result.exchanged.insert(origin.clone());
                    if to != origin && names.contains(&origin) && result.mixed_return(&origin) {
                        disputed.push(origin);
                    }
                } else {
                    result.recorded.insert(origin);
                }
            }
            let renames = node.renamed_paths().chain(swaps.iter().cloned());
            for (from, to) in renames.clone() {
                if result.origin(from.clone()) != to {
                    result.displaced.insert(to);
                }
                if result.paths.get(&from) == Some(&FileOrigin::Created)
                    && result.mixed_return(&from)
                {
                    disputed.push(from);
                }
            }
            result.apply(renames.clone());
            result.remember_copies(&changes);
            let comparing_targets = index
                .as_ref()
                .is_none_or(|i| i.track_sources || i.source.is_some());
            for key in node.folded.created.iter().chain(
                node.folded
                    .restored
                    .iter()
                    .filter(|key| comparing_targets || sources.contains(*key)),
            ) {
                result.paths.insert(key.clone(), FileOrigin::Created);
                result.displaced.insert(key.clone());
            }
            let joined = (node.parents.len() > 1).then(|| result.displaced.iter().cloned());
            for to in renames
                .map(|(_, to)| to)
                .chain(joined.into_iter().flatten())
            {
                if result.paths.get(&to) == Some(&FileOrigin::Original(to.clone()))
                    && result.mixed_return(&to)
                {
                    result.paths.insert(to, FileOrigin::Created);
                }
            }
            node.unmapped.extend(disputed);
            for (_, to) in swaps {
                let origin = result.origin(to.clone());
                if let Some(input) = node.input_origins.get_mut(&to) {
                    *input = origin.clone();
                    if let Some(from) = node.rename_source(&to) {
                        node.input_origins.insert(from, origin);
                    }
                }
            }
            for change in &changes {
                if change.old.is_none() || change.new.is_none() {
                    let key = change.path.clone();
                    if change.new.is_none()
                        && !earlier.is_empty()
                        && node.path_changes == PathChanges::Unknown
                        && let Some([base, tree]) = peer
                        && let original = snapshots.entry_at(base, &change.path)?
                        && original != change.old
                        && original != snapshots.entry_at(tree, &change.path)?
                    {
                        edited.insert(key.clone());
                    }
                    if change.new.is_none()
                        && (trace_names
                            || edited.contains(&key)
                            || result.paths.contains_key(&key)
                            || index.is_none() && !edited.is_empty())
                    {
                        result.paths.insert(key, FileOrigin::Vacant);
                    } else if result.paths.get(&key) == Some(&FileOrigin::Created) {
                        result.displaced.insert(key);
                    }
                }
            }
            if !changes.is_empty()
                && index.is_some()
                && let Some((Work::Plan(plan), _)) = node.move_plan()
                && changes.len() <= 2 * plan.steps.len()
            {
                node.changes = Some(changes);
            }
            if id != tip && !result.paths.is_empty() {
                branches.insert(id, std::mem::take(&mut result));
            }
        }
        if index.is_some_and(|i| i.track_sources) {
            for origin in result.paths.values() {
                if let FileOrigin::Original(from) = origin {
                    edited.remove(from);
                }
            }
            result
                .paths
                .retain(|key, origin| *origin != FileOrigin::Vacant || edited.contains(key));
        }
        Ok((result, ordered))
    }

    fn target_transfers(
        &self,
        tip: AcceptanceId,
        included: &HashSet<AcceptanceId>,
        tracking: (Option<&mut RenameIndex>, Option<[TreeId; 2]>),
    ) -> Result<(FileOrigins, Vec<MoveSnapshot>), StoreError> {
        self.accepted_transfers(
            tip,
            &mut |id| Err(StoreError::NotFound(id)),
            &mut |_, _| Ok(()),
            tracking,
            |id, _, _| Ok(!included.contains(&id)),
            AcceptedPlans::All,
        )
    }

    /// Whether a fast-forward with identical file contents carries a rename.
    pub(crate) fn inherits_renames(
        &self,
        ancestry: &crate::ancestry::Ancestry<AcceptanceId>,
        [ours, theirs]: [AcceptanceId; 2],
    ) -> Result<bool, StoreError> {
        let (history, _) =
            self.target_transfers(theirs, &ancestry.reachable([ours]), (None, None))?;
        Ok(history.paths.into_iter().any(|(to, origin)| match origin {
            FileOrigin::Original(from) => from != to,
            FileOrigin::Created => true,
            FileOrigin::Vacant => false,
        }))
    }

    /// Classify path changes that cannot hide a rename or an exact swap.
    pub(crate) fn path_changes(
        &self,
        before: TreeId,
        after: TreeId,
    ) -> Result<PathChanges, StoreError> {
        let mut paths = PathChanges::Stable;
        let mut pending = vec![(before, after)];
        let mut removed = HashSet::new();
        let mut added = Vec::new();
        let mut seen = HashSet::new();
        while let Some((old, new)) = pending.pop() {
            if old == new || !seen.insert((old, new)) {
                continue;
            }
            let [old, new] = [self.read(old.into())?, self.read(new.into())?];
            let [before, after] = [&old, &new].map(|tree| {
                tree.tree_content().map_err(|source| StoreError::Decode {
                    id: tree.id(),
                    source,
                })
            });
            let (before, after) = (before?, after?);
            let shrinking = before.len() > after.len();
            if before.len() != after.len() {
                let direction = if shrinking {
                    PathChanges::Removed
                } else {
                    PathChanges::Added
                };
                if paths != PathChanges::Stable && paths != direction {
                    return Ok(PathChanges::Unknown);
                }
                paths = direction;
            }
            let (small, large) = if shrinking {
                ((new.id(), after), (old.id(), before))
            } else {
                ((old.id(), before), (new.id(), after))
            };
            let Some(changes) = TreeLayout::changed_directories(small, large, |from, to| {
                let (from, to) = if shrinking { (to, from) } else { (from, to) };
                removed.insert(from);
                added.push(to);
            })
            .map_err(|(id, source)| StoreError::Decode { id, source })?
            else {
                return Ok(PathChanges::Unknown);
            };
            for (a, b) in changes {
                pending.push(if shrinking { (b, a) } else { (a, b) });
            }
        }
        if added.iter().any(|id| removed.contains(id)) {
            return Ok(PathChanges::Unknown);
        }
        Ok(paths)
    }

    /// Return the changed files, reusing directory layouts across landings.
    fn replay_changes(
        &self,
        old: TreeId,
        new: TreeId,
        layouts: &mut HashMap<RepoPath, TreeLayout>,
    ) -> Result<Vec<FileChange>, StoreError> {
        if self.read_access().is_some_and(|access| !access.reads_all()) {
            return self.diff(old, new);
        }
        let mut changes = Vec::new();
        self.replay_dir(&RepoPath::root(), old, new, layouts, &mut changes)?;
        Ok(changes)
    }

    fn replay_dir(
        &self,
        dir: &RepoPath,
        old: TreeId,
        new: TreeId,
        layouts: &mut HashMap<RepoPath, TreeLayout>,
        changes: &mut Vec<FileChange>,
    ) -> Result<(), StoreError> {
        if old == new {
            return Ok(());
        }
        let tree = match layouts.entry(dir.clone()) {
            Entry::Occupied(entry) if entry.get().id() == old => entry.into_mut(),
            entry => {
                let id = old.into();
                let tree = TreeLayout::new(self.read(id)?)
                    .map_err(|source| StoreError::Decode { id, source })?;
                entry.insert_entry(tree).into_mut()
            }
        };
        let Some(edits) = tree.advance(self.read(new.into())?) else {
            changes.extend(self.diff_at(dir, Some(old), Some(new))?);
            return Ok(());
        };
        for (name, old, new) in edits {
            let path = dir.join(&name);
            if let (Some(a), Some(b)) = (old.and_then(TreeEntry::subtree), new.subtree()) {
                self.replay_dir(&path, a, b, layouts, changes)?;
            } else {
                changes.push(FileChange {
                    path,
                    old,
                    new: Some(new),
                });
            }
        }
        Ok(())
    }

    /// Follow recorded moves through exact manual renames on either parent.
    fn move_history<E: From<StoreError>>(
        &self,
        ordered: Vec<MoveSnapshot>,
        index: &mut RenameIndex,
        mut need: impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<(Vec<MoveSnapshot>, HashMap<AcceptanceId, usize>), E> {
        let mut history: Vec<MoveSnapshot> = Vec::new();
        let mut positions: HashMap<_, usize> = HashMap::new();
        let tip = ordered.last().map(|n| n.tree);
        let mut layout = HashMap::new();
        for mut node in ordered {
            let id = node.id;
            node.parents.retain(|p| positions.contains_key(p));
            if node.moved.is_some() || !node.parents.is_empty() {
                if Some(node.tree) != tip {
                    need(RecordId::Acceptance(id), Vec::new())?;
                }
                let sources: HashSet<_> = node.renamed_paths().map(|(from, _)| from).collect();
                if (index.track_sources && !index.moved.is_empty())
                    || !index.moved.is_subset(&sources)
                {
                    for parent in &node.parents {
                        let changes = match node.changes.take() {
                            Some(changes) => changes,
                            None => self.replay_changes(
                                history[positions[parent]].tree,
                                node.tree,
                                &mut layout,
                            )?,
                        };
                        for (from, to, _) in index.renames(&changes, |index, key, _| {
                            index.moved.contains(key) && !sources.contains(key)
                        }) {
                            if !node.renames.contains_key(&to) {
                                node.writes.push((to, from));
                            }
                        }
                        if index.track_sources && node.parents.len() == 1 {
                            let parent_tree = history[positions[parent]].tree;
                            if let Some((Work::Plan(plan), _)) = node.move_plan()
                                && plan.input != parent_tree
                            {
                                let draft = self.diff(parent_tree, plan.input)?;
                                for (from, to, _) in index.renames(&draft, |index, key, file| {
                                    file.new.is_none()
                                        && index.moved.contains(key)
                                        && !sources.contains(key)
                                }) {
                                    node.draft_names.push((to.clone(), from.clone()));
                                    if !node.renamed_paths().any(|(key, _)| key == from) {
                                        let final_name = node
                                            .renamed_paths()
                                            .find_map(|(source, name)| {
                                                (source == to).then_some(name)
                                            })
                                            .unwrap_or(to);
                                        if final_name != from {
                                            node.writes.push((final_name, from));
                                        }
                                    }
                                }
                            }
                            node.deleted = changes
                                .iter()
                                .filter(|file| file.new.is_none())
                                .map(|file| file.path.clone())
                                .filter(|key| !node.renamed_paths().any(|(from, _)| from == *key))
                                .collect();
                        }
                        if index.track_sources {
                            let renamed: HashMap<_, _> = node.renamed_paths().collect();
                            let outputs: HashMap<_, _> = changes
                                .iter()
                                .map(|file| (file.path.clone(), file.new))
                                .collect();
                            node.staging
                                .extend(changes.into_iter().filter_map(|mut file| {
                                    let key = file.path.clone();
                                    if !index.moved.contains(&key) || file.old.is_none() {
                                        return None;
                                    }
                                    if let Some(to) = renamed.get(&key) {
                                        file.new = *outputs.get(to)?;
                                    }
                                    (file.new.is_some() && file.old != file.new)
                                        .then_some((*parent, file))
                                }));
                        }
                    }
                }
                for (from, to) in node.renamed_paths() {
                    if index.moved.contains(&from) {
                        index.moved.insert(to);
                    }
                }
                positions.insert(id, history.len());
                history.push(node);
            }
        }
        Ok((history, positions))
    }

    /// Compare a move against the file at its new name, keeping the base path
    /// as the lookup key. A shared rename can shadow only an unchanged file.
    fn renamed_entry(
        files: &mut HashMap<RepoPath, FileChange>,
        from: &RepoPath,
        to: &RepoPath,
        unchanged_only: bool,
    ) {
        if let Some(dst) = files.get(to)
            && dst.old.is_none()
            && let Some(entry) = dst.new
            && let Some(src) = files.get_mut(from)
            && src.new.is_none()
            && (!unchanged_only || src.old == Some(entry))
        {
            src.new = Some(entry);
        }
    }

    /// Carry an edit through an exact recorded rename, even when a second
    /// copy obscures the destination. Both sides may have recorded the move.
    fn shared_renames(
        &self,
        merge: &mut Merge,
        [base, source, onto]: [TreeId; 3],
        pending: &HashMap<RepoPath, RepoPath>,
        landed: &HashMap<RepoPath, RepoPath>,
        replay: impl Fn(RepoPath) -> bool,
    ) -> Result<(), StoreError> {
        let mut agreed = BTreeMap::new();
        let mut changes = None;
        let mut accepted = None;
        let mut renamed = HashMap::new();
        let mut snapshots = Snapshots::new(self);
        for path in merge.conflicts.paths() {
            let key = path.clone();
            if let Some(from) = pending.get(&key)
                && landed.get(&key) == Some(from)
                && let Some(file) = self.indexed_changes(&mut changes, base, source)?.get(from)
                && file.new.is_none()
                && let Some(old) = file.old
                && matches!(old.kind, EntryKind::File | EntryKind::Executable)
                && snapshots.entry_at(onto, &file.path)?.is_none()
                && snapshots.entry_at(base, &path)?.is_none()
                && let Some(ours) = snapshots.entry_at(source, &path)?
                && let Some(theirs) = snapshots.entry_at(onto, &path)?
                && (ours == old || theirs == old)
            {
                agreed.insert(path, Some(if theirs == old { ours } else { theirs }));
                continue;
            }
            let Some(old) = snapshots.entry_at(base, &path)? else {
                continue;
            };
            if !matches!(old.kind, EntryKind::File | EntryKind::Executable) {
                continue;
            }
            let target = (onto, source, landed, &mut accepted);
            let other = (source, onto, pending, &mut changes);
            for (tree, edited, origins, cache) in
                std::iter::once(target).chain(replay(key.clone()).then_some(other))
            {
                if origins.is_empty() || snapshots.entry_at(tree, &path)?.is_some() {
                    continue;
                }
                let Some(edit) = snapshots.entry_at(edited, &path)? else {
                    continue;
                };
                if !matches!(edit.kind, EntryKind::File | EntryKind::Executable) {
                    continue;
                }
                let files = self.indexed_changes(cache, base, tree)?;
                if let Some((_, file)) = TransferHistory::renamed(origins, &key, files)
                    && file.new == Some(old)
                    && snapshots.entry_at(edited, &file.path)?.is_none()
                {
                    if tree == onto {
                        renamed.insert(key.clone(), file.path.clone());
                    }
                    agreed.insert(path.clone(), None);
                    agreed.insert(file.path.clone(), Some(edit));
                }
            }
        }
        if !agreed.is_empty() {
            snapshots.include(&merge.objects)?;
            let paths = agreed.keys().cloned().collect::<Vec<_>>();
            if merge.patch(&snapshots, agreed)? {
                merge.conflicts.resolve(&paths);
                merge.renamed.extend(renamed);
            }
        }
        Ok(())
    }

    /// Check recorded file origins and moved lines on each side of a target merge.
    pub(crate) fn merge_targets(
        &self,
        ancestry: &crate::ancestry::Ancestry<AcceptanceId>,
        tips: [AcceptanceId; 2],
        [base, source, onto]: [TreeId; 3],
    ) -> Result<Merge, StoreError> {
        let [left, right] = tips.map(|tip| ancestry.reachable([tip]));
        let side = |tip, other: &HashSet<AcceptanceId>, peer| {
            let mut index = RenameIndex {
                track_sources: true,
                ..Default::default()
            };
            let (origins, nodes) =
                self.target_transfers(tip, other, (Some(&mut index), Some([base, peer])))?;
            Ok::<_, StoreError>((origins.into_pairs(), nodes, index))
        };
        let (landed, ours, left_index) = side(tips[0], &right, source)?;
        let (pending, theirs, right_index) = side(tips[1], &left, onto)?;
        let mut merge = self.merge_with(
            Some(base),
            source,
            onto,
            OnConflict::KeepOurs,
            [Some(&pending), Some(&landed)],
        )?;
        if !merge.conflicts.is_empty() {
            self.shared_renames(&mut merge, [base, source, onto], &pending, &landed, |_| {
                true
            })?;
            if !merge.conflicts.is_empty() {
                return Ok(merge);
            }
        }
        let mut shared = false;
        if pending == landed
            && !pending.is_empty()
            && let Some((left, plan)) = MoveSnapshot::single_plan(&ours)
            && let Some((right, other)) = MoveSnapshot::single_plan(&theirs)
            && let Some(moves) = self.original_transfers(base, left, plan, &pending)?
            && self
                .original_transfers(base, right, other, &pending)?
                .as_ref()
                == Some(&moves)
        {
            let changed = self
                .diff(source, onto)?
                .into_iter()
                .map(|file| file.path.clone())
                .collect::<HashSet<_>>();
            let untouched = |from, to| !changed.contains(&from) && !changed.contains(&to);
            shared = pending
                .iter()
                .all(|(to, from)| untouched(from.clone(), to.clone()))
                && moves
                    .iter()
                    .all(|t| untouched(t.paths.from.clone(), t.paths.to.clone()));
        }
        if shared {
            merge.absorbed.extend(
                pending
                    .iter()
                    .filter(|(to, from)| to != from)
                    .map(|(to, _)| to.clone()),
            );
        }
        let same_moves = shared
            || source == onto
                && ours
                    .iter()
                    .filter_map(MoveSnapshot::move_plan)
                    .eq(theirs.iter().filter_map(MoveSnapshot::move_plan));
        if !same_moves
            && ours
                .iter()
                .chain(&theirs)
                .any(|n| n.moved.is_some() || !n.unmapped.is_empty())
        {
            let changes = |tree| {
                Ok::<_, StoreError>(
                    self.diff(base, tree)?
                        .into_iter()
                        .map(|file| (file.path.clone(), file))
                        .collect::<HashMap<_, _>>(),
                )
            };
            let mut left_changes = changes(onto)?;
            let mut right_changes = changes(source)?;
            for (names, peer, nodes, edits) in [
                (&landed, &pending, &ours, &mut left_changes),
                (&pending, &landed, &theirs, &mut right_changes),
            ] {
                if names.is_empty() {
                    continue;
                }
                let moved: HashSet<_> = nodes
                    .iter()
                    .flat_map(|n| n.input_origins.values())
                    .collect();
                for (to, from) in names {
                    if peer.get(to) == Some(from) || !moved.contains(from) && !moved.contains(to) {
                        Self::renamed_entry(edits, from, to, true);
                    }
                }
            }
            for (nodes, names, tree, changes, peer) in [
                (&ours, &landed, onto, &right_changes, &theirs),
                (&theirs, &pending, source, &left_changes, &ours),
            ] {
                if nodes
                    .iter()
                    .any(|n| n.moved.is_some() || !n.unmapped.is_empty())
                {
                    let paths = self.replacement_conflicts(
                        [base, tree],
                        nodes,
                        names,
                        changes,
                        peer.iter()
                            .filter_map(MoveSnapshot::move_plan)
                            .flat_map(|(work, _)| self.recorded_moves(work)),
                        (&mut |id| Err(StoreError::NotFound(id)), &mut |_, _| {
                            Ok::<_, StoreError>(())
                        }),
                    )?;
                    if !paths.is_empty() {
                        merge.conflicts =
                            Conflicts::new(Snapshots::new(self).path_conflicts(onto, paths)?);
                        return Ok(merge);
                    }
                }
            }
            let matching_moves = MoveSnapshot::moves(&ours, &left_changes, &right_changes)
                .eq(MoveSnapshot::moves(&theirs, &right_changes, &left_changes));
            for (nodes, mut index, tree, target, peer, own, peer_edits) in [
                (
                    ours,
                    left_index,
                    onto,
                    source,
                    tips[1],
                    &left_changes,
                    &right_changes,
                ),
                (
                    theirs,
                    right_index,
                    source,
                    onto,
                    tips[0],
                    &right_changes,
                    &left_changes,
                ),
            ] {
                if index.moved.is_empty() {
                    continue;
                }
                let (nodes, _) =
                    self.move_history(nodes, &mut index, |_, _| Ok::<_, StoreError>(()))?;
                let mut transfers = Transfers::default();
                let mut pending = HashMap::new();
                for mut node in nodes.into_iter().rev() {
                    for (from, _) in node.renamed_paths() {
                        transfers.paths.remove(&from);
                    }
                    transfers.ranges = pending.remove(&node.id).unwrap_or_default();
                    let mut inputs = Vec::new();
                    if let Some((_, revision)) = &mut node.moved
                        && let Work::Plan(plan) = &mut revision.work
                        && transfers.project(
                            self,
                            node.tree,
                            plan,
                            [own, peer_edits],
                            matching_moves,
                            &mut inputs,
                        )?
                    {
                        let checked = self.check_transfers(
                            [base, target],
                            (revision, &node.folded),
                            Some(TransferPeer::Accepted(peer)),
                            Some(TargetReplay {
                                tree,
                                transfers: &transfers,
                                peer: peer_edits,
                            }),
                            |_| Ok(merge.clone()),
                        )?;
                        if !checked.conflicts.is_empty() {
                            return Ok(checked);
                        }
                        if checked.tree != merge.tree {
                            merge = checked;
                        }
                    }
                    transfers.rename(self, &node, peer_edits)?;
                    node.rewind(self, transfers.ranges, &inputs, &mut pending)?;
                }
            }
        }
        for (tip, tree, peer) in [(tips[0], onto, source), (tips[1], source, onto)] {
            if let [Source::Revision(id)] = self.get(tip)?.body().landed[..]
                && let revision = self.get(id)?
                && revision.snapshot == tree
            {
                self.reconcile_writes(base, &revision, [peer], &mut merge)?;
                if !merge.conflicts.is_empty() {
                    return Ok(merge);
                }
            }
        }
        if pending.is_empty() && landed.is_empty() {
            return Ok(merge);
        }
        let changes = self
            .diff(base, source)?
            .into_iter()
            .map(|file| (file.path.clone(), file))
            .collect();
        let (_, paths) =
            self.rename_chains(&pending, &landed, &changes, [base, onto], true, None)?;
        merge.conflicts = Conflicts::new(Snapshots::new(self).path_conflicts(onto, paths)?);
        Ok(merge)
    }

    /// Pair each readable move with the tree its positions refer to.
    fn recorded_moves<'a>(&self, work: &'a Work) -> impl Iterator<Item = (TreeId, &'a Transfer)> {
        self.readable_plan(work).into_iter().flat_map(|plan| {
            plan.steps.iter().filter_map(|step| match step {
                Step::Move(t) => Some((plan.input, t)),
                _ => None,
            })
        })
    }

    /// Replay from a revision every branch still uses after undo. Compare
    /// the branches at their actual fork so an unchanged head does not
    /// bring back an operation undone on another head.
    fn replay_parent<E: From<StoreError>>(
        &self,
        revision: &Revision,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<Option<ReplayParent>, E> {
        let heads = match revision.predecessors.as_slice() {
            [] => return Ok(None),
            [id] => {
                return Ok(Some(ReplayParent {
                    id: *id,
                    converged: None,
                }));
            }
            heads => heads,
        };
        let mut saves = HashMap::new();
        let ancestry = crate::ancestry::Ancestry::walk(heads, |id| {
            let save = self.get_or_fetch(id, fetch)?;
            let record = (save.predecessors.clone(), save.snapshot);
            saves.insert(id, save);
            Ok::<_, E>(record)
        })?;
        let restored = |save: &Revision| {
            let (&from, heads) = save.predecessors.split_last()?;
            (!heads.is_empty()
                && saves[&from].snapshot == save.snapshot
                && heads.iter().any(|&head| ancestry.descends(head, from)))
            .then_some(from)
        };
        if let Some(id) = restored(revision) {
            return Ok(Some(ReplayParent {
                id,
                converged: None,
            }));
        }
        let mut children = HashMap::<_, usize>::new();
        let mut undos = HashMap::new();
        for (&id, save) in &saves {
            if let Some(from) = restored(save) {
                undos.insert(id, from);
            }
            for parent in &save.predecessors {
                *children.entry(*parent).or_default() += 1;
            }
        }
        let parents_of = |id: &RevisionId| {
            undos
                .get(id)
                .map_or(saves[id].predecessors.as_slice(), std::slice::from_ref)
        };
        let fork = |graph: &crate::ancestry::Ancestry<RevisionId>, parents: &[RevisionId]| {
            let mut candidates = parents.to_vec();
            while candidates.len() > 1 {
                let groups: Vec<_> = candidates.iter().map(std::slice::from_ref).collect();
                candidates = graph.best_common(&groups);
            }
            candidates.pop()
        };
        let shared = fork(&ancestry, heads);
        let mut reverted = HashSet::new();
        let base = if undos.is_empty() {
            shared
        } else {
            let replay = crate::ancestry::Ancestry::walk(heads, |id| {
                Ok::<_, E>((parents_of(&id).to_vec(), saves[&id].snapshot))
            })?;
            let base = fork(&replay, heads);
            if shared != base {
                reverted = ancestry.reachable(shared);
            }
            base
        };
        let Some(base) = base else {
            return Ok(None);
        };
        let mut origins = HashMap::from([(base, FileOrigins::default())]);
        let join = |parents: &[RevisionId], origins: &mut HashMap<_, FileOrigins>| {
            if let [parent] = parents {
                return if children.get(parent) == Some(&1) {
                    origins.remove(parent).unwrap_or_default()
                } else {
                    origins[parent].clone()
                };
            }
            let shared = fork(&ancestry, parents).and_then(|id| origins.get(&id));
            let mut merged = FileOrigins::default();
            for parent in parents {
                let mut side = origins[parent].clone();
                if let Some(base) = shared
                    && !undos.is_empty()
                {
                    for key in base.paths.keys().cloned() {
                        side.paths
                            .entry(key.clone())
                            .or_insert(FileOrigin::Original(key));
                    }
                }
                merged.join(side, shared);
            }
            merged
        };
        let renamed: HashSet<_> = saves
            .values()
            .filter_map(|save| match &save.work {
                Work::Plan(plan) => Some(FileOrigins::rename_pairs(plan)),
                Work::Snapshot => None,
            })
            .flatten()
            .map(|(_, to)| to)
            .collect();
        let mut snapshots = Snapshots::new(self);
        let mut history = Convergence::default();
        let mut order = Vec::new();
        let mut next = heads.to_vec();
        while let Some(&id) = next.last() {
            if origins.contains_key(&id) {
                next.pop();
                continue;
            }
            let save = &saves[&id];
            let parents = parents_of(&id);
            if let Some(parent) = parents.iter().find(|p| !origins.contains_key(*p)) {
                next.push(*parent);
                continue;
            }
            let mut names = join(parents, &mut origins);
            let mut edits = LineEdits::default();
            if let [parent] = *parents {
                let prior = &saves[&parent];
                if let Work::Plan(plan) = &save.work
                    && plan.input == prior.snapshot
                    && save.work != prior.work
                {
                    if !reverted.contains(&id) {
                        edits.record(plan, |key| names.origin(key.clone()));
                    }
                    names.apply(FileOrigins::rename_pairs(plan));
                    if save.base != saves[&base].base {
                        history
                            .after_pull
                            .extend(FileOrigins::rename_pairs(plan).map(|(_, to)| to));
                    }
                    if !reverted.contains(&id)
                        && plan.steps.iter().any(|step| matches!(step, Step::Move(_)))
                    {
                        let origins = plan
                            .steps
                            .iter()
                            .flat_map(|step| match step {
                                Step::Move(t) => {
                                    [Some(t.paths.from.clone()), Some(t.paths.to.clone())]
                                }
                                Step::WriteFrom(p) | Step::Rename(p) => [Some(p.to.clone()), None],
                                _ => [None, None],
                            })
                            .flatten()
                            .map(|key| (key.clone(), names.origin(key)))
                            .collect();
                        history.moves.push(BranchMove {
                            id,
                            save: save.clone(),
                            origins,
                            later_edits: LineEdits::default(),
                        });
                    }
                }
                if prior.snapshot != save.snapshot && prior.base == save.base {
                    need(RecordId::Revision(parent), Vec::new())?;
                    need(RecordId::Revision(id), Vec::new())?;
                    for file in self.diff(prior.snapshot, save.snapshot)? {
                        let key = file.path.clone();
                        if file.new.is_none() {
                            names.paths.insert(key, FileOrigin::Vacant);
                            continue;
                        }
                        if file.old.is_some()
                            || matches!(names.paths.get(&key), Some(FileOrigin::Original(_)))
                        {
                            continue;
                        }
                        need(save.base.into(), Vec::new())?;
                        let original =
                            snapshots.entry_at(self.base_snapshot(save.base)?, &file.path)?;
                        if original.is_none()
                            && !names.paths.contains_key(&key)
                            && !renamed.contains(&key)
                        {
                            continue;
                        }
                        names.paths.insert(key.clone(), FileOrigin::Created);
                        if original == file.new
                            && !renamed.contains(&key)
                            && matches!(&save.work, Work::Plan(plan) if plan.digest == Recipe::snapshot_digest(save.snapshot))
                        {
                            history.restored.insert(key);
                        }
                    }
                }
            }
            order.push((id, parents, edits));
            origins.insert(id, names);
        }
        history.trace_edits(base, order);
        history.finish(&join(heads, &mut origins));
        Ok(Some(ReplayParent {
            id: base,
            converged: Some(history),
        }))
    }

    /// Trace a destination back through the saves in a single landing.
    fn saved_versions<E: From<StoreError>>(
        &self,
        node: &MoveSnapshot,
        names: &HashMap<AcceptanceId, RepoPath>,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<Vec<(RecordId, TreeId, RepoPath)>, E> {
        let mut saves = Vec::new();
        let Some(id) = node.revision else {
            return Ok(saves);
        };
        let mut name = names[&node.id].clone();
        let mut revision = self.get_or_fetch(id, fetch)?;
        while let Some(ReplayParent {
            id: parent,
            converged,
        }) = self.replay_parent(&revision, fetch, need)?
        {
            let previous = self.get_or_fetch(parent, fetch)?;
            if previous.change != revision.change {
                break;
            }
            if previous.base != revision.base
                && let origin_shared::Base::Acceptance(onto) = revision.base
                && names.get(&onto) == Some(&name)
                && let origin_shared::Base::Acceptance(base) = previous.base
                && let Some(prior) = names.get(&base).cloned()
            {
                if name != prior
                    && self
                        .rewind_names((&previous, Some(parent)), None, fetch, need)?
                        .origin(prior.clone())
                        != name
                {
                    name = prior;
                }
            } else if let Some(history) = converged {
                if let Some((from, _)) = history.pairs.into_iter().find(|(_, to)| *to == name) {
                    name = from;
                }
            } else if let Work::Plan(plan) = &revision.work
                && plan.input == previous.snapshot
                && let Some((from, _)) = FileOrigins::rename_pairs(plan).find(|(_, to)| *to == name)
            {
                name = from;
            }
            if previous.snapshot != revision.snapshot {
                saves.push((RecordId::Revision(parent), previous.snapshot, name.clone()));
            }
            revision = previous;
        }
        Ok(saves)
    }

    /// Find pending edits that remove a line replaced on the target.
    /// Follow the destination from the move input through its final name.
    fn replacement_conflicts<'a, E: From<StoreError>>(
        &self,
        [base, onto]: [TreeId; 2],
        nodes: &[MoveSnapshot],
        origins: &HashMap<RepoPath, RepoPath>,
        changes: &HashMap<RepoPath, FileChange>,
        peer: impl Iterator<Item = (TreeId, &'a Transfer)>,
        (fetch, need): (
            &mut impl FnMut(ObjectId) -> Result<(), E>,
            &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
        ),
    ) -> Result<Vec<RepoPath>, E> {
        let mut insertions = HashSet::new();
        let mut replacements = HashMap::new();
        for (input, t) in peer {
            if t.replaced == 0 {
                insertions.insert((input, t));
                continue;
            }
            replacements
                .entry(t.original.as_ref().unwrap_or(&t.paths).to.clone())
                .or_insert_with(HashSet::new)
                .insert((input, t));
        }
        let mut snapshots = Snapshots::new(self);
        let mut renamed = HashMap::new();
        if !origins.is_empty() {
            for file in self.diff(base, onto)? {
                let key = file.path.clone();
                if let Some(from) = origins.get(&key).cloned()
                    && key != from
                    && file.new.is_some()
                {
                    renamed.insert(from, file.path);
                }
            }
        }
        let mut conflicts = BTreeSet::new();
        let mut preserved = HashSet::new();
        let mut cuts = HashSet::new();
        for node in nodes {
            for key in &node.unmapped {
                if let Some(file) = changes.get(key) {
                    conflicts.insert(file.path.clone());
                }
                for (_, t) in replacements.get(key).into_iter().flatten() {
                    if let Some(file) = changes.get(&t.paths.from) {
                        conflicts.insert(file.path.clone());
                    }
                }
            }
            for (key, &input) in &node.cuts {
                if let Some(file) = changes.get(key)
                    && let [parent] = node.parents[..]
                    && self.get(parent)?.body().state == input
                {
                    need(RecordId::Acceptance(parent), Vec::new())?;
                    need(RecordId::Acceptance(node.id), Vec::new())?;
                    cuts.insert((
                        key.clone(),
                        snapshots.entry_at(input, &file.path)?,
                        snapshots.entry_at(node.tree, &file.path)?,
                    ));
                }
            }
        }
        for (i, node) in nodes.iter().enumerate() {
            let Some((Work::Plan(plan), tree)) = node.move_plan() else {
                continue;
            };
            let input_record = || -> Result<_, StoreError> {
                if plan.input != base
                    && let [parent] = node.parents[..]
                {
                    if self.get(parent)?.body().state == plan.input {
                        return Ok(Some(RecordId::Acceptance(parent)));
                    }
                    if node.folded.input.is_some() {
                        return Ok(node.folded.input);
                    }
                    if let Some((_, revision)) = &node.moved {
                        return Ok(self
                            .plan_input(revision, plan)?
                            .map(|(id, _)| RecordId::Revision(id)));
                    }
                }
                Ok(None)
            };
            let mut input_names = None;
            let mut moved_files = None;
            let mut output_names = None;
            let mut originals_by_move = node.folded.written.iter().copied();
            for step in &plan.steps {
                let Step::Move(t) = step else { continue };
                let original = originals_by_move.next().flatten();
                let paths = t.original.as_ref().unwrap_or(&t.paths);
                let origin = |path| node.input_origins.get(&path).cloned().unwrap_or(path);
                let original_key = origin(paths.to.clone());
                let key = if let Some(from) = node.rename_source(&t.paths.to) {
                    origin(from)
                } else if renamed.contains_key(&original_key)
                    || node.renames.contains_key(&t.paths.to)
                {
                    original_key
                } else {
                    origin(t.paths.to.clone())
                };
                let mut initial = |input,
                                   file: &FileChange,
                                   fallback: &RepoPath,
                                   snapshots: &mut Snapshots<'_, P>|
                 -> Result<_, E> {
                    let Some(record) = input_record()? else {
                        return Ok(file.old);
                    };
                    let path = if input == file.path {
                        &file.path
                    } else {
                        need(record, Vec::new())?;
                        self.indexed_changes(&mut input_names, base, plan.input)?
                            .get(&input)
                            .map_or(fallback, |f| &f.path)
                    };
                    snapshots.historical_entry(record, plan.input, path, need)
                };
                if let Some(source) = changes
                    .get(&origin(paths.from.clone()))
                    .or_else(|| changes.get(&origin(t.paths.from.clone())))
                    .or_else(|| changes.get(&t.paths.from))
                {
                    let original =
                        initial(paths.from.clone(), source, &source.path, &mut snapshots)?;
                    let shared = if t.replaced > 0 {
                        replacements
                            .get(&key)
                            .is_some_and(|peers| peers.iter().any(|(_, peer)| *peer == t))
                    } else if let Some(dst) = changes.get(&key) {
                        let path = renamed.get(&key).unwrap_or(&dst.path);
                        let insertion = FileChange {
                            old: snapshots.entry_at(onto, path)?,
                            new: changes.get(path).map_or(dst.new, |file| file.new),
                            ..dst.clone()
                        };
                        let initial = initial(paths.to.clone(), dst, &dst.path, &mut snapshots)?;
                        (insertion.old == insertion.new
                            && insertions.contains(&(plan.input, t))
                            && source.new == snapshots.entry_at(onto, &source.path)?
                            || insertion.insertion_state(self, initial, original, t)?
                                == Insertion::Intact)
                            && !FileChange::drops_copy(
                                self,
                                [initial, insertion.old, insertion.new],
                                original,
                                t,
                            )?
                    } else {
                        false
                    };
                    if !shared && self.removes_lines(original, source.old, source.new, t, None)? {
                        conflicts.insert(source.path.clone());
                    }
                }
                let Some(file) = changes.get(&key) else {
                    if t.replaced > 0
                        && let Some(peers) = replacements.get(&key)
                    {
                        let mut inputs = HashMap::new();
                        for &(input, other) in peers {
                            if other.paths.from == t.paths.from {
                                continue;
                            }
                            let Some(src) = changes.get(&other.paths.from) else {
                                continue;
                            };
                            let mut mapped = other.clone();
                            if input != plan.input {
                                let record = input_record()?;
                                if let Some(record) = record {
                                    need(record, Vec::new())?;
                                }
                                let files = self.indexed_changes(
                                    inputs.entry(input).or_default(),
                                    input,
                                    plan.input,
                                )?;
                                if let Some(file) = files.get(&key) {
                                    if let Some(record) = record {
                                        snapshots.historical_entry(
                                            record, plan.input, &file.path, need,
                                        )?;
                                    }
                                    if !file.translate_move(self, &mut mapped, false)? {
                                        conflicts.insert(src.path.clone());
                                        continue;
                                    }
                                }
                            }
                            if mapped.before.saturating_sub(mapped.replaced) < t.before
                                && t.before.saturating_sub(t.replaced) < mapped.before
                            {
                                conflicts.insert(src.path.clone());
                            }
                        }
                    }
                    continue;
                };
                if t.replaced == 0 {
                    if tree == onto && plan.input == base || preserved.contains(&key) {
                        continue;
                    }
                    if !file.drops_lines(self)? {
                        preserved.insert(key);
                        continue;
                    }
                }
                let dest = renamed.get(&key).unwrap_or(&file.path);
                let mut landed = FileChange {
                    path: dest.clone(),
                    old: file.old,
                    new: snapshots.entry_at(onto, dest)?,
                };
                let mut other = file.clone();
                let input = initial(paths.to.clone(), file, dest, &mut snapshots)?;
                let source = if input != landed.old
                    && landed.new != other.new
                    && let Some(record) = input_record()?
                {
                    need(record, Vec::new())?;
                    need(RecordId::Acceptance(node.id), Vec::new())?;
                    if let Some(file) = self
                        .indexed_changes(&mut moved_files, plan.input, tree)?
                        .get(&paths.from)
                    {
                        snapshots.historical_entry(record, plan.input, &file.path, need)?
                    } else {
                        None
                    }
                } else {
                    None
                };
                let written = {
                    let path = if t.paths.to == key {
                        &file.path
                    } else {
                        need(RecordId::Acceptance(node.id), Vec::new())?;
                        self.indexed_changes(&mut output_names, base, tree)?
                            .get(&t.paths.to)
                            .map_or(dest, |f| &f.path)
                    };
                    snapshots.historical_entry(RecordId::Acceptance(node.id), tree, path, need)?
                };
                let inserted = original
                    .or_else(|| written.map(|entry| WrittenMove::new(entry, input, t, false)));
                let mut restored =
                    landed.restored_lines(self, input, other.new, (source, inserted), t)?;
                let later = FileChange {
                    old: written,
                    ..landed.clone()
                };
                if restored == Restoration::CheckHistory
                    && t.replaced > 0
                    && later.insertion_state(self, input, source, t)?.rewritten()
                {
                    restored = Restoration::Disputed;
                }
                if restored == Restoration::CheckHistory {
                    let mut names = HashMap::from([(node.id, t.paths.to.clone())]);
                    'history: for later in &nodes[i + 1..] {
                        let Some(from) = later.parents.iter().find_map(|p| names.get(p)).cloned()
                        else {
                            continue;
                        };
                        let name = later
                            .renamed_paths()
                            .find_map(|(old, to)| (old == from).then_some(to))
                            .unwrap_or(from);
                        names.insert(later.id, name.clone());
                        let saves = self.saved_versions(later, &names, fetch, need)?;
                        let accepted = (later.tree != onto && later.tree != tree).then_some((
                            RecordId::Acceptance(later.id),
                            later.tree,
                            name,
                        ));
                        for (record, version, at) in saves.into_iter().chain(accepted) {
                            if snapshots.rewrote_move(
                                (record, base, version),
                                (at, &file.path),
                                [written, input, source],
                                t,
                                need,
                            )? {
                                restored = Restoration::Disputed;
                                break 'history;
                            }
                        }
                    }
                }
                if restored == Restoration::Disputed {
                    conflicts.insert(file.path.clone());
                }
                if let Some(entry) = input {
                    other.old = Some(entry);
                    landed.old = Some(entry);
                }
                if t.replaced > 0 {
                    if !other.keeps_replacement(self, t)? && landed.may_keep_replacement(self, t)? {
                        conflicts.insert(file.path.clone());
                    }
                    continue;
                }
                if later.old.is_some()
                    && later.old != later.new
                    && later.drops_lines(self)?
                    && let Some(replacement) = later.collapsed_replacement(
                        self,
                        [other.old, other.new],
                        t,
                        !cuts.contains(&(t.paths.to.clone(), later.old, later.new)),
                    )?
                    && !other.keeps_replacement(self, &replacement)?
                {
                    conflicts.insert(file.path.clone());
                }
            }
        }
        Ok(conflicts.into_iter().collect())
    }

    /// Compare a plan with one accepted batch in the original file names.
    /// Only exact renames may precede the accepted move on its input files.
    fn identical_transfers(
        &self,
        base: TreeId,
        pending: &Recipe,
        origins: &HashMap<RepoPath, RepoPath>,
        nodes: &[MoveSnapshot],
    ) -> Result<bool, StoreError> {
        if pending.input != base {
            return Ok(false);
        }
        let names: HashMap<_, _> = FileOrigins::rename_pairs(pending)
            .map(|(from, to)| (to, from))
            .collect();
        if names.is_empty() || names.iter().any(|(to, from)| origins.get(to) != Some(from)) {
            return Ok(false);
        }
        let Some((node, plan)) = MoveSnapshot::single_plan(nodes) else {
            return Ok(false);
        };
        Ok(self
            .original_transfers(base, node, plan, &names)?
            .is_some_and(|moves| moves.into_iter().eq(Self::input_transfers(pending))))
    }

    fn input_transfers(plan: &Recipe) -> impl Iterator<Item = Transfer> + '_ {
        plan.steps.iter().filter_map(|step| {
            let Step::Move(t) = step else { return None };
            let mut t = t.clone();
            if let Some(paths) = t.original.take() {
                t.paths = paths;
            }
            Some(t)
        })
    }

    /// Map a batch to the base only across verified, exact renames.
    fn original_transfers(
        &self,
        base: TreeId,
        node: &MoveSnapshot,
        plan: &Recipe,
        names: &HashMap<RepoPath, RepoPath>,
    ) -> Result<Option<Vec<Transfer>>, StoreError> {
        let mut inputs = None;
        let files = self.indexed_changes(&mut inputs, base, plan.input)?;
        let mut moves = Vec::new();
        for mut t in Self::input_transfers(plan) {
            for path in [&mut t.paths.from, &mut t.paths.to] {
                if let Some(file) = files.get(path) {
                    let Some(from) = names.get(path).cloned() else {
                        return Ok(None);
                    };
                    if file.old.is_some()
                        || file.new.is_none()
                        || node.input_origins.get(path) != Some(&from)
                        || !files
                            .get(&from)
                            .is_some_and(|prior| prior.old == file.new && prior.new.is_none())
                    {
                        return Ok(None);
                    }
                    *path = from;
                }
            }
            moves.push(t);
        }
        Ok(Some(moves))
    }

    /// Visit the peer draft or accepted plans, tracking renames even when no
    /// moved lines need checking. Returns the origins and destination edits.
    fn transfer_history<E: From<StoreError>>(
        &self,
        (revision, plan, earlier): (&Revision, Option<&Recipe>, &[(TreeId, Transfer)]),
        peer: TransferPeer<'_>,
        [base_tree, onto]: [TreeId; 2],
        mut fetch: impl FnMut(ObjectId) -> Result<(), E>,
        mut need: impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
        mut visit: impl FnMut(
            RevisionId,
            Revision,
            &[&Revision],
            &Destinations,
            Option<usize>,
        ) -> Result<Option<TreeId>, E>,
    ) -> Result<TransferHistory, E> {
        let mut destinations = Destinations::new();
        for step in plan.into_iter().flat_map(|p| &p.steps) {
            if let Step::Move(t) = step {
                for paths in std::iter::once(&t.paths).chain(&t.original) {
                    destinations
                        .entry(paths.to.clone())
                        .or_default()
                        .insert(t.paths.to.clone(), MovePath::Exact);
                }
            }
        }
        let tip = match peer {
            TransferPeer::Accepted(tip) => tip,
            TransferPeer::Draft(id, other) => {
                let mut history = TransferHistory::default();
                if let Work::Plan(plan) = &other.work {
                    history
                        .origins
                        .extend(FileOrigins::rename_pairs(plan).map(|(from, to)| (to, from)));
                    if !destinations.is_empty() {
                        visit(id, other.clone(), &[], &destinations, None)?;
                    }
                }
                return Ok(history);
            }
        };
        let mut index = RenameIndex::default();
        if !destinations.is_empty() {
            for (old, name, _) in
                self.destination_renames(base_tree, onto, &destinations, &mut index, None)?
            {
                destinations.remove(&old);
                destinations.insert(name.clone(), HashMap::from([(name, MovePath::Exact)]));
            }
        }
        let mut inherited = HashSet::new();
        let mut parents = Vec::new();
        let mut root = revision.base;
        let base = self.follow_base(revision.base, &mut fetch, |parent| {
            root = parent.base;
            if let Work::Plan(plan) = &parent.work {
                inherited.insert((parent.change, plan.input, plan.digest));
                if plan.steps.iter().any(|s| matches!(s, Step::Move(_))) {
                    parents.push(parent.clone());
                }
            }
        })?;
        let mut through = HashMap::new();
        let peer = Some([base_tree, revision.snapshot]);
        if let origin_shared::Base::Acceptance(start) = root
            && let destination = self.get(tip)?
            && base.body().target != destination.body().target
        {
            let (source, _) = self.accepted_transfers(
                start,
                &mut fetch,
                &mut need,
                (None, peer),
                |_, acceptance, fetch| {
                    self.after_base(&destination, acceptance, &mut through, fetch)
                },
                AcceptedPlans::All,
            )?;
            index.source = Some(source);
            through.clear();
        }
        let (mut origins, ordered) = self.accepted_transfers(
            tip,
            &mut fetch,
            &mut need,
            (Some(&mut index), peer),
            |_, acceptance, fetch| self.after_base(&base, acceptance, &mut through, fetch),
            AcceptedPlans::Except(&inherited),
        )?;
        let replaced = index
            .source
            .take()
            .map_or_else(HashSet::new, |source| origins.relative_to(&source));
        let mut result = TransferHistory {
            origins: origins.into_pairs(),
            ..TransferHistory::default()
        };
        if revision.snapshot == onto
            && earlier.is_empty()
            && let Some(pending) = plan
            && self.identical_transfers(base_tree, pending, &result.origins, &ordered)?
        {
            result.identical = true;
        }
        if ordered
            .iter()
            .any(|node| node.moved.is_some() || !node.unmapped.is_empty())
        {
            let mut changes: HashMap<_, _> = self
                .diff(base_tree, revision.snapshot)?
                .into_iter()
                .map(|file| (file.path.clone(), file))
                .collect();
            if let Work::Plan(pending) = &revision.work {
                let moved: HashSet<_> = pending
                    .steps
                    .iter()
                    .filter_map(|s| match s {
                        Step::Move(t) => Some(t.paths.to.clone()),
                        _ => None,
                    })
                    .collect();
                for (from, to) in FileOrigins::rename_pairs(pending) {
                    if !moved.contains(&to) || result.origins.get(&to) == Some(&from) {
                        Self::renamed_entry(&mut changes, &from, &to, false);
                    }
                }
            }
            result.replacement_conflicts = self.replacement_conflicts(
                [base_tree, onto],
                &ordered,
                &result.origins,
                &changes,
                self.recorded_moves(&revision.work)
                    .chain(earlier.iter().map(|(input, t)| (*input, t))),
                (&mut fetch, &mut need),
            )?;
        }
        if !replaced.is_empty() {
            result.replacement_conflicts.extend(
                self.diff(base_tree, revision.snapshot)?
                    .into_iter()
                    .filter(|file| file.old.is_some() && replaced.contains(&file.path))
                    .map(|file| file.path),
            );
        }
        if destinations.is_empty() {
            return Ok(result);
        }
        let (mut history, positions) = self.move_history(ordered, &mut index, &mut need)?;
        let Some(head) = history.last_mut() else {
            return Ok(result);
        };
        let aliases: Vec<_> = result
            .origins
            .iter()
            .filter_map(|(to, from)| {
                destinations
                    .get(from)
                    .map(|paths| (to.clone(), paths.clone()))
            })
            .collect();
        for (to, paths) in aliases {
            MovePath::Exact.extend(&mut destinations, to, &paths);
        }
        let mut names = Rc::new(destinations);
        if head.tree != onto {
            let mut inferred = HashMap::new();
            let pairs = self.destination_renames(
                onto,
                head.tree,
                &names,
                &mut index,
                Some((&mut inferred, &mut head.edits)),
            )?;
            MoveSnapshot::follow_back(&inferred, pairs, &mut names);
        }
        head.include(names);
        while let Some(node) = history.pop() {
            let aliases: Vec<_> = node
                .renamed_paths()
                .filter(|(from, _)| index.moved.contains(from))
                .collect();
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
                unchanged_paths = visit(
                    r,
                    other,
                    &matching,
                    &names,
                    (node.edits > 1).then_some(index.versions.len()),
                )?;
            }
            for parent in node.parents {
                let older = &mut history[positions[&parent]];
                let mut branch = Rc::clone(&names);
                let mut edits = node.edits;
                if unchanged_paths == Some(older.tree)
                    && node.tree != older.tree
                    && index.moved.len() == 1
                {
                    edits = edits.saturating_add(1);
                } else if node.tree != older.tree {
                    let mut renames = node.renames.clone();
                    let mut pairs = self.destination_renames(
                        node.tree,
                        older.tree,
                        &branch,
                        &mut index,
                        Some((&mut renames, &mut edits)),
                    )?;
                    if !aliases.is_empty() {
                        let mut paths = Aliases::new();
                        for (from, to) in aliases.iter().cloned() {
                            paths.entry(from).or_default().insert(to);
                        }
                        index.versions.push(DestinationVersion::Renamed(paths));
                    }
                    for (to, from) in node.writes.iter().cloned() {
                        if branch.contains_key(&to) {
                            pairs.push((to.clone(), from, MovePath::Exact));
                            pairs.push((to.clone(), to, MovePath::Exact));
                        }
                    }
                    if !index.missing.is_empty() {
                        need(
                            RecordId::Acceptance(node.id),
                            std::mem::take(&mut index.missing),
                        )?;
                    }
                    MoveSnapshot::follow_back(&renames, pairs, &mut branch);
                }
                older.edits = older.edits.max(edits);
                older.include(branch);
            }
        }
        result.versions = index.versions;
        Ok(result)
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

    /// Adds the peer's moves except those a parent made from the same
    /// source and destination contents. Other files in the plans may differ.
    /// Returns the input if every tracked path changed without taking another’s contents.
    fn record_moves(
        &self,
        other: Revision,
        parents: &[&Revision],
        names: &Destinations,
        intermediate: Option<usize>,
        (differences, replacements): (
            Option<&HashMap<RepoPath, FileChange>>,
            &HashMap<RepoPath, RepoPath>,
        ),
        moves: &mut HashMap<RepoPath, Vec<RecordedMove>>,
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
                    changed.extend(self.diff(a, b)?.iter().map(|file| file.path.clone()));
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
                    .entry(change.path.clone())
                    .or_insert_with(|| change.unchanged());
            }
        }
        for step in plan.steps {
            if let Step::Move(t) = step
                && let Some(file) = files.get(&t.paths.from)
                && file.new.is_some()
            {
                let Some(destinations) = names.get(&t.paths.to) else {
                    continue;
                };
                let input_path = t.original.as_ref().unwrap_or(&t.paths).to.clone();
                let mut recorded = RecordedMove {
                    path: MovePath::Exact,
                    source: file.clone(),
                    destination: files.get(&t.paths.to).cloned(),
                    inputs: None,
                    transfer: t,
                    base: other.base,
                    snapshot: other.snapshot,
                    intermediate,
                };
                for (destination, &path) in destinations {
                    recorded.path = path;
                    let pending = replacements
                        .get(destination)
                        .cloned()
                        .unwrap_or_else(|| destination.clone());
                    recorded.inputs = differences.and_then(|files| files.get(&pending)).cloned();
                    if pending != input_path
                        && let Some(input) = &mut recorded.inputs
                        && let Some(peer) = differences.and_then(|files| files.get(&input_path))
                    {
                        input.new = peer.new;
                    }
                    moves
                        .entry(destination.clone())
                        .or_default()
                        .push(recorded.clone());
                }
            }
        }
        Ok(unchanged_paths.then_some(plan.input))
    }

    /// Check both sides of connected renames, including occupied names whose
    /// contents did not change. Recorded origins distinguish identical copies.
    /// Only the full histories can distinguish a deletion from a matching
    /// rename made outside the single move being replayed. Defer isolated
    /// replacements to `reconcile_drafts` so text conflicts keep their blocks.
    fn rename_chains(
        &self,
        pending: &HashMap<RepoPath, RepoPath>,
        landed: &HashMap<RepoPath, RepoPath>,
        changes: &HashMap<RepoPath, FileChange>,
        [base, onto]: [TreeId; 2],
        complete_history: bool,
        deferred: Option<&HashSet<RepoPath>>,
    ) -> Result<(HashSet<RepoPath>, Vec<RepoPath>), StoreError> {
        let mut handled = HashSet::new();
        let mut conflicts = Vec::new();
        if pending.is_empty() && landed.is_empty() {
            return Ok((handled, conflicts));
        }
        let target: HashMap<_, _> = self
            .diff(base, onto)?
            .into_iter()
            .map(|file| (file.path.clone(), file))
            .collect();
        let live = |pairs: &HashMap<RepoPath, RepoPath>,
                    own: &HashMap<RepoPath, FileChange>,
                    edits: &HashMap<RepoPath, FileChange>| {
            pairs
                .iter()
                .filter_map(|(to, from)| {
                    let source = own.get(from).or_else(|| edits.get(from));
                    let gone = own.get(to).map_or_else(
                        || edits.get(to).is_some_and(|c| c.old.is_none()),
                        |c| c.new.is_none(),
                    );
                    if gone {
                        None
                    } else if source.is_some_and(|c| c.old.is_none()) {
                        own.get(to)
                            .filter(|c| c.old.is_some())
                            .map(|_| (to.clone(), to.clone()))
                    } else {
                        Some((to.clone(), from.clone()))
                    }
                })
                .collect::<HashMap<_, _>>()
        };
        for (origins, own, edits) in [(pending, changes, &target), (landed, &target, changes)] {
            if !origins.is_empty() {
                for (from, to) in FileOrigins::exchanges(own.values(), std::iter::empty()) {
                    if (origins.get(&to).is_some_and(|source| *source != from)
                        || origins.get(&from) == Some(&from) && origins.get(&to) != Some(&from))
                        && let Some(file) = edits.get(&from)
                        && file.new.is_some()
                        && own[&from].new.is_none()
                        && own[&to].old.is_none()
                    {
                        conflicts.push(file.path.clone());
                    }
                }
            }
        }
        let local = live(pending, changes, &target);
        let accepted = live(landed, &target, changes);
        let mut unchanged = None;
        for (pairs, other, origins, own, edits, draft) in [
            (&local, &accepted, landed, changes, &target, true),
            (&accepted, &local, pending, &target, changes, false),
        ] {
            let mut destinations = HashMap::new();
            for (to, from) in other {
                destinations
                    .entry(from.clone())
                    .or_insert_with(Vec::new)
                    .push(to.clone());
            }
            let mut writes = HashMap::new();
            for (key, file) in edits {
                if let Some(new) = file.new {
                    writes
                        .entry(new.id)
                        .or_insert_with(Vec::new)
                        .push(key.clone());
                }
            }
            let inferred = LazyCell::new(|| {
                FileOrigins::exchanges(edits.values(), std::iter::empty())
                    .into_iter()
                    .collect::<HashSet<_>>()
            });
            let renames = pairs.iter().map(|(to, from)| (from.clone(), to.clone()));
            for (chain, group) in FileChange::rename_groups(renames) {
                let occupied = chain
                    || group.iter().any(|key| {
                        pairs.contains_key(key)
                            && own
                                .get(key)
                                .or_else(|| edits.get(key))
                                .is_some_and(|c| c.old.is_some())
                    })
                    || group.iter().all(|key| {
                        own.get(key).map_or_else(
                            || edits.get(key).is_some_and(|c| c.old.is_some()),
                            |c| c.new.is_some(),
                        )
                    });
                if occupied && draft {
                    handled.extend(group.iter().cloned());
                }
                let same = group.iter().all(|k| target.get(k) == changes.get(k));
                let different = group.iter().any(|to| {
                    pairs.get(to).is_some_and(|from| {
                        other.get(to).is_some_and(|origin| origin != from)
                            || complete_history
                                && other.get(to) != Some(from)
                                && edits.get(from).is_some_and(|file| file.new.is_none())
                                && (!same
                                    || from != to
                                        && (origins.contains_key(to)
                                            || !inferred.contains(&(from.clone(), to.clone()))))
                            || draft
                                && destinations
                                    .get(from)
                                    .is_some_and(|names| names.iter().any(|dest| dest != to))
                    })
                });
                let overlap = group
                    .iter()
                    .filter_map(|k| edits.get(k))
                    .min_by_key(|file| &file.path);
                if draft
                    && !different
                    && let [key] = group.as_slice()
                    && deferred.is_some_and(|paths| paths.contains(key))
                {
                    continue;
                }
                if different || occupied && !same && overlap.is_some() {
                    if different
                        && !occupied
                        && let Some(file) = group
                            .iter()
                            .filter(|k| pairs.contains_key(k))
                            .find_map(|k| own.get(k))
                    {
                        conflicts.push(file.path.clone());
                        continue;
                    }
                    let file = overlap.or_else(|| {
                        group
                            .iter()
                            .filter_map(|k| own.get(k))
                            .min_by_key(|file| &file.path)
                    });
                    if let Some(file) = file {
                        conflicts.push(file.path.clone());
                    } else {
                        let files = match &unchanged {
                            Some(files) => files,
                            None => unchanged.insert(self.diff_at(
                                &RepoPath::root(),
                                None,
                                Some(base),
                            )?),
                        };
                        if let Some(file) = files.iter().find(|f| group.contains(&f.path)) {
                            conflicts.push(file.path.clone());
                        }
                    }
                } else if same
                    && !group
                        .iter()
                        .any(|k| pairs.contains_key(k) && pairs.get(k) == other.get(k))
                    && let Some(source) = group
                        .iter()
                        .filter_map(|k| own.get(k))
                        .find(|c| c.new.is_none())
                    && let Some(old) = source.old
                    && writes
                        .get(&old.id)
                        .is_some_and(|names| names.iter().any(|k| !group.contains(k)))
                {
                    conflicts.push(source.path.clone());
                }
            }
        }
        Ok((handled, conflicts))
    }

    /// Did this snapshot follow the initial, unedited revision of the change?
    fn first_save<E: From<StoreError>>(
        &self,
        revision: &Revision,
        base: TreeId,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
    ) -> Result<bool, E> {
        if matches!(revision.work, Work::Snapshot)
            && let [parent] = revision.predecessors[..]
            && let initial = self.get_or_fetch(parent, fetch)?
        {
            return Ok(initial.predecessors.is_empty()
                && initial.change == revision.change
                && initial.base == revision.base
                && initial.snapshot == base
                && matches!(initial.work, Work::Snapshot));
        }
        Ok(false)
    }

    /// Return the peer if it landed directly on the same base with its snapshot intact.
    fn direct_peer(
        &self,
        revision: &Revision,
        onto: TreeId,
        body: &AcceptanceBody,
    ) -> Result<Option<Revision>, StoreError> {
        if body.state == onto
            && body.prev.map(origin_shared::Base::Acceptance) == Some(revision.base)
            && let [Source::Revision(id)] = body.landed[..]
            && let peer = self.get(id)?
            && peer.base == revision.base
            && peer.snapshot == onto
        {
            return Ok(Some(peer));
        }
        Ok(None)
    }

    /// Return whether `tip` only added files in a first save and the draft kept its paths.
    fn independent_additions(
        &self,
        base: TreeId,
        revision: &Revision,
        onto: TreeId,
        tip: AcceptanceId,
    ) -> Result<bool, StoreError> {
        let acceptance = self.get(tip)?;
        let body = acceptance.body();
        if body.path_changes == PathChanges::Added
            && let Some(peer) = self.direct_peer(revision, onto, body)?
            && self.first_save(&peer, base, &mut |id| Err(StoreError::NotFound(id)))?
            && self.path_changes(base, revision.snapshot)? == PathChanges::Stable
        {
            return Ok(self.diff(base, onto)?.iter().all(|file| file.old.is_none()));
        }
        Ok(false)
    }

    /// Replays a revision's recorded moves and renames from `base` onto
    /// `onto`. Pass the acceptance that supplied `onto` as `tip` when known.
    /// A matching move since the base can share the source removal.
    /// If the target matches both ends of a draft move, keep later writes
    /// to its destinations once, unless the merge reported a conflict.
    /// Calls `fallback` for the conflict mode if the snapshots must be merged.
    /// Reports a conflict if a merge restores a transfer at its destination
    /// while leaving the target's removal at the source unchanged.
    ///
    /// # Errors
    ///
    /// Fails if a required tree or file cannot be read or the fallback fails.
    pub fn replay_transfers<'a>(
        &self,
        base: TreeId,
        revision: &Revision,
        onto: TreeId,
        tip: Option<AcceptanceId>,
        fallback: impl FnOnce() -> OnConflict<'a>,
    ) -> Result<Merge, StoreError> {
        let merge = |origins: [Option<&HashMap<RepoPath, RepoPath>>; 2]| {
            self.merge_with(Some(base), revision.snapshot, onto, fallback(), origins)
        };
        if base == revision.snapshot
            || base == onto
                && tip.is_none_or(|id| revision.base == origin_shared::Base::Acceptance(id))
            || self.read_access().is_some_and(|access| !access.reads_all())
        {
            return merge(Default::default());
        }
        if let Some(tip) = tip
            && matches!(&revision.work, Work::Plan(p) if p.input != base)
            && self.independent_additions(base, revision, onto, tip)?
        {
            return merge(Default::default());
        }
        let mut drafts = DraftMoves::default();
        let replay = self.pending_moves(revision, Some(onto), &mut drafts)?;
        if revision.snapshot == onto
            && let Some(tip) = tip
            && let Some(insertion) = drafts.insertion(revision)
            && let Some(peer) = self.direct_peer(revision, onto, self.get(tip)?.body())?
        {
            let mut saved = DraftMoves::default();
            self.pending_moves(&peer, Some(onto), &mut saved)?;
            if saved.insertion(&peer) == Some(insertion) {
                return merge(Default::default());
            }
        }
        let mut merged = self.check_transfers(
            [base, onto],
            (&replay, &drafts.folded),
            tip.map(TransferPeer::Accepted),
            None,
            merge,
        )?;
        self.reconcile_drafts(base, revision, [onto], &drafts, &mut merged, None)?;
        Ok(merged)
    }

    /// Return a single recipe for replay, or `None` when a move or a
    /// recreated file still needs an intermediate snapshot. Pass the new
    /// edits when saving a draft and `None` when combining revisions.
    ///
    /// # Errors
    ///
    /// Fails if a predecessor or its files cannot be read.
    pub fn replay_replacements<'a, E: From<StoreError>>(
        &self,
        (id, revision): (RevisionId, &'a Revision),
        changes: Option<&[FileChange]>,
        mut fetch: impl FnMut(ObjectId) -> Result<(), E>,
        mut need: impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<Option<Cow<'a, Revision>>, E> {
        if let Some(changes) = changes {
            if self.reuses_removal((revision, id), changes, &mut fetch, &mut need)? {
                return Ok(None);
            }
            if matches!(revision.work, Work::Snapshot) {
                return Ok(Some(Cow::Borrowed(revision)));
            }
        }
        let mut drafts = DraftMoves::default();
        let replay = self.written_moves(
            revision,
            (Some(id), None),
            &mut drafts,
            None,
            &mut fetch,
            &mut need,
        )?;
        if changes.is_none() && !drafts.folded.renames.is_empty() {
            let files = self.diff(self.base_snapshot(revision.base)?, revision.snapshot)?;
            let inferred = FileChange::manual_renames(
                files
                    .iter()
                    .filter(|file| file.old.is_none() || file.new.is_none()),
            );
            drafts
                .folded
                .renames
                .retain(|to, from| inferred.get(to) != Some(from));
        }
        Ok((!drafts.needs_history()).then_some(replay))
    }

    fn pending_moves<'a>(
        &self,
        revision: &'a Revision,
        onto: Option<TreeId>,
        drafts: &mut DraftMoves,
    ) -> Result<Cow<'a, Revision>, StoreError> {
        self.written_moves(
            revision,
            (None, onto),
            drafts,
            None,
            &mut |id| Err(StoreError::NotFound(id)),
            &mut |_, _| Ok(()),
        )
    }

    fn written_moves<'a, E: From<StoreError>>(
        &self,
        revision: &'a Revision,
        (saved, onto): (Option<RevisionId>, Option<TreeId>),
        drafts: &mut DraftMoves,
        branch_moves: Option<&HashSet<RevisionId>>,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<Cow<'a, Revision>, E> {
        let mut result = Cow::Borrowed(revision);
        let mut snapshots = Snapshots::new(self);
        let mut inputs = HashMap::new();
        let names = self.earlier_moves((revision, saved), drafts, &mut inputs, fetch, need)?;
        if let Some(branch_moves) = branch_moves {
            drafts
                .earlier
                .retain(|draft| branch_moves.contains(&draft.id));
        }
        let earlier = &drafts.earlier;
        let mut history = &drafts.renames[..drafts.since_pull.unwrap_or(drafts.renames.len())];
        let finish = |history: &mut &[DraftRenames], result: &mut Cow<'_, Revision>| {
            DraftRenames::fold(history, result, None);
            if let Work::Plan(plan) = &result.work
                && (!drafts.deleted.is_empty()
                    || !drafts.folded.renames.is_empty()
                    || !names.is_empty()
                        && FileOrigins::rename_pairs(plan)
                            .any(|(from, to)| names.get(&from) != Some(&to)))
                && let Work::Plan(plan) = &mut result.to_mut().work
            {
                let origins: HashMap<_, _> = names
                    .iter()
                    .map(|(from, to)| (to.clone(), from.clone()))
                    .collect();
                plan.steps.retain_mut(|step| match step {
                    Step::Rename(p) | Step::WriteFrom(p) => {
                        if let Some(from) = drafts
                            .folded
                            .renames
                            .get(&p.to)
                            .or_else(|| origins.get(&p.to))
                        {
                            p.from = from.clone();
                        }
                        !drafts.deleted.contains(&p.to) && p.from != p.to
                    }
                    _ => true,
                });
            }
        };
        if earlier.is_empty() {
            finish(&mut history, &mut result);
            return Ok(result);
        }
        let base = self.base_snapshot(revision.base)?;
        inputs.insert(base, revision.base.into());
        if let Some(saved) = saved {
            need(revision.base.into(), Vec::new())?;
            need(RecordId::Revision(saved), Vec::new())?;
        }
        if let Some(onto) = onto
            && earlier.len() >= 2
        {
            let mut changes = None;
            let peer = self.indexed_changes(&mut changes, base, onto)?;
            if self.independent_of(base, revision, earlier, peer)? {
                drafts.earlier.clear();
                finish(&mut history, &mut result);
                return Ok(result);
            }
        }
        let load = |file: &FileChange| -> Result<(), E> {
            if let Some(saved) = saved {
                snapshots.historical_entry(revision.base.into(), base, &file.path, need)?;
                snapshots.historical_entry(
                    RecordId::Revision(saved),
                    revision.snapshot,
                    &file.path,
                    need,
                )?;
            }
            Ok(())
        };
        if let Some(steps) = self.independent_insertions(base, revision, earlier, None, load)? {
            finish(&mut history, &mut result);
            let work = &mut result.to_mut().work;
            if let Work::Plan(current) = work {
                current.input = base;
                current.steps.retain(|step| !matches!(step, Step::Move(_)));
                current.steps.extend(steps);
            } else {
                *work = Work::Plan(Box::new(Recipe {
                    input: base,
                    digest: Recipe::snapshot_digest(revision.snapshot),
                    steps,
                }));
            }
            return Ok(result);
        }
        let mut mark_unmapped = |input, steps: &[Step]| {
            for step in steps {
                if let Step::Move(t) = step {
                    if t.replaced > 0 {
                        drafts.folded.replacements.push((input, t.clone()));
                    }
                    for paths in std::iter::once(&t.paths).chain(&t.original) {
                        drafts
                            .unmapped
                            .extend([paths.from.clone(), paths.to.clone()]);
                    }
                }
            }
        };
        for draft in earlier {
            let DraftMove {
                later_saves,
                id,
                revision: prior,
                renamed: onward,
                cuts,
            } = draft;
            let Work::Plan(mut plan) = prior.work.clone() else {
                continue;
            };
            let record = RecordId::Revision(*id);
            need(record, Vec::new())?;
            let Some(input) = inputs.get(&plan.input).copied() else {
                mark_unmapped(plan.input, &plan.steps);
                continue;
            };
            let mut renamed = None;
            let mut later = None;
            let edits = self.indexed_changes(&mut later, prior.snapshot, revision.snapshot)?;
            let mut moves = Vec::new();
            let mut written = Vec::new();
            for step in &plan.steps {
                let Step::Move(t) = step else { continue };
                let mut transfer = t.clone();
                let mut destination = None;
                for key in [&mut transfer.paths.from, &mut transfer.paths.to] {
                    if let Some(last) = onward.get(key).cloned() {
                        transfer.original.get_or_insert(t.paths.clone());
                        *key = last;
                    }
                }
                let to = transfer.paths.to.clone();
                if let Some(file) = edits.get(&t.paths.to) {
                    let path = &file.path;
                    let mut later_file;
                    let file = if to == t.paths.to {
                        file
                    } else {
                        let Some(output) = edits.get(&to) else {
                            continue;
                        };
                        later_file = output.clone();
                        later_file.old = file.old;
                        &later_file
                    };
                    let original = t.original.as_ref().unwrap_or(&t.paths).to.clone();
                    let before = if original == t.paths.to {
                        path
                    } else {
                        need(input, Vec::new())?;
                        let Some(source) = self
                            .indexed_changes(&mut renamed, plan.input, prior.snapshot)?
                            .get(&original)
                        else {
                            continue;
                        };
                        &source.path
                    };
                    let initial = snapshots.historical_entry(input, plan.input, before, need)?;
                    snapshots.historical_entry(record, prior.snapshot, path, need)?;
                    if let Some(saved) = saved {
                        snapshots.historical_entry(
                            RecordId::Revision(saved),
                            revision.snapshot,
                            &file.path,
                            need,
                        )?;
                    }
                    let mut versions =
                        DraftRenames::versions(&drafts.renames[..*later_saves], t.paths.to.clone())
                            .peekable();
                    let changed = file.may_change_block(self, t)?;
                    if t.replaced > 0 || changed || versions.peek().is_some() {
                        let from = t.original.as_ref().unwrap_or(&t.paths).from.clone();
                        let source = if let Some(src) = self
                            .indexed_changes(&mut renamed, plan.input, prior.snapshot)?
                            .get(&from)
                        {
                            snapshots.historical_entry(input, plan.input, &src.path, need)?
                        } else {
                            None
                        };
                        let state = if changed {
                            file.insertion_state(self, initial, source, &transfer)?
                        } else {
                            Insertion::Intact
                        };
                        let mut rewritten = state.rewritten()
                            || t.replaced > 0
                                && !FileChange {
                                    old: initial,
                                    ..file.clone()
                                }
                                .may_keep_replacement(self, t)?;
                        for (save, name) in versions {
                            if rewritten {
                                break;
                            }
                            if name != t.paths.to
                                && let Some(prior) = inputs.get(&save.input).copied()
                            {
                                need(prior, Vec::new())?;
                            }
                            rewritten = snapshots.rewrote_move(
                                (RecordId::Revision(save.id), save.input, save.snapshot),
                                (name, path),
                                [file.old, initial, source],
                                &transfer,
                                need,
                            )?;
                        }
                        if t.replaced > 0 || rewritten || state != Insertion::Intact {
                            destination = file
                                .old
                                .map(|entry| WrittenMove::new(entry, initial, t, rewritten));
                        }
                        if let Insertion::Relocated(before) = state {
                            transfer.before = before;
                        } else if t.replaced == 0 && state.rewritten() {
                            if let Some(replacement) = file.collapsed_replacement(
                                self,
                                [initial, initial],
                                &transfer,
                                state == Insertion::Gone && !cuts.contains(&t.paths.to),
                            )? {
                                transfer = replacement;
                            } else if state == Insertion::Gone && !file.adds_lines(self, initial)? {
                                continue;
                            }
                        }
                    }
                }
                moves.push(Step::Move(transfer));
                written.push(destination);
            }
            if !moves.is_empty() {
                let mut renamed = onward.clone();
                for step in &plan.steps {
                    if let Step::WriteFrom(p) | Step::Rename(p) = step {
                        if renamed.get(&p.to) == Some(&p.from) {
                            renamed.remove(&p.to);
                            continue;
                        }
                        if edits.get(&p.from).is_some_and(|file| file.old.is_some())
                            && !renamed.contains_key(&p.to)
                        {
                            continue;
                        }
                        if let Some(to) = renamed.remove(&p.to) {
                            let paths = MovePaths {
                                from: p.from.clone(),
                                to,
                            };
                            moves.push(match step {
                                Step::Rename(_) => Step::Rename(paths),
                                _ => Step::WriteFrom(paths),
                            });
                        } else if edits.get(&p.to).is_none_or(|file| file.new.is_some()) {
                            moves.push(step.clone());
                        }
                    }
                }
                for (from, to) in renamed {
                    if from != to && edits.get(&from).is_some_and(|f| f.new.is_none()) {
                        moves.push(Step::Rename(MovePaths { from, to }));
                    }
                }
                let mut remaining = history;
                let mut candidate = Cow::Borrowed(result.as_ref());
                DraftRenames::fold(&mut remaining, &mut candidate, Some(prior.snapshot));
                if let Work::Plan(current) = &mut candidate.to_mut().work
                    && current.has_transfers()
                {
                    if !self.translate_moves(current, plan.input, &moves, &inputs, need)? {
                        mark_unmapped(plan.input, &moves);
                        continue;
                    }
                    if !onward.is_empty() {
                        let destinations: HashSet<_> = onward.values().cloned().collect();
                        current.steps.retain(|step| match step {
                            Step::Rename(p) | Step::WriteFrom(p) => !destinations.contains(&p.to),
                            _ => true,
                        });
                    }
                    let count = current
                        .steps
                        .iter()
                        .filter(|s| matches!(s, Step::Move(_)))
                        .count();
                    drafts.folded.written.resize(count, None);
                    let mut entries = written.into_iter();
                    for step in moves {
                        let entry = entries.next();
                        if let Some(i) = current
                            .steps
                            .iter()
                            .filter(|s| matches!(s, Step::Move(_)))
                            .position(|s| s == &step)
                        {
                            if let Some(Some(saved)) = entry {
                                drafts.folded.written[i] = Some(saved);
                            }
                        } else if !current.steps.contains(&step) {
                            drafts.folded.written.extend(entry);
                            current.steps.push(step);
                        }
                    }
                } else {
                    drafts.folded.written = written;
                    plan.steps = moves;
                    candidate.to_mut().work = Work::Plan(plan);
                }
                history = remaining;
                if let Cow::Owned(next) = candidate {
                    result = Cow::Owned(next);
                }
            }
        }
        if !drafts.unmapped.is_empty() {
            for (from, to) in &names {
                if drafts.unmapped.contains(to) {
                    drafts.unmapped.insert(from.clone());
                }
            }
        }
        finish(&mut history, &mut result);
        if let Work::Plan(plan) = &result.work {
            drafts.folded.input = inputs.get(&plan.input).copied();
        }
        Ok(result)
    }

    /// Can all earlier insertions stand without touching the peer’s changes?
    fn independent_of(
        &self,
        base: TreeId,
        revision: &Revision,
        earlier: &[DraftMove],
        peer: &HashMap<RepoPath, FileChange>,
    ) -> Result<bool, StoreError> {
        Ok(self
            .independent_insertions(base, revision, earlier, Some(peer), |_| {
                Ok::<_, StoreError>(())
            })?
            .is_some())
    }

    /// Verify a series of independent insertions using just its endpoints.
    /// Undo each exact cut in reverse order and require the original file.
    fn independent_insertions<E: From<StoreError>>(
        &self,
        base: TreeId,
        revision: &Revision,
        earlier: &[DraftMove],
        peer: Option<&HashMap<RepoPath, FileChange>>,
        mut load: impl FnMut(&FileChange) -> Result<(), E>,
    ) -> Result<Option<Vec<Step>>, E> {
        let latest =
            matches!(&revision.work, Work::Plan(p) if p.has_transfers()).then_some(&revision.work);
        if earlier.len() + usize::from(latest.is_some()) < 2
            || earlier.iter().any(|d| !d.renamed.is_empty())
        {
            return Ok(None);
        }
        let plans = latest
            .into_iter()
            .chain(earlier.iter().map(|d| &d.revision.work));
        let mut sources = HashSet::new();
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for work in plans {
            let Some(t) = DraftMove::insertion(work) else {
                return Ok(None);
            };
            if !sources.insert(t.paths.from.clone())
                || peer.is_some_and(|files| files.contains_key(&t.paths.from))
            {
                return Ok(None);
            }
            groups.entry(t.paths.to.clone()).or_default().push(t);
        }
        let mut changes = None;
        let files = self.indexed_changes(&mut changes, base, revision.snapshot)?;
        let mut moves: Vec<Transfer> = Vec::new();
        for (to, group) in groups {
            let Some(dst) = files.get(&to).filter(|_| !sources.contains(&to)) else {
                return Ok(None);
            };
            load(dst)?;
            let Some([original, result]) = self.text_inputs([dst.old, dst.new])? else {
                return Ok(None);
            };
            let other = if let Some(file) = peer.and_then(|files| files.get(&to)) {
                let Some([text]) = self.text_inputs([file.new])? else {
                    return Ok(None);
                };
                text
            } else {
                Vec::new()
            };
            let competing: HashSet<_> = FileChange::lines(&other)
                .map(<[u8]>::trim_ascii_start)
                .collect();
            let mut lines: Vec<_> = result.split_inclusive(|&b| b == b'\n').collect();
            let mut seen = HashSet::new();
            let mut repeated = HashSet::new();
            if group.len() > 1 {
                repeated.extend(
                    FileChange::lines(&result)
                        .map(<[u8]>::trim_ascii_start)
                        .filter(|line| !seen.insert(*line)),
                );
            }
            let first = moves.len();
            for t in group {
                let Some(src) = files.get(&t.paths.from) else {
                    return Ok(None);
                };
                load(src)?;
                let Some([input]) = self.text_inputs([src.old])? else {
                    return Ok(None);
                };
                let Some((span, true)) = src.removal(t, &input) else {
                    return Ok(None);
                };
                let block = &input[span];
                let Ok(start) = usize::try_from(t.before.saturating_sub(1)) else {
                    return Ok(None);
                };
                let range = start..start.saturating_add(FileChange::lines(block).count());
                let content = || FileChange::lines(block).map(<[u8]>::trim_ascii_start);
                if lines
                    .get(range.clone())
                    .is_none_or(|slice| slice.concat() != block)
                    || content().any(|line| competing.contains(line))
                    || content().all(|line| repeated.contains(line))
                {
                    return Ok(None);
                }
                for later in &mut moves[first..] {
                    if later.before > t.before {
                        later.before = later.before.saturating_sub(t.count).max(t.before);
                    }
                }
                moves.push(t.clone());
                lines.drain(range);
            }
            if lines.concat() != original {
                return Ok(None);
            }
        }
        Ok(Some(moves.into_iter().rev().map(Step::Move).collect()))
    }

    /// Keep a common input when all later moves can be expressed against it.
    fn translate_moves<E: From<StoreError>>(
        &self,
        plan: &mut Recipe,
        input: TreeId,
        earlier: &[Step],
        inputs: &HashMap<TreeId, RecordId>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<bool, E> {
        if plan.input == input {
            return Ok(true);
        }
        let Some(prior) = inputs.get(&plan.input).copied() else {
            return Ok(false);
        };
        let next = inputs[&input];
        need(prior, Vec::new())?;
        need(next, Vec::new())?;
        let mut snapshots = Snapshots::new(self);
        let mut files = None;
        let differences = self.indexed_changes(&mut files, plan.input, input)?;
        if earlier.iter().all(|step| {
            let Step::Move(t) = step else { return false };
            t.original.is_none()
                && plan.steps.contains(step)
                && !differences.contains_key(&t.paths.from)
                && !differences.contains_key(&t.paths.to)
        }) {
            return Ok(true);
        }
        let mut mapped = Vec::new();
        for (i, step) in plan.steps.iter().enumerate() {
            let Step::Move(t) = step else { continue };
            let paths = t.original.as_ref().unwrap_or(&t.paths);
            let mut movement = t.clone();
            for (key, source) in [(paths.from.clone(), true), (paths.to.clone(), false)] {
                if let Some(file) = differences.get(&key) {
                    snapshots.historical_entry(prior, plan.input, &file.path, need)?;
                    snapshots.historical_entry(next, input, &file.path, need)?;
                    if !file.translate_move(self, &mut movement, source)? {
                        return Ok(false);
                    }
                }
            }
            mapped.push((i, movement));
        }
        for (i, t) in mapped {
            plan.steps[i] = Step::Move(t);
        }
        plan.input = input;
        Ok(true)
    }

    /// Names that were occupied in the base and vacant before a later write.
    fn removed_paths(
        &self,
        base: TreeId,
        input: TreeId,
    ) -> Result<HashMap<RepoPath, FileChange>, StoreError> {
        Ok(self
            .diff(base, input)?
            .into_iter()
            .filter(|file| file.new.is_none())
            .map(|file| (file.path.clone(), file))
            .collect())
    }

    fn missing_files(
        &self,
        base: TreeId,
        input: TreeId,
        paths: PathChanges,
    ) -> Result<HashMap<RepoPath, FileChange>, StoreError> {
        match paths {
            PathChanges::Removed | PathChanges::Unknown => self.removed_paths(base, input),
            _ => Ok(HashMap::new()),
        }
    }

    /// Find saved copies when the original disappears or another candidate
    /// for the same missing file changes. Keep recorded destinations distinct.
    fn copies_before_removal<E: From<StoreError>>(
        &self,
        base: TreeId,
        revision: &Revision,
        missing: &HashMap<RepoPath, FileChange>,
        changes: &[FileChange],
        sources: &HashMap<RepoPath, RepoPath>,
        rewind: &mut impl FnMut() -> Result<FileOrigins, E>,
    ) -> Result<Vec<(RepoPath, FileOrigin)>, E> {
        let mut snapshots = Snapshots::new(self);
        let mut edited_copies = HashSet::new();
        if !missing.is_empty() {
            let entries: HashSet<_> = missing.values().filter_map(|file| file.old).collect();
            for file in changes {
                if let Some(entry) = file.old.filter(|entry| entries.contains(entry))
                    && snapshots.entry_at(base, &file.path)?.is_none()
                {
                    edited_copies.insert(entry);
                }
            }
        }
        if edited_copies.is_empty() && !changes.iter().any(|file| file.new.is_none()) {
            return Ok(Vec::new());
        }
        let renamed: HashSet<_> = changes
            .iter()
            .filter(|file| !sources.is_empty() && file.old.is_none())
            .filter_map(|file| sources.get(&file.path).cloned())
            .collect();
        let mut removed = HashSet::new();
        let mut deleted = HashSet::new();
        let mut originals = Vec::new();
        for file in changes {
            if file.new.is_none() {
                let key = file.path.clone();
                if renamed.contains(&key) {
                    continue;
                }
                deleted.insert(key.clone());
                if let Some(entry) = snapshots.entry_at(base, &file.path)? {
                    originals.push((key, entry));
                    removed.insert(entry);
                }
            }
        }
        if deleted.is_empty() && edited_copies.is_empty() {
            return Ok(Vec::new());
        }
        let earlier = self.diff(base, revision.snapshot)?;
        let names = rewind()?;
        let mut carried = HashMap::new();
        let mut refilled = names
            .surviving_paths()
            .filter(|(original, path)| original != path)
            .map(|(_, path)| path)
            .collect::<HashSet<_>>();
        for file in &earlier {
            let key = file.path.clone();
            refilled.remove(&key);
            originals.extend(file.old.map(|entry| (key, entry)));
        }
        for (key, entry) in originals {
            let destination = names.origin(key.clone());
            if deleted.contains(&destination) {
                removed.insert(entry);
            } else if destination != key {
                carried.insert(destination, (key, Some(entry)));
            } else if missing.contains_key(&key) && edited_copies.contains(&entry) {
                removed.insert(entry);
            }
        }
        let candidates: HashSet<_> = refilled
            .iter()
            .map(|path| names.origin(path.clone()))
            .filter(|original| !deleted.contains(original))
            .collect();
        if !candidates.is_empty()
            && earlier.iter().any(|file| {
                file.old.is_none()
                    && file.new.is_some_and(|entry| removed.contains(&entry))
                    && candidates.contains(&file.path)
            })
        {
            for file in snapshots.diff_at(&RepoPath::root(), Some(base), None)? {
                let from = file.path.clone();
                if refilled.contains(&from) {
                    carried
                        .entry(names.origin(from.clone()))
                        .or_insert((from, None));
                }
            }
        }
        let overwritten: HashSet<_> = changes
            .iter()
            .filter(|file| {
                file.old.is_some() && file.new.is_some_and(|entry| removed.contains(&entry))
            })
            .map(|file| file.path.clone())
            .collect();
        let origin = |key| {
            carried.get(&key).map_or(FileOrigin::Created, |(from, _)| {
                FileOrigin::Original(from.clone())
            })
        };
        let mut ambiguous = HashSet::new();
        let mut copies = Vec::new();
        for file in earlier.into_iter().filter(|file| file.old.is_none()) {
            let key = file.path.clone();
            if overwritten.contains(&key) {
                copies.push((key.clone(), origin(key)));
            } else if let Some(entry) = file.new.filter(|entry| removed.contains(entry)) {
                if deleted.contains(&key) {
                    ambiguous.insert(entry);
                } else if let Some((from, original)) = carried.get(&key).cloned() {
                    if Some(entry) != original {
                        copies.push((key, FileOrigin::Original(from)));
                    }
                } else {
                    copies.push((key, FileOrigin::Created));
                }
            }
        }
        if !ambiguous.is_empty() {
            for file in changes.iter().filter(|file| file.old.is_none()) {
                let key = file.path.clone();
                if file.new.is_some_and(|entry| ambiguous.contains(&entry))
                    && !sources.contains_key(&key)
                {
                    copies.push((key, FileOrigin::Created));
                }
            }
        }
        copies.extend(
            refilled
                .into_iter()
                .filter(|key| {
                    !names.displaced.contains(key) && deleted.contains(&names.origin(key.clone()))
                })
                .map(|key| (key.clone(), origin(key))),
        );
        Ok(copies)
    }

    /// Whether a write reuses a removed entry or a name used before a rename.
    fn reuses_removal<E: From<StoreError>>(
        &self,
        (revision, saved): (&Revision, RevisionId),
        changes: &[FileChange],
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<bool, E> {
        need(revision.base.into(), Vec::new())?;
        let base = self.base_snapshot(revision.base)?;
        if base == revision.snapshot {
            return Ok(false);
        }
        let mut snapshots = Snapshots::new(self);
        let mut added = false;
        for file in changes {
            if file.old.is_none()
                || file.new.is_some() && snapshots.entry_at(base, &file.path)?.is_none()
            {
                added = true;
                break;
            }
        }
        if !added && !changes.iter().any(|file| file.new.is_none()) {
            return Ok(false);
        }
        let mut rewind = || self.rewind_names((revision, Some(saved)), None, fetch, need);
        let paths = self.path_changes(base, revision.snapshot)?;
        let removed = self.missing_files(base, revision.snapshot, paths)?;
        if !self
            .copies_before_removal(
                base,
                revision,
                &removed,
                changes,
                &HashMap::new(),
                &mut rewind,
            )?
            .is_empty()
        {
            return Ok(true);
        }
        if !added || removed.is_empty() {
            return Ok(false);
        }
        Ok(changes
            .iter()
            .any(|file| file.old.is_none() && removed.contains_key(&file.path))
            || !self
                .recreated_entries(revision, &removed, changes, &HashMap::new(), &mut rewind)?
                .is_empty())
    }

    /// Trace the original names through saves and resolutions.
    fn rewind_names<E: From<StoreError>>(
        &self,
        (revision, mut saved): (&Revision, Option<RevisionId>),
        mut pulls: Option<&mut PulledNames>,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<FileOrigins, E> {
        let mut names = FileOrigins::default();
        let mut current = revision;
        let mut prior;
        let mut outstanding: Option<BeforePull> = None;
        let mut edits = PullEdits::default();
        while let Some(ReplayParent { id, converged }) = self.replay_parent(current, fetch, need)? {
            let parent = self.get_or_fetch(id, fetch)?;
            let rebased = current.base != parent.base;
            edits.remember(current, &parent, saved.map(RecordId::Revision));
            if let Some(history) = &converged {
                names.apply(
                    history
                        .pairs
                        .iter()
                        .map(|(from, to)| (to.clone(), from.clone())),
                );
                for key in history.created.iter().cloned() {
                    names.paths.insert(key, FileOrigin::Created);
                }
            } else if let Work::Plan(plan) = &current.work
                && (plan.input == parent.snapshot || rebased)
            {
                if pulls.is_some()
                    && !rebased
                    && current.base == revision.base
                    && plan.steps.iter().any(|step| matches!(step, Step::Write(_)))
                {
                    need(current.base.into(), Vec::new())?;
                    need(RecordId::Revision(id), Vec::new())?;
                    let missing =
                        self.removed_paths(self.base_snapshot(current.base)?, parent.snapshot)?;
                    for step in &plan.steps {
                        if let Step::Write(Write { path: key, .. }) = step
                            && missing.contains_key(key)
                        {
                            names
                                .paths
                                .entry(key.clone())
                                .or_insert(FileOrigin::Created);
                        }
                    }
                }
                let pairs = FileOrigins::rename_pairs(plan).map(|(from, to)| (to, from));
                if let Some(earlier) = &mut outstanding {
                    let paths = &mut earlier.paths;
                    let pairs: Vec<_> = pairs
                        .filter(|(to, from)| {
                            paths.contains(to)
                                || paths.contains(from) && !earlier.superseded.contains(to)
                        })
                        .collect();
                    earlier.names.apply(pairs.iter().cloned());
                    for (to, _) in &pairs {
                        paths.remove(to);
                    }
                    paths.extend(pairs.into_iter().map(|(_, from)| from));
                } else {
                    names.apply(pairs);
                }
            }
            if parent.change != revision.change
                || rebased && matches!(&current.work, Work::Plan(plan) if plan.has_transfers())
            {
                break;
            }
            if rebased {
                let resolution = edits.changes(
                    self,
                    (id, &parent),
                    (current, saved.map(RecordId::Revision)),
                    converged.as_ref(),
                    need,
                )?;
                let mut paths = resolution.changes.clone();
                paths.extend(
                    edits
                        .carried_paths()
                        .filter(|key| !resolution.target_edits.contains(key)),
                );
                if saved.is_some() {
                    need(parent.base.into(), Vec::new())?;
                }
                if let Some(later) = &mut outstanding {
                    later.apply(self, &mut names, pulls.as_deref_mut(), fetch, need)?;
                    paths.retain(|key| later.paths.contains(key));
                }
                if paths.is_empty() && resolution.target_edits.is_empty() {
                    return Ok(names);
                }
                outstanding = Some(BeforePull {
                    resolution,
                    bases: Pull {
                        base: parent.base,
                        onto: current.base,
                    },
                    paths,
                    superseded: outstanding
                        .take()
                        .map_or_else(HashSet::new, |later| later.superseded),
                    names: FileOrigins::default(),
                });
            }
            saved = Some(id);
            prior = parent;
            current = &prior;
        }
        if let Some(mut earlier) = outstanding
            && earlier.names.surviving_paths().next().is_some()
        {
            earlier.apply(self, &mut names, pulls, fetch, need)?;
        }
        Ok(names)
    }

    /// Find the names a clean pull inherited, even if a later landing edited the file.
    fn inherited_names<'a, E: From<StoreError>>(
        &self,
        interval: Pull,
        pulls: &'a mut PulledNames,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<&'a InheritedNames, E> {
        if interval.base == interval.onto {
            return Ok(pulls.known.entry(interval).or_default());
        }
        pulls.pending.push(interval);
        while let Some(&pull) = pulls.pending.last() {
            if pulls.known.contains_key(&pull) {
                pulls.pending.pop();
                continue;
            }
            if let Some(names) = self.names_across(pull, pulls, fetch, need)? {
                pulls.known.insert(pull, names);
                pulls.pending.pop();
            }
        }
        Ok(&pulls.known[&interval])
    }

    /// Return the renames between two bases, or queue earlier pulls and return
    /// `None` if their names are needed first.
    fn names_across<E: From<StoreError>>(
        &self,
        Pull { base, onto }: Pull,
        pulls: &mut PulledNames,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<Option<InheritedNames>, E> {
        need(base.into(), Vec::new())?;
        need(onto.into(), Vec::new())?;
        let changes = self.diff(self.base_snapshot(base)?, self.base_snapshot(onto)?)?;
        let mut pairs: HashMap<_, _> = FileChange::manual_renames(changes.iter())
            .into_iter()
            .map(|(to, from)| (from, to))
            .collect();
        let removed: HashSet<_> = changes
            .iter()
            .filter(|file| file.new.is_none())
            .map(|file| file.path.clone())
            .collect();
        let mut replaced: HashSet<_> = changes
            .iter()
            .filter(|file| file.old.is_none())
            .map(|file| file.path.clone())
            .collect();
        if let origin_shared::Base::Acceptance(tip) = onto {
            let start = self.follow_base(base, fetch, |_| {})?;
            let mut through = HashMap::new();
            let depth = pulls.pending.len();
            let (names, _) = self.accepted_transfers(
                tip,
                fetch,
                need,
                (None, None),
                |_, acceptance, fetch| self.after_base(&start, acceptance, &mut through, fetch),
                AcceptedPlans::NamesOnly(pulls),
            )?;
            if depth != pulls.pending.len() {
                return Ok(None);
            }
            pairs.retain(|_, to| !names.paths.contains_key(to));
            replaced.extend(names.created_paths());
            pairs.extend(names.surviving_paths().filter(|(from, to)| from != to));
        }
        replaced.extend(pairs.values().cloned());
        Ok(Some(InheritedNames {
            removed,
            renamed: pairs,
            replaced,
        }))
    }

    /// Find writes that reuse a renamed path or copy a missing file to another name.
    fn recreated_entries<E: From<StoreError>>(
        &self,
        revision: &Revision,
        removed: &HashMap<RepoPath, FileChange>,
        changes: &[FileChange],
        sources: &HashMap<RepoPath, RepoPath>,
        rewind: &mut impl FnMut() -> Result<FileOrigins, E>,
    ) -> Result<HashMap<RepoPath, FileOrigin>, E> {
        let entries: HashSet<_> = removed.values().filter_map(|file| file.old).collect();
        let mut added = changes
            .iter()
            .filter(|file| {
                file.old.is_none() || file.new.is_some_and(|entry| entries.contains(&entry))
            })
            .peekable();
        if added.peek().is_none() {
            return Ok(HashMap::new());
        }
        let rewound = rewind()?;
        let deleted: HashSet<_> = removed
            .iter()
            .filter(|(key, _)| !matches!(rewound.paths.get(key), Some(FileOrigin::Original(_))))
            .filter_map(|(_, file)| file.old)
            .collect();
        let carried: HashMap<_, _> = rewound.surviving_paths().collect();
        let inputs: HashMap<_, _> = changes
            .iter()
            .filter(|file| !sources.is_empty() && file.old.is_some())
            .map(|file| (file.path.clone(), &file.path))
            .collect();
        let mut recreated = HashMap::new();
        let mut snapshots = Snapshots::new(self);
        for file in added {
            let key = file.path.clone();
            let matches_removed = file.new.is_some_and(|entry| entries.contains(&entry));
            let matches_deleted = file.new.is_some_and(|entry| deleted.contains(&entry));
            let source = sources.get(&key);
            let prior = carried
                .get(source.unwrap_or(&key))
                .cloned()
                .filter(|path| source.is_some() || removed.contains_key(path));
            let copied_from = if let Some(path) = prior.clone() {
                matches_deleted && removed.get(&path).and_then(|f| f.old) != file.new
            } else {
                matches_removed
            };
            if let Some(from) = source {
                let refilled = removed.contains_key(&key)
                    && rewound.origin(key.clone()) != *from
                    && prior.is_none();
                if !refilled && !copied_from {
                    continue;
                }
                let original = match inputs.get(from) {
                    Some(path) => snapshots.entry_at(self.base_snapshot(revision.base)?, path)?,
                    None => None,
                };
                if original.is_none() && prior.is_none() {
                    recreated.insert(key, FileOrigin::Created);
                } else if matches_deleted && original != file.new {
                    recreated.insert(key, FileOrigin::Original(prior.unwrap_or(from.clone())));
                }
                continue;
            }
            let origin = rewound.paths.get(&key);
            let renamed = file.old.is_none()
                && origin.is_some_and(|from| *from != FileOrigin::Original(key.clone()));
            let copied = !removed.contains_key(&key)
                && copied_from
                && (file.old.is_none()
                    || snapshots
                        .entry_at(self.base_snapshot(revision.base)?, &file.path)?
                        .is_none());
            if copied
                && file.old.is_some()
                && let Some(from) = prior
            {
                recreated.insert(key, FileOrigin::Original(from));
            } else if renamed || copied {
                recreated.insert(key, FileOrigin::Created);
            }
        }
        Ok(recreated)
    }

    /// Collect moves through clean rebases. Across a conflict, keep only file identities.
    /// Restoring a missing file during resolution and then renaming it
    /// continues the original file. A second name kept alongside it is a copy.
    fn earlier_moves<E: From<StoreError>>(
        &self,
        (revision, saved): (&Revision, Option<RevisionId>),
        drafts: &mut DraftMoves,
        inputs: &mut HashMap<TreeId, RecordId>,
        fetch: &mut impl FnMut(ObjectId) -> Result<(), E>,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<HashMap<RepoPath, RepoPath>, E> {
        let mut names = HashMap::new();
        let mut edits = LineEdits::default();
        let mut saw_transfer = false;
        let mut authored = revision.snapshot;
        let mut authored_changes = None;
        let mut inherited_names = PulledNames::default();
        let mut current = revision;
        let mut prior;
        let mut identities_only = false;
        let mut earlier_rename = false;
        let mut saw_convergence = false;
        let mut pulls = Vec::new();
        let mut pull_edits = PullEdits::default();
        let mut replaced = HashSet::new();
        while let Some(ReplayParent { mut id, converged }) =
            self.replay_parent(current, fetch, need)?
        {
            let parent = self.get_or_fetch(id, fetch)?;
            if parent.change != revision.change {
                break;
            }
            let record = inputs
                .get(&current.snapshot)
                .copied()
                .or(saved.map(RecordId::Revision));
            pull_edits.remember(current, &parent, record);
            inputs.insert(parent.snapshot, RecordId::Revision(id));
            if parent.base != current.base {
                authored = parent.snapshot;
                let bases = Pull {
                    base: parent.base,
                    onto: current.base,
                };
                let mut resolution = if pull_edits.saves.is_empty() && pull_edits.carried.is_empty()
                {
                    PullResolution::default()
                } else {
                    pull_edits.changes(
                        self,
                        (id, &parent),
                        (current, record),
                        converged.as_ref(),
                        need,
                    )?
                };
                if !resolution.unchanged.is_empty() {
                    resolution.resolve_refills(self.inherited_names(
                        bases,
                        &mut inherited_names,
                        fetch,
                        need,
                    )?);
                }
                for path in resolution
                    .restored
                    .keys()
                    .chain(&resolution.kept)
                    .chain(resolution.copies.keys())
                {
                    replaced.remove(path);
                }
                drafts
                    .folded
                    .created
                    .extend(resolution.added.iter().cloned());
                pulls.push(DraftPull {
                    bases,
                    carried: pull_edits.carried_paths().collect(),
                    created: std::mem::take(&mut drafts.folded.created),
                    later: std::mem::take(&mut names),
                    resolution,
                });
            }
            if let Some(history) = &converged {
                saw_convergence = true;
                drafts.converge(history, &names, &pulls, &mut edits, inputs);
                replaced.extend(history.created.iter().cloned());
            }
            let mut remember_names = |names: &mut HashMap<RepoPath, RepoPath>,
                                      recorded: &[(RepoPath, RepoPath)],
                                      earlier: bool| {
                let pairs: Vec<_> = recorded
                    .iter()
                    .filter(|&(_, to)| !replaced.contains(to))
                    .cloned()
                    .map(|(from, to)| (from, names.get(&to).cloned().unwrap_or(to)))
                    .collect();
                earlier_rename |= earlier && !pairs.is_empty();
                for (_, to) in recorded {
                    names.remove(to);
                }
                names.extend(pairs);
            };
            if let Some(history) = &converged {
                if parent.base != current.base
                    && let Some(pull) = pulls.last_mut()
                {
                    let (later, earlier): (Vec<_>, Vec<_>) = history
                        .pairs
                        .iter()
                        .cloned()
                        .partition(|(_, to)| history.after_pull.contains(to));
                    remember_names(&mut pull.later, &later, true);
                    remember_names(&mut names, &earlier, true);
                } else {
                    remember_names(&mut names, &history.pairs, true);
                }
            }
            let plan = match &current.work {
                Work::Plan(plan)
                    if (parent.base == current.base || plan.has_transfers())
                        && !plan.steps.iter().any(|s| matches!(s, Step::Resolve(_))) =>
                {
                    plan
                }
                _ => {
                    if parent.base == current.base && parent.snapshot != current.snapshot {
                        if let Some(record) = record {
                            need(record, Vec::new())?;
                        }
                        need(RecordId::Revision(id), Vec::new())?;
                        replaced.extend(
                            self.removed_paths(parent.snapshot, current.snapshot)?
                                .into_keys(),
                        );
                    }
                    if converged.is_some() {
                        drafts.remember_plan(id, &parent, &names, &pulls, &edits);
                    } else if !matches!(
                        (&current.work, &parent.work),
                        (Work::Snapshot, Work::Snapshot)
                    ) {
                        identities_only = true;
                    }
                    prior = parent;
                    current = &prior;
                    continue;
                }
            };
            let input = plan.input;
            let digest = plan.digest;
            let manual = digest == Recipe::snapshot_digest(current.snapshot);
            let recorded: Vec<_> = FileOrigins::rename_pairs(plan).collect();
            let renames = !recorded.is_empty();
            let retained = |r: &Revision| {
                let Work::Plan(p) = &r.work else { return false };
                p.input == input
                    && (p.digest == digest
                        || renames
                            && manual
                            && p.digest == Recipe::snapshot_digest(r.snapshot)
                            && FileOrigins::rename_pairs(p).eq(recorded.iter().cloned()))
            };
            if (parent.base != current.base || retained(&parent))
                && (renames || plan.has_transfers() && !retained(&parent))
            {
                if parent.base != current.base && renames {
                    drafts.since_pull.get_or_insert(drafts.renames.len());
                }
                prior = parent;
                current = &prior;
                continue;
            }
            if !identities_only && manual {
                for (_, to) in recorded.iter().cloned() {
                    let end = DraftPull::destination(&names, &pulls, to.clone());
                    drafts.folded.manual.entry(end).or_default().push(to);
                }
            }
            remember_names(
                &mut names,
                &recorded,
                identities_only || drafts.since_pull.is_some(),
            );
            edits.record(plan, |key| {
                DraftPull::destination(&names, &pulls, key.clone())
            });
            let final_path = |key: &RepoPath| names.get(key).cloned().unwrap_or(key.clone());
            let base = current.base;
            if parent.snapshot == input
                && !plan.steps.is_empty()
                && let original = self.base_snapshot(base)?
                && original != input
            {
                need(base.into(), Vec::new())?;
                need(RecordId::Revision(id), Vec::new())?;
                let paths = self.path_changes(original, input)?;
                if paths == PathChanges::Stable
                    && parent.base == base
                    && drafts.renames.is_empty()
                    && !renames
                    && self.first_save(&parent, original, fetch)?
                {
                    break;
                }
                let removed = self.missing_files(original, input, paths)?;
                let may_delete = plan
                    .steps
                    .iter()
                    .any(|step| matches!(step, Step::Delete(_)));
                if may_delete || !removed.is_empty() {
                    if let Some(saved) = saved {
                        need(RecordId::Revision(saved), Vec::new())?;
                        if revision.base != base {
                            need(revision.base.into(), Vec::new())?;
                        }
                        for tree in [current.snapshot, authored] {
                            if let Some(record) = inputs.get(&tree).copied() {
                                need(record, Vec::new())?;
                            }
                        }
                    }
                    let changes = self.diff(input, current.snapshot)?;
                    let sources = recorded
                        .iter()
                        .cloned()
                        .map(|(from, to)| (to, from))
                        .collect();
                    let mut rewind = || self.rewind_names((&parent, Some(id)), None, fetch, need);
                    if may_delete {
                        drafts.remember_deletions(&changes, &names, &replaced);
                    }
                    for (copy, origin) in self.copies_before_removal(
                        original,
                        &parent,
                        &removed,
                        &changes,
                        &sources,
                        &mut rewind,
                    )? {
                        if !replaced.contains(&copy) {
                            drafts.folded.remember_origin(final_path(&copy), origin);
                        }
                    }
                    if !removed.is_empty() {
                        let recreated = self.recreated_entries(
                            &parent,
                            &removed,
                            &changes,
                            &sources,
                            &mut rewind,
                        )?;
                        let latest = self.base_snapshot(revision.base)?;
                        let inherited = self.inherited_names(
                            Pull {
                                base,
                                onto: revision.base,
                            },
                            &mut inherited_names,
                            fetch,
                            need,
                        )?;
                        for step in &plan.steps {
                            let (from, to) = match step {
                                Step::Write(Write { path: key, .. })
                                | Step::DeleteLines(Write { path: key, .. })
                                | Step::Delete(key) => (key, key),
                                Step::Move(t) => {
                                    (&t.original.as_ref().unwrap_or(&t.paths).to, &t.paths.to)
                                }
                                Step::Rename(p) | Step::WriteFrom(p) => {
                                    if !replaced.contains(&p.to)
                                        && let Some(origin) = recreated.get(&p.to).cloned()
                                    {
                                        drafts.folded.remember_origin(final_path(&p.from), origin);
                                    }
                                    continue;
                                }
                                Step::Resolve(_) => continue,
                            };
                            if replaced.contains(to) {
                                continue;
                            }
                            let mut destination = final_path(to);
                            if let Some(file) = removed.get(from) {
                                let mut snapshots = Snapshots::new(self);
                                let path = inherited.renamed.get(from).unwrap_or(from);
                                if path != from {
                                    destination = final_path(path);
                                }
                                if manual
                                    && !recreated.contains_key(from)
                                    && !names.contains_key(from)
                                    && snapshots.entry_at(authored, &file.path)? == file.old
                                    && (revision.base == base
                                        || !self
                                            .indexed_changes(
                                                &mut authored_changes,
                                                latest,
                                                revision.snapshot,
                                            )?
                                            .contains_key(path))
                                {
                                    drafts.folded.restored.insert(destination);
                                    continue;
                                }
                            } else {
                                if let Some(origin) = recreated.get(from).cloned() {
                                    drafts.folded.remember_origin(destination, origin);
                                }
                                continue;
                            }
                            drafts.folded.created.insert(destination);
                        }
                    }
                }
            }
            replaced.extend(recorded.iter().cloned().map(|(_, to)| to));
            for (from, _) in &recorded {
                replaced.remove(from);
            }
            saw_transfer |= plan.has_transfers();
            prior = parent;
            if identities_only {
                current = &prior;
                continue;
            }
            if prior.base != base || prior.snapshot != input {
                if prior.base == base && !saw_transfer && !retained(&prior) {
                    break;
                }
                loop {
                    let original = match prior.base {
                        origin_shared::Base::Acceptance(id) => {
                            self.get_or_fetch(id, fetch)?.body().state
                        }
                        origin_shared::Base::Revision(id) => self.get_or_fetch(id, fetch)?.snapshot,
                    };
                    inputs.insert(original, prior.base.into());
                    if retained(&prior) || inputs.contains_key(&input) {
                        break;
                    }
                    let Some(ReplayParent { id: parent, .. }) =
                        self.replay_parent(&prior, fetch, need)?
                    else {
                        break;
                    };
                    prior = self.get_or_fetch(parent, fetch)?;
                    if prior.change != revision.change {
                        break;
                    }
                    inputs.insert(prior.snapshot, RecordId::Revision(parent));
                }
                if !retained(&prior) {
                    break;
                }
                current = &prior;
                continue;
            }
            if matches!(prior.work, Work::Snapshot) && saw_transfer {
                let input_revision = id;
                let tree_base = self.base_snapshot(base)?;
                while matches!(prior.work, Work::Snapshot) && prior.snapshot != tree_base {
                    saw_convergence |= prior.predecessors.len() > 1;
                    let history = self.replay_parent(&prior, fetch, need)?;
                    let previous = if let Some(ReplayParent { id: parent, .. }) = history
                        && let snapshot = self.get_or_fetch(parent, fetch)?
                        && snapshot.change == revision.change
                    {
                        if snapshot.base != base {
                            break;
                        }
                        Some((RecordId::Revision(parent), snapshot))
                    } else {
                        None
                    };
                    if id == input_revision && prior.predecessors.len() < 2 {
                        need(base.into(), Vec::new())?;
                        need(RecordId::Revision(id), Vec::new())?;
                        let net = self.diff(tree_base, prior.snapshot)?;
                        let at_most_one_input = net
                            .iter()
                            .filter(|file| file.old.is_some())
                            .nth(1)
                            .is_none();
                        if net.iter().all(|file| file.new.is_none())
                            || (at_most_one_input && net.iter().all(|file| file.new.is_some()))
                        {
                            drafts.renames.push(DraftRenames::snapshot(
                                id,
                                tree_base,
                                prior.snapshot,
                                &net,
                                None,
                            ));
                            break;
                        }
                    }
                    let (source, tree) = previous
                        .as_ref()
                        .map_or((prior.base.into(), tree_base), |(id, r)| (*id, r.snapshot));
                    need(source, Vec::new())?;
                    let changes = self.diff(tree, prior.snapshot)?;
                    if previous.is_some() {
                        drafts.remember_deletions(&changes, &names, &replaced);
                    }
                    let convergence = history.and_then(|h| h.converged);
                    if let Some(branch) = &convergence {
                        drafts.converge(branch, &names, &pulls, &mut edits, inputs);
                    }
                    drafts.renames.push(DraftRenames::snapshot(
                        id,
                        tree,
                        prior.snapshot,
                        &changes,
                        convergence.map(|h| h.pairs),
                    ));
                    let Some((RecordId::Revision(parent), snapshot)) = previous else {
                        break;
                    };
                    pull_edits.remember(&prior, &snapshot, Some(RecordId::Revision(id)));
                    inputs.insert(tree, source);
                    id = parent;
                    prior = snapshot;
                }
            }
            drafts.remember_plan(id, &prior, &names, &pulls, &edits);
            current = &prior;
        }
        let mut kept = HashSet::new();
        for mut pull in pulls.into_iter().rev() {
            let inherited = if names.is_empty() {
                None
            } else {
                let inherited =
                    self.inherited_names(pull.bases, &mut inherited_names, fetch, need)?;
                pull.resolution.follow_rotation(
                    inherited,
                    names.iter().map(|(from, to)| (from.clone(), to.clone())),
                );
                Some(inherited)
            };
            kept.retain(|key| pull.carried.contains(key));
            kept.extend(pull.resolution.kept.iter().cloned());
            kept.extend(pull.resolution.restored.keys().cloned());
            for key in &kept {
                pull.created.remove(pull.later.get(key).unwrap_or(key));
            }
            if let Some(inherited) = inherited {
                for (from, to) in &names {
                    let destination = pull.later.get(to).unwrap_or(to);
                    if pull.resolution.added.contains(destination)
                        && inherited.source(from.clone(), to).is_some()
                    {
                        pull.created.remove(destination);
                    }
                }
            }
            pull.later.retain(|_, to| !pull.created.contains(to));
            let earlier = std::mem::replace(&mut names, pull.later);
            let created = std::mem::replace(&mut drafts.folded.created, pull.created);
            for key in created {
                if !pull.resolution.restored.contains_key(&key) {
                    drafts
                        .folded
                        .created
                        .insert(names.remove(&key).unwrap_or(key));
                }
            }
            let Some(inherited) = inherited else { continue };
            let pairs = earlier
                .into_iter()
                .filter(|(_, to)| !pull.resolution.restored.contains_key(to))
                .filter(|(_, to)| !pull.resolution.copies.contains_key(to) || kept.contains(to))
                .filter_map(|(from, to)| {
                    let source = inherited.source(from.clone(), &to)?;
                    Some((source, names.remove(&to).unwrap_or(to)))
                })
                .collect::<Vec<_>>();
            for (source, destination) in pairs {
                names.entry(source).or_insert(destination);
            }
        }
        if saw_convergence || earlier_rename && !names.is_empty() {
            if let Some(saved) = saved {
                need(revision.base.into(), Vec::new())?;
                need(RecordId::Revision(saved), Vec::new())?;
            }
            let mut changes = self.diff(self.base_snapshot(revision.base)?, revision.snapshot)?;
            if saw_convergence && !drafts.folded.restored.is_empty() {
                for file in &changes {
                    drafts.folded.restored.remove(&file.path);
                }
                drafts
                    .folded
                    .created
                    .retain(|key| !drafts.folded.restored.contains(key));
            }
            let removed: HashMap<_, _> = changes
                .extract_if(.., |file| file.new.is_none())
                .map(|file| (file.path.clone(), file))
                .collect();
            if saw_convergence && !removed.is_empty() {
                let entries: HashSet<_> = removed.values().filter_map(|file| file.old).collect();
                changes.retain(|file| {
                    file.old.is_none() && file.new.is_some_and(|entry| entries.contains(&entry))
                });
                if !changes.is_empty() {
                    let origins = self.rewind_names((revision, saved), None, fetch, need)?;
                    let carried: HashSet<_> = origins
                        .surviving_paths()
                        .chain(names.iter().map(|(from, to)| (to.clone(), from.clone())))
                        .filter_map(|(to, from)| removed.contains_key(&from).then_some(to))
                        .collect();
                    drafts.folded.created.extend(
                        changes
                            .iter()
                            .map(|file| file.path.clone())
                            .filter(|key| !carried.contains(key)),
                    );
                }
            }
            let destinations = names.values().cloned().collect::<HashSet<_>>();
            for (from, to) in &names {
                if from == to || drafts.deleted.contains(to) {
                    continue;
                }
                if !removed.contains_key(from) && !destinations.contains(from) {
                    drafts.folded.created.insert(to.clone());
                    continue;
                }
                if drafts.deleted.contains(from) {
                    drafts.folded.created.remove(from);
                }
                drafts
                    .folded
                    .renames
                    .entry(to.clone())
                    .or_insert_with(|| from.clone());
            }
        }
        Ok(names)
    }

    /// Trace surviving names back to the fork, before a later save can
    /// refill a vacated path or change the contents of a destination.
    fn branch_names<E: From<StoreError>>(
        &self,
        mut id: RevisionId,
        fork: RevisionId,
        need: &mut impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<FileOrigins, E> {
        let mut names = FileOrigins::default();
        let mut settled = HashSet::<RepoPath>::new();
        let mut pulls = PulledNames::default();
        let mut fetch = |id| Err(StoreError::NotFound(id).into());
        while id != fork {
            let save = self.get(id)?;
            let Some(parent) = self.replay_parent(&save, &mut fetch, need)? else {
                break;
            };
            let prior = self.get(parent.id)?;
            let pulled = prior.base != save.base;
            let mut follow = |later: bool, settled: &HashSet<RepoPath>| {
                if let Some(history) = &parent.converged {
                    names.apply(
                        history
                            .pairs
                            .iter()
                            .filter(|&(_, to)| {
                                !settled.contains(to)
                                    && (pulled && history.after_pull.contains(to)) == later
                            })
                            .cloned()
                            .map(|(from, to)| (to, from)),
                    );
                }
            };
            if pulled {
                follow(true, &settled);
                let inherited = self.inherited_names(
                    Pull {
                        base: prior.base,
                        onto: save.base,
                    },
                    &mut pulls,
                    &mut fetch,
                    need,
                )?;
                settled.extend(inherited.replaced.iter().cloned());
            }
            follow(false, &settled);
            if !pulled && parent.converged.is_none() && prior.snapshot != save.snapshot {
                need(RecordId::Revision(parent.id), Vec::new())?;
                need(RecordId::Revision(id), Vec::new())?;
                let changes = self.diff(prior.snapshot, save.snapshot)?;
                let recorded = self
                    .readable_plan(&save.work)
                    .filter(|plan| plan.input == prior.snapshot)
                    .into_iter()
                    .flat_map(FileOrigins::rename_pairs);
                let pairs = FileOrigins::exchanges(changes.iter(), recorded.clone());
                names.apply(
                    pairs
                        .into_iter()
                        .chain(recorded)
                        .filter(|(_, to)| !settled.contains(to))
                        .map(|(from, to)| (to, from)),
                );
                for file in changes {
                    if file.old.is_none() && !settled.contains(&file.path) {
                        names.paths.insert(file.path.clone(), FileOrigin::Vacant);
                    }
                }
            }
            id = parent.id;
        }
        Ok(names)
    }

    /// Check competing renames and moves since the fork against each peer's work.
    /// Keep one copy of matching insertions and report disputes before publication.
    ///
    /// # Errors
    ///
    /// Fails if a required revision, tree or file cannot be read.
    pub fn converging_moves<'a, E: From<StoreError>>(
        &self,
        [base, merged]: [TreeId; 2],
        heads: impl IntoIterator<Item = (RevisionId, &'a Revision)>,
        fork: Option<RevisionId>,
        movers: &HashSet<RevisionId>,
        conflicts: &Conflicts,
        mut need: impl FnMut(RecordId, Vec<RepoPath>) -> Result<(), E>,
    ) -> Result<Merge, E> {
        let mut checked = Merge::clean(merged);
        if self.read_access().is_some_and(|access| !access.reads_all()) {
            return Ok(checked);
        }
        let mut paths = BTreeSet::new();
        let mut renamed = HashMap::new();
        let mut sources = HashMap::new();
        let mut deleted = HashSet::new();
        let mut snapshots = Snapshots::new(self);
        let mut branches = Vec::new();
        let mut competing = HashSet::new();
        let mut overlaps = Vec::new();
        let mut histories = Vec::new();
        for (id, revision) in heads {
            if revision.snapshot == base && fork.is_none() {
                continue;
            }
            let changes = self.diff(base, revision.snapshot)?;
            let mut removed: HashSet<_> = changes
                .iter()
                .filter(|file| file.new.is_none())
                .map(|file| file.path.clone())
                .collect();
            if fork.is_some() || changes.iter().any(|file| file.new.is_some()) {
                let names = match fork {
                    Some(fork) => self.branch_names(id, fork, &mut need)?,
                    None => FileOrigins::default(),
                };
                let recorded = names
                    .surviving_paths()
                    .map(|(to, from)| (from, to))
                    .filter(|(from, to)| from != to);
                let pairs: HashMap<_, _> = FileOrigins::exchanges(changes.iter(), recorded.clone())
                    .into_iter()
                    .chain(recorded)
                    .map(|(from, to)| (to, from))
                    .collect();
                if fork.is_some() {
                    let edits = changes
                        .iter()
                        .map(|f| (f.path.clone(), f.clone()))
                        .collect();
                    for (tree, other) in &histories {
                        let (_, disputed) =
                            self.rename_chains(&pairs, other, &edits, [base, *tree], true, None)?;
                        overlaps.extend(disputed);
                    }
                }
                for file in changes {
                    if file.new.is_some()
                        && let Some(from) = pairs.get(&file.path).cloned()
                        && snapshots.entry_at(merged, &file.path)?.is_some()
                    {
                        removed.remove(&from);
                        if sources
                            .insert(file.path.clone(), from.clone())
                            .is_some_and(|old| old != from)
                        {
                            paths.insert(file.path.clone());
                        }
                        if let Some(previous) = renamed.insert(from.clone(), file.path.clone())
                            && previous != file.path
                        {
                            competing.insert(from);
                            paths.extend([previous, file.path]);
                        }
                    }
                }
                if fork.is_some() {
                    histories.push((revision.snapshot, pairs));
                }
            }
            deleted.extend(removed);
            if movers.is_empty() {
                continue;
            }
            let mut drafts = DraftMoves::default();
            let mut branch = Cow::Borrowed(revision);
            if !movers.contains(&id)
                && self.recorded_moves(&revision.work).next().is_some()
                && let Work::Plan(plan) = &mut branch.to_mut().work
            {
                plan.steps.retain(|step| !matches!(step, Step::Move(_)));
            }
            let replay = self.written_moves(
                &branch,
                (Some(id), None),
                &mut drafts,
                Some(movers),
                &mut |id| Err(StoreError::NotFound(id).into()),
                &mut need,
            )?;
            branches.push((id, revision, replay.into_owned(), drafts));
        }
        paths.extend(
            overlaps
                .into_iter()
                .filter(|path| !competing.contains(path)),
        );
        paths.extend(deleted.iter().filter_map(|key| renamed.get(key).cloned()));
        for (id, revision, replay, drafts) in &branches {
            if self.recorded_moves(&replay.work).next().is_none() && drafts.earlier.is_empty() {
                continue;
            }
            for (other, head, peer, saved) in &branches {
                if id == other
                    || revision.snapshot == head.snapshot
                        && drafts
                            .insertion(revision)
                            .is_some_and(|step| saved.insertion(head) == Some(step))
                {
                    continue;
                }
                let mut result = self.check_transfers(
                    [base, peer.snapshot],
                    (replay, &drafts.folded),
                    Some(TransferPeer::Draft(*other, peer)),
                    None,
                    |_| {
                        let mut result = Merge::clean(merged);
                        for (_, t) in self.recorded_moves(&replay.work) {
                            if let Some(to) = renamed.get(&t.paths.to) {
                                result.renamed.insert(t.paths.to.clone(), to.clone());
                            }
                        }
                        Ok(result)
                    },
                )?;
                self.reconcile_drafts(
                    base,
                    revision,
                    [peer.snapshot],
                    drafts,
                    &mut result,
                    self.readable_plan(&peer.work),
                )?;
                for path in result.conflicts.paths() {
                    paths.insert(renamed.get(&path).cloned().unwrap_or(path));
                }
                if result.tree != merged {
                    let mut snapshots = Snapshots::new(self);
                    snapshots.include(&result.objects)?;
                    let corrections =
                        snapshots.diff_at(&RepoPath::root(), Some(merged), Some(result.tree))?;
                    if branches.len() == 2
                        && (checked.tree == merged || checked.tree == result.tree)
                        && corrections
                            .iter()
                            .all(|file| conflicts.get(&file.path).is_none())
                    {
                        checked = result;
                    } else {
                        paths.extend(corrections.into_iter().map(|file| file.path));
                    }
                }
            }
        }
        snapshots.include(&checked.objects)?;
        paths.retain(|path| conflicts.get(path).is_none());
        checked.conflicts =
            Conflicts::new(snapshots.path_conflicts(checked.tree, paths.into_iter().collect())?);
        Ok(checked)
    }

    /// Reconcile earlier moves with each peer, keeping shared insertions once
    /// and reporting every disputed destination.
    ///
    /// # Errors
    ///
    /// Fails if a predecessor, tree or file cannot be read.
    pub fn reconcile_writes(
        &self,
        base: TreeId,
        revision: &Revision,
        peers: impl IntoIterator<Item = TreeId>,
        merged: &mut Merge,
    ) -> Result<(), StoreError> {
        let mut drafts = DraftMoves::default();
        self.pending_moves(revision, None, &mut drafts)?;
        self.reconcile_drafts(base, revision, peers, &drafts, merged, None)
    }

    fn reconcile_drafts(
        &self,
        base: TreeId,
        revision: &Revision,
        peers: impl IntoIterator<Item = TreeId>,
        drafts: &DraftMoves,
        merged: &mut Merge,
        plan: Option<&Recipe>,
    ) -> Result<(), StoreError> {
        let mut disputed = BTreeSet::new();
        if drafts.earlier.is_empty() && drafts.folded.created.is_empty() {
            return Ok(());
        }
        let mut snapshots = Snapshots::new(self);
        for onto in peers {
            let mut changes = None;
            let peer = self.indexed_changes(&mut changes, base, onto)?;
            for key in drafts.unmapped.iter().chain(&drafts.folded.created) {
                if let Some(file) = peer.get(key)
                    && (drafts.unmapped.contains(key)
                        || file.old.is_some() && file.new.is_some()
                        || snapshots.entry_at(revision.snapshot, &file.path)? != file.new)
                {
                    disputed.insert(file.path.clone());
                }
            }
            if self.independent_of(base, revision, &drafts.earlier, peer)? {
                continue;
            }
            for current in &drafts.earlier {
                self.reconcile_moves(
                    [base, onto],
                    revision,
                    current,
                    (peer, plan),
                    merged,
                    &mut disputed,
                )?;
            }
        }
        if !disputed.is_empty() {
            snapshots.include(&merged.objects)?;
            let previous = merged.conflicts.paths();
            disputed.retain(|p| !previous.contains(p));
            for conflict in snapshots.path_conflicts(merged.tree, disputed.into_iter().collect())? {
                merged.conflicts.push_unsorted(conflict);
            }
            merged.conflicts.sort_paths();
        }
        Ok(())
    }

    fn reconcile_moves(
        &self,
        [base, onto]: [TreeId; 2],
        revision: &Revision,
        draft: &DraftMove,
        (peer_files, peer_plan): (&HashMap<RepoPath, FileChange>, Option<&Recipe>),
        merged: &mut Merge,
        conflicts: &mut BTreeSet<RepoPath>,
    ) -> Result<(), StoreError> {
        let current = &draft.revision;
        let Work::Plan(plan) = &current.work else {
            return Ok(());
        };
        let changed: HashSet<_> = self
            .diff(current.snapshot, onto)?
            .iter()
            .map(|file| file.path.clone())
            .collect();
        let drafts = self.transfer_inputs(base, plan)?;
        let mut shared = HashMap::new();
        let mut competing = HashSet::new();
        for step in &plan.steps {
            if let Step::Move(t) = step
                && !merged.transplanted.contains(t)
            {
                if let Some(src) = peer_files.get(&t.paths.from)
                    && let new = src.new.or_else(|| {
                        if let Some(entry) = peer_plan
                            .into_iter()
                            .flat_map(FileOrigins::rename_pairs)
                            .filter(|(from, _)| *from == t.paths.from)
                            .filter_map(|(_, to)| peer_files.get(&to))
                            .find(|f| f.old.is_none() && f.new == src.old)
                        {
                            return entry.new;
                        }
                        let to = draft.renamed.get(&t.paths.from)?;
                        peer_files
                            .get(to)
                            .filter(|f| f.old.is_none() && merged.absorbed.contains(to))?
                            .new
                    })
                    && self.removes_lines(
                        drafts.get(&t.paths.from).map_or(src.old, |file| file.new),
                        src.old,
                        new,
                        t,
                        None,
                    )?
                {
                    competing.insert(t.paths.to.clone());
                } else if !changed.contains(&t.paths.from) {
                    competing.insert(t.paths.to.clone());
                }
                shared
                    .entry(t.paths.to.clone())
                    .or_insert_with(Vec::new)
                    .push(t);
            }
        }
        let mut snapshots = Snapshots::new(self);
        let mut files: HashMap<_, _> = self
            .diff(current.snapshot, revision.snapshot)?
            .into_iter()
            .map(|file| (file.path.clone(), file))
            .collect();
        for file in self.diff(base, current.snapshot)? {
            let key = file.path.clone();
            if competing.contains(&key) || peer_files.contains_key(&key) {
                files.entry(key).or_insert(file);
            }
        }
        for mut file in files.into_values() {
            let key = file.path.clone();
            let Some(moves) = shared.get(&key) else {
                continue;
            };
            let input = snapshots.entry_at(base, &file.path)?;
            if file.new.is_none()
                && let Some(to) = draft.renamed.get(&key)
                && merged.absorbed.contains(to)
                && let Some(dest) = peer_files.get(to)
                && dest.old.is_none()
            {
                file.path.clone_from(&dest.path);
                file.new = snapshots.entry_at(revision.snapshot, &file.path)?;
            }
            let peer = snapshots.entry_at(onto, &file.path)?;
            let mut disputed = false;
            if competing.contains(&key) {
                file.old = input;
                disputed = !merged.share_insertions(&mut snapshots, &file, peer, moves)?;
            } else if input != peer {
                let other = FileChange {
                    path: file.path.clone(),
                    old: input,
                    new: peer,
                };
                for &t in moves {
                    if t.replaced > 0 {
                        let initial = drafts.get(&key).map_or(input, |file| file.new);
                        let prior = FileChange {
                            old: initial,
                            ..other.clone()
                        };
                        let latest = FileChange {
                            old: initial,
                            ..file.clone()
                        };
                        disputed |= !prior.keeps_replacement(self, t)?
                            && latest.may_keep_replacement(self, t)?;
                        continue;
                    }
                    if let Some(replacement) = file.collapsed_replacement(
                        self,
                        [input, peer],
                        t,
                        !draft.cuts.contains(&t.paths.to),
                    )? {
                        disputed |= !other.keeps_replacement(self, &replacement)?;
                    }
                }
            }
            if disputed {
                conflicts.insert(file.path);
            }
        }
        Ok(())
    }

    /// Index a snapshot difference once for all moves in this replay.
    fn indexed_changes<'a>(
        &self,
        cache: &'a mut Option<HashMap<RepoPath, FileChange>>,
        base: TreeId,
        tree: TreeId,
    ) -> Result<&'a HashMap<RepoPath, FileChange>, StoreError> {
        Ok(match cache {
            Some(files) => files,
            None => cache.insert(
                self.diff(base, tree)?
                    .into_iter()
                    .map(|file| (file.path.clone(), file))
                    .collect(),
            ),
        })
    }

    /// Look up the peer's changes relative to the merge base, including
    /// exact renames already followed across the two targets.
    fn peer_files<'a>(
        &self,
        target: Option<TargetReplay<'a>>,
        cache: &'a mut Option<HashMap<RepoPath, FileChange>>,
        base: TreeId,
        onto: TreeId,
    ) -> Result<&'a HashMap<RepoPath, FileChange>, StoreError> {
        match target {
            Some(t) => Ok(t.peer),
            None => self.indexed_changes(cache, base, onto),
        }
    }

    /// Check a recorded plan against the other side. For a target landing
    /// check the final snapshots and keep the result of the target merge.
    fn check_transfers(
        &self,
        [base, onto]: [TreeId; 2],
        (revision, folded): (&Revision, &FoldedMoves),
        tip: Option<TransferPeer<'_>>,
        target: Option<TargetReplay<'_>>,
        fallback: impl FnOnce([Option<&HashMap<RepoPath, RepoPath>>; 2]) -> Result<Merge, StoreError>,
    ) -> Result<Merge, StoreError> {
        let snapshot = target.map_or(revision.snapshot, |t| t.tree);
        let recipe = self
            .readable_plan(&revision.work)
            .filter(|p| p.has_transfers());
        let mut drafts = HashMap::new();
        let mut originals = BTreeMap::new();
        let mut accepted = HashMap::new();
        let mut changes = HashMap::new();
        let diff = || {
            Ok::<_, StoreError>(
                self.diff(base, snapshot)?
                    .into_iter()
                    .map(|c| (c.path.clone(), c)),
            )
        };
        let mut moves = None;
        if let Some(plan) = recipe
            && plan.steps.iter().any(|s| matches!(s, Step::Move(_)))
        {
            drafts = self.transfer_inputs(base, plan)?;
            if tip.is_some() {
                changes.extend(diff()?);
                if folded.written.iter().flatten().any(|m| m.rewritten)
                    || self.may_share_move(onto, plan, &changes, &drafts)?
                {
                    moves = Some(plan);
                }
            }
            if !drafts.is_empty()
                && let Some((_, prior)) = self.plan_input(revision, plan)?
            {
                originals = self.edited_sources(&prior, revision, plan)?;
            }
        }
        let converging = matches!(tip, Some(TransferPeer::Draft(..)));
        let mut matching_batch = false;
        let mut peer_moves = HashSet::new();
        let history = if let Some(tip) = tip {
            let replacements: HashMap<_, _> = moves
                .into_iter()
                .flat_map(|plan| &plan.steps)
                .filter_map(|step| match step {
                    Step::Move(t) if t.replaced > 0 => Some((
                        t.paths.to.clone(),
                        t.original.as_ref().unwrap_or(&t.paths).to.clone(),
                    )),
                    _ => None,
                })
                .collect();
            self.transfer_history(
                (revision, moves, &folded.replacements),
                tip,
                [base, onto],
                |id| Err(StoreError::NotFound(id)),
                |_, _| Ok(()),
                |_, other, parents, names, intermediate| {
                    let mut inputs = None;
                    if let (Some(plan), Work::Plan(peer)) = (moves, &other.work)
                        && plan.input != peer.input
                        && !replacements.is_empty()
                        && names
                            .values()
                            .any(|paths| paths.keys().any(|key| replacements.contains_key(key)))
                    {
                        self.indexed_changes(&mut inputs, plan.input, peer.input)?;
                    }
                    if let (Some(plan), Work::Plan(peer)) = (moves, &other.work)
                        && intermediate.is_none()
                    {
                        if plan.input == peer.input {
                            let recorded = |s: &&Step| {
                                !matches!(
                                    s,
                                    Step::Write(_) | Step::Delete(_) | Step::DeleteLines(_)
                                )
                            };
                            matching_batch |= plan
                                .steps
                                .iter()
                                .filter(recorded)
                                .eq(peer.steps.iter().filter(recorded));
                        }
                        for step in &peer.steps {
                            let Step::Move(t) = step else { continue };
                            if plan.input != peer.input {
                                if t.replaced == 0 || !plan.steps.contains(step) {
                                    continue;
                                }
                                let changes =
                                    self.indexed_changes(&mut inputs, plan.input, peer.input)?;
                                if changes.contains_key(&t.paths.from)
                                    || changes.contains_key(&t.paths.to)
                                {
                                    continue;
                                }
                            }
                            peer_moves.insert(t.clone());
                        }
                    }
                    self.record_moves(
                        other,
                        parents,
                        names,
                        intermediate,
                        (inputs.as_ref(), &replacements),
                        &mut accepted,
                    )
                },
            )?
        } else {
            TransferHistory::default()
        };
        if changes.is_empty() {
            changes.extend(diff()?);
        }
        let recorded = recipe.into_iter().flat_map(FileOrigins::rename_pairs);
        let pending: HashMap<_, _> = recorded
            .map(|(from, to)| (to, from))
            .chain(
                folded
                    .renames
                    .iter()
                    .map(|(to, from)| (to.clone(), from.clone())),
            )
            .chain(folded.created.iter().map(|key| (key.clone(), key.clone())))
            .collect();
        let fallback = || fallback([Some(&pending), Some(&history.origins)]);
        if recipe.is_none()
            && pending.is_empty()
            && history.origins.is_empty()
            && history.replacement_conflicts.is_empty()
        {
            return fallback();
        }
        if history.identical && target.is_none() {
            let mut merged = fallback()?;
            merged.absorbed.extend(pending.keys().cloned());
            return Ok(merged);
        }
        let (chains, mut disputed_paths) = self.rename_chains(
            &pending,
            &history.origins,
            &changes,
            [base, onto],
            target.is_none(),
            target.is_none().then_some(&folded.created),
        )?;
        let mut snapshots = Snapshots::new(self);
        let mut peer_changes = None;
        disputed_paths.extend(history.replacement_conflicts.iter().cloned());
        let mut edits = BTreeMap::new();
        let mut merge = Merge::clean(onto);
        let mut removals = Vec::new();
        let mut shared = HashSet::new();
        let mut destinations = HashSet::new();
        let mut shared_moves = Vec::new();
        let mut seen = HashSet::new();
        if let Some(plan) = recipe {
            for step in &plan.steps {
                let paths = match step {
                    Step::Rename(p) | Step::WriteFrom(p)
                        if folded.created.contains(&p.to)
                            && changes.get(&p.to).and_then(|f| f.new)
                                != changes.get(&p.from).and_then(|f| f.old) =>
                    {
                        continue;
                    }
                    Step::Rename(p) | Step::WriteFrom(p) => p,
                    Step::Move(t) => {
                        if t.replaced == 0
                            && !peer_moves.contains(t)
                            && let Some(peers) = accepted.get(&t.paths.to)
                            && let Some(source) = changes.get(&t.paths.from)
                        {
                            let input = drafts.get(&t.paths.from).map_or(source.old, |f| f.new);
                            for peer in peers {
                                if peer.intermediate.is_none() && peer.matches(self, t, input)? {
                                    peer_moves.insert(t.clone());
                                    break;
                                }
                            }
                        }
                        if let Some(input) = &t.original {
                            destinations.insert(input.to.clone());
                        }
                        &t.paths
                    }
                    _ => continue,
                };
                destinations.insert(paths.to.clone());
                for key in [paths.from.clone(), paths.to.clone()] {
                    if !seen.insert(key.clone()) {
                        shared.insert(key);
                    }
                }
            }
            if !peer_moves.is_empty() && snapshot != onto {
                for file in self.diff(snapshot, onto)? {
                    let key = file.path.clone();
                    if !seen.contains(&key) {
                        continue;
                    }
                    let moves: Vec<_> = plan
                        .steps
                        .iter()
                        .filter_map(|step| match step {
                            Step::Move(t) if t.paths.to == key && peer_moves.contains(t) => Some(t),
                            _ => None,
                        })
                        .collect();
                    let Some(dst) = changes.get(&key).filter(|_| !moves.is_empty()) else {
                        matching_batch = false;
                        continue;
                    };
                    shared_moves.push((dst.clone(), file.new, moves));
                }
            }
            let mut local = Transfers::default();
            let transfers = target.map_or_else(
                || {
                    local.record(plan);
                    &local
                },
                |t| t.transfers,
            );
            for step in &plan.steps {
                if let Step::Move(t) = step
                    && !matching_batch
                    && transfers.paths.contains_key(&t.paths.to)
                    && let Some(source) = changes.get(&t.paths.from)
                    && let current = snapshots.entry_at(onto, &source.path)?
                    && current != source.old
                    && self.removes_lines(
                        drafts
                            .get(&t.paths.from)
                            .map_or(source.old, |file| file.new),
                        source.old,
                        current,
                        t,
                        None,
                    )?
                {
                    let prior = drafts.get(&t.paths.to).map_or_else(
                        || changes.get(&t.paths.to).and_then(|file| file.old),
                        |file| file.new,
                    );
                    for to in transfers.onward(&t.paths.to) {
                        if let Some(file) = changes.get(&to)
                            && file.new.is_some()
                            && (file.new != prior
                                || transfers.renamed.get(&t.paths.to) != Some(&to))
                        {
                            let mut paths = t.paths.clone();
                            paths.to = to;
                            removals.push((paths, None, file.path.clone(), false));
                        }
                    }
                }
            }
        }
        let restored: HashMap<_, _> = if drafts.values().any(|d| d.old.is_none()) {
            FileOrigins::exchanges(changes.values(), std::iter::empty())
                .into_iter()
                .map(|(from, to)| (to, from))
                .collect()
        } else {
            HashMap::new()
        };
        let renamed_sources: HashMap<_, _> = pending
            .iter()
            .filter_map(|(to, from)| {
                let file = changes.get(to)?;
                file.new.map(|_| (from.clone(), file.path.clone()))
            })
            .collect();
        let mut concurrent = Vec::new();
        let mut disputed = Vec::new();
        let mut original_edits = None;
        let mut unchanged_sources = HashMap::new();
        let mut hidden_renames = HashMap::new();
        let mut refilled = Vec::new();
        let mut dirs = HashSet::new();
        let mut check_renames = |path: &RepoPath| {
            dirs.insert(path.ancestors().nth(1).unwrap_or_default());
        };
        let resolved = if target.is_none() {
            folded.resolved_renames(&changes, &seen)
        } else {
            Vec::new()
        };
        let mut complete = !converging
            && target.is_none()
            && (recipe.is_some() || !resolved.is_empty())
            && disputed_paths.is_empty();
        let mut installed_renames = HashSet::new();
        let mut originals_by_move = folded.written.iter().copied();
        for step in recipe.into_iter().flat_map(|p| &p.steps).chain(&resolved) {
            let (paths, transfer) = match step {
                Step::WriteFrom(p) | Step::Rename(p) if folded.created.contains(&p.to) => {
                    complete = false;
                    continue;
                }
                Step::WriteFrom(p) | Step::Rename(p) if chains.contains(&p.from) => continue,
                Step::Rename(paths) => (paths, None),
                Step::WriteFrom(paths)
                    if changes.get(&paths.from).is_some_and(|c| c.new.is_none()) =>
                {
                    (paths, None)
                }
                Step::Move(t) => (&t.paths, Some(t)),
                Step::Write(_) | Step::Delete(_) | Step::DeleteLines(_) | Step::WriteFrom(_) => {
                    continue;
                }
                Step::Resolve(_) => return fallback(),
            };
            let inserted = transfer.and_then(|_| originals_by_move.next().flatten());
            if let Some(t) = transfer
                && !matching_batch
            {
                let input = t.original.as_ref().unwrap_or(paths).to.clone();
                let old = if drafts.contains_key(&input) || input == paths.to {
                    pending.get(&paths.to).cloned().unwrap_or(input.clone())
                } else {
                    input.clone()
                };
                let old = if drafts
                    .get(&old)
                    .or_else(|| changes.get(&old))
                    .is_none_or(|d| d.old.is_none())
                {
                    restored.get(&paths.to).cloned().unwrap_or(old)
                } else {
                    old
                };
                if (old != paths.to || drafts.contains_key(&input))
                    && let peer = self.peer_files(target, &mut peer_changes, base, onto)?
                    && let Some(file) = peer.get(&old)
                {
                    let mut prior = file.clone();
                    if prior.new.is_none()
                        && let Some((_, new)) =
                            TransferHistory::renamed(&history.origins, &old, peer)
                    {
                        prior.new = new.new;
                    }
                    let initial = drafts.get(&input).map_or(prior.old, |d| d.new);
                    let output = FileChange {
                        new: changes.get(&paths.to).map_or(prior.old, |f| f.new),
                        ..prior.clone()
                    };
                    prior.old = initial;
                    let from = t.original.as_ref().unwrap_or(paths).from.clone();
                    let source = drafts.get(&from).map_or_else(
                        || changes.get(&from).and_then(|file| file.old),
                        |file| file.new,
                    );
                    if output.restored_lines(self, initial, prior.new, (source, inserted), t)?
                        == Restoration::Disputed
                        || t.replaced > 0 && !prior.keeps_replacement(self, t)?
                    {
                        disputed_paths.push(prior.path);
                    }
                }
            }
            let refilled_source =
                if let (Some(t), Some(TargetReplay { transfers, .. })) = (transfer, target) {
                    let from = t.original.as_ref().unwrap_or(paths).from.clone();
                    transfers.incoming.contains(&from)
                        || matches!(drafts.get(&from), Some(input) if input.may_refill(self, t)?)
                } else {
                    false
                };
            let mut change = |key| {
                if shared.contains(key) {
                    complete = false;
                    changes.get(key).cloned()
                } else {
                    changes.remove(key)
                }
            };
            let destination = change(&paths.to);
            let Some(mut destination) = destination.or_else(|| {
                transfer.and_then(|_| drafts.get(&paths.to).map(FileChange::unchanged))
            }) else {
                if let Some(t) = transfer {
                    let peer = self.peer_files(target, &mut peer_changes, base, onto)?;
                    let mut movement = t.clone();
                    if snapshot != revision.snapshot && t.replaced == 0 {
                        let touched =
                            self.indexed_changes(&mut original_edits, base, revision.snapshot)?;
                        if let Some(dst) = touched.get(&paths.to) {
                            let input = drafts.get(&paths.from).map_or_else(
                                || touched.get(&paths.from).and_then(|src| src.old),
                                |src| src.new,
                            );
                            let Some(span) =
                                FileChange::replacement_gap(self, [dst.old, dst.new], input, t)?
                            else {
                                complete = false;
                                continue;
                            };
                            movement.before = span.end as u64 + 1;
                            movement.replaced = span.len() as u64;
                        }
                    }
                    let t = &movement;
                    if let Some(dst) = peer.get(&paths.to) {
                        let mut file = dst.clone();
                        if file.new.is_none()
                            && history.replacement_conflicts.is_empty()
                            && let Some((to, other)) =
                                TransferHistory::renamed(&history.origins, &paths.to, peer)
                            && !accepted.contains_key(&to)
                        {
                            file.new = other.new;
                            hidden_renames.insert(paths.to.clone(), other.path.clone());
                        }
                        if !file.keeps_replacement(self, t)? {
                            disputed_paths.push(dst.path.clone());
                        }
                    }
                    if !matching_batch
                        && !peer_moves.contains(t)
                        && let Some(src) = peer.get(&paths.from)
                        && let new = src.new.or_else(|| {
                            let (to, file) =
                                TransferHistory::renamed(&history.origins, &paths.from, peer)?;
                            file.new.filter(|_| pending.get(&to) == Some(&paths.from))
                        })
                        && self.removes_lines(
                            drafts.get(&paths.from).map_or(src.old, |file| file.new),
                            src.old,
                            new,
                            t,
                            None,
                        )?
                    {
                        disputed_paths.push(src.path.clone());
                    }
                    for other in accepted.get(&paths.to).into_iter().flatten() {
                        if other.competes(self, t, onto)? {
                            disputed_paths.push(other.source.path.clone());
                            break;
                        }
                    }
                }
                if transfer.is_none()
                    && let Some(source) = changes.get(&paths.from)
                    && source.new.is_none()
                    && snapshots.entry_at(onto, &source.path)?.is_none()
                {
                    disputed.push(Conflicted {
                        path: source.path.clone(),
                        written: None,
                        hunks: Vec::new(),
                    });
                }
                complete = false;
                continue;
            };
            let dest = snapshots.entry_at(onto, &destination.path)?;
            let source = change(&paths.from);
            if converging
                && transfer.is_some()
                && !history.origins.is_empty()
                && !accepted.contains_key(&paths.to)
            {
                let peer = self.indexed_changes(&mut peer_changes, base, onto)?;
                let untouched = |key| {
                    peer.get(&key).is_none_or(|file| {
                        file.new.is_none()
                            && TransferHistory::renamed(&history.origins, &key, peer)
                                .is_some_and(|(_, renamed)| renamed.new == file.old)
                    })
                };
                if untouched(paths.from.clone()) && untouched(paths.to.clone()) {
                    continue;
                }
            }
            if let Some(t) = transfer
                && let Some(input) = &t.original
                && recipe.is_some_and(|p| p.input == base)
            {
                let peer = self.indexed_changes(&mut peer_changes, base, onto)?;
                let common = |old, new| {
                    let file = peer.get(&old)?;
                    file.old.filter(|_| {
                        file.new.is_none()
                            && pending.get(&new) == Some(&old)
                            && history.origins.get(&new) == Some(&old)
                    })
                };
                let mut movement = t.clone();
                if let Some(path) = renamed_sources.get(&input.from)
                    && common(input.from.clone(), path.clone()).is_some()
                    && snapshots.entry_at(onto, path)? == snapshots.entry_at(snapshot, path)?
                {
                    movement.paths.from = path.clone();
                }
                let from = common(input.from.clone(), movement.paths.from.clone());
                let to = common(input.to.clone(), paths.to.clone());
                if destination.old.is_none() && dest == to {
                    destination.old = to;
                }
                if dest == destination.new
                    && let Some(src) = &source
                    && snapshots.entry_at(onto, &src.path)? == src.new
                    && let Some([other]) = accepted.get(&paths.to).map(Vec::as_slice)
                    && other.matches_rename(&movement, [from, to], [src.old, destination.old])
                {
                    complete = false;
                    continue;
                }
            }
            if destination.old == destination.new && dest.is_none() {
                check_renames(&destination.path);
            }
            if transfer.is_some()
                && paths.from != paths.to
                && (refilled_source || destinations.contains(&paths.from))
                && dest != destination.old
                && !matching_batch
            {
                refilled.push((destination.clone(), dest));
            }
            let Some(source) = source else {
                if let Some(t) = transfer
                    && dest != destination.new
                {
                    unchanged_sources
                        .entry(paths.from.clone())
                        .or_insert_with(Vec::new)
                        .push((t, destination.path));
                }
                complete = false;
                continue;
            };
            let mut current = snapshots.entry_at(onto, &source.path)?;
            if transfer.is_none()
                && source.new.is_none()
                && current.is_none()
                && destination.old.is_none()
                && history.origins.get(&paths.to) == Some(&paths.from)
                && dest.is_some()
                && (dest == source.old || destination.new == source.old)
            {
                complete = false;
                continue;
            }
            let mut common = target
                .filter(|_| snapshot == onto)
                .and_then(|_| history.origins.get(&paths.from).cloned());
            if transfer.is_some()
                && current.is_none()
                && source.new.is_none()
                && let Some(path) = renamed_sources.get(&paths.from)
                && let name = path.clone()
                && history.origins.get(&name) == Some(&paths.from)
            {
                common = Some(name);
                current = snapshots.entry_at(onto, path)?;
            }
            if transfer.is_none()
                && source.new.is_none()
                && current.is_some()
                && dest != destination.old
                && dest == destination.new
            {
                removals.push((paths.clone(), None, destination.path, true));
                complete = false;
                continue;
            }
            let original = drafts.get(&paths.from).map_or(source.old, |file| file.new);
            if let Some(t) = transfer
                && t.replaced > 0
                && !matching_batch
                && !peer_moves.contains(t)
                && current != source.old
                && self.removes_lines(original, source.old, current, t, None)?
            {
                disputed_paths.push(source.path.clone());
            }
            let mut others = if shared.contains(&paths.to) {
                accepted.get(&paths.to).cloned()
            } else {
                accepted.remove(&paths.to)
            }
            .unwrap_or_default();
            let recorded = !others.is_empty();
            if let Some(t) = transfer {
                if (dest == destination.old || t.replaced > 0) && !matching_batch {
                    for other in &others {
                        if other.competes(self, t, onto)? {
                            disputed_paths.push(destination.path.clone());
                            complete = false;
                            break;
                        }
                    }
                }
                if let [other] = &others[..]
                    && current == source.new
                    && original == source.old
                    && original == other.source.new
                    && let Some(peer) = &other.destination
                    && t.before != other.transfer.before
                    && let Some(local) = destination.base_insertion(
                        self,
                        drafts
                            .get(&paths.to)
                            .map_or(destination.old, |file| file.new),
                        t,
                    )?
                    && let Some(remote) =
                        destination.base_insertion(self, peer.new, &other.transfer)?
                    && local == remote
                    && destination.shares_insertion(self, &source, dest, &local)?
                {
                    complete = false;
                    continue;
                }
                for i in (0..others.len()).rev() {
                    let other = &others[i];
                    if common == Some(other.transfer.paths.from.clone())
                        && original.is_some()
                        && original == other.source.new
                        && other
                            .destination
                            .as_ref()
                            .is_some_and(|dst| dst.new == destination.old)
                    {
                        let mut renamed = t.clone();
                        renamed.paths.from = other.transfer.paths.from.clone();
                        if other.transfer == renamed {
                            others.swap_remove(i);
                            continue;
                        }
                    }
                    if other.matches(self, t, original)? {
                        let tree = self.base_snapshot(other.base)?;
                        let same_inputs = target.is_some()
                            && original == other.source.new
                            && other.destination.as_ref().is_some_and(|file| {
                                file.new
                                    == drafts
                                        .get(&paths.to)
                                        .map_or(destination.old, |input| input.new)
                            });
                        if same_inputs
                            || other.base == revision.base
                            || (snapshots.entry_at(tree, &source.path)? == source.old
                                && snapshots.entry_at(tree, &destination.path)? == destination.old)
                        {
                            others.swap_remove(i);
                        }
                    }
                }
            }
            if matching_batch
                && current == source.new
                && (dest == destination.new
                    || shared_moves
                        .iter()
                        .any(|(file, _, _)| file.path == destination.path))
            {
                complete = false;
                continue;
            }
            if let Some(t) = transfer
                && recorded
                && others.is_empty()
                && dest != destination.new
                && (original == source.old || t.replaced == 0 && peer_moves.contains(t))
                && (current == source.new
                    || t.replaced == 0
                        && self.removes_lines(original, source.old, current, t, None)?)
                && destination.shares_insertion(
                    self,
                    &FileChange {
                        old: original,
                        ..source.clone()
                    },
                    dest,
                    t,
                )?
            {
                complete = false;
                continue;
            }
            let replaced = if let Some(t) = transfer {
                current != source.old
                    && if dest == destination.new && recorded {
                        !others.is_empty()
                    } else {
                        destination.replaces_lines(
                            self,
                            &source,
                            [paths.from.clone(), paths.to.clone()].map(|key| drafts.get(&key)),
                            t,
                        )? || t.replaced == 0
                            && dest != destination.old
                            && FileChange::drops_copy(
                                self,
                                [destination.old, destination.new, dest],
                                original,
                                t,
                            )?
                    }
            } else {
                false
            };
            let independent = if let Some(t) = transfer {
                t.replaced > 0
                    && inserted.is_some_and(|saved| saved.rewritten)
                    && current == source.old
                    && others.is_empty()
                    && FileChange {
                        new: dest,
                        ..destination.clone()
                    }
                    .keeps_replacement(self, t)?
            } else {
                false
            };
            if let Some(t) = transfer
                && !independent
                && (current != source.new || !others.is_empty())
                && (dest != destination.old
                    || drafts.contains_key(&paths.to)
                        && (current != source.old || !others.is_empty()))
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
                        Some((&source, &destination, originals.get(&paths.from).copied())),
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
                    if let Some(t) = transfer
                        && Some(target) != destination.new
                    {
                        merge.transplanted.insert(t.clone());
                    }
                    if transfer.is_none()
                        && !shared.contains(&paths.from)
                        && !shared.contains(&paths.to)
                    {
                        installed_renames.insert(paths.from.clone());
                    }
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
        let replay_pending = complete;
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
        if target.is_none()
            && !result.conflicts.is_empty()
            && (!pending.is_empty() || !history.origins.is_empty())
        {
            self.shared_renames(
                &mut result,
                [base, snapshot, onto],
                &pending,
                &history.origins,
                |key| replay_pending || installed_renames.contains(&key),
            )?;
        }
        for (dst, peer, moves) in shared_moves {
            if !result.share_insertions(&mut snapshots, &dst, peer, &moves)? {
                disputed_paths.push(dst.path);
            }
        }
        result.renamed.extend(hidden_renames);
        result
            .absorbed
            .extend(pending.iter().filter_map(|(to, from)| {
                (history.origins.get(to) == Some(from)).then_some(to.clone())
            }));
        if !unchanged_sources.is_empty() {
            for change in self.diff(base, onto)? {
                let key = change.path.clone();
                if let Some(moves) = unchanged_sources.remove(&key) {
                    if change.new.is_none() {
                        check_renames(&change.path);
                    }
                    let input = drafts.get(&key).map_or(change.old, |file| file.new);
                    for (t, to) in moves {
                        if self.removes_lines(input, change.old, change.new, t, None)? {
                            removals.push((t.paths.clone(), None, to, false));
                        }
                    }
                }
            }
        }
        let mut recorded = RecordedRenames::new(Some(base), onto, Some(&history.origins));
        for dir in dirs {
            let mut read = |tree| -> Result<Tree, StoreError> {
                match snapshots.entry_at(tree, &dir)?.and_then(TreeEntry::subtree) {
                    Some(id) => self.get(id),
                    None => Ok(Tree::default()),
                }
            };
            let (old, target, pending) = (read(base)?, read(onto)?, read(snapshot)?);
            for (from, to, _, blob) in Self::exact_renames(&old, &target, &pending, PartialEq::eq) {
                let key = dir.join(from);
                let path = dir.join(to);
                if recorded.allows(self, &key, &path, blob)? {
                    result.renamed.insert(key, path);
                }
            }
        }
        if removals.is_empty()
            && refilled.is_empty()
            && concurrent.is_empty()
            && disputed.is_empty()
            && disputed_paths.is_empty()
        {
            return Ok(result);
        }
        snapshots.include(&result.objects)?;
        disputed.extend(snapshots.path_conflicts(result.tree, disputed_paths)?);
        for (destination, peer) in refilled {
            if !result.keeps_insertion(&mut snapshots, &destination, peer)? {
                disputed.push(Conflicted {
                    written: snapshots
                        .entry_at(result.tree, &destination.path)?
                        .map(|e| e.id),
                    path: destination.path,
                    hunks: Vec::new(),
                });
            }
        }
        for (transfer, source, mut destination, mut others) in concurrent {
            if let Some(to) = result.renamed.get(&transfer.paths.to) {
                destination.path.clone_from(to);
                if let Some(moved) = accepted.remove(to) {
                    others.extend(moved);
                }
            }
            let path = result
                .renamed
                .get(&transfer.paths.from)
                .unwrap_or(&source.path);
            let inputs = [transfer.paths.from.clone(), transfer.paths.to.clone()]
                .map(|key| drafts.get(&key));
            let merging_targets = target.is_some();
            let current = match snapshots.entry_at(onto, path)? {
                None if merging_targets && source.old.is_none() => {
                    inputs[0].and_then(|draft| draft.new)
                }
                entry => entry,
            };
            let target = snapshots.entry_at(onto, &destination.path)?;
            let remaining = renamed_sources.get(&transfer.paths.from).unwrap_or(path);
            let file = snapshots.entry_at(result.tree, remaining)?;
            let missing = remaining != path || file.is_none() || file == current;
            if file == current && others.is_empty() {
                continue;
            }
            let overlap = RecordedMove::overlaps(
                &others,
                (&history.versions, base),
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
            let disputed_move = if overlap || file == current {
                overlap
            } else if merging_targets
                && current.is_none()
                && source.old.is_none()
                && target != destination.old
                && transfer
                    .original
                    .as_ref()
                    .is_some_and(|p| p.from != transfer.paths.from)
            {
                !result.keeps_insertion(&mut snapshots, &destination, target)?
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
                    [current, file, target],
                )?
            };
            if disputed_move {
                let path = if missing { &destination.path } else { path };
                disputed.push(Conflicted {
                    path: path.clone(),
                    written: snapshots.entry_at(result.tree, path)?.map(|e| e.id),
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
