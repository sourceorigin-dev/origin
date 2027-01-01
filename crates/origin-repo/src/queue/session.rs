//! Landing one candidate: rebasing it onto the target's tip, checking the
//! evidence the policy requires, then appending its acceptance, or keeping
//! it waiting.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::slice;

use origin_os::{LockedFile, Platform};
use origin_shared::landing::{Blocked, Landing, Pending, Proposal};
use origin_shared::object::work::{Recipe, Work};
use origin_shared::policy::Requirement;
use origin_shared::{
    AcceptanceBody, AcceptanceId, Base, ChangeId, Digest, EncodedObject, Head, Kind, Record,
    RecordId, Revision, RevisionId, Source, Statement, StatementId, TargetId, TargetName, TreeId,
};

use crate::ancestry::Ancestry;
use crate::annotations::{Annotations, Claim};
use crate::conflict::Conflicts;
use crate::oplog::Effect;
use crate::permissions::Forbidden;
use crate::policy::{Policy, PolicyError};
use crate::store::{Store, StoreError};
use crate::tree::{Merge, Moves, OnConflict};

use super::pending::PendingFile;
use super::{LandError, Queue};

/// The part of two targets' histories this node holds, for merging them.
pub(super) struct History {
    /// The ancestry graph within the held chains.
    pub(super) ancestry: Ancestry<AcceptanceId>,
    /// Acceptances in `ancestry` whose walk skipped a parent outside a held
    /// chain.
    pub(super) truncated: HashSet<AcceptanceId>,
}

/// Landings onto one target, made while holding its queue's lock.
pub(super) struct Session<'q, 'a, P> {
    pub(super) queue: &'q Queue<'a, P>,
    pub(super) onto: TargetName,
    pub(super) policy: Policy,
    /// The acceptance of `policy` that holds `policy`.
    pub(super) policy_head: AcceptanceId,
    /// The target's latest acceptance, and its snapshot.
    pub(super) tip: Head,
    pub(super) state: TreeId,
    /// The earliest time the next acceptance can have: no acceptance is older than
    /// one it follows or lands.
    pub(super) timestamp: origin_shared::Timestamp,
    /// The statements, through an index brought up to date when the lock was
    /// taken.
    pub(super) annotations: &'q mut Annotations<'a, P>,
    pub(super) _lock: LockedFile,
}

/// What a session is about to land.
pub(super) struct Candidate {
    /// What lands.
    pub(super) proposal: Proposal,
    /// What the queue keeps waiting, if the candidate waits: the landing of the
    /// stack it is in.
    pub(super) kept_as: Proposal,
    pub(super) source: Source,
    /// The revisions the acceptance lists after `source`: those that record what a
    /// target landing moved. Empty if nothing moved or a revision lands.
    pub(super) moved: Vec<RevisionId>,
    /// What the evidence must be about.
    pub(super) subject: RecordId,
    /// The target's snapshot once it lands.
    pub(super) state: TreeId,
    /// The objects the merge made, to write first.
    pub(super) objects: Vec<EncodedObject>,
    /// The revisions to write after `objects`, `subject` first: a rebased revision,
    /// or the merge of a target landing. Empty if a revision lands as it is.
    pub(super) revisions: Vec<EncodedObject>,
}

impl<P: Platform> Session<'_, '_, P> {
    fn store(&self) -> &Store<P> {
        self.queue.store
    }

    /// Returns the heads to land for `change`, bottom first: the change's head
    /// and, following each one's base downward, the heads of the changes the
    /// target does not have yet.
    pub(super) fn stack(&self, change: ChangeId) -> Result<Vec<(RevisionId, Revision)>, LandError> {
        let index = self.annotations.index();
        let mut stack = Vec::new();
        let mut seen = HashSet::new();
        let mut next = Some(change);
        while let Some(change) = next.take() {
            if !seen.insert(change) {
                break;
            }
            let head = match index.heads(change)[..] {
                [head] => head,
                [] => return Err(LandError::UnknownChange(change)),
                ref heads => {
                    return Err(LandError::Divergent {
                        change,
                        heads: heads.to_vec(),
                    });
                }
            };
            let revision: Revision = self.store().get(head)?;
            let landing = self.store().landing(head, &revision)?;
            if landing.is_some_and(|landing| landing.body().target == self.onto.id()) {
                break;
            }
            let claims = self.annotations.claims(RecordId::Revision(head))?;
            for claim in &claims {
                let statement = claim.statement();
                if statement.kind == Kind::ABANDON
                    && self.policy.authorizes(self.store(), statement)?
                {
                    return Err(LandError::Abandoned(change));
                }
            }
            let conflicts = Conflicts::of(self.store(), &claims, &revision)?;
            if !conflicts.is_empty() {
                return Err(LandError::Unresolved {
                    change,
                    paths: self.queue.paths.shown_all(&conflicts.paths()),
                });
            }
            if let Base::Revision(below) = revision.base {
                next = Some(self.store().get(below)?.change);
            }
            stack.push((head, revision));
        }
        stack.reverse();
        Ok(stack)
    }

    /// Rebases the revision `id` onto the tip and lands it, as part of the
    /// landing of `stack`. If it has to wait, the queue keeps `stack` waiting.
    pub(super) fn land_revision(
        &mut self,
        stack: &Proposal,
        id: RevisionId,
        revision: Revision,
    ) -> Result<Landing, LandError> {
        let proposal = Proposal::Change(revision.change);
        let merge = self.store().rebase(
            &revision,
            self.tip.acceptance,
            OnConflict::KeepOurs,
            |_| Ok::<_, StoreError>(()),
            |_| Ok(()),
        )?;
        if !merge.conflicts.is_empty() {
            return self.block(stack.clone(), RecordId::Revision(id), &merge.conflicts);
        }
        if merge.tree == self.state {
            self.forget(&proposal)?;
            return Ok(Landing::Unchanged(proposal));
        }
        let tip = Base::Acceptance(self.tip.acceptance);
        if revision.base == tip {
            return self.submit(Candidate {
                proposal,
                kept_as: stack.clone(),
                source: Source::Revision(id),
                moved: Vec::new(),
                subject: RecordId::Revision(id),
                state: merge.tree,
                objects: merge.objects,
                revisions: Vec::new(),
            });
        }
        // INVARIANT: held until the rebased revision is published, so no push diverges the change.
        let _publishing = self.publishing(revision.change, id)?;
        let rebased = Revision {
            timestamp: self.store().now(),
            work: self.store().rebased_work(&revision, self.state, &merge)?,
            predecessors: vec![id],
            base: tip,
            snapshot: merge.tree,
            author: self.queue.principal(),
            ..revision
        }
        .encode();
        let rebased_id = RevisionId::from(rebased.id());
        self.submit(Candidate {
            proposal,
            kept_as: stack.clone(),
            source: Source::Revision(rebased_id),
            moved: Vec::new(),
            subject: RecordId::Revision(rebased_id),
            state: merge.tree,
            objects: merge.objects,
            revisions: vec![rebased],
        })
    }

    /// Returns the revision on `onto` that holds `merge`, the merge of the
    /// acceptances `onto` and `other`, with `description`. `moves` is what moved
    /// from the snapshot of `onto` to the merged one. If this node already holds
    /// that revision with another timestamp, returns the held one. Writes the
    /// recipe of `moves`.
    pub(super) fn merged(
        &self,
        [onto, other]: [AcceptanceId; 2],
        merge: &Merge,
        moves: &Moves,
        description: &EncodedObject,
    ) -> Result<Revision, LandError> {
        let store = self.store();
        let digest = Digest::of(&[*onto.as_bytes(), *other.as_bytes()].concat());
        let mut change = [0; ChangeId::LEN];
        change.copy_from_slice(&digest.as_bytes()[..ChangeId::LEN]);
        let merged = Revision {
            timestamp: store.now(),
            work: if moves.is_empty() {
                Work::Snapshot
            } else {
                let digest = Recipe::snapshot_digest(merge.tree);
                let input = store.get(onto)?.body().state;
                let recipe = moves.recipe(input, digest).encode();
                store.write_all(slice::from_ref(&recipe))?;
                Work::Plan(recipe.id().into())
            },
            change: ChangeId::from_bytes(change),
            predecessors: Vec::new(),
            base: Base::Acceptance(onto),
            deps: Vec::new(),
            snapshot: merge.tree,
            description: description.id().into(),
            author: self.queue.principal(),
        };
        for &id in self.annotations.index().revisions(merged.change) {
            let existing = store.get(id)?;
            let timestamp = existing.timestamp;
            if existing
                == (Revision {
                    timestamp,
                    ..merged.clone()
                })
            {
                return Ok(existing);
            }
        }
        Ok(merged)
    }

    /// Takes the lock every publication of revisions takes (see
    /// [`Store::lock_pushes`]), then checks that `head` is still the only head
    /// of `change`, and fails if it is not.
    fn publishing(&mut self, change: ChangeId, head: RevisionId) -> Result<LockedFile, LandError> {
        let lock = self.store().lock_pushes()?;
        self.annotations.refresh()?;
        if self.annotations.index().heads(change) != [head] {
            return Err(LandError::Moved(change));
        }
        Ok(lock)
    }

    /// Checks the policy for `candidate`, and lands it if its evidence is there
    /// or else keeps it waiting. Makes each layer durable before the next
    /// refers to it. Takes the shared collection lock.
    pub(super) fn submit(&mut self, candidate: Candidate) -> Result<Landing, LandError> {
        let store = self.queue.store;
        let _held = store.hold_objects()?;
        if !self.queue.paths.writes_all() {
            let mut snapshots = crate::tree::Snapshots::new(store);
            snapshots.include(&candidate.objects)?;
            for change in snapshots.diff_at(
                &origin_shared::RepoPath::root(),
                Some(self.state),
                Some(candidate.state),
            )? {
                if !self.queue.paths.writes(&change.path) {
                    return Err(Forbidden::Write(self.queue.paths.shown(&change.path)).into());
                }
            }
        }
        if !candidate.objects.is_empty() {
            store.write_all(&candidate.objects)?;
        }
        let landed_policy = if self.onto == TargetName::POLICY {
            self.queue.authorize(&self.policy, &self.onto)?;
            let next = Queue::check_policy(store, candidate.state)?;
            self.policy
                .successor(&next)
                .map_err(LandError::InvalidPolicy)?;
            Some(next)
        } else {
            None
        };
        let requirements = self.policy.requirements(&self.onto).to_vec();
        let mut evidence = Vec::new();
        let mut missing = Vec::new();
        if !requirements.is_empty() {
            store.write_all(candidate.revisions.get(..1).unwrap_or_default())?;
            let claims = self.annotations.claims(candidate.subject)?;
            for requirement in requirements {
                match self.evidence(&claims, &requirement) {
                    Some(id) if !evidence.contains(&id) => evidence.push(id),
                    Some(_) => {}
                    None => missing.push(requirement),
                }
            }
        }
        if !missing.is_empty() {
            let pending = Pending {
                onto: self.onto.clone(),
                proposal: candidate.kept_as,
                subject: candidate.subject,
                blocked: Blocked::Evidence(missing),
                expires: self.queue.submitter.expires(),
            };
            self.keep(&pending)?;
            return Ok(Landing::Pending(pending));
        }

        let mut landed = vec![candidate.source];
        landed.extend(candidate.moved.into_iter().map(Source::Revision));
        let acceptance = AcceptanceBody {
            timestamp: store.now().max(self.timestamp),
            target: self.onto.id(),
            seq: self.tip.seq + 1,
            prev: Some(self.tip.acceptance),
            state: candidate.state,
            landed,
            evidence,
            policy: Some(self.policy_head),
        }
        .sign(self.queue.key);
        let encoded = acceptance.encode();
        if Policy::governing(encoded.id().into(), acceptance.body())? != self.policy_head {
            return Err(PolicyError::NotPredecessor(acceptance.body().seq).into());
        }
        let id = encoded.id().into();
        store.append_all(
            &self.onto,
            slice::from_ref(&acceptance),
            &candidate.revisions,
        )?;
        self.tip = Head {
            seq: acceptance.body().seq,
            acceptance: id,
        };
        self.timestamp = acceptance.body().timestamp;
        self.state = candidate.state;
        if let Some(policy) = landed_policy {
            self.policy = policy;
            self.policy_head = id;
        }
        self.forget(&candidate.proposal)?;
        Ok(Landing::Landed {
            proposal: candidate.proposal,
            source: candidate.source,
            acceptance: self.tip,
        })
    }

    /// Returns the first of `claims` that meets `requirement`: of the required
    /// kind and verdict, from an issuer the policy admits, issued directly on the candidate.
    fn evidence(&self, claims: &[Claim], requirement: &Requirement) -> Option<StatementId> {
        claims
            .iter()
            .find(|claim| {
                let claimed = claim.statement();
                claimed.promoted_from.is_none()
                    && claimed.kind == requirement.kind
                    && claimed.verdict == Some(requirement.verdict)
                    && self.policy.admits(&requirement.issuer, &claimed.issuer)
            })
            .map(Claim::id)
    }

    /// Blocks a landing on `conflicts` and keeps it waiting. Issues a
    /// `core.blocked` statement about `subject` listing them, unless this
    /// node's latest one already lists the same.
    pub(super) fn block(
        &mut self,
        proposal: Proposal,
        subject: RecordId,
        conflicts: &Conflicts,
    ) -> Result<Landing, LandError> {
        let issuer = self.queue.principal();
        let current = self.annotations.current(subject, &Kind::BLOCKED, &issuer)?;
        let (payload, conflict) = conflicts.statement(self.store().now(), subject, issuer, current);
        let blocked = Statement {
            kind: Kind::BLOCKED,
            ..conflict
        };
        let unchanged = match current {
            Some(id) => self.store().get(id)?.payload == blocked.payload,
            None => false,
        };
        let statement = match current {
            Some(id) if unchanged => id,
            _ => self.annotations.issue(&blocked, Some(payload))?,
        };
        let pending = Pending {
            onto: self.onto.clone(),
            proposal,
            subject,
            blocked: conflicts.blocked(statement),
            expires: self.queue.submitter.expires(),
        };
        self.keep(&pending)?;
        Ok(Landing::Pending(pending))
    }

    /// Returns the path of the file that keeps a waiting landing of `proposal`.
    fn pending_path(&self, proposal: &Proposal) -> Result<PathBuf, StoreError> {
        let name = match proposal {
            Proposal::Change(change) => format!("change-{change}"),
            Proposal::Target(target) => format!("target-{}", target.id()),
        };
        Ok(self.queue.queue_dir(self.onto.id())?.join(name))
    }

    /// Durably writes a waiting landing to its file, replacing the last
    /// attempt's, and logs that it waits.
    fn keep(&self, pending: &Pending) -> Result<(), StoreError> {
        let write = self.store().durable_write();
        write.stage(
            self.pending_path(&pending.proposal)?,
            PendingFile::encode(pending, &self.queue.submitter).as_bytes(),
        )?;
        let waiting = Effect::Waiting {
            onto: pending.onto.clone(),
            proposal: pending.proposal.clone(),
        };
        self.store().commit_logged(write, &[waiting])?;
        Ok(())
    }

    /// Durably deletes the file of a landing that waited, if there is one.
    pub(super) fn forget(&self, proposal: &Proposal) -> Result<(), StoreError> {
        let path = self.pending_path(proposal)?;
        match fs::remove_file(&path) {
            Ok(()) => self.store().sync_dir(path.parent().unwrap_or(&path)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(StoreError::io(&path, source)),
        }
    }

    /// Reads the history of `tips`, the target's tip and another target's, for
    /// [merging](Ancestry::merge_base) the other target from the newest
    /// acceptance both histories share. An acceptance's parents are the
    /// acceptance before it and the acceptances of other targets it landed. A
    /// target's first acceptance lands the one it was created from, so targets
    /// created from the same acceptance share history.
    ///
    /// Both histories are read whole, each acceptance once, because the nearest
    /// shared acceptance can be an old one: a target may have forked early and
    /// landed recently. They keep to the acceptances on this node's chains
    /// (see [`Store::held`]), so they stop where those start.
    pub(super) fn history(&self, tips: &[AcceptanceId]) -> Result<History, StoreError> {
        let mut chains = HashMap::new();
        let mut held = |target: TargetId, seq: u64| {
            let held = match chains.entry(target) {
                Entry::Occupied(held) => held.into_mut(),
                Entry::Vacant(vacant) => vacant.insert(self.store().held(target)?),
            };
            Ok::<_, StoreError>(held.as_ref().is_some_and(|held| held.contains(&seq)))
        };
        let mut truncated = HashSet::new();
        let ancestry = Ancestry::walk(tips, |id| {
            let acceptance = self.store().get(id)?;
            let body = acceptance.body();
            let mut parents = Vec::new();
            if let Some(prev) = body.prev {
                if let Some(seq) = body.seq.checked_sub(1)
                    && held(body.target, seq)?
                {
                    parents.push(prev);
                } else {
                    truncated.insert(id);
                }
            }
            for source in &body.landed {
                if let Source::Target(landed) = *source {
                    let other = self.store().get(landed)?;
                    if self
                        .store()
                        .acceptance_at(other.body().target, other.body().seq)?
                        == Some(landed)
                    {
                        parents.push(landed);
                    } else {
                        truncated.insert(id);
                    }
                }
            }
            Ok::<_, StoreError>((parents, body.state))
        })?;
        Ok(History {
            ancestry,
            truncated,
        })
    }
}
