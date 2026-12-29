//! The target commands: `land`, `target new` and `targets`, and starting a
//! change on a target with `new --on`.
//!
//! They go through the repository's
//! [`OriginService`](crate::service::OriginService), whose landing queue runs
//! in this process, as this node. If the repository has a remote that has the
//! target, they go to the remote instead, whose node must be the target's
//! authority: `land` pushes the stack first, then fetches the target's chain
//! and the stack's records. After a landing, the working copy follows its
//! change (see "Behind" in `docs/design.md`).

use std::collections::HashSet;
use std::{mem, slice};

use origin_shared::api::{LandRequest, Landings, NewTarget};
use origin_shared::landing::{Blocked, Landing, Pending, Proposal};
use origin_shared::object::work::{Recipe, Step, Work};
use origin_shared::{
    AcceptanceId, Base, ChangeId, EncodedObject, Record, RecordId, Revision, RevisionId, Source,
    TargetName, TreeId,
};

use super::{Behind, WorkingCopy, Workspace, WorkspaceError};
use crate::conflict::Conflicts;
use crate::index::Index;
use crate::oplog::Why;
use crate::remote::Remote;
use crate::service::Caller;
use crate::tree::{Merge, Snapshots};

impl Workspace {
    /// `origin land [<change>] [--onto <target>]`: lands a change, by default the
    /// working copy's, together with the changes below it that the target doesn't
    /// have yet. By default, it lands on the target the stack is on.
    ///
    /// # Errors
    ///
    /// Fails if the change cannot be found or cannot land, this node isn't the
    /// target's authority, or the records cannot be read or written.
    pub fn land(
        &mut self,
        change: Option<&str>,
        onto: Option<TargetName>,
    ) -> Result<(), WorkspaceError> {
        let mut working_copy = self.save_draft()?;
        let change = working_copy.find_change(change.unwrap_or("@"))?;
        let onto = if let Some(onto) = onto {
            onto
        } else {
            let head = Self::single_head(&working_copy.index, change)?;
            self.store.stack_target(head)?
        };
        let request = LandRequest {
            proposal: Proposal::Change(change),
            onto: Some(onto.clone()),
        };
        let Landings { onto, landings } =
            if let Some(remote) = self.remote_queue(&onto)? {
                let sync = self.sync(remote);
                Self::print_unsent(&sync.push(&[change])?);
                let landed = remote.land(&request)?;
                sync.fetch_chains(slice::from_ref(&landed.onto))?;
                let mut changes = vec![change];
                changes.extend(landed.landings.iter().filter_map(
                    |landing| match landing.proposal() {
                        Proposal::Change(change) => Some(*change),
                        Proposal::Target(_) => None,
                    },
                ));
                sync.fetch_changes(&changes)?;
                landed
            } else {
                if self.remote()?.is_some() {
                    self.need_stack(&working_copy.index, change, &onto)?;
                }
                self.service(Some(mem::take(&mut working_copy.index)))
                    .land(&Caller::Owner, &request)?
            };
        for landing in &landings {
            self.print_landing(landing, &onto)?;
        }
        working_copy.index = Index::open(&self.store)?;
        working_copy.behind =
            self.behind(&working_copy.index, working_copy.id, &working_copy.revision)?;
        let unchanged = Landing::Unchanged(Proposal::Change(working_copy.revision.change));
        if landings.contains(&unchanged) {
            let base = working_copy.revision.snapshot;
            self.start_on(&mut working_copy, &onto, "", base)?;
        } else {
            self.follow(&mut working_copy)?;
        }
        Ok(())
    }

    fn need_stack(
        &self,
        index: &Index,
        mut change: ChangeId,
        onto: &TargetName,
    ) -> Result<(), WorkspaceError> {
        let mut seen = HashSet::new();
        while seen.insert(change) {
            let head = Self::single_head(index, change)?;
            let revision = self.store.get(head)?;
            if self
                .store
                .landing(head, &revision)?
                .is_some_and(|a| a.body().target == onto.id())
            {
                break;
            }
            self.need(&[RecordId::Revision(head), revision.base.into()])?;
            self.need_move_input(&revision)?;
            let Base::Revision(below) = revision.base else {
                break;
            };
            change = self.store.get(below)?.change;
        }
        Ok(())
    }

    pub(super) fn need_move_input(&self, current: &Revision) -> Result<(), WorkspaceError> {
        if let Work::Plan(recipe) = &current.work
            && recipe.steps.iter().any(|s| matches!(s, Step::Move(_)))
            && let Some((parent, prior)) = self.store.plan_input(current, recipe)?
        {
            self.need(&[RecordId::Revision(parent), prior.base.into()])?;
        }
        Ok(())
    }

    /// Fetch the recorded moves on both sides of a pull or convergence.
    pub(super) fn need_replay(
        &self,
        id: RevisionId,
        current: &Revision,
        tip: AcceptanceId,
        [base, state]: [TreeId; 2],
    ) -> Result<(), WorkspaceError> {
        self.need_move_input(current)?;
        if let Some(remote) = self.remote()? {
            self.replay_replacements(id, current, None)?;
            let sync = self.sync(remote);
            self.store.competing_moves(
                current,
                tip,
                [base, state],
                |id| sync.need_record(id).map_err(WorkspaceError::from),
                self.replay_files([state, base]),
                |id, other, parents, _, _| {
                    self.need_accepted_move(&sync, id, &other, [state, base])?;
                    for parent in parents {
                        self.need(&[parent.base.into()])?;
                        self.need_move_input(parent)?;
                    }
                    Ok(None)
                },
            )?;
        }
        Ok(())
    }

    /// Fetch each historical tree once and read blobs only at requested paths.
    pub(super) fn replay_files(
        &self,
        have: [TreeId; 2],
    ) -> impl FnMut(RecordId, Vec<origin_shared::RepoPath>) -> Result<(), WorkspaceError> {
        let mut fetched = HashSet::new();
        move |id, paths| {
            if paths.is_empty() {
                if !fetched.insert(id) {
                    return Ok(());
                }
                if let Some(tree) = self.store.snapshot_of(id)?
                    && self.store.holds(tree)?
                {
                    return Ok(());
                }
            }
            let Some(remote) = self.remote()? else {
                return Ok(());
            };
            let sync = self.sync(remote);
            if paths.is_empty() {
                sync.need_trees(id, &have)
            } else {
                sync.fetch_paths(id, paths)
            }
            .map_err(WorkspaceError::from)
        }
    }

    /// Find an additional revision or pre-pull base to fetch for the recorded lines.
    fn move_input(
        &self,
        revision: &Revision,
        input: TreeId,
    ) -> Result<Option<RecordId>, WorkspaceError> {
        if self.store.holds(input)?
            || input == revision.snapshot
            || self.store.base_snapshot(revision.base)? == input
        {
            return Ok(None);
        }
        let mut next = revision.predecessors.clone();
        let mut seen = HashSet::new();
        while let Some(id) = next.pop() {
            if !seen.insert(id) {
                continue;
            }
            let prior = self.store.get(id)?;
            if prior.snapshot == input {
                return Ok(Some(RecordId::Revision(id)));
            }
            if prior.change == revision.change {
                if self.store.base_snapshot(prior.base)? == input {
                    return Ok(Some(prior.base.into()));
                }
                next.extend(prior.predecessors);
            }
        }
        Ok(None)
    }

    /// Reads only the source and destination files of a historical move.
    fn need_accepted_move(
        &self,
        sync: &crate::sync::Sync<'_>,
        id: RevisionId,
        revision: &Revision,
        have: [TreeId; 2],
    ) -> Result<(), WorkspaceError> {
        let Work::Plan(plan) = &revision.work else {
            return Ok(());
        };
        let base = revision.base.into();
        let input = self.move_input(revision, plan.input)?;
        let records = [RecordId::Revision(id), base].into_iter().chain(input);
        let mut trees = Vec::new();
        for record in records {
            let Some(tree) = self.store.snapshot_of(record)? else {
                continue;
            };
            if !self.store.holds(tree)? && !trees.iter().any(|&(_, t)| t == tree) {
                sync.need_trees(record, &have)?;
                trees.push((record, tree));
            }
        }
        if trees.is_empty() {
            return Ok(());
        }
        let mut keys = HashSet::new();
        for step in &plan.steps {
            if let Step::Move(t) = step {
                keys.extend([t.paths.from, t.paths.to]);
                if let Some(old) = &t.original {
                    keys.extend([old.from, old.to]);
                }
            }
        }
        let mut paths = Vec::new();
        for file in self.store.diff(revision.snapshot, plan.input)? {
            if keys.remove(&Recipe::key(&file.path)) {
                paths.push(file.path);
            }
        }
        if !keys.is_empty() {
            for (record, _) in trees {
                sync.need(record, &have)?;
            }
            return Ok(());
        }
        let mut snapshots = Snapshots::new(&self.store);
        for (record, tree) in trees {
            let mut missing = Vec::new();
            for path in &paths {
                if let Some(entry) = snapshots.entry_at(tree, path)?
                    && !entry.kind.is_tree()
                    && !self.store.contains(entry.id)?
                {
                    missing.push(path.clone());
                }
            }
            if !missing.is_empty() {
                sync.fetch_paths(record, missing)?;
            }
        }
        Ok(())
    }

    /// `origin land --from <target> --onto <target>`: lands the tip of one target
    /// on another.
    ///
    /// # Errors
    ///
    /// Fails if a target doesn't exist, this node isn't the authority of `onto`, or
    /// the records cannot be read or written.
    pub fn land_target(&self, from: &TargetName, onto: &TargetName) -> Result<(), WorkspaceError> {
        let request = LandRequest {
            proposal: Proposal::Target(from.clone()),
            onto: Some(onto.clone()),
        };
        let landed = match self.remote_queue(onto)? {
            Some(remote) => {
                let landed = remote.land(&request)?;
                self.sync(remote).fetch_chains(slice::from_ref(onto))?;
                landed
            }
            None => self.service(None).land(&Caller::Owner, &request)?,
        };
        for landing in &landed.landings {
            self.print_landing(landing, onto)?;
        }
        Ok(())
    }

    /// `origin land --status`: lists the landings that are waiting, and why: first
    /// in this node's queues, then in the remote's.
    ///
    /// # Errors
    ///
    /// Fails if the queues cannot be read.
    pub fn land_status(&self) -> Result<(), WorkspaceError> {
        let mut pending = self.service(None).landings(&Caller::Owner)?;
        if let Some(remote) = self.remote()? {
            pending.extend(remote.landings()?);
        }
        if pending.is_empty() {
            println!("No landing waits.");
        }
        for pending in &pending {
            Self::print_pending(pending);
        }
        Ok(())
    }

    /// `origin target new <name> --from <target>`: creates a target at the tip of
    /// another.
    ///
    /// # Errors
    ///
    /// Fails if the name is taken, `from` doesn't exist, this node wouldn't be the
    /// new target's authority, or the records cannot be written.
    pub fn target_new(&self, name: &TargetName, from: &TargetName) -> Result<(), WorkspaceError> {
        let request = NewTarget {
            name: name.clone(),
            from: from.clone(),
        };
        let head = match self.remote_queue(from)? {
            Some(remote) => {
                let head = remote.create_target(&request)?;
                self.sync(remote).fetch_chains(slice::from_ref(name))?;
                head
            }
            None => self.service(None).create_target(&Caller::Owner, &request)?,
        };
        let landed = self.store.get(head.acceptance)?.body().landed.clone();
        let from = match landed[..] {
            [Source::Target(from)] => self.describe_acceptance(from)?,
            _ => format!("`{from}`"),
        };
        println!("Created target `{name}` at {from}");
        Ok(())
    }

    /// `origin targets`: lists every target with its tip, its authority and what
    /// landing on it requires. If the repository has a remote, lists the remote's
    /// targets first, since this repository only holds those it follows, then this
    /// repository's own.
    ///
    /// # Errors
    ///
    /// Fails if the remote fails, or the targets or the policy cannot be read.
    pub fn targets(&self) -> Result<(), WorkspaceError> {
        let mut targets = self.service(None).targets(&Caller::Owner)?;
        if let Some(remote) = self.remote()? {
            let remote = remote.targets()?;
            targets.retain(|own| !remote.iter().any(|target| target.name == own.name));
            targets.extend(remote);
            targets.sort_by(|a, b| a.name.cmp(&b.name));
        }
        for target in targets {
            let authority = target
                .authority
                .map_or_else(|| "no authority".to_owned(), |node| format!("node:{node}"));
            println!(
                "{} #{} {} ({authority})",
                target.name,
                target.head.seq,
                target.head.acceptance.short()
            );
            for requirement in &target.requirements {
                println!("    requires {requirement}");
            }
        }
        Ok(())
    }

    /// Returns the remote to submit landings on `target` to, or `None` if they land
    /// here: when the repository has no remote, or `target` is this repository's
    /// own, which the remote doesn't have. The chains of other targets are copies
    /// of the remote's, which only the remote extends, even when this node is their
    /// authority.
    fn remote_queue(&self, target: &TargetName) -> Result<Option<&Remote>, WorkspaceError> {
        let Some(remote) = self.remote()? else {
            return Ok(None);
        };
        let own = self.store.head(target)?.is_some()
            && !remote.targets()?.iter().any(|known| known.name == *target);
        Ok((!own).then_some(remote))
    }

    /// `origin new [description] --on <target>`: starts a change on the tip of a
    /// target.
    ///
    /// # Errors
    ///
    /// Fails if the target doesn't exist, the working copy cannot be snapshotted or
    /// is behind its change, or the change cannot be written or checked out.
    pub fn new_on(&mut self, target: &TargetName, description: &str) -> Result<(), WorkspaceError> {
        let mut working_copy = self.refresh()?;
        let files = working_copy.files;
        self.start_on(&mut working_copy, target, description, files)
    }

    /// `origin pull`: fetches, if the repository has a remote, then moves the
    /// working copy to where its change went, merging the edits made since: to a
    /// new change on the target's tip if it landed, to the queue's rebase if it
    /// was rebased, else onto its stack's target once the change below landed or it moved.
    ///
    /// # Errors
    ///
    /// Fails like [`Workspace::fetch`], or if the working copy cannot be
    /// snapshotted, a file was edited during the move, or the records cannot be
    /// read or written.
    pub fn pull(&mut self, structured: bool) -> Result<(), WorkspaceError> {
        if self.remote()?.is_some() {
            self.fetch(&[], &[])?;
        }
        let mut working_copy = self.save_draft()?;
        if structured
            && (working_copy.behind.is_some()
                || !working_copy.conflicts.is_empty()
                || !matches!(working_copy.revision.base, Base::Acceptance(_)))
        {
            return Err(WorkspaceError::StructuredPull);
        }
        if self.follow(&mut working_copy)? {
            return Ok(());
        }
        let Base::Acceptance(base) = working_copy.revision.base else {
            println!("The working copy is on a stack of changes, which stays where it is.");
            return Ok(());
        };
        let target = self.target_name(self.store.get(base)?.body().target)?;
        let tip = self
            .store
            .head(&target)?
            .ok_or_else(|| WorkspaceError::UnknownTarget(target.clone()))?;
        if tip.acceptance == base {
            println!("The working copy is on the tip of `{target}`.");
            return Ok(());
        }
        self.rebase_onto_tip(&mut working_copy, &target, structured)
    }

    /// Starts a change with `description` on the tip of `target`, carrying over the
    /// edits that turned `base` into the working copy's files, and checks it out
    /// over them.
    fn start_on(
        &mut self,
        working_copy: &mut WorkingCopy,
        target: &TargetName,
        description: &str,
        base: TreeId,
    ) -> Result<(), WorkspaceError> {
        let tip = self
            .store
            .head(target)?
            .ok_or_else(|| WorkspaceError::UnknownTarget(target.clone()))?;
        self.need(&[RecordId::Acceptance(tip.acceptance)])?;
        let state = self.store.get(tip.acceptance)?.body().state;
        let tip_label = format!("{target} #{}", tip.seq);
        let Merge {
            tree: snapshot,
            conflicts,
            ..
        } = self.merge_edits(
            working_copy,
            base,
            &working_copy.conflicts,
            (state, Some(tip.acceptance)),
            &tip_label,
        )?;
        let description = EncodedObject::attachment(description.as_bytes());
        let revision = Revision {
            timestamp: self.store.now(),
            work: Work::Snapshot,
            change: ChangeId::random().map_err(WorkspaceError::Random)?,
            predecessors: Vec::new(),
            base: Base::Acceptance(tip.acceptance),
            deps: Vec::new(),
            snapshot,
            description: description.id().into(),
            author: self.config.user(),
        };
        let encoded = revision.encode();
        let layers = self.revision_layers(vec![description], &encoded, &conflicts);
        self.move_to(
            working_copy,
            encoded.id().into(),
            &revision,
            &layers,
            &conflicts,
        )
    }

    /// The name conflict markers give the working copy's side.
    const OURS: &str = "working copy";

    /// Merges working copy edits since `base` onto `state`, labeling the
    /// target side with `label`. Writes the merged tree and returns the
    /// merge. A block from `inherited` that the target accepted stays
    /// resolved if it survives the merge byte for byte.
    /// Fails if a required object cannot be read, decoded or written.
    fn merge_edits(
        &self,
        working_copy: &WorkingCopy,
        base: TreeId,
        inherited: &Conflicts,
        (state, tip): (TreeId, Option<AcceptanceId>),
        label: &str,
    ) -> Result<Merge, WorkspaceError> {
        let files = working_copy.files;
        let mut local = working_copy.conflicts.clone();
        if working_copy.revision.snapshot != files {
            local = local.after_edit(&self.store, files)?;
        }
        let replay = (local.is_empty() && working_copy.revision.snapshot == files)
            .then_some(&working_copy.revision)
            .zip(tip);
        self.merge_work(
            Some(base),
            inherited,
            true,
            replay,
            [(files, local), (state, Conflicts::default())],
            [Self::OURS, label],
        )
    }

    /// Moves the working copy to where its change went without it, merging the
    /// edits made since, or rebases it onto the tip once the change below it
    /// landed. Returns whether it moved.
    fn follow(&mut self, working_copy: &mut WorkingCopy) -> Result<bool, WorkspaceError> {
        let original = working_copy.id;
        if working_copy.behind.is_none()
            && matches!(working_copy.revision.base, Base::Revision(_))
            && let [head] = working_copy.index.heads(working_copy.revision.change)[..]
            && head != working_copy.id
        {
            let successor = self.store.get(head)?;
            if successor.base != working_copy.revision.base {
                self.need(&[RecordId::Revision(head)])?;
                let conflicts = self.conflicts(&mut working_copy.index, head, &successor)?;
                self.move_to(working_copy, head, &successor, &[], &conflicts)?;
                *working_copy = self.snapshot()?;
            }
        }
        match &working_copy.behind {
            Some(Behind::Landed { target, .. }) => {
                let base = working_copy.revision.snapshot;
                self.start_on(working_copy, &target.clone(), "", base)?;
                return Ok(true);
            }
            Some(Behind::Rebased(rebased)) => {
                self.move_onto(working_copy, *rebased)?;
                return Ok(true);
            }
            None => {}
        }
        let Base::Revision(below) = working_copy.revision.base else {
            return Ok(working_copy.id != original);
        };
        let below: Revision = self.store.get(below)?;
        let [head] = working_copy.index.heads(below.change)[..] else {
            return Ok(working_copy.id != original);
        };
        let Some(landing) = self.store.landing(head, &self.store.get(head)?)? else {
            return Ok(working_copy.id != original);
        };
        let target = self.target_name(landing.body().target)?;
        self.rebase_onto_tip(working_copy, &target, false)?;
        Ok(true)
    }

    /// Moves the working copy onto `rebased`, the landing queue's rebase of it,
    /// with the edits made since in a new revision that evolves from it.
    fn move_onto(
        &mut self,
        working_copy: &mut WorkingCopy,
        rebased: RevisionId,
    ) -> Result<(), WorkspaceError> {
        self.need(&[RecordId::Revision(rebased)])?;
        let theirs: Revision = self.store.get(rebased)?;
        if working_copy.files == working_copy.revision.snapshot {
            return self.move_to(working_copy, rebased, &theirs, &[], &Conflicts::default());
        }
        let Merge {
            tree: snapshot,
            conflicts,
            ..
        } = self.merge_edits(
            working_copy,
            working_copy.revision.snapshot,
            &working_copy.conflicts,
            (theirs.snapshot, None),
            &rebased.short(),
        )?;
        let revision = Revision {
            timestamp: self.store.now(),
            work: Work::Snapshot,
            predecessors: vec![rebased],
            snapshot,
            author: self.config.user(),
            ..theirs
        };
        let encoded = revision.encode();
        let layers = self.revision_layers(Vec::new(), &encoded, &conflicts);
        self.move_to(
            working_copy,
            encoded.id().into(),
            &revision,
            &layers,
            &conflicts,
        )
    }

    /// Fetches the working copy's base if needed and rebases onto the tip of `onto`.
    fn rebase_onto_tip(
        &mut self,
        working_copy: &mut WorkingCopy,
        onto: &TargetName,
        structured: bool,
    ) -> Result<(), WorkspaceError> {
        let tip = self
            .store
            .head(onto)?
            .ok_or_else(|| WorkspaceError::UnknownTarget(onto.clone()))?;
        self.need(&[RecordId::Acceptance(tip.acceptance)])?;
        let state = self.store.get(tip.acceptance)?.body().state;
        let current = &working_copy.revision;
        let base = self.base_tree(current.base)?;
        self.need_replay(working_copy.id, current, tip.acceptance, [base, state])?;
        let inherited = self.base_conflicts(&mut working_copy.index, current.base)?;
        let tip_label = format!("{onto} #{}", tip.seq);
        let merge = if structured {
            let merge =
                self.store
                    .replay_transfers(base, current, state, Some(tip.acceptance), || {
                        crate::tree::OnConflict::Project(origin_shared::landing::Projection {
                            source: working_copy.id,
                            target: tip.acceptance,
                            span: None,
                        })
                    })?;
            self.write(std::slice::from_ref(&merge.objects))?;
            merge
        } else {
            self.merge_edits(
                working_copy,
                base,
                &inherited,
                (state, Some(tip.acceptance)),
                &tip_label,
            )?
        };
        let revision = Revision {
            timestamp: self.store.now(),
            work: if merge.conflicts.is_empty()
                && working_copy.conflicts.is_empty()
                && working_copy.files == current.snapshot
            {
                self.store.rebased_work(current, [base, state], &merge)?
            } else {
                Work::Snapshot
            },
            predecessors: vec![working_copy.id],
            base: Base::Acceptance(tip.acceptance),
            snapshot: merge.tree,
            author: self.config.user(),
            ..current.clone()
        };
        let encoded = revision.encode();
        let layers = self.revision_layers(Vec::new(), &encoded, &merge.conflicts);
        self.move_to(
            working_copy,
            encoded.id().into(),
            &revision,
            &layers,
            &merge.conflicts,
        )
    }

    /// Checks out `revision`, whose ID is `id`, over the working copy, writes
    /// `unwritten`, the layers that write it if it's new, and makes it the working
    /// copy. Then prints it, with its unresolved `conflicts`.
    fn move_to(
        &mut self,
        working_copy: &WorkingCopy,
        id: RevisionId,
        revision: &Revision,
        unwritten: &[Vec<EncodedObject>],
        conflicts: &Conflicts,
    ) -> Result<(), WorkspaceError> {
        self.switch_to(working_copy, id, revision, unwritten, Why::Command)?;
        println!("Working copy: {}", self.headline(revision)?);
        println!("On top of: {}", self.describe_base(revision.base)?);
        if !conflicts.is_empty() {
            Self::print_conflicts(conflicts);
        }
        Ok(())
    }

    fn print_landing(&self, landing: &Landing, onto: &TargetName) -> Result<(), WorkspaceError> {
        match landing {
            Landing::Landed {
                proposal,
                source,
                acceptance,
            } => {
                let landed = match source {
                    Source::Revision(revision) => format!(", revision {},", revision.short()),
                    Source::Target(_) => String::new(),
                };
                println!(
                    "Landed {proposal}{landed} on {}",
                    self.describe_acceptance(acceptance.acceptance)?
                );
            }
            Landing::Unchanged(proposal) => {
                println!("Landing {proposal} would change nothing on `{onto}`");
            }
            Landing::Pending(pending) => Self::print_pending(pending),
        }
        Ok(())
    }

    fn print_pending(pending: &Pending) {
        let Pending {
            onto,
            proposal,
            subject,
            blocked,
            ..
        } = pending;
        let retry = match proposal {
            Proposal::Change(change) => format!("origin land {} --onto {onto}", change.short()),
            Proposal::Target(target) => format!("origin land --from {target} --onto {onto}"),
        };
        match blocked {
            Blocked::Evidence(missing) => {
                let missing: Vec<_> = missing.iter().map(ToString::to_string).collect();
                println!(
                    "The landing of {proposal} on `{onto}` waits for {}",
                    missing.join(", ")
                );
                if pending.expired() {
                    println!(
                        "    about {}, but the token it was submitted with expired, so it's no \
                         longer retried: run `{retry}`",
                        subject.describe()
                    );
                } else {
                    println!(
                        "    about {}: once they're issued, run `{retry}`",
                        subject.describe()
                    );
                }
            }
            Blocked::Conflict { paths, hunks, .. } => {
                println!(
                    "The landing of {proposal} on `{onto}` conflicts in {}",
                    Self::list_paths(paths)
                );
                for (path, overlaps) in hunks {
                    for hunk in overlaps {
                        println!(
                            "    {path}  source {}, {onto} {}, base {}",
                            hunk.ours, hunk.theirs, hunk.base
                        );
                    }
                }
                println!("    resolve it in a new revision, then run `{retry}`");
            }
        }
    }
}
