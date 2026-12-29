//! Summarizes visible tree changes and distinguishes recorded intent from exact matches.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use origin_shared::landing::LineRange;
use origin_shared::object::work::{Recipe, Step, Work};
use origin_shared::{Digest, EntryKind, ObjectId, RecordId, RepoPath, TreeId};
use serde::Serialize;

use super::Workspace;
use crate::output::FileDiff;
use crate::tree::{FileChange, Snapshots};

#[derive(Serialize)]
struct Review<'a> {
    recorded: Vec<Action<'a>>,
    inferred: Vec<Action<'a>>,
    files: Vec<Change<'a>>,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Action<'a> {
    Rename {
        from: &'a RepoPath,
        to: &'a RepoPath,
    },
    Move {
        from: &'a RepoPath,
        start: u64,
        count: u64,
        to: &'a RepoPath,
        before: u64,
    },
    Resolve {
        path: &'a RepoPath,
        id: Digest,
        offset: u64,
        length: u64,
    },
    Write {
        #[serde(skip_serializing_if = "Option::is_none")]
        from: Option<&'a RepoPath>,
        path: &'a RepoPath,
    },
}

impl std::fmt::Display for Action<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rename { from, to } => write!(f, "rename {from} → {to}"),
            Self::Move {
                from,
                start,
                count,
                to,
                before,
            } => {
                let unit = if *count == 1 { "line" } else { "lines" };
                write!(
                    f,
                    "move {from}:{start} → {to} before input line {before} ({count} {unit})"
                )
            }
            Self::Resolve {
                path,
                id,
                offset,
                length,
            } => write!(
                f,
                "resolve {path}  {}  ({length} bytes at {offset})",
                id.short()
            ),
            Self::Write {
                path,
                from: Some(source),
            } => write!(f, "write {path} from {source}"),
            Self::Write { path, from: None } => write!(f, "write {path}"),
        }
    }
}

#[derive(Serialize)]
struct Change<'a> {
    path: &'a RepoPath,
    old: Option<String>,
    new: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<[LineRange; 2]>,
}

#[derive(Default)]
struct Matches<'a> {
    removed: Vec<(&'a RepoPath, LineRange)>,
    added: Vec<(&'a RepoPath, LineRange)>,
}

impl<'a> Review<'a> {
    fn record(&mut self, plan: &Recipe, names: &BTreeMap<Digest, &'a RepoPath>) {
        self.recorded.extend(plan.steps.iter().filter_map(|step| {
            Some(match step {
                Step::Rename(p) => Action::Rename {
                    from: names.get(&p.from)?,
                    to: names.get(&p.to)?,
                },
                Step::Move(t) => Action::Move {
                    from: names.get(&t.paths.from)?,
                    to: names.get(&t.paths.to)?,
                    start: t.start,
                    count: t.count,
                    before: t.before,
                },
                Step::Resolve(c) => Action::Resolve {
                    path: names.get(&c.path)?,
                    id: c.id,
                    offset: c.offset,
                    length: c.length,
                },
                Step::WriteFrom(p) => Action::Write {
                    from: names.get(&p.from).copied(),
                    path: names.get(&p.to)?,
                },
                Step::Write(key) | Step::DeleteLines(key) => Action::Write {
                    from: None,
                    path: names.get(key)?,
                },
            })
        }));
    }

    fn inspect(
        &mut self,
        workspace: &Workspace,
        base: TreeId,
        changes: &'a [FileChange],
    ) -> Result<()> {
        let mut files = BTreeMap::<(ObjectId, String), Matches>::new();
        let mut blocks = BTreeMap::<Digest, Matches>::new();
        let mut covered = BTreeSet::new();
        let mut snapshots = Snapshots::new(&workspace.store);
        for action in &self.recorded {
            match action {
                Action::Write {
                    from: Some(from), ..
                } if snapshots.entry_at(base, from)?.is_none() => {}
                Action::Rename { from, to }
                | Action::Move { from, to, .. }
                | Action::Write {
                    from: Some(from),
                    path: to,
                } => {
                    covered.extend([*from, *to]);
                }
                Action::Write { .. } | Action::Resolve { .. } => {}
            }
        }
        for change in changes {
            let path = &change.path;
            let mut file = Change {
                path,
                old: change.old.map(|e| e.kind.to_string()),
                new: change.new.map(|e| e.kind.to_string()),
                lines: None,
            };
            if change
                .old
                .into_iter()
                .chain(change.new)
                .all(|e| matches!(e.kind, EntryKind::File | EntryKind::Executable))
            {
                if let (Some(e), None) | (None, Some(e)) = (change.old, change.new) {
                    let matched = files.entry((e.id, e.kind.to_string())).or_default();
                    let list = if change.old.is_some() {
                        &mut matched.removed
                    } else {
                        &mut matched.added
                    };
                    list.push((path, (0..0).into()));
                }
                let diff = FileDiff::new(&workspace.store, change)?;
                if let Some((ranges, transfer)) = diff.changed_lines() {
                    file.lines = Some(ranges);
                    if let Some(key) = transfer {
                        let matched = blocks.entry(key).or_default();
                        let [old, new] = ranges;
                        if old.count > 0 {
                            matched.removed.push((path, old));
                        } else {
                            matched.added.push((path, new));
                        }
                    }
                }
            }
            self.files.push(file);
        }
        for matches in files.values() {
            if let ([(from, _)], [(to, _)]) = (&matches.removed[..], &matches.added[..])
                && !covered.contains(from)
                && !covered.contains(to)
            {
                self.inferred.push(Action::Rename { from, to });
                covered.extend([*from, *to]);
            }
        }
        for matches in blocks.values() {
            if let ([(from, range)], [(to, dest)]) = (&matches.removed[..], &matches.added[..])
                && !covered.contains(from)
                && !covered.contains(to)
            {
                self.inferred.push(Action::Move {
                    from,
                    to,
                    start: range.start.try_into()?,
                    count: range.count.try_into()?,
                    before: dest.start.try_into()?,
                });
            }
        }
        Ok(())
    }

    fn print(&self) {
        for (label, actions) in [("Recorded", &self.recorded), ("Inferred", &self.inferred)] {
            for action in actions {
                println!("{label}  {action}");
            }
        }
        for file in &self.files {
            let old = file.old.as_deref().unwrap_or("absent");
            let new = file.new.as_deref().unwrap_or("absent");
            print!("{}  ", file.path);
            if old != new {
                print!("{old} → {new}  ");
            }
            if let Some([a, b]) = file.lines {
                print!("{a} → {b}");
            } else if old == new {
                print!("content changed");
            }
            println!();
        }
        if self.files.is_empty() {
            println!("No file changes.");
        }
    }
}

impl Workspace {
    /// Prints recorded operations, inferred transfers and changes since the base,
    /// as JSON if `json` is set. Omit the revision to include unrecorded workspace
    /// edits. Takes the shared collection lock.
    ///
    /// # Errors
    ///
    /// Fails if the revision is ambiguous or a visible file cannot be read.
    pub fn review(&mut self, revision: Option<&str>, json: bool) -> Result<()> {
        let mut copy = self.snapshot()?;
        let (revision, tree) = if let Some(name) = revision {
            let id = copy.find_revision(name)?;
            self.need(&[RecordId::Revision(id)])?;
            let saved = self.store.get(id)?;
            let tree = saved.snapshot;
            (saved, tree)
        } else {
            (copy.revision, copy.files)
        };
        let base = self.base_tree(revision.base)?;
        let changes = self.store.diff(base, tree)?;
        let mut report = Review {
            recorded: Vec::new(),
            inferred: Vec::new(),
            files: Vec::new(),
        };
        let mut extra = Vec::new();
        let unchanged;
        if let Work::Plan(plan) = &revision.work
            && tree == revision.snapshot
        {
            if let Some((parent, prior)) = self.store.plan_input(&revision, plan)? {
                if base != plan.input {
                    self.need(&[RecordId::Revision(parent)])?;
                    extra.extend(
                        self.store
                            .diff(plan.input, tree)?
                            .into_iter()
                            .map(|c| c.path),
                    );
                }
                if plan.steps.iter().any(|s| matches!(s, Step::Resolve(_))) {
                    extra.extend(
                        self.conflicts(&mut copy.index, parent, &prior)?
                            .paths()
                            .into_iter()
                            .filter(|p| self.store.read_access().is_none_or(|a| a.reads(p))),
                    );
                }
            }
            let mut names: BTreeMap<_, _> = changes
                .iter()
                .map(|c| &c.path)
                .chain(&extra)
                .map(|p| (Recipe::key(p), p))
                .collect();
            let missing: BTreeSet<_> = plan
                .steps
                .iter()
                .flat_map(|step| match step {
                    Step::Move(t) => [Some(t.paths.from), Some(t.paths.to)],
                    Step::WriteFrom(p) => [Some(p.from), Some(p.to)],
                    _ => [None, None],
                })
                .flatten()
                .filter(|key| !names.contains_key(key))
                .collect();
            if !missing.is_empty() {
                unchanged = self.store.diff_at(&RepoPath::root(), None, Some(tree))?;
                names.extend(unchanged.iter().filter_map(|file| {
                    let key = Recipe::key(&file.path);
                    missing.contains(&key).then_some((key, &file.path))
                }));
            }
            report.record(plan, &names);
        }
        report.inspect(self, base, &changes)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            report.print();
        }
        Ok(())
    }
}
