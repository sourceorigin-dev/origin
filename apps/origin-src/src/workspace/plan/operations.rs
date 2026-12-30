//! Replayable edits against an explicit input tree.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use anyhow::{Context, Result, ensure};
use origin_shared::landing::LineRange;
use origin_shared::object::work::{Paths, Step, Transfer, Write};
use origin_shared::{Digest, EncodedObject, EntryKind, RepoPath, TreeEntry, TreeId};
use serde::{Deserialize, Serialize};

use super::{FileChange, Snapshots, WorkingCopy, Workspace};

/// A sequence of edits to a recorded snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationPlan {
    /// Tree id returned by `origin operations`.
    pub base: TreeId,
    /// Operations in execution order.
    pub operations: Vec<Operation>,
}

/// One edit in a plan. Line numbers start at one. A zero count in
/// `Replace` inserts text before the starting line.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    /// Insert, delete or replace whole lines.
    Replace {
        /// File to edit.
        path: RepoPath,
        /// Lines to replace.
        range: LineRange,
        /// UTF-8 text without NUL. Empty text deletes the range. Nonempty
        /// text must end in a newline unless the range ends at EOF.
        text: String,
    },
    /// Move whole lines between files.
    Move {
        /// Source file.
        from: RepoPath,
        /// Lines to move.
        range: LineRange,
        /// Destination file, created if absent.
        to: RepoPath,
        /// Insert before this line. Append one past the last line of an
        /// empty or newline-terminated file.
        before: usize,
    },
    /// Move a regular file to a vacant path and keep its executable bit.
    Rename {
        /// Source file.
        from: RepoPath,
        /// Destination path.
        to: RepoPath,
    },
}

impl Operation {
    fn paths(&self) -> (&RepoPath, Option<&RepoPath>) {
        match self {
            Self::Replace { path, .. } => (path, None),
            Self::Rename { from, to } | Self::Move { from, to, .. } => (from, Some(to)),
        }
    }

    fn span(bytes: &[u8], range: LineRange) -> Result<Range<usize>> {
        ensure!(!bytes.contains(&0), "binary input");
        let offsets = Workspace::offsets(bytes);
        let start = range
            .start
            .checked_sub(1)
            .context("line numbers start at one")?;
        let end = start.checked_add(range.count).context("range overflow")?;
        ensure!(end < offsets.len(), "range outside file");
        Ok(offsets[start]..offsets[end])
    }

    fn transplant(base: &[u8], now: &[u8], range: LineRange) -> Result<Range<usize>> {
        let span = Self::span(base, range)?;
        let (prefix, suffix) = (&base[..span.start], &base[span.end..]);
        let moved = now
            .strip_prefix(prefix)
            .and_then(|tail| tail.strip_suffix(suffix))
            .context("edits outside the move")?;
        ensure!(
            !moved.is_empty()
                && !moved.contains(&0)
                && (suffix.is_empty() || moved.ends_with(b"\n")),
            "move overlaps a deletion or partial line"
        );
        Ok(span.start..span.start + moved.len())
    }
}

/// A consumed input range and its insertion gap if it traveled.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct LineOrigin {
    from: RepoPath,
    start: u64,
    count: u64,
    before: Option<u64>,
    replaced: u64,
    edited_after_move: bool,
}

/// A replacement may cover several input ranges or change their length.
#[derive(Clone)]
struct Lines {
    count: u64,
    resized: bool,
    origins: Vec<LineOrigin>,
}

impl Lines {
    fn mark_edited(&mut self) {
        for origin in &mut self.origins {
            origin.edited_after_move = origin.before.is_some();
        }
    }

    /// Split exact ranges in step with the output. For a resized edit,
    /// either surviving part still depends on the whole input.
    fn split_off(&mut self, left: u64) -> Self {
        let mut right = self.clone();
        right.count -= left;
        if let ([a], [b]) = (self.origins.as_mut_slice(), right.origins.as_mut_slice())
            && !self.resized
        {
            a.count = left;
            b.start += left;
            b.count = right.count;
        }
        self.count = left;
        right
    }
}

/// Track only the prefix touched by a batch. The remaining lines still
/// come from the input file, starting at `next`.
struct BatchFile {
    input: Option<RepoPath>,
    next: u64,
    runs: Vec<Lines>,
}

impl BatchFile {
    fn new(input: Option<RepoPath>) -> Self {
        Self {
            input,
            next: 1,
            runs: Vec::new(),
        }
    }

    /// Split before a one-based line and return the index of the right run.
    fn split(&mut self, before: u64) -> usize {
        let mut left = before - 1;
        for (i, run) in self.runs.iter_mut().enumerate() {
            if left == 0 {
                return i;
            }
            if left < run.count {
                let right = run.split_off(left);
                self.runs.insert(i + 1, right);
                return i + 1;
            }
            left -= run.count;
        }
        if left > 0
            && let Some(from) = self.input.clone()
        {
            self.runs.push(Lines {
                count: left,
                resized: false,
                origins: vec![LineOrigin {
                    from,
                    start: self.next,
                    count: left,
                    before: None,
                    replaced: 0,
                    edited_after_move: false,
                }],
            });
            self.next += left;
        }
        self.runs.len()
    }

    fn take(&mut self, start: u64, count: u64) -> Vec<Lines> {
        let first = self.split(start);
        let end = self.split(start + count);
        self.runs.drain(first..end).collect()
    }

    fn edit(&mut self, range: LineRange, before: &[u8], after: &[u8]) -> Result<()> {
        if range.count > 1 && self.reorder(range, before, after) {
            return Ok(());
        }
        let edits = FileChange::replacement_edits(before, after);
        let mut shifted = Vec::new();
        if edits.len() > 1 && edits.iter().any(|[_, new]| !new.is_empty()) {
            for [old, _] in edits.iter().filter(|[old, _]| !old.is_empty()) {
                let first = self.split(u64::try_from(range.start + old.start)?);
                let end = self.split(u64::try_from(range.start + old.end)?);
                shifted.extend_from_slice(&self.runs[first..end]);
            }
        }
        for [old, new] in edits.into_iter().rev() {
            self.replace(
                u64::try_from(range.start + old.start)?,
                u64::try_from(old.len())?,
                u64::try_from(new.len())?,
                &shifted,
            );
        }
        Ok(())
    }

    /// Reorder the original runs, leaving new lines without an origin.
    fn reorder(&mut self, range: LineRange, before: &[u8], after: &[u8]) -> bool {
        let Some(order) = FileChange::line_order(before, after) else {
            return false;
        };
        let start = range.start as u64;
        let count = range.count;
        let mut input = Vec::with_capacity(count);
        for mut run in self.take(start, count as u64) {
            while run.count > 1 {
                let rest = run.split_off(1);
                input.push(run);
                run = rest;
            }
            input.push(run);
        }
        let mut unmatched = Lines {
            count: 1,
            resized: true,
            origins: Vec::new(),
        };
        let placed: BTreeSet<_> = order.iter().flatten().map(|&(i, _)| i).collect();
        let mut alternatives = BTreeMap::<_, Vec<_>>::new();
        let lines: Vec<_> = FileChange::lines(before)
            .map(<[u8]>::trim_ascii_start)
            .collect();
        for (i, run) in input.iter().enumerate() {
            if !placed.contains(&i) {
                unmatched.origins.extend_from_slice(&run.origins);
                alternatives
                    .entry(lines[i])
                    .or_default()
                    .extend_from_slice(&run.origins);
            }
        }
        for i in placed {
            if alternatives.contains_key(lines[i]) {
                unmatched.origins.extend_from_slice(&input[i].origins);
            }
        }
        unmatched.mark_edited();
        let first = self.split(start);
        self.runs.splice(
            first..first,
            order.into_iter().map(|i| match i {
                Some((i, edited)) => {
                    let mut line = input[i].clone();
                    if edited {
                        line.mark_edited();
                    } else if let Some(others) = alternatives.get(lines[i]) {
                        line.origins.extend_from_slice(others);
                        line.resized = true;
                    }
                    line
                }
                None => unmatched.clone(),
            }),
        );
        true
    }

    /// Preserve the source of an edit made before a move. An edit made
    /// after a move keeps that move in dispute until the text leaves.
    fn replace(&mut self, start: u64, count: u64, lines: u64, shifted: &[Lines]) {
        let mut runs = self.take(start, count);
        if lines == 0 {
            return;
        }
        let i = self.split(start);
        runs.extend_from_slice(shifted);
        for run in &mut runs {
            run.mark_edited();
        }
        if lines != count || count > 1 || !shifted.is_empty() {
            let origins = runs
                .into_iter()
                .flat_map(|run| run.origins)
                .collect::<BTreeSet<_>>();
            runs = vec![Lines {
                count: lines,
                resized: true,
                origins: origins.into_iter().collect(),
            }];
        }
        self.runs.splice(i..i, runs);
    }

    fn gap(&self, i: usize) -> u64 {
        self.runs[i..]
            .iter()
            .flat_map(|run| &run.origins)
            .map(|origin| origin.before.unwrap_or(origin.start))
            .next()
            .unwrap_or(self.next)
    }

    /// Retain the gap in the input even when other edits shift the output.
    fn insert(&mut self, before: u64, mut runs: Vec<Lines>) {
        let i = self.split(before);
        let gap = self.gap(i);
        let mut left = self.runs[..i]
            .iter()
            .flat_map(|run| &run.origins)
            .filter(|origin| origin.before.is_none())
            .map(|origin| origin.start + origin.count)
            .next_back()
            .unwrap_or(1);
        for run in &mut runs {
            run.origins.retain(|origin| !origin.edited_after_move);
            for origin in &mut run.origins {
                if Some(origin.from.clone()) == self.input
                    && left <= origin.start
                    && origin.start + origin.count <= gap
                {
                    origin.before = None;
                    left = origin.start + origin.count;
                } else {
                    origin.before = Some(gap);
                }
            }
        }
        self.runs.splice(i..i, runs);
    }

    /// Locate moved runs between the input lines that still surround them
    /// after every edit in the batch. Count matching lines as replacements.
    fn replacements(&mut self, before: &[u8], after: &[u8]) -> Result<()> {
        let positions = FileChange::fixed_lines(after, before);
        let gaps = FileChange::fixed_gaps(&positions);
        let mut start = 0;
        for run in &mut self.runs {
            let end = start + usize::try_from(run.count)?;
            ensure!(
                start < end && end <= positions.len(),
                "invalid batch line range"
            );
            let mut matched = positions[start..end].iter().copied().flatten();
            let placement = if let Some(first) = matched.next() {
                let last = matched.next_back().unwrap_or(first);
                Some((last as u64 + 2, (last - first + 1) as u64))
            } else {
                gaps[start].map(|gap| (gap, 0))
            };
            if let Some((gap, replaced)) = placement {
                for origin in &mut run.origins {
                    if origin.before.is_some() {
                        origin.before = Some(gap);
                        origin.replaced = replaced;
                    }
                }
            }
            start = end;
        }
        Ok(())
    }

    fn transfers(self, to: RepoPath) -> impl Iterator<Item = Transfer> {
        let mut seen = BTreeSet::new();
        self.runs
            .into_iter()
            .flat_map(|run| run.origins)
            .filter_map(move |origin| {
                let before = origin.before?;
                if !seen.insert(origin.clone()) {
                    return None;
                }
                let from = origin.from;
                Some(Transfer {
                    paths: Paths {
                        from: from.clone(),
                        to: to.clone(),
                    },
                    original: self
                        .input
                        .as_ref()
                        .filter(|input| *input != &to)
                        .map(|to| Paths {
                            from,
                            to: to.clone(),
                        }),
                    start: origin.start,
                    count: origin.count,
                    before,
                    replaced: origin.replaced,
                })
            })
    }
}

impl Workspace {
    /// Records pending edits and returns an empty plan for the resulting snapshot.
    ///
    /// # Errors
    ///
    /// Fails if the workspace is behind or its draft cannot be saved.
    pub fn operations(&mut self) -> Result<OperationPlan> {
        Ok(OperationPlan {
            base: self.refresh()?.files,
            operations: Vec::new(),
        })
    }

    /// Applies a JSON file or a saved plan by digest. Returns the plan digest.
    /// Pass `rebase` to carry concurrent edits as described in [`Self::apply`].
    ///
    /// # Errors
    ///
    /// Fails if the plan cannot be read, decoded or applied by [`Self::apply`].
    pub fn apply_operations(&mut self, source: &str, rebase: bool) -> Result<Digest> {
        let bytes = Self::read_plan(&self.store.root().join("operations"), source)?;
        self.apply(&serde_json::from_slice(&bytes)?, rebase)
    }

    fn accepts_base(&self, copy: &WorkingCopy, base: TreeId) -> Result<bool> {
        if base == copy.revision.snapshot || base == self.base_tree(copy.revision.base)? {
            return Ok(true);
        }
        let mut seen = BTreeSet::new();
        let mut pending = copy.revision.predecessors.clone();
        while let Some(id) = pending.pop() {
            if seen.insert(id) {
                let prior = self.store.get(id)?;
                if prior.snapshot == base {
                    self.need(&[origin_shared::RecordId::Revision(id)])?;
                    return Ok(true);
                }
                pending.extend(prior.predecessors);
            }
        }
        Ok(false)
    }

    /// Applies the edits in order, saves the plan, records a revision and returns
    /// the digest. With `rebase`, a plan based on this revision, a predecessor
    /// or the base can carry concurrent edits in moves and renames.
    ///
    /// # Errors
    ///
    /// Fails on stale inputs, invalid operations, unresolved conflicts or a
    /// failure to read, check out or record the revision. Also fails if the
    /// plan leaves the tree unchanged or cannot be saved.
    pub fn apply(&mut self, plan: &OperationPlan, rebase: bool) -> Result<Digest> {
        let copy = self.snapshot_for_edit()?;
        let copy = self.following(copy)?;
        ensure!(
            copy.conflicts.is_empty(),
            "resolve conflicts before applying operations"
        );
        let rebasing = plan.base != copy.files;
        ensure!(
            !rebasing || rebase && self.accepts_base(&copy, plan.base)?,
            "stale plan base"
        );
        let mut touched = BTreeSet::new();
        let mut repeated = BTreeSet::new();
        for op in &plan.operations {
            let (source, destination) = op.paths();
            for path in std::iter::once(source).chain(destination) {
                if !touched.insert(path) {
                    repeated.insert(path);
                }
            }
        }
        ensure!(
            !rebasing || repeated.is_empty(),
            "a rebased plan can touch each file once"
        );
        let mut tree = copy.files;
        let mut steps = Vec::with_capacity(plan.operations.len());
        let mut files = BTreeMap::<RepoPath, BatchFile>::new();
        let mut origins = BTreeMap::new();
        for op in &plan.operations {
            let (source, destination) = op.paths();
            let batch =
                repeated.contains(source) || destination.is_some_and(|p| repeated.contains(p));
            let (entry, bytes) = Self::editable(&self.store, tree, source)?;
            let previous = if rebasing {
                let (old, original) = Self::editable(&self.store, plan.base, source)?;
                ensure!(old.kind == entry.kind, "source kind changed");
                Some(original)
            } else {
                None
            };
            let mut snapshots = Snapshots::new(&self.store);
            let mut target = None;
            if let Some(to) = destination {
                ensure!(
                    source != to && !to.starts_with(source) && !source.starts_with(to),
                    "overlapping source and destination"
                );
                ensure!(
                    self.store.read_access().is_none_or(|a| a.reads(to)),
                    "cannot read {to}"
                );
                target = snapshots.entry_at(tree, to)?;
                ensure!(
                    !rebasing || snapshots.entry_at(plan.base, to)? == target,
                    "changed or repeated destination"
                );
            }
            let paths = |to: &RepoPath| Paths {
                from: source.clone(),
                to: to.clone(),
            };
            match op {
                Operation::Replace { range, text, .. } => {
                    ensure!(
                        previous.is_none_or(|original| original == bytes),
                        "changed replacement input"
                    );
                    let span = Operation::span(&bytes, *range)?;
                    let (result, entry) =
                        self.splice(tree, source, entry, &bytes, span.clone(), text.as_bytes())?;
                    tree = result;
                    let key = source.clone();
                    if batch && bytes[span.clone()] != *text.as_bytes() {
                        let file = files
                            .entry(key.clone())
                            .or_insert_with(|| BatchFile::new(Some(key)));
                        file.edit(*range, &bytes[span.clone()], text.as_bytes())?;
                    } else if !batch && text.is_empty() {
                        steps.push(Step::DeleteLines(Write { path: key, entry }));
                    } else if repeated.is_empty() {
                        steps.push(Step::Write(Write { path: key, entry }));
                    }
                }
                Operation::Rename { to, .. } => {
                    ensure!(target.is_none(), "destination already exists");
                    let paths = paths(to);
                    if batch {
                        let file = files
                            .remove(&paths.from)
                            .unwrap_or_else(|| BatchFile::new(Some(paths.from.clone())));
                        origins.remove(&paths.from);
                        if let Some(input) = &file.input {
                            origins.insert(paths.to.clone(), input.clone());
                        }
                        files.insert(paths.to, file);
                    } else {
                        steps.push(Step::Rename(paths));
                    }
                    tree = self.set_file(tree, source, None)?;
                    tree = self.set_file(tree, to, Some(entry))?;
                }
                Operation::Move {
                    range, to, before, ..
                } => {
                    ensure!(range.count > 0, "empty move");
                    let span = Operation::transplant(
                        previous.as_deref().unwrap_or(&bytes),
                        &bytes,
                        *range,
                    )?;
                    let (dest, content) = if target.is_some() {
                        Self::editable(&self.store, tree, to)?
                    } else {
                        (
                            TreeEntry {
                                kind: EntryKind::File,
                                ..entry
                            },
                            Vec::new(),
                        )
                    };
                    let gap = Operation::span(
                        &content,
                        LineRange {
                            start: *before,
                            count: 0,
                        },
                    )?;
                    let movement = Transfer {
                        original: None,
                        paths: paths(to),
                        start: u64::try_from(range.start)?,
                        count: u64::try_from(
                            bytes[span.clone()].split_inclusive(|&b| b == b'\n').count(),
                        )?,
                        before: u64::try_from(*before)?,
                        replaced: 0,
                    };
                    if batch {
                        let Paths { from, to } = movement.paths;
                        let runs = files
                            .entry(from.clone())
                            .or_insert_with(|| BatchFile::new(Some(from)))
                            .take(movement.start, movement.count);
                        files
                            .entry(to.clone())
                            .or_insert_with(|| BatchFile::new(target.is_some().then_some(to)))
                            .insert(movement.before, runs);
                    } else {
                        steps.push(Step::Move(movement));
                    }
                    (tree, _) = self.splice(tree, to, dest, &content, gap, &bytes[span.clone()])?;
                    (tree, _) = self.splice(tree, source, entry, &bytes, span, &[])?;
                }
            }
        }
        ensure!(tree != copy.files, "unchanged plan");
        let encoded = serde_json::to_vec(plan)?;
        let id = Digest::of(&encoded);
        self.write_durably(
            self.store.root().join("operations").join(id.to_hex()),
            &encoded,
        )?;
        if !repeated.is_empty() {
            for (destination, mut file) in files {
                if let Some(input) = &file.input
                    && file
                        .runs
                        .iter()
                        .any(|r| r.origins.iter().any(|o| o.before.is_some()))
                {
                    let (_, before) = Self::editable(&self.store, copy.files, input)?;
                    let (_, after) = Self::editable(&self.store, tree, &destination)?;
                    file.replacements(&before, &after)?;
                }
                steps.extend(file.transfers(destination).map(Step::Move));
            }
            let mut transferred = BTreeSet::new();
            for step in &steps {
                if let Step::Rename(p) | Step::Move(Transfer { paths: p, .. }) = step {
                    transferred.extend([&p.from, &p.to]);
                } else if let Step::DeleteLines(key) = step {
                    transferred.insert(&key.path);
                }
            }
            let mut writes = self.writes(&self.store.diff(copy.files, tree)?, &origins, false)?;
            writes.retain(|step| !matches!(step, Step::Write(Write {path,..}) | Step::Delete(path) if transferred.contains(path)));
            steps.extend(writes);
        }
        self.commit_edit(copy, tree, id, steps)?;
        Ok(id)
    }

    fn splice(
        &self,
        tree: TreeId,
        path: &RepoPath,
        mut entry: TreeEntry,
        bytes: &[u8],
        span: Range<usize>,
        replacement: &[u8],
    ) -> Result<(TreeId, TreeEntry)> {
        ensure!(
            !replacement.contains(&0)
                && (replacement.is_empty()
                    || ((span.start == 0 || bytes[span.start - 1] == b'\n')
                        && (span.end == bytes.len() || replacement.ends_with(b"\n")))),
            "partial line or NUL in replacement"
        );
        let blob =
            EncodedObject::blob(&[&bytes[..span.start], replacement, &bytes[span.end..]].concat());
        entry.id = blob.id();
        self.store.write_all(&[blob])?;
        Ok((self.set_file(tree, path, Some(entry))?, entry))
    }
}
