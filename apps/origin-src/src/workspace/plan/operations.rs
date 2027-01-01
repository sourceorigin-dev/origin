//! Replayable edits against an explicit input tree.

use std::collections::BTreeSet;
use std::ops::Range;

use anyhow::{Context, Result, ensure};
use origin_shared::landing::LineRange;
use origin_shared::object::work::{Paths, Span, Transfer};
use origin_shared::{Digest, EncodedObject, EntryKind, RepoPath, TreeEntry, TreeId};
use serde::{Deserialize, Serialize};

use super::{Moves, Snapshots, WorkingCopy, Workspace};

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
        if rebasing {
            let mut touched = BTreeSet::new();
            for op in &plan.operations {
                let (source, destination) = op.paths();
                for path in std::iter::once(source).chain(destination) {
                    ensure!(
                        touched.insert(path),
                        "a rebased plan can touch each file once"
                    );
                }
            }
        }
        let mut tree = copy.files;
        let mut moves = Moves::default();
        for op in &plan.operations {
            let (source, destination) = op.paths();
            let before_edit = tree;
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
            let step: Moves = match op {
                Operation::Replace { range, text, .. } => {
                    ensure!(
                        previous.is_none_or(|original| original == bytes),
                        "changed replacement input"
                    );
                    let span = Operation::span(&bytes, *range)?;
                    tree = self.splice(tree, source, entry, &bytes, span, text.as_bytes())?;
                    let start = range.start - 1;
                    moves = self.store.follow_edit(
                        [copy.files, before_edit, tree],
                        &moves,
                        source,
                        start..start + range.count,
                    )?;
                    continue;
                }
                Operation::Rename { to, .. } => {
                    ensure!(target.is_none(), "destination already exists");
                    tree = self.set_file(tree, source, None)?;
                    tree = self.set_file(tree, to, Some(entry))?;
                    paths(to).into()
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
                    let count = u64::try_from(Self::offsets(&bytes[span.clone()]).len() - 1)?;
                    tree = self.splice(tree, to, dest, &content, gap, &bytes[span.clone()])?;
                    tree = self.splice(tree, source, entry, &bytes, span, &[])?;
                    let [source, output] = [range.start, *before]
                        .map(|start| u64::try_from(start).map(|start| Span { start, count }));
                    Transfer {
                        paths: paths(to),
                        source: source?,
                        output: output?,
                    }
                    .into()
                }
            };
            moves = self
                .store
                .follow_moves([copy.files, before_edit, tree], &moves, &step)?;
        }
        ensure!(tree != copy.files, "unchanged plan");
        let encoded = serde_json::to_vec(plan)?;
        let id = Digest::of(&encoded);
        self.write_durably(
            self.store.root().join("operations").join(id.to_hex()),
            &encoded,
        )?;
        self.commit_edit(copy, tree, id, moves)?;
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
    ) -> Result<TreeId> {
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
        self.set_file(tree, path, Some(entry))
    }
}
