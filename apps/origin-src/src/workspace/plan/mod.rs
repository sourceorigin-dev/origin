//! Checked edits and reusable decisions for text conflicts.

mod operations;
mod review;
pub use operations::{Operation, OperationPlan};

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use origin_shared::landing::{ConflictHunk, Projection};
use origin_shared::object::work::{Choice, Paths, Recipe, Step, Work, Write};
use origin_shared::{
    Base, Digest, EncodedObject, EntryKind, EntryName, Record, RecordId, RepoPath, Revision,
    RevisionId, Tree, TreeEntry, TreeId,
};
use serde::{Deserialize, Serialize};

use super::{Conflicts, Index, Why, WorkingCopy, Workspace, WorkspaceError};
use crate::store::Store;
use crate::tree::{FileChange, Snapshots};

/// One choice in a resolution plan. Set `replacement` to select this block.
/// Replacing an outer block can also resolve conflicts nested inside it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    /// File containing the overlap.
    pub path: RepoPath,
    /// The overlap reported by the merge.
    pub id: Digest,
    /// Digest of the provisional text or the entire marked block.
    pub expected: Digest,
    /// Replacement text. An empty string deletes the block. Nonempty text must end
    /// in a newline unless the block ends the file. NUL is invalid.
    pub replacement: Option<String>,
    /// Original base, local and target text for a structured pull.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<[String; 3]>,
}

struct Edit {
    tree: TreeId,
    steps: Vec<Step>,
    conflicts: Conflicts,
}

impl Workspace {
    fn inputs(&self, path: &RepoPath, project: Projection) -> Result<[(Vec<u8>, Vec<usize>); 3]> {
        self.need(&[
            RecordId::Revision(project.source),
            RecordId::Acceptance(project.target),
        ])?;
        let source = self.store.get(project.source)?;
        let trees = [
            self.base_tree(source.base)?,
            source.snapshot,
            self.store.get(project.target)?.body().state,
        ];
        let mut inputs = [(vec![], vec![]), (vec![], vec![]), (vec![], vec![])];
        for (input, tree) in inputs.iter_mut().zip(trees) {
            let bytes = if Snapshots::new(&self.store).entry_at(tree, path)?.is_some() {
                Self::editable(&self.store, tree, path)?.1
            } else {
                Vec::new()
            };
            let offsets = Self::offsets(&bytes);
            *input = (bytes, offsets);
        }
        Ok(inputs)
    }

    fn location(hunk: &ConflictHunk) -> Result<origin_shared::landing::LineRange> {
        if let Some(project) = hunk.projection {
            return project
                .span
                .context("provisional ranges unavailable, resolve the path explicitly");
        }
        hunk.marked
            .filter(|span| span.count >= 2)
            .context("ambiguous conflict boundaries, repair the tags or resolve the path")
    }

    /// Lists unresolved overlaps with usable ranges and no replacements
    /// selected. Takes the shared collection lock.
    ///
    /// # Errors
    ///
    /// Fails for a stale workspace or unreadable conflict data.
    pub fn decisions(&mut self) -> Result<Vec<Decision>> {
        let mut decisions = Vec::new();
        self.visit_conflicts(|decision, _, _| decisions.push(decision))?;
        Ok(decisions)
    }

    /// Prints unresolved text and lists paths requiring manual resolution.
    /// Takes the shared collection lock.
    ///
    /// # Errors
    ///
    /// Fails for a stale workspace or unreadable conflict data.
    pub fn show_conflicts(&mut self) -> Result<()> {
        let mut shown = std::collections::BTreeSet::new();
        let paths = self.visit_conflicts(|decision, line, bytes| {
            shown.insert(decision.path.clone());
            println!("{}:{line}  conflict {}", decision.path, decision.id.short());
            if let Some(inputs) = decision.inputs {
                for (label, text) in ["Base", "Ours", "Theirs"].into_iter().zip(inputs) {
                    println!("  {label}");
                    Self::show_text(&text);
                }
            } else {
                Self::show_text(&String::from_utf8_lossy(bytes));
            }
        })?;
        if paths.is_empty() {
            println!("No unresolved conflicts.");
        }
        for path in paths {
            if !shown.contains(&path) {
                println!("{path}  inspect the file and run `origin resolve {path}`");
            }
        }
        Ok(())
    }

    fn show_text(text: &str) {
        if text.is_empty() {
            println!("    (empty)");
        }
        for line in text.lines() {
            let text: String = line
                .chars()
                .map(|c| {
                    if c.is_control() && c != '\t' {
                        '�'
                    } else {
                        c
                    }
                })
                .collect();
            println!("    {text}");
        }
    }

    fn visit_conflicts(
        &mut self,
        mut visit: impl FnMut(Decision, usize, &[u8]),
    ) -> Result<Vec<RepoPath>> {
        let copy = self.snapshot()?;
        let copy = self.following(copy)?;
        for (path, hunks) in copy.conflicts.hunks() {
            if hunks
                .iter()
                .any(|h| h.projection.is_some_and(|p| p.span.is_none()))
            {
                eprintln!(
                    "provisional ranges unavailable, inspect the file and run `origin resolve {path}`"
                );
                continue;
            }
            let (_, bytes) = Self::editable(&self.store, copy.files, path)?;
            let offsets = Self::offsets(&bytes);
            let mut cached = None;
            for hunk in hunks {
                let span = match Self::location(hunk) {
                    Ok(span) => span,
                    Err(error) => {
                        eprintln!("{path}  {error}");
                        continue;
                    }
                };
                let range = Self::block(&offsets, span)?;
                let inputs = if let Some(p) = hunk.projection {
                    if !matches!(&cached, Some((source,target,_)) if (*source,*target)==(p.source,p.target))
                    {
                        cached = Some((p.source, p.target, self.inputs(path, p)?));
                    }
                    let mut parts = [String::new(), String::new(), String::new()];
                    for ((part, (data, positions)), span) in parts
                        .iter_mut()
                        .zip(&cached.as_ref().context("missing inputs")?.2)
                        .zip([hunk.base, hunk.ours, hunk.theirs])
                    {
                        str::from_utf8(&data[Self::block(positions, span)?])?.clone_into(part);
                    }
                    Some(parts)
                } else {
                    None
                };
                let decision = Decision {
                    path: path.clone(),
                    id: hunk.id,
                    expected: Digest::of(&bytes[range.clone()]),
                    replacement: None,
                    inputs,
                };
                visit(decision, span.start, &bytes[range]);
            }
        }
        Ok(copy.conflicts.paths())
    }

    fn offsets(bytes: &[u8]) -> Vec<usize> {
        let mut offsets = vec![0];
        let mut end = 0;
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            end += line.len();
            offsets.push(end);
        }
        offsets
    }

    fn block(
        offsets: &[usize],
        span: origin_shared::landing::LineRange,
    ) -> Result<std::ops::Range<usize>> {
        let start = span
            .start
            .checked_sub(1)
            .context("invalid conflict start")?;
        let end = start
            .checked_add(span.count)
            .context("invalid conflict end")?;
        ensure!(end < offsets.len(), "conflict outside file");
        Ok(offsets[start]..offsets[end])
    }

    /// Combines revisions named by revision or change id into one workspace
    /// revision. Returns the digest of the sorted, distinct revision ids.
    /// Takes the shared collection lock and the push lock when publishing.
    ///
    /// # Errors
    ///
    /// Fails if read access is limited, the workspace is behind or conflicted,
    /// a revision is missing or unresolved, a base differs from the working
    /// tree, the edits conflict or change nothing, or a read, write or
    /// checkout fails.
    pub fn combine(&mut self, sources: &[String]) -> Result<Digest> {
        let copy = self.snapshot_for_edit()?;
        let mut copy = self.following(copy)?;
        ensure!(
            copy.conflicts.is_empty(),
            "resolve conflicts before combining"
        );
        let mut ids = sources
            .iter()
            .map(|name| copy.find_revision(name))
            .collect::<Result<Vec<_>, _>>()?;
        ids.sort_unstable();
        ids.dedup();
        let mut trees = Vec::with_capacity(ids.len());
        let mut transfers = BTreeMap::new();
        let mut destinations = BTreeSet::new();
        let mut origins = BTreeMap::new();
        self.need(
            &ids.iter()
                .copied()
                .map(RecordId::Revision)
                .collect::<Vec<_>>(),
        )?;
        let incompatible = |id: RevisionId| {
            anyhow::anyhow!(
                "cannot combine {id} without losing intermediate edits. Land this revision separately"
            )
        };
        for &id in &ids {
            let revision = self.store.get(id)?;
            ensure!(
                self.base_tree(revision.base)? == copy.files,
                "revision {id} has a different base"
            );
            ensure!(
                self.conflicts(&mut copy.index, id, &revision)?.is_empty(),
                "unresolved conflicts in {id}"
            );
            trees.push(revision.snapshot);
            let revision = self
                .replay_replacements(id, &revision, None)?
                .ok_or_else(|| incompatible(id))?;
            if let Work::Plan(recipe) = &revision.work {
                let mut originals = BTreeMap::new();
                let mut predecessor = None;
                if recipe.input != copy.files {
                    let Some((parent, prior)) = self.store.plan_input(&revision, recipe)? else {
                        if recipe
                            .steps
                            .iter()
                            .any(|step| matches!(step, Step::Move(_)))
                        {
                            return Err(incompatible(id));
                        }
                        continue;
                    };
                    self.need(&[RecordId::Revision(parent), prior.base.into()])?;
                    originals = self.store.edited_sources(&prior, &revision, recipe)?;
                    predecessor = Some(prior.work);
                }
                let draft = self.store.transfer_inputs(copy.files, recipe)?;
                let mut renamed_sources = BTreeMap::new();
                if let Some(Work::Plan(previous)) = predecessor
                    && previous.input == copy.files
                {
                    let sources: BTreeSet<_> = recipe
                        .steps
                        .iter()
                        .filter_map(|s| match s {
                            Step::Move(t) => Some(t.paths.from.clone()),
                            _ => None,
                        })
                        .collect();
                    for step in previous.steps {
                        if let Step::Rename(p) | Step::WriteFrom(p) = &step
                            && sources.contains(&p.to)
                            && draft.get(&p.from).is_some_and(|f| f.new.is_none())
                            && draft.get(&p.to).is_some_and(|f| f.old.is_none())
                        {
                            renamed_sources.insert(p.to.clone(), step);
                        }
                    }
                }
                let plan_renames: BTreeMap<_, _> = recipe
                    .steps
                    .iter()
                    .filter_map(|step| match step {
                        Step::Rename(p) | Step::WriteFrom(p) => {
                            Some((p.to.clone(), p.from.clone()))
                        }
                        _ => None,
                    })
                    .collect();
                for step in recipe.steps.iter().chain(renamed_sources.values()) {
                    let paths = match step {
                        Step::Move(t) => {
                            destinations.insert(t.original.as_ref().unwrap_or(&t.paths).to.clone());
                            &t.paths
                        }
                        Step::Rename(p) | Step::WriteFrom(p) => p,
                        _ => continue,
                    };
                    let mut inputs =
                        [paths.from.clone(), paths.to.clone()].map(|key| draft.get(&key).cloned());
                    let (step, from, movement) = if let Step::Move(t) = step {
                        let mut t = t.clone();
                        if let Some(src) = &inputs[0] {
                            if let Some(Step::Rename(p) | Step::WriteFrom(p)) =
                                renamed_sources.get(&paths.from)
                            {
                                t.paths.from = p.from.clone();
                            }
                            if let Some(file) = draft.get(&t.paths.from)
                                && file.map_to_base(&self.store, src.new, &mut t, true)?
                            {
                                inputs[0] = None;
                            }
                        }
                        let input = t.original.as_ref().unwrap_or(&t.paths).to.clone();
                        let renamed_to = plan_renames
                            .get(&t.paths.to)
                            .cloned()
                            .filter(|to| t.replaced > 0 || &input == to);
                        if t.replaced > 0
                            && let Some(to) = &renamed_to
                        {
                            if let Some(dst) = draft.get(to) {
                                let contents = draft.get(&input).and_then(|f| f.new);
                                ensure!(
                                    dst.map_to_base(&self.store, contents, &mut t, false)?,
                                    incompatible(id)
                                );
                            }
                            inputs[1] = None;
                        } else if let Some(dst) = &inputs[1]
                            && dst.map_to_base(&self.store, dst.new, &mut t, false)?
                        {
                            inputs[1] = None;
                        }
                        t.original = renamed_to.map(|to| Paths {
                            from: t.paths.from.clone(),
                            to,
                        });
                        let movement = (t.start, t.count, t.paths.to.clone(), t.before);
                        let from = t.paths.from.clone();
                        (Step::Move(t), from, Some(movement))
                    } else {
                        if matches!(step, Step::WriteFrom(_)) {
                            origins.insert(paths.to.clone(), paths.from.clone());
                        }
                        if renamed_sources.get(&paths.to) == Some(step) {
                            inputs = [None, None];
                        }
                        (Step::Rename(paths.clone()), paths.from.clone(), None)
                    };
                    let (prev, prior, sources) = transfers
                        .entry((from, movement))
                        .or_insert_with(|| (step.clone(), inputs.clone(), BTreeMap::new()));
                    ensure!(
                        prev == &step && prior == &inputs,
                        "competing transfers in {id}"
                    );
                    sources.insert(id, originals.get(&paths.from).copied());
                }
            }
        }
        let mut incoming = BTreeMap::new();
        let mut endpoints = BTreeMap::new();
        let mut renamed = BTreeMap::new();
        for (step, _, sources) in transfers.values() {
            let paths = match step {
                Step::Rename(p) => {
                    destinations.insert(p.to.clone());
                    renamed.insert(p.to.clone(), sources);
                    p
                }
                Step::Move(t) => {
                    incoming
                        .entry(t.paths.to.clone())
                        .or_insert_with(Vec::new)
                        .push(t);
                    destinations.insert(t.paths.to.clone());
                    &t.paths
                }
                _ => continue,
            };
            for key in [paths.from.clone(), paths.to.clone()] {
                if let Some(other) = endpoints.insert(key, sources)
                    && let Some(id) = other
                        .keys()
                        .find(|id| !sources.contains_key(*id))
                        .or_else(|| sources.keys().find(|id| !other.contains_key(*id)))
                {
                    anyhow::bail!("competing transfers in batch at revision {id}");
                }
            }
        }
        let mut merge = self
            .store
            .compose(copy.files, &trees)?
            .context("cannot combine revisions, check access and overlapping paths")?;
        for (i, &id) in ids.iter().enumerate() {
            let peers = trees[..i].iter().chain(&trees[i + 1..]).copied();
            self.store
                .reconcile_writes(copy.files, &self.store.get(id)?, peers, &mut merge)?;
            ensure!(
                merge.conflicts.is_empty(),
                "competing transfer and edit in {id}"
            );
        }
        ensure!(merge.tree != copy.files, "unchanged plan");
        if !transfers.is_empty() {
            let mut snapshots = Snapshots::new(&self.store);
            snapshots.include(&merge.objects)?;
            let mut edits = BTreeMap::new();
            for (&id, &tree) in ids.iter().zip(&trees) {
                for change in self.store.diff(copy.files, tree)? {
                    let key = change.path.clone();
                    let replaced = change.new.is_some()
                        && matches!(transfers.get(&(key.clone(), None)), Some((Step::Rename(_), _, sources)) if !sources.contains_key(&id));
                    ensure!(
                        !replaced
                            && renamed
                                .get(&key)
                                .is_none_or(|sources| sources.contains_key(&id)),
                        "competing transfers at {} in {id}",
                        change.path
                    );
                    if endpoints.contains_key(&key) {
                        edits.insert((id, key), change);
                    }
                }
            }

            for (step, inputs, sources) in transfers.values() {
                let Step::Move(t) = step else { continue };
                let mut pending = sources.keys().map(|&id| {
                    [t.paths.from.clone(), t.paths.to.clone()].map(|key| edits.get(&(id, key)))
                });
                let Some(first) = pending.next() else {
                    continue;
                };
                let [src, dst] = first;
                for [other, peer] in pending {
                    ensure!(src == other, "competing transfers after rebase");
                    if dst != peer {
                        if t.replaced > 0
                            && let Some(file) = dst.or(peer)
                            && (dst.is_none() || peer.is_none())
                            && file.keeps_replacement(&self.store, t)?
                        {
                            continue;
                        }
                        let (Some(a), Some(b)) = (dst, peer) else {
                            anyhow::bail!("competing transfers after rebase");
                        };
                        if let Some(moves) = incoming.remove(&t.paths.to) {
                            ensure!(
                                merge.share_insertions(&mut snapshots, a, b.new, &moves)?,
                                "competing transfers after rebase"
                            );
                        }
                    }
                }
                let Some(dst) = dst
                    .cloned()
                    .or_else(|| inputs[1].as_ref().map(FileChange::unchanged))
                else {
                    for &id in ids.iter().filter(|id| !sources.contains_key(*id)) {
                        if let Some(peer) = edits.get(&(id, t.paths.to.clone())) {
                            ensure!(
                                peer.keeps_replacement(&self.store, t)?,
                                "competing move and edit at {}",
                                peer.path
                            );
                        }
                    }
                    continue;
                };
                if t.paths.from != t.paths.to && destinations.contains(&t.paths.from) {
                    for id in ids.iter().filter(|id| !sources.contains_key(*id)) {
                        if let Some(peer) = edits.get(&(*id, t.paths.to.clone())) {
                            ensure!(
                                merge.keeps_insertion(&mut snapshots, &dst, peer.new)?,
                                "competing move and insertion at {}",
                                dst.path
                            );
                        }
                    }
                }
                let Some(src) = src else { continue };
                let remaining = if let Some((Step::Rename(p), _, _)) =
                    transfers.get(&(t.paths.from.clone(), None))
                {
                    sources
                        .keys()
                        .find_map(|&id| edits.get(&(id, p.to.clone())))
                } else {
                    None
                };
                let from = snapshots.entry_at(merge.tree, &remaining.unwrap_or(src).path)?;
                let target = if inputs[1].is_none() {
                    dst.old
                } else if dst.old == dst.new {
                    snapshots.entry_at(merge.tree, &dst.path)?
                } else {
                    ids.iter()
                        .filter_map(|&id| edits.get(&(id, t.paths.to.clone())))
                        .find(|edit| edit.new != dst.new)
                        .map_or(dst.old, |edit| edit.new)
                };
                for (&id, &tree) in ids.iter().zip(&trees) {
                    let edit = edits.get(&(id, t.paths.to.clone()));
                    if sources.contains_key(&id) || (inputs[1].is_none() && edit.is_none()) {
                        continue;
                    }
                    let current = edits
                        .get(&(id, t.paths.from.clone()))
                        .map_or(src.old, |c| c.new);
                    if current != from {
                        let destination = edit
                            .filter(|_| dst.old != dst.new)
                            .map_or(target, |c| c.new);
                        ensure!(
                            !merge.move_needs_review(
                                &mut snapshots,
                                t,
                                inputs.each_ref().map(Option::as_ref),
                                [src, &dst],
                                [copy.files, tree],
                                [current, from, destination],
                            )?,
                            "competing move and insertion at {}",
                            dst.path
                        );
                    }
                }
            }
            for ((id, key), change) in &edits {
                for (_, (step, [source, destination], sources)) in transfers
                    .range((key.clone(), None)..)
                    .take_while(|((from, _), _)| from == key)
                {
                    if sources.contains_key(id) {
                        continue;
                    }
                    let (removed, changed_source) = match step {
                        Step::Move(t) => {
                            let Some(&mover) = sources.keys().next() else {
                                continue;
                            };
                            let dst = edits
                                .get(&(mover, t.paths.to.clone()))
                                .cloned()
                                .or_else(|| destination.as_ref().map(FileChange::unchanged));
                            let src = edits.get(&(mover, key.clone()));
                            let mut removed = false;
                            for &original in sources.values() {
                                removed = self.store.removes_lines(
                                    source.as_ref().map_or(change.old, |c| c.new),
                                    change.old,
                                    change.new,
                                    t,
                                    src.zip(dst.as_ref()).map(|(src, dst)| (src, dst, original)),
                                )?;
                                if removed {
                                    break;
                                }
                            }
                            (removed, src.is_some())
                        }
                        _ => (true, true),
                    };
                    ensure!(
                        !removed
                            && (!changed_source
                                || source.is_some()
                                || snapshots.entry_at(merge.tree, &change.path)? != change.new),
                        "competing transfer and deletion at {}",
                        change.path
                    );
                }
            }
        }
        let mut moves = Vec::new();
        for (step, inputs, sources) in transfers.into_values() {
            if inputs.iter().any(Option::is_some) {
                if matches!(step, Step::Move(_))
                    && let Some(&id) = sources.keys().next()
                {
                    return Err(incompatible(id));
                }
                continue;
            }
            if !matches!(&step, Step::Rename(p) if origins.contains_key(&p.to)) {
                moves.push(step);
            }
        }
        self.store.write_all(&merge.objects)?;
        let changes = self.store.diff(copy.files, merge.tree)?;
        let mut steps = self.writes(&changes, &origins, false)?;
        steps.extend(moves);
        let claimed: HashMap<_, _> = steps
            .iter()
            .filter_map(|step| match step {
                Step::Rename(p) | Step::WriteFrom(p) => Some((p.from.clone(), p.to.clone())),
                _ => None,
            })
            .collect();
        let mut removed = HashMap::new();
        let mut reserved = HashSet::new();
        for file in &changes {
            let Some(entry) = file.old else { continue };
            if let Some(to) = claimed.get(&file.path) {
                reserved.insert(to);
            } else if file.new.is_none() {
                removed
                    .entry(entry)
                    .or_insert_with(Vec::new)
                    .push(&file.path);
            }
        }
        let copies: Vec<_> = changes
            .iter()
            .filter_map(|file| Some((file, removed.get(&file.new?)?)))
            .filter(|(file, _)| !reserved.contains(&file.path))
            .collect();
        for (&id, &tree) in ids.iter().zip(&trees) {
            let mut snapshots = Snapshots::new(&self.store);
            for &(file, paths) in &copies {
                if snapshots.entry_at(tree, &file.path)? != file.new {
                    continue;
                }
                for path in paths {
                    if snapshots.entry_at(tree, path)?.is_some() {
                        return Err(incompatible(id));
                    }
                }
            }
        }
        let digest = Digest::of(&serde_json::to_vec(&ids)?);
        self.commit_edit(copy, merge.tree, digest, steps)?;
        Ok(digest)
    }

    /// Compare exchanges with both sides of a pull and the intervening saves.
    /// Stop at the last move or clean pull touching any name in the chain.
    /// Keep later exchanges and transfers to names outside the conflict.
    fn exclude_resolving_moves(
        &self,
        copy: &mut WorkingCopy,
        changes: &[FileChange],
        origins: &mut BTreeMap<RepoPath, RepoPath>,
    ) -> Result<(), WorkspaceError> {
        enum Compare {
            RestoredFiles,
            SavedRotation,
            SavedExchange,
        }

        let mut groups: Vec<_> =
            FileChange::rename_groups(origins.iter().map(|(to, from)| (from.clone(), to.clone())))
                .map(|(_, group)| group)
                .collect();
        let moved: BTreeSet<_> = groups.iter().flatten().cloned().collect();
        let edits: BTreeMap<_, _> = changes
            .iter()
            .map(|file| (file.path.clone(), file))
            .filter(|(key, _)| moved.contains(key))
            .collect();
        let mut prior = copy.revision.clone();
        let mut id = copy.id;
        let mut saves = Vec::new();

        while let [parent_id] = prior.predecessors[..] {
            if groups.is_empty() {
                break;
            }
            let parent: Revision = self.store.get(parent_id)?;
            if parent.change != prior.change {
                break;
            }
            let revision_id = std::mem::replace(&mut id, parent_id);
            let current = std::mem::replace(&mut prior, parent);
            if prior.base == current.base {
                if let Work::Plan(plan) = &current.work
                    && plan.input == prior.snapshot
                {
                    let renamed: BTreeSet<_> = plan
                        .steps
                        .iter()
                        .filter_map(|step| match step {
                            Step::Rename(p) | Step::WriteFrom(p) => {
                                Some([p.from.clone(), p.to.clone()])
                            }
                            _ => None,
                        })
                        .flatten()
                        .collect();
                    groups.retain(|group| !group.iter().any(|key| renamed.contains(key)));
                }
                saves.push((revision_id, current.snapshot));
                continue;
            }
            let carried: BTreeSet<_> = self
                .conflicts(&mut copy.index, parent_id, &prior)?
                .paths()
                .into_iter()
                .collect();
            let paths = self
                .conflicts(&mut copy.index, revision_id, &current)?
                .paths();
            let mut conflicts: BTreeSet<_> = paths.into_iter().collect();
            let mut snapshots = Snapshots::new(&self.store);
            let mut pulled = BTreeSet::new();
            if prior.snapshot != current.snapshot {
                self.need(&[
                    RecordId::Revision(parent_id),
                    RecordId::Revision(revision_id),
                ])?;
                for (key, file) in &edits {
                    if snapshots.entry_at(current.snapshot, &file.path)?
                        != snapshots.entry_at(prior.snapshot, &file.path)?
                    {
                        pulled.insert(key);
                    }
                }
            }
            let mut pending = BTreeMap::new();
            for group in &groups {
                let disputed = group.iter().any(|key| conflicts.contains(key));
                for key in group {
                    if disputed && pulled.contains(key) {
                        conflicts.insert(key.clone());
                    }
                    if let Some(from) = origins.get(key) {
                        pending.insert(key.clone(), from.clone());
                    }
                }
            }
            let relevant = |to: &RepoPath, from: &RepoPath| {
                conflicts.contains(to)
                    && conflicts.contains(from)
                    && (!carried.contains(to) || !carried.contains(from))
            };
            if !saves.is_empty() && pending.iter().any(|(to, from)| relevant(to, from)) {
                self.need(&[current.base.into(), RecordId::Revision(parent_id)])?;
                let target = self.store.base_snapshot(current.base)?;
                self.need(&[prior.base.into()])?;
                let before = self.store.base_snapshot(prior.base)?;
                let mut files = BTreeMap::new();
                for path in &conflicts {
                    let change = FileChange {
                        old: snapshots.entry_at(target, path)?,
                        new: snapshots.entry_at(
                            if carried.contains(path) {
                                before
                            } else {
                                prior.snapshot
                            },
                            path,
                        )?,
                        path: path.clone(),
                    };
                    files.insert(path.clone(), change);
                }
                let rotations =
                    FileChange::manual_renames(files.values().filter(|f| f.old != f.new));
                let edges = pending
                    .iter()
                    .chain(&rotations)
                    .filter(|(to, from)| relevant(to, from))
                    .map(|(to, from)| (from.clone(), to.clone()));
                let mut excluded = BTreeSet::new();
                'group: for (_, group) in FileChange::rename_groups(edges) {
                    if !group.iter().any(|key| pending.contains_key(key))
                        || !group.iter().any(|key| rotations.contains_key(key))
                    {
                        continue;
                    }
                    let mut versions = HashSet::new();
                    for key in &group {
                        let file = &files[key];
                        let pulled = snapshots.entry_at(current.snapshot, &file.path)?;
                        versions.extend([file.old, file.new, pulled].into_iter().flatten());
                    }
                    let mut exchanged = group.iter().filter_map(|key| edits.get(key)?.old);
                    let edited = exchanged.clone().any(|entry| !versions.contains(&entry));
                    let authored = edited && exchanged.all(|entry| !versions.contains(&entry));
                    let refilling = group
                        .iter()
                        .any(|key| pending.contains_key(key) && edits[key].old.is_none());
                    let mut side = |tree, compare| -> Result<_, WorkspaceError> {
                        let mut draft = true;
                        let mut landed = true;
                        let mut matched = 0;
                        for key in &group {
                            let file = &files[key];
                            let entry = snapshots.entry_at(tree, &file.path)?;
                            if matches!(compare, Compare::RestoredFiles) {
                                if refilling && entry.is_none() {
                                    continue;
                                }
                            } else if entry.is_some_and(|e| !versions.contains(&e)) {
                                continue;
                            } else if matches!(compare, Compare::SavedExchange)
                                && !edits.contains_key(key)
                            {
                                let pulled = snapshots.entry_at(current.snapshot, &file.path)?;
                                if entry.is_none() || edited && entry != pulled {
                                    continue;
                                }
                            }
                            matched += usize::from(entry.is_some());
                            draft &= entry == file.new;
                            landed &= entry == file.old;
                        }
                        let required = match compare {
                            Compare::SavedExchange if authored => 0,
                            Compare::SavedExchange if edited && tree == copy.revision.snapshot => 1,
                            _ => 2,
                        };
                        if matched < required {
                            return Ok((false, false));
                        }
                        Ok((draft, landed))
                    };
                    let (draft, landed) = side(copy.files, Compare::RestoredFiles)?;
                    for &(revision, tree) in &saves {
                        self.need(&[RecordId::Revision(revision)])?;
                        let compare = if draft || landed {
                            Compare::SavedRotation
                        } else {
                            Compare::SavedExchange
                        };
                        let (was_draft, was_landed) = side(tree, compare)?;
                        if was_draft || was_landed {
                            let candidate = self.store.get(revision)?;
                            let open = self.conflicts(&mut copy.index, revision, &candidate)?;
                            if open.paths().iter().any(|path| group.contains(path)) {
                                continue;
                            }
                            if !draft && !landed || draft && was_draft || landed && was_landed {
                                continue 'group;
                            }
                            break;
                        }
                    }
                    excluded.extend(group);
                }
                origins.retain(|to, from| {
                    !pending.contains_key(to) || !excluded.contains(to) || !excluded.contains(from)
                });
            }
            let clean = |key: &RepoPath| pulled.contains(key) && !conflicts.contains(key);
            groups.retain(|group| {
                !group
                    .iter()
                    .any(|to| clean(to) || pending.get(to).is_some_and(|from| relevant(to, from)))
            });
        }
        Ok(())
    }

    /// Read the saves needed to replay, combine or extend a draft.
    pub(super) fn replay_replacements<'a>(
        &self,
        id: RevisionId,
        revision: &'a Revision,
        changes: Option<&[FileChange]>,
    ) -> Result<Option<std::borrow::Cow<'a, Revision>>, WorkspaceError> {
        let base = self.store.base_snapshot(revision.base)?;
        self.store.replay_replacements(
            (id, revision),
            changes,
            |id| {
                if let Some(remote) = self.remote()? {
                    self.sync(remote).need_record(id)?;
                }
                Ok(())
            },
            self.replay_files([revision.snapshot, base]),
        )
    }

    /// Keep transfers across manual edits. Replay destination edits against
    /// the original move so that a later save can relocate or remove it.
    pub(super) fn snapshot_work(&self, copy: &mut WorkingCopy) -> Result<Work, WorkspaceError> {
        if self
            .store
            .read_access()
            .is_some_and(|access| !access.reads_all())
        {
            return Ok(Work::Snapshot);
        }
        let input = copy.revision.snapshot;
        let changes = self.store.diff(input, copy.files)?;
        let conflicts: BTreeSet<_> = copy.conflicts.paths().into_iter().collect();
        let mut origins = FileChange::manual_renames(
            changes
                .iter()
                .filter(|file| !conflicts.contains(&file.path)),
        );
        if !origins.is_empty() {
            self.exclude_resolving_moves(copy, &changes, &mut origins)?;
        }
        let record = || -> Result<_, WorkspaceError> {
            Ok(Work::Plan(Box::new(Recipe {
                input,
                digest: Recipe::snapshot_digest(copy.files),
                steps: self.writes(&changes, &origins, true)?,
            })))
        };
        if !origins.is_empty() {
            return record();
        }
        let Some(std::borrow::Cow::Borrowed(revision)) =
            self.replay_replacements(copy.id, &copy.revision, Some(&changes))?
        else {
            return record();
        };
        let Work::Plan(plan) = &revision.work else {
            return Ok(Work::Snapshot);
        };
        if !plan.has_transfers() {
            return Ok(Work::Snapshot);
        }
        let touched: BTreeSet<_> = changes.iter().map(|file| file.path.clone()).collect();
        let sources: BTreeSet<_> = plan
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::Move(t) => Some(t.paths.from.clone()),
                _ => None,
            })
            .collect();
        let mut snapshots = Snapshots::new(&self.store);
        let mut deleted = BTreeSet::new();
        let mut restored = BTreeSet::new();
        for file in &changes {
            let key = file.path.clone();
            if sources.contains(&key) && snapshots.entry_at(plan.input, &file.path)? == file.new {
                restored.insert(key.clone());
            }
            if file.new.is_none() {
                deleted.insert(key);
            }
        }
        if plan.steps.iter().any(|step| {
            matches!(step, Step::Move(t)
            if touched.contains(&t.paths.to) && !restored.contains(&t.paths.from))
        }) {
            return record();
        }
        let mut updated = plan.clone();
        if plan.digest == Recipe::snapshot_digest(input) {
            updated.digest = Recipe::snapshot_digest(copy.files);
        }
        let mut writes = touched.clone();
        updated.steps.retain_mut(|step| {
            if let Step::Write(Write { path: key, .. })
            | Step::DeleteLines(Write { path: key, .. })
            | Step::Delete(key) = step
            {
                return !touched.contains(key);
            }
            if let Step::Move(t) = step {
                if restored.contains(&t.paths.from) {
                    return false;
                }
                writes.remove(&t.paths.from);
                return true;
            }
            let (Step::Rename(p) | Step::WriteFrom(p)) = step else {
                return false;
            };
            if deleted.contains(&p.to) {
                return false;
            }
            writes.remove(&p.to);
            *step = Step::WriteFrom(p.clone());
            true
        });
        if !updated.has_transfers() {
            return Ok(Work::Snapshot);
        }
        updated.steps.extend(
            changes
                .into_iter()
                .filter(|file| writes.contains(&file.path))
                .map(|file| Step::change(file.path, file.new)),
        );
        Ok(Work::Plan(updated))
    }

    fn writes(
        &self,
        changes: &[FileChange],
        origins: &BTreeMap<RepoPath, RepoPath>,
        manual: bool,
    ) -> Result<Vec<Step>, WorkspaceError> {
        let mut steps = Vec::new();
        for change in changes {
            let path = &change.path;
            if origins.get(path).is_none_or(|from| from == path) {
                steps.push(match change.new {
                    Some(entry) if manual && change.deletes_lines(&self.store)? => {
                        Step::DeleteLines(Write {
                            path: path.clone(),
                            entry,
                        })
                    }
                    entry => Step::change(path.clone(), entry),
                });
            }
        }
        for (to, from) in origins {
            if from != to {
                steps.push(Step::WriteFrom(Paths {
                    from: from.clone(),
                    to: to.clone(),
                }));
            }
        }
        Ok(steps)
    }

    fn recorded_choices(&mut self, source: &str) -> Result<(Digest, Vec<Decision>)> {
        let copy = self.snapshot()?;
        let id = copy.find_revision(source)?;
        let revision = self.store.get(id)?;
        let Work::Plan(recipe) = revision.work else {
            anyhow::bail!("revision has no recorded decisions");
        };
        let mut choices = BTreeMap::new();
        for step in recipe.steps {
            let Step::Resolve(choice) = step else {
                anyhow::bail!("expected a resolution revision");
            };
            ensure!(
                choices.insert(choice.id, choice).is_none(),
                "duplicate decision"
            );
        }
        self.need(&[RecordId::Revision(id)])?;
        let mut selected = Vec::new();
        let mut file = None;
        for mut decision in self.decisions()? {
            let Some(choice) = choices.remove(&decision.id) else {
                continue;
            };
            ensure!(
                choice.path == decision.path && choice.expected == decision.expected,
                "stale conflict {}",
                decision.id
            );
            if file.as_ref().is_none_or(|(path, _)| path != &decision.path) {
                let (_, bytes) = Self::editable(&self.store, revision.snapshot, &decision.path)?;
                file = Some((decision.path.clone(), bytes));
            }
            let start = usize::try_from(choice.offset)?;
            let end = start
                .checked_add(usize::try_from(choice.length)?)
                .context("invalid choice length")?;
            let text = file
                .as_ref()
                .and_then(|(_, bytes)| bytes.get(start..end))
                .context("invalid choice range")?;
            decision.replacement = Some(str::from_utf8(text)?.to_owned());
            selected.push(decision);
        }
        ensure!(choices.is_empty(), "unknown or already resolved conflict");
        Ok((recipe.digest, selected))
    }

    /// Applies decisions from a JSON file, a saved digest or `rev:<revision>`.
    /// Supply every decision in each selected structured file. Returns the
    /// plan id. With `through`, applies the same choices to each descendant up
    /// to the named tip and checks out the resolved revision of the current
    /// change. Takes the shared collection lock and the push lock when publishing.
    ///
    /// # Errors
    ///
    /// Fails if no replacement is selected, the plan changes nothing, or a
    /// choice is invalid, stale, overlapping or duplicated.
    /// Also fails if the plan, files or revision cannot be read or written.
    pub fn apply_decisions(&mut self, source: &str, through: Option<&str>) -> Result<Digest> {
        let plans = self.store.root().join("resolutions");
        let (expected, mut decisions): (_, Vec<Decision>) =
            if let Some(rev) = source.strip_prefix("rev:") {
                let (digest, selected) = self.recorded_choices(rev)?;
                (Some(digest), selected)
            } else {
                (
                    None,
                    serde_json::from_slice(&Self::read_plan(&plans, source)?)?,
                )
            };
        decisions.retain(|d| d.replacement.is_some());
        for decision in &mut decisions {
            decision.inputs = None;
        }
        decisions.sort_by_key(|d| d.id);
        ensure!(!decisions.is_empty(), "no replacements selected");
        let encoded = serde_json::to_vec(&decisions)?;
        let plan = Digest::of(&encoded);
        ensure!(
            expected.is_none_or(|digest| digest == plan),
            "recorded choices do not match their digest"
        );
        let copy = self.snapshot_for_edit()?;
        let mut copy = self.following(copy)?;
        let edit = self.resolve_tree(copy.files, &copy.conflicts, &decisions)?;
        let mut descendants = Vec::new();
        if let Some(tip) = through {
            ensure!(
                copy.files == copy.revision.snapshot,
                "record the draft before resolving a stack"
            );
            let mut id = copy.find_revision(tip)?;
            while id != copy.id {
                let revision = self.store.get(id)?;
                let Base::Revision(parent) = revision.base else {
                    anyhow::bail!("the named stack does not descend from this revision");
                };
                self.need(&[RecordId::Revision(id)])?;
                let conflicts = self.conflicts(&mut copy.index, id, &revision)?;
                let edit = self
                    .resolve_tree(revision.snapshot, &conflicts, &decisions)
                    .with_context(|| format!("cannot reuse choices on {}", id.short()))?;
                descendants.push((id, revision, edit));
                id = parent;
            }
        }
        self.write_durably(plans.join(plan.to_hex()), &encoded)?;
        self.publish_edits(copy, plan, edit, through.map(|_| descendants))?;
        Ok(plan)
    }

    fn resolve_tree(
        &self,
        input: TreeId,
        conflicts: &Conflicts,
        decisions: &[Decision],
    ) -> Result<Edit> {
        let mut steps = Vec::with_capacity(decisions.len());
        let mut pending = BTreeMap::new();
        for decision in decisions {
            ensure!(
                pending.insert(decision.id, decision).is_none(),
                "duplicate conflict id"
            );
        }
        let mut accepted = Vec::new();
        let mut tree = input;
        for (path, hunks) in conflicts.hunks() {
            let mut selected = Vec::new();
            for hunk in hunks {
                if let Some(choice) = pending.remove(&hunk.id) {
                    ensure!(
                        &choice.path == path,
                        "wrong path for conflict {}",
                        choice.id
                    );
                    selected.push((Self::location(hunk)?, choice));
                }
            }
            if selected.is_empty() {
                continue;
            }
            if hunks.iter().any(|h| h.projection.is_some()) {
                ensure!(
                    selected.len() == hunks.len(),
                    "select every structured conflict in {path}"
                );
                accepted.push(path.clone());
            }
            let (mut entry, bytes) = Self::editable(&self.store, tree, path)?;
            let offsets = Self::offsets(&bytes);
            let mut output = Vec::new();
            let mut cursor = 0;
            for (marked, choice) in selected {
                let span = Self::block(&offsets, marked)?;
                ensure!(span.start >= cursor, "overlapping decisions for {path}");
                ensure!(
                    Digest::of(&bytes[span.clone()]) == choice.expected,
                    "stale conflict {}",
                    choice.id
                );
                output.extend_from_slice(&bytes[cursor..span.start]);
                let text = choice
                    .replacement
                    .as_deref()
                    .context("missing replacement")?;
                ensure!(
                    !text.contains('\0')
                        && (text.is_empty() || text.ends_with('\n') || span.end == bytes.len()),
                    "invalid replacement for {}",
                    choice.id
                );
                steps.push(Step::Resolve(Choice {
                    path: path.clone(),
                    id: choice.id,
                    expected: choice.expected,
                    offset: u64::try_from(output.len())?,
                    length: u64::try_from(text.len())?,
                }));
                output.extend_from_slice(text.as_bytes());
                cursor = span.end;
            }
            output.extend_from_slice(&bytes[cursor..]);
            let blob = EncodedObject::blob(&output);
            entry.id = blob.id();
            self.store.write_all(&[blob])?;
            tree = self.set_file(tree, path, Some(entry))?;
        }
        ensure!(pending.is_empty(), "unknown or already resolved conflict");
        ensure!(tree != input || !accepted.is_empty(), "unchanged plan");
        let mut conflicts = conflicts.clone();
        conflicts.resolve(&accepted);
        let conflicts = conflicts.after_edit(&self.store, tree)?;
        Ok(Edit {
            tree,
            steps,
            conflicts,
        })
    }

    fn read_plan(plans: &Path, source: &str) -> Result<Vec<u8>> {
        let saved = source.parse::<Digest>().ok();
        let file = saved.map_or_else(
            || Path::new(source).to_owned(),
            |id| plans.join(id.to_hex()),
        );
        let bytes = fs::read(&file).with_context(|| format!("read {}", file.display()))?;
        ensure!(
            saved.is_none_or(|id| id == Digest::of(&bytes)),
            "damaged plan"
        );
        Ok(bytes)
    }

    fn editable(store: &Store, tree: TreeId, path: &RepoPath) -> Result<(TreeEntry, Vec<u8>)> {
        ensure!(
            store.read_access().is_none_or(|access| access.reads(path)),
            "cannot read {path}"
        );
        let entry = Snapshots::new(store)
            .entry_at(tree, path)?
            .with_context(|| format!("missing {path}"))?;
        ensure!(
            matches!(entry.kind, EntryKind::File | EntryKind::Executable),
            "expected a regular file at {path}"
        );
        let bytes = store
            .try_blob(entry.id)?
            .with_context(|| format!("missing contents for {path}"))?;
        Ok((entry, bytes))
    }

    fn set_file(
        &self,
        tree: TreeId,
        path: &RepoPath,
        mut entry: Option<TreeEntry>,
    ) -> Result<TreeId> {
        ensure!(
            !path.is_root() && self.store.read_access().is_none_or(|a| a.reads(path)),
            "invalid file path {path}"
        );
        let mut current = Some(tree);
        let mut parents = Vec::new();
        let mut parts = path.components().peekable();
        while let Some(name) = parts.next() {
            let directory: Tree = current
                .map(|id| self.store.get(id))
                .transpose()?
                .unwrap_or_default();
            if parts.peek().is_some() {
                current = directory
                    .get(name)
                    .map(|e| e.subtree().context("parent is not a directory"))
                    .transpose()?;
            }
            parents.push((directory, EntryName::new(name)?));
        }
        let mut objects = Vec::new();
        while let Some((mut directory, name)) = parents.pop() {
            if let Some(new) = entry {
                directory.insert(name, new);
            } else {
                directory
                    .remove(name.as_str())
                    .context("missing file to remove")?;
            }
            if directory.is_empty() && !parents.is_empty() {
                entry = None;
            } else {
                let object = directory.encode();
                entry = Some(TreeEntry {
                    kind: EntryKind::Tree,
                    id: object.id(),
                });
                objects.push(object);
            }
        }
        self.store.write_all(&objects)?;
        Ok(entry.context("missing root")?.id.into())
    }

    fn commit_edit(
        &mut self,
        copy: WorkingCopy,
        tree: TreeId,
        plan: Digest,
        steps: Vec<Step>,
    ) -> Result<()> {
        let conflicts = copy.conflicts.clone().after_edit(&self.store, tree)?;
        self.publish_edits(
            copy,
            plan,
            Edit {
                tree,
                steps,
                conflicts,
            },
            None,
        )
    }

    fn publish_edits(
        &mut self,
        copy: WorkingCopy,
        plan: Digest,
        edit: Edit,
        descendants: Option<Vec<(RevisionId, Revision, Edit)>>,
    ) -> Result<()> {
        let mut copy = self.record_snapshot(copy)?;
        let mut layers = Vec::new();
        let lock = descendants
            .as_ref()
            .map(|_| self.store.lock_pushes())
            .transpose()?;
        if lock.is_some() {
            copy.index = Index::open(&self.store)?;
        }
        let mut stack = lock.as_ref().map(|_| &mut copy.index);
        let (id, lower) = self.plan_revision(
            copy.id,
            copy.revision.clone(),
            edit,
            plan,
            &mut layers,
            stack.as_deref_mut(),
        )?;
        let mut parent = id;
        for (old, mut revision, edit) in descendants.unwrap_or_default().into_iter().rev() {
            revision.base = Base::Revision(parent);
            (parent, _) =
                self.plan_revision(old, revision, edit, plan, &mut layers, stack.as_deref_mut())?;
        }
        if lock.is_some() {
            let publish = |ws: &Self| {
                ws.store.write_layers(&layers)?;
                Ok(())
            };
            self.switch_with(&copy, id, &lower, parent, Some(publish), Why::Command)?;
        } else {
            self.switch_to(&copy, id, &lower, &layers, Why::Command)?;
        }
        drop(lock);
        copy.index.add(layers.iter().flatten())?;
        self.flag_divergence(&copy.index, lower.change)?;
        Ok(())
    }

    fn plan_revision(
        &self,
        old: RevisionId,
        revision: Revision,
        edit: Edit,
        plan: Digest,
        layers: &mut Vec<Vec<EncodedObject>>,
        stack: Option<&mut Index>,
    ) -> Result<(RevisionId, Revision)> {
        let mut revision = Revision {
            timestamp: self.store.now(),
            work: Work::Plan(Box::new(Recipe {
                input: revision.snapshot,
                digest: plan,
                steps: edit.steps,
            })),
            predecessors: vec![old],
            snapshot: edit.tree,
            author: self.config.user(),
            ..revision
        };
        if let Some(index) = stack {
            let [head] = index.heads(revision.change)[..] else {
                return Err(WorkspaceError::StackChanged(revision.change).into());
            };
            let current = self.store.get(head)?;
            ensure!(
                self.store.landing(head, &current)?.is_none(),
                WorkspaceError::StackChanged(revision.change)
            );
            if head != old {
                revision.timestamp = current.timestamp;
                ensure!(
                    current == revision && self.conflicts(index, head, &current)? == edit.conflicts,
                    WorkspaceError::StackChanged(revision.change)
                );
                return Ok((head, current));
            }
        }
        let encoded = revision.encode();
        let payload = EncodedObject::attachment(plan.to_hex().as_bytes());
        let statement = origin_shared::Statement {
            timestamp: self.store.now(),
            subject: RecordId::Revision(encoded.id().into()),
            kind: origin_shared::Kind::PLAN,
            verdict: None,
            issuer: self.config.user(),
            inputs: None,
            payload: Some(payload.id().into()),
            supersedes: None,
            promoted_from: None,
        };
        let mut batch = self.revision_layers(vec![payload], &encoded, &edit.conflicts);
        batch[1].push(statement.encode());
        layers.extend(batch);
        Ok((encoded.id().into(), revision))
    }
}
