//! Sync: sharing records with a [remote](crate::remote); `docs/design.md`
//! has the details.
//!
//! - **Fetching** brings each followed target's chain after the last
//!   acceptance held—or its tip on a clone, and a new target's chain when
//!   it meets a held one—verified against its policy, then moved changes
//!   ([`Sync::moved`]). [`Sync::need`] fetches a snapshot on demand, skipping
//!   unread paths ([`Store::with_withheld`]).
//! - **Pushing** shares revisions, with their snapshots, and the user's
//!   statements, refusing a stale change or one the user may not write.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::{iter, mem};

use origin_os::Native;
use origin_shared::access::{Level, PathAccess};
use origin_shared::api::{
    ErrorCode, EventsQuery, Expected, FetchRecords, FetchSnapshot, Inventory, InventoryRequest,
    List, LogQuery, PutQuery,
};
use origin_shared::event::EventKind;
use origin_shared::object::DecodeError;
use origin_shared::object::work::Work;
use origin_shared::pack::{Pack, Packer, Part};
use origin_shared::{
    Acceptance, AcceptanceId, Base, ChangeId, EncodedObject, Head, Kind, Object, ObjectId,
    ObjectKind, Principal, PrincipalName, RecipeId, Record, RecordId, RepoPath, Revision,
    RevisionId, Source, Statement, StatementId, TargetName, TreeId,
};

use crate::annotations::Annotations;
use crate::conflict::Conflicts;
use crate::index::Index;
use crate::permissions::{Effects, Forbidden};
pub use crate::policy::Unverified;
use crate::policy::{Policy, PolicyError};
use crate::remote::{Remote, RemoteError};
use crate::service::Dependencies;
use crate::store::{Batch, Store, StoreError};

/// A store, and the remote it syncs with.
pub struct Sync<'a> {
    store: &'a Store,
    remote: &'a Remote,
    /// This node, which flags the changes that fetched revisions show
    /// diverged.
    node: Principal,
    /// The user, whose statements pushes share.
    user: Principal,
    /// The paths the user may write on the remote, as of the last fetch.
    writes: PathAccess,
    /// The most bytes one request of a push holds: [`Pack::LIMIT`], except in
    /// tests.
    pack_limit: usize,
}

/// A target whose chain a fetch extended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Advanced {
    /// The target.
    pub target: TargetName,
    /// Its head before the fetch, if this node followed it.
    pub from: Option<Head>,
    /// Its head now.
    pub to: Head,
}

/// What fetching records did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fetched {
    /// The number of revisions fetched.
    pub revisions: usize,
    /// The number of statements fetched.
    pub statements: usize,
}

/// What a fetch did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fetch {
    /// The targets whose chains it extended.
    pub advanced: Vec<Advanced>,
    /// The records it fetched.
    pub fetched: Fetched,
    /// The remote's event cursor to fetch from next time.
    pub cursor: Cursor,
}

/// A position in the remote's events: a sequence number of its op log. It
/// only means something in the op log of the same generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    /// The generation of the remote's op log.
    pub generation: String,
    /// The sequence number to read after.
    pub next: u64,
}

/// What the remote's events say moved since a cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Moved {
    /// The remote's cursor after those events: where the next fetch reads
    /// from.
    pub cursor: Cursor,
    /// The changes whose revisions or statements the events name, or `None` if
    /// the events since the cursor are unknown: there was no cursor, the remote
    /// no longer has those events, or the cursor is from another op log.
    pub changes: Option<HashSet<ChangeId>>,
}

/// What a push shared.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pushed {
    /// The number of revisions the remote didn't have.
    pub revisions: usize,
    /// The number of statements the remote didn't have.
    pub statements: usize,
    /// The number of objects sent: those revisions and statements, and the
    /// blobs and trees of their snapshots that the remote lacked.
    pub objects: usize,
    /// The user's statements left unsent: they need a record the remote
    /// neither has nor received (such as a statement about another change that
    /// they supersede, or the original they promote), or an unsent statement
    /// supersedes them.
    pub unsent: Vec<StatementId>,
}

/// The statements a push sends, in order, and those it leaves unsent.
struct Statements {
    statements: Vec<(StatementId, Statement)>,
    unsent: Vec<StatementId>,
}

/// What a push sends, and what each of its requests expects of the
/// remote.
#[derive(Default)]
struct Transfer {
    /// The objects, each after the objects it needs.
    ids: Vec<ObjectId>,
    /// The objects that go in the same request as the object before them.
    joined: HashSet<ObjectId>,
    /// The change of each revision sent, and the revisions it evolves from.
    revisions: HashMap<ObjectId, (ChangeId, Vec<RevisionId>)>,
    /// The heads of each change on the remote, as of the requests sent so
    /// far.
    heads: HashMap<ChangeId, Vec<RevisionId>>,
}

/// A target's new acceptances, verified and ready to be appended.
struct Chain {
    target: TargetName,
    /// This node's head of the target, if it has one.
    from: Option<Head>,
    /// The remote's head: the last of `acceptances`.
    to: Head,
    acceptances: Vec<(AcceptanceId, Acceptance)>,
}

/// The records a [`Sync::closure`] fetches: those queued, the records they
/// refer to, and what the acceptances queued by [`Wanted::land`] landed.
struct Wanted<'a, 'b> {
    store: &'a Store,
    held: &'a Batch<'b, Native>,
    /// The records not to fetch.
    skip: &'a HashSet<ObjectId>,
    /// The records fetched or queued.
    seen: HashSet<ObjectId>,
    /// The records queued.
    ids: Vec<ObjectId>,
    /// The records whose landings come with them.
    landings: HashSet<ObjectId>,
    /// What each acceptance fetched outside `landings` landed.
    unlanded: HashMap<ObjectId, Vec<Source>>,
}

impl<'a, 'b> Wanted<'a, 'b> {
    /// Nothing yet, from `store`, whose records `held` makes durable, never
    /// fetching `skip`.
    fn new(store: &'a Store, held: &'a Batch<'b, Native>, skip: &'a HashSet<ObjectId>) -> Self {
        Self {
            store,
            held,
            skip,
            seen: HashSet::new(),
            ids: Vec::new(),
            landings: HashSet::new(),
            unlanded: HashMap::new(),
        }
    }

    /// Queues `id`, unless it is skipped or queued, or this node holds it.
    /// Returns whether this node holds it.
    fn want(&mut self, id: ObjectId) -> Result<bool, StoreError> {
        if self.skip.contains(&id) || self.seen.contains(&id) {
            return Ok(false);
        }
        if self.held.depend(id)? {
            return Ok(true);
        }
        self.seen.insert(id);
        self.ids.push(id);
        Ok(false)
    }

    /// Queues `source` and, if it is an acceptance, what it landed,
    /// recursively, whether this node fetches it or holds it.
    fn land(&mut self, source: Source) -> Result<(), StoreError> {
        let mut next = vec![source];
        while let Some(source) = next.pop() {
            let id = source.id();
            if !self.landings.insert(id) {
                continue;
            }
            let held = self.want(id)?;
            let Source::Target(acceptance) = source else {
                continue;
            };
            let landed = match self.unlanded.remove(&id) {
                Some(landed) => landed,
                None if held => self.store.get(acceptance)?.body().landed.clone(),
                None => continue,
            };
            next.extend(landed);
        }
        Ok(())
    }

    /// Takes `object`, just fetched as `id`: queues the records it refers to,
    /// and what it landed if its landings come with it.
    fn fetched(&mut self, id: ObjectId, object: &Object) -> Result<(), StoreError> {
        for (dependency, _) in Dependencies::of(object).records {
            self.want(dependency)?;
        }
        if let Object::Acceptance(acceptance) = object {
            let landed = acceptance.body().landed.clone();
            if self.landings.contains(&id) {
                for source in landed {
                    self.land(source)?;
                }
            } else {
                self.unlanded.insert(id, landed);
            }
        }
        Ok(())
    }
}

/// A union-find over items by position: joins items into groups, each
/// named by its first item.
struct Groups(Vec<usize>);

impl Groups {
    /// `len` items, each in its own group.
    fn new(len: usize) -> Self {
        Self((0..len).collect())
    }

    /// Returns the first item of the group holding item `at`.
    fn root(&mut self, mut at: usize) -> usize {
        while self.0[at] != at {
            self.0[at] = self.0[self.0[at]];
            at = self.0[at];
        }
        at
    }

    /// Joins the groups of `a` and `b`.
    fn join(&mut self, a: usize, b: usize) {
        let (a, b) = (self.root(a), self.root(b));
        self.0[a.max(b)] = a.min(b);
    }
}

impl Transfer {
    /// Adds `revisions`, each in one request with its recipe, if `recipes` has it and
    /// no earlier one brings it, and with the reserved statements of `statements` about it (such as its conflicts or its abandonment) and the
    /// statements those need, so the remote never has a revision without them.
    /// Those statements go after the last revision they need, in one request
    /// with every revision from the first one they are about. Returns the other
    /// statements.
    fn add_revisions(
        &mut self,
        revisions: &[(RevisionId, Revision)],
        mut recipes: HashSet<RecipeId>,
        statements: Vec<(StatementId, Statement)>,
    ) -> Vec<(StatementId, Statement)> {
        let sent: HashMap<RecordId, usize> = revisions
            .iter()
            .enumerate()
            .map(|(at, &(id, _))| (RecordId::Revision(id), at))
            .collect();
        let position = Self::positions(&statements);
        let mut with: Vec<bool> = statements
            .iter()
            .map(|(_, statement)| {
                statement.kind.is_reserved() && sent.contains_key(&statement.subject)
            })
            .collect();
        let mut groups = Groups::new(statements.len());
        for at in (0..statements.len()).rev() {
            if !with[at] {
                continue;
            }
            for (needed, _) in Dependencies::of_statement(&statements[at].1).records {
                if let Some(&other) = position.get(&needed) {
                    with[other] = true;
                    groups.join(at, other);
                }
            }
        }
        let mut spans: HashMap<usize, (usize, usize)> = HashMap::new();
        for (at, (_, statement)) in statements.iter().enumerate() {
            if let Some(&revision) = sent.get(&statement.subject)
                && with[at]
            {
                let span = spans.entry(groups.root(at)).or_insert((usize::MAX, 0));
                if statement.kind.is_reserved() {
                    span.0 = span.0.min(revision);
                }
                span.1 = span.1.max(revision);
            }
        }
        let mut joined = vec![false; revisions.len()];
        let mut after = vec![Vec::new(); revisions.len()];
        for &(first, last) in spans.values() {
            joined[first + 1..=last].fill(true);
        }
        for at in (0..statements.len()).filter(|&at| with[at]) {
            after[spans[&groups.root(at)].1].push(statements[at].0);
        }
        for (((id, revision), joined), after) in revisions.iter().zip(joined).zip(after) {
            if joined {
                self.joined.insert((*id).into());
            }
            self.ids.push((*id).into());
            if let Work::Plan(recipe) = revision.work
                && recipes.remove(&recipe)
            {
                self.joined.insert(recipe.into());
                self.ids.push(recipe.into());
            }
            self.revisions.insert(
                (*id).into(),
                (revision.change, revision.predecessors.clone()),
            );
            for statement in after {
                self.joined.insert(statement.into());
                self.ids.push(statement.into());
            }
        }
        statements
            .into_iter()
            .zip(with)
            .filter_map(|(statement, with)| (!with).then_some(statement))
            .collect()
    }

    /// Adds `statements`, each after those of them it needs. The statements
    /// about one record, with those they need or that need them, go in one
    /// request. So a landing waiting on the record never takes a result whose
    /// replacement, or the change's abandonment, is still to come.
    fn add_statements(&mut self, statements: &[(StatementId, Statement)]) {
        let position = Self::positions(statements);
        let mut groups = Groups::new(statements.len());
        let mut about: HashMap<RecordId, usize> = HashMap::new();
        for (at, (_, statement)) in statements.iter().enumerate() {
            let same_subject = *about.entry(statement.subject).or_insert(at);
            let needed = Dependencies::of_statement(statement)
                .records
                .into_iter()
                .filter_map(|(id, _)| position.get(&id).copied());
            for other in iter::once(same_subject).chain(needed) {
                groups.join(at, other);
            }
        }
        let mut members: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for at in 0..statements.len() {
            members.entry(groups.root(at)).or_default().push(at);
        }
        for members in members.into_values() {
            for (nth, at) in members.into_iter().enumerate() {
                let id = statements[at].0.into();
                if nth > 0 {
                    self.joined.insert(id);
                }
                self.ids.push(id);
            }
        }
    }

    /// Returns the position of each of `statements` in the list.
    fn positions(statements: &[(StatementId, Statement)]) -> HashMap<ObjectId, usize> {
        statements
            .iter()
            .enumerate()
            .map(|(at, &(id, _))| (id.into(), at))
            .collect()
    }

    /// Returns the heads that the changes of `revisions`, sent in one request,
    /// must have on the remote before it: the heads left by the earlier
    /// requests. Then updates those heads as the request will.
    fn expect(&mut self, revisions: &[ObjectId]) -> Vec<Expected> {
        let mut expect: Vec<Expected> = Vec::new();
        for id in revisions {
            let (change, predecessors) = &self.revisions[id];
            let heads = self.heads.entry(*change).or_default();
            if !expect.iter().any(|expected| expected.change == *change) {
                expect.push(Expected {
                    change: *change,
                    heads: heads.clone(),
                });
            }
            heads.retain(|head| !predecessors.contains(head));
            heads.push((*id).into());
        }
        expect
    }
}

/// A copied stack. Publish the statements before their revisions.
pub(crate) struct Adoption {
    pub head: RevisionId,
    pub changes: Vec<ChangeId>,
    pub payloads: Vec<EncodedObject>,
    pub statements: Vec<EncodedObject>,
    pub revisions: Vec<EncodedObject>,
}

impl<'a> Sync<'a> {
    /// The most events one page of [`Sync::moved`] asks for: as many as a
    /// server sends.
    const EVENTS: u32 = 1024;

    /// Syncs `store` with `remote`, as the node `node`, for `user`. The user
    /// may write everything until [`Sync::writing`] says otherwise.
    ///
    /// # Errors
    ///
    /// Fails if the local founding policy cannot be verified or the remote
    /// cannot supply the same first policy acceptance.
    pub fn new(
        store: &'a Store,
        remote: &'a Remote,
        node: PrincipalName,
        user: Principal,
    ) -> Result<Self, SyncError> {
        if store.head(&TargetName::POLICY)?.is_some() {
            let expected = store.repository_id().map_err(RemoteError::from)?;
            Unverified::check_identity(expected, remote.identity()?).map_err(RemoteError::from)?;
        }
        Ok(Self::connected(store, remote, node, user))
    }

    /// Reuses a remote whose genesis the workspace checked on connection.
    pub(crate) fn connected(
        store: &'a Store,
        remote: &'a Remote,
        node: PrincipalName,
        user: Principal,
    ) -> Self {
        Self {
            store,
            remote,
            node: Principal::Node(node),
            user,
            writes: PathAccess::uniform(Level::Write),
            pack_limit: Pack::LIMIT,
        }
    }

    /// Returns this sync, knowing the user may only write `paths`, so a push
    /// the remote would refuse fails before sending anything.
    #[must_use]
    pub fn writing(self, paths: PathAccess) -> Self {
        Self {
            writes: paths,
            ..self
        }
    }

    /// Returns this sync, pushing requests of at most `limit` bytes.
    #[cfg(test)]
    fn with_pack_limit(self, limit: usize) -> Self {
        Self {
            pack_limit: limit,
            ..self
        }
    }

    /// Fetches as the module docs describe: the chains of the targets this node
    /// follows and of `targets`, then the records of `changes` and of the
    /// changes this node knows that moved since `cursor` (the remote's event
    /// cursor as of the last fetch). Without a cursor, fetches the records of
    /// every change it knows.
    ///
    /// # Errors
    ///
    /// Fails like [`Sync::fetch_chains`] and [`Sync::fetch_changes`].
    pub fn fetch(
        &self,
        targets: &[TargetName],
        changes: &[ChangeId],
        cursor: Option<&Cursor>,
    ) -> Result<Fetch, SyncError> {
        // INVARIANT: read first, so what moves while this fetches is fetched again.
        let moved = self.moved(cursor)?;
        let (advanced, landed) = self.chains(targets)?;
        let mut wanted: Vec<ChangeId> = match &moved.changes {
            Some(moved) if moved.is_empty() => Vec::new(),
            Some(moved) => {
                let index = Index::open(self.store)?;
                moved
                    .iter()
                    .copied()
                    .filter(|&change| !index.revisions(change).is_empty())
                    .collect()
            }
            None => Index::open(self.store)?.changes().collect(),
        };
        wanted.extend(changes.iter().chain(&landed));
        wanted.sort_unstable();
        wanted.dedup();
        Ok(Fetch {
            advanced,
            fetched: self.fetch_changes(&wanted)?,
            cursor: moved.cursor,
        })
    }

    /// Fetches the chains of `policy`, of the targets this node holds, and of
    /// `more`, with what they landed, as the module docs describe. Returns the
    /// targets that moved, `policy` first. Also learns the names of all the
    /// remote's targets, so it can describe acceptances of targets this node
    /// doesn't follow.
    ///
    /// # Errors
    ///
    /// Fails if the remote doesn't have a target of `more`, a target's chain
    /// differs from the remote's, an acceptance doesn't verify, or the remote or
    /// the store fails.
    pub fn fetch_chains(&self, more: &[TargetName]) -> Result<Vec<Advanced>, SyncError> {
        let (advanced, landed) = self.chains(more)?;
        self.fetch_changes(&landed)?;
        Ok(advanced)
    }

    /// Does what [`Sync::fetch_chains`] does, except fetching the records of
    /// the changes that landed: it returns those changes for the caller to
    /// fetch.
    fn chains(&self, more: &[TargetName]) -> Result<(Vec<Advanced>, Vec<ChangeId>), SyncError> {
        let remote: HashMap<TargetName, Head> = self
            .remote
            .targets()?
            .into_iter()
            .map(|target| (target.name, target.head))
            .collect();
        for name in remote.keys() {
            self.store.name_target(name)?;
        }
        let held_targets = self.store.targets()?;
        let has_targets = held_targets
            .iter()
            .any(|target| *target != TargetName::POLICY);
        let mut follow = Vec::new();
        let mut seen = HashSet::new();
        for target in more {
            if !remote.contains_key(target) {
                return Err(SyncError::UnknownTarget(target.clone()));
            }
        }
        for target in held_targets.into_iter().chain(more.iter().cloned()) {
            if target != TargetName::POLICY && seen.insert(target.clone()) {
                follow.push(target);
            }
        }
        let mut chains = Vec::new();
        for target in [TargetName::POLICY].into_iter().chain(follow) {
            if let Some(&head) = remote.get(&target) {
                chains.extend(self.chain(target, head, has_targets)?);
            }
        }
        if has_targets {
            self.trim_unmet(&mut chains)?;
        }
        self.verify(&chains)?;
        if let Some(chain) = chains.first_mut()
            && chain.target == TargetName::POLICY
            && chain.from.is_none()
        {
            let history = &mut chain.acceptances;
            let prefix = history.len() - 1;
            let genesis = history[0].0;
            let records: Vec<_> = history
                .drain(..prefix)
                .map(|(_, entry)| entry.encode())
                .collect();
            self.store.write_all(&records)?;
            let write = self.store.durable_write();
            write
                .stage(
                    self.store.root().join(Store::<Native>::IDENTITY),
                    format!("{genesis}\n").as_bytes(),
                )
                .map_err(StoreError::from)?;
            write.commit().map_err(StoreError::from)?;
        }
        let appending: HashSet<ObjectId> = chains
            .iter()
            .flat_map(|chain| &chain.acceptances)
            .map(|&(id, _)| id.into())
            .collect();
        let _held = self.store.hold_objects()?;
        let held = self.store.batch();
        let mut wanted = Wanted::new(self.store, &held, &appending);
        for chain in &chains {
            for (_, acceptance) in &chain.acceptances {
                for &source in &acceptance.body().landed {
                    wanted.land(source)?;
                }
            }
        }
        let records = self.closure(wanted)?;
        held.commit()?;

        let mut revised = Self::revised(&records)?;
        revised.sort_unstable();
        revised.dedup();
        self.remember_published(revised.iter().copied())?;
        self.write(records)?;
        let mut advanced = Vec::new();
        for chain in chains {
            let acceptances: Vec<_> = chain.acceptances.into_iter().map(|(_, a)| a).collect();
            self.store
                .append_fetched(&chain.target, chain.from, &acceptances)?;
            advanced.push(Advanced {
                target: chain.target,
                from: chain.from,
                to: chain.to,
            });
        }
        Ok((advanced, revised))
    }

    /// Returns the acceptances of `target` after the last one this node holds,
    /// up to `theirs`, the remote's head. If this node holds nothing of
    /// `target`, fetches the full policy log for verification and only the
    /// tip of other targets on clone. Later fetches request the available
    /// history of newly followed targets. Returns `None` if none are new.
    /// Fails with [`SyncError::Diverged`] if a held entry disagrees with
    /// the advertised tip, or [`SyncError::Unverified`] if the log misses
    /// that tip. The log may extend beyond it.
    fn chain(
        &self,
        target: TargetName,
        theirs: Head,
        has_targets: bool,
    ) -> Result<Option<Chain>, SyncError> {
        let ours = self.store.head(&target)?;
        if ours == Some(theirs) {
            return Ok(None);
        }
        if ours.is_some_and(|ours| theirs.seq <= ours.seq)
            && self
                .store
                .acceptance_at(target.id(), theirs.seq)?
                .is_some_and(|held| held != theirs.acceptance)
        {
            return Err(SyncError::Diverged(target));
        }
        let full = ours.is_none() && (target == TargetName::POLICY || has_targets);
        let query = LogQuery {
            target: target.clone(),
            since: ours.map_or(if full { 0 } else { theirs.seq }, |ours| ours.seq),
            limit: None,
        };
        let mut entries = self.remote.log(&query)?.into_iter();
        if let Some(ours) = ours {
            match entries.next() {
                Some(entry) if entry.id == ours.acceptance => {}
                Some(entry) if entry.acceptance.body().seq > ours.seq => {
                    return Err(SyncError::Truncated {
                        target,
                        seq: ours.seq,
                    });
                }
                _ => return Err(SyncError::Diverged(target)),
            }
        }
        let mut acceptances = Vec::new();
        let mut before = ours;
        for entry in entries {
            let body = entry.acceptance.body();
            let unverified = |why| SyncError::Unverified {
                target: Box::new(target.clone()),
                seq: body.seq,
                why,
            };
            if entry.acceptance.encode().id() != entry.id.into() || body.target != target.id() {
                return Err(unverified(Unverified::Id(entry.id)));
            }
            if body.seq == theirs.seq && entry.id != theirs.acceptance {
                return Err(unverified(Unverified::Id(theirs.acceptance)));
            }
            let follows = body.seq < u64::MAX
                && match before {
                    Some(before) => {
                        body.seq == before.seq + 1 && body.prev == Some(before.acceptance)
                    }
                    None => {
                        (target != TargetName::POLICY || body.seq == 0)
                            && body.seq >= query.since
                            && body.seq <= theirs.seq
                            && body.prev.is_none() == (body.seq == 0)
                    }
                };
            if !follows {
                return Err(unverified(Unverified::Order));
            }
            before = Some(Head {
                seq: body.seq,
                acceptance: entry.id,
            });
            acceptances.push((entry.id, entry.acceptance));
        }
        let Some(to) = before.filter(|to| to.seq >= theirs.seq) else {
            return Err(SyncError::Unverified {
                target: Box::new(target),
                seq: theirs.seq,
                why: Unverified::Order,
            });
        };
        if acceptances.is_empty() {
            return Ok(None);
        }
        Ok(Some(Chain {
            target,
            from: ours,
            to,
            acceptances,
        }))
    }

    /// Trims newly followed non-`policy` chains down to their tip unless they
    /// meet a held chain or another chain in `chains`: from seq 0 if one of
    /// their acceptances lands a held acceptance, or from the earliest
    /// acceptance landed by a held chain's kept suffix. Repeats until nothing
    /// widens.
    fn trim_unmet(&self, chains: &mut [Chain]) -> Result<(), SyncError> {
        let mut keep_from: Vec<usize> = chains
            .iter()
            .map(|chain| {
                if chain.from.is_some() || chain.target == TargetName::POLICY {
                    0
                } else {
                    chain.acceptances.len() - 1
                }
            })
            .collect();
        for (i, start) in keep_from.iter_mut().enumerate() {
            if *start > 0 && self.meets_held(i, chains)? {
                *start = 0;
            }
        }
        if keep_from.iter().all(|&start| start == 0) {
            return Ok(());
        }
        let mut landed = self.landed_by_held(chains, &keep_from)?;
        loop {
            let mut changed = false;
            for i in 0..chains.len() {
                if keep_from[i] == 0 {
                    continue;
                }
                let Some(idx) = chains[i].acceptances[..keep_from[i]]
                    .iter()
                    .position(|(id, _)| landed.contains(id))
                else {
                    continue;
                };
                let old = mem::replace(&mut keep_from[i], idx);
                changed = true;
                for (_, acceptance) in &chains[i].acceptances[idx..old] {
                    Self::collect_landed_targets(acceptance, &mut landed);
                }
            }
            if !changed {
                break;
            }
        }
        for (chain, start) in chains.iter_mut().zip(keep_from) {
            if start > 0 {
                chain.acceptances.drain(..start);
            }
        }
        Ok(())
    }

    /// Returns every target acceptance landed by a non-`policy` chain this node
    /// holds or the kept suffix of one in `chains`.
    fn landed_by_held(
        &self,
        chains: &[Chain],
        keep_from: &[usize],
    ) -> Result<HashSet<AcceptanceId>, SyncError> {
        let mut landed = HashSet::new();
        for (chain, &start) in chains.iter().zip(keep_from) {
            if chain.target != TargetName::POLICY {
                for (_, acceptance) in &chain.acceptances[start..] {
                    Self::collect_landed_targets(acceptance, &mut landed);
                }
            }
        }
        for target in self.store.targets()? {
            if target == TargetName::POLICY {
                continue;
            }
            for id in self.store.log(&target)? {
                Self::collect_landed_targets(&self.store.get(id)?, &mut landed);
            }
        }
        Ok(landed)
    }

    /// Inserts every target acceptance landed by `acceptance` into `out`.
    fn collect_landed_targets(acceptance: &Acceptance, out: &mut HashSet<AcceptanceId>) {
        for source in &acceptance.body().landed {
            if let Source::Target(other) = *source {
                out.insert(other);
            }
        }
    }

    /// Returns whether any acceptance of `chains[self_idx]` landed an
    /// acceptance on a non-`policy` chain this node holds or another chain in
    /// `chains`.
    fn meets_held(&self, self_idx: usize, chains: &[Chain]) -> Result<bool, SyncError> {
        for (_, acceptance) in &chains[self_idx].acceptances {
            for source in &acceptance.body().landed {
                if let Source::Target(landed) = *source
                    && self.holds_acceptance(landed, self_idx, chains)?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Returns whether `id` is on a non-`policy` chain this node already holds
    /// or on another chain in `chains` (besides `self_idx`).
    fn holds_acceptance(
        &self,
        id: AcceptanceId,
        self_idx: usize,
        chains: &[Chain],
    ) -> Result<bool, SyncError> {
        if chains.iter().enumerate().any(|(idx, chain)| {
            idx != self_idx
                && chain.target != TargetName::POLICY
                && chain
                    .acceptances
                    .iter()
                    .any(|&(acceptance, _)| acceptance == id)
        }) {
            return Ok(true);
        }
        let acceptance = match self.store.get(id) {
            Ok(acceptance) => acceptance,
            Err(StoreError::NotFound(_)) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let body = acceptance.body();
        Ok(body.target != TargetName::POLICY.id()
            && self.store.acceptance_at(body.target, body.seq)? == Some(id))
    }

    /// Verifies acceptance times, signatures and policy succession in `chains`.
    /// Pass the `policy` chain first if present. Loads each policy advance
    /// after checking its signature.
    /// Fails if a chain is invalid, a governing policy cannot be read, or
    /// the identity provider changes.
    fn verify(&self, chains: &[Chain]) -> Result<(), SyncError> {
        let first = match self.store.held(TargetName::POLICY.id())? {
            Some(held) => self
                .store
                .acceptance_at(TargetName::POLICY.id(), *held.start())?
                .map(|id| self.store.get(id))
                .transpose()?,
            None => chains
                .iter()
                .find(|chain| chain.target == TargetName::POLICY)
                .and_then(|chain| chain.acceptances.first())
                .map(|(_, acceptance)| acceptance.clone()),
        };
        let mut policies: HashMap<AcceptanceId, Policy> = HashMap::new();
        for chain in chains {
            let mut last_time = chain
                .from
                .map(|head| self.store.get(head.acceptance))
                .transpose()?
                .map(|entry| entry.body().timestamp);
            for (id, acceptance) in &chain.acceptances {
                let body = acceptance.body();
                let unverified = |why| SyncError::Unverified {
                    target: Box::new(chain.target.clone()),
                    seq: body.seq,
                    why,
                };
                if last_time.is_some_and(|time| body.timestamp < time) {
                    return Err(unverified(Unverified::Order));
                }
                last_time = Some(body.timestamp);
                let load = |id, state| {
                    self.fetch_snapshot(RecordId::Acceptance(id), state, &[])?;
                    let policy = Policy::of_snapshot(self.store, state)?
                        .ok_or_else(|| unverified(Unverified::NoPolicy))?;
                    if policy.authority(&TargetName::POLICY).is_none() {
                        return Err(unverified(Unverified::NoAuthority));
                    }
                    Ok::<_, SyncError>(policy)
                };
                let governing = Policy::governing(*id, body)
                    .map_err(|error| unverified(Unverified::Policy(error)))?;
                let policy = match policies.entry(governing) {
                    Entry::Occupied(policy) => policy.into_mut(),
                    Entry::Vacant(vacant) => {
                        let state = if governing == *id {
                            body.state
                        } else {
                            self.policy_state(governing, first.as_ref())?
                                .ok_or_else(|| unverified(Unverified::OffChain(governing)))?
                        };
                        vacant.insert(load(governing, state)?)
                    }
                };
                policy
                    .verify(&chain.target, acceptance)
                    .map_err(unverified)?;
                if chain.target == TargetName::POLICY && body.seq != 0 {
                    let next = load(*id, body.state)?;
                    policy.successor(&next)?;
                    policies.insert(*id, next);
                }
            }
        }
        Ok(())
    }

    /// Returns the snapshot of the `policy` acceptance `id`, if it is on this
    /// node's chain of `policy`, which it verified when it appended it, or
    /// before it: `first`, the chain's first acceptance, leads back to it
    /// through the verified predecessors stored outside the tip log.
    fn policy_state(
        &self,
        id: AcceptanceId,
        first: Option<&Acceptance>,
    ) -> Result<Option<TreeId>, SyncError> {
        let policy = |id: AcceptanceId| -> Result<_, SyncError> {
            Ok(self.stored(id)?.filter(|acceptance| {
                let body = acceptance.body();
                body.target == TargetName::POLICY.id() && Policy::governing(id, body).is_ok()
            }))
        };
        let Some(acceptance) = policy(id)? else {
            return Ok(None);
        };
        let body = acceptance.body();
        let on_chain = match first {
            Some(first) if body.seq < first.body().seq => {
                let mut at = first.body().prev;
                let mut seq = first.body().seq - 1;
                while let Some(prev) = at.filter(|&prev| prev != id && seq > body.seq) {
                    let Some(before) = policy(prev)?.filter(|before| before.body().seq == seq)
                    else {
                        break;
                    };
                    at = before.body().prev;
                    seq -= 1;
                }
                at == Some(id) && seq == body.seq
            }
            _ => self.store.acceptance_at(body.target, body.seq)? == Some(id),
        };
        Ok(on_chain.then_some(body.state))
    }

    /// Returns the remote's cursor after its events since `since`, and the
    /// changes those events say moved: those with a new revision, or a
    /// statement issued about them or about a statement about them. Without
    /// `since`, or if the remote no longer has those events, or its op log is
    /// of another generation (as after a restore), returns the remote's current
    /// cursor and no changes: every change may have moved.
    ///
    /// # Errors
    ///
    /// Fails if the remote or the store fails.
    pub fn moved(&self, since: Option<&Cursor>) -> Result<Moved, SyncError> {
        let kinds = ["revision.created", "statement.issued"]
            .into_iter()
            .filter_map(|kind| kind.parse().ok())
            .collect();
        let mut query = EventsQuery {
            kind: List(kinds),
            limit: Some(Self::EVENTS),
            ..EventsQuery::default()
        };
        let everything = |query: &mut EventsQuery| {
            query.cursor = None;
            query.generation = None;
            let page = self.remote.events(query)?;
            Ok(Moved {
                cursor: Cursor {
                    generation: page.generation,
                    next: page.next,
                },
                changes: None,
            })
        };
        let Some(since) = since else {
            return everything(&mut query);
        };
        let mut cursor = since.clone();
        let mut events = Vec::new();
        loop {
            query.cursor = Some(cursor.next);
            query.generation = Some(cursor.generation.clone());
            let page = match self.remote.events(&query) {
                Err(error) if error.code() == Some(ErrorCode::Expired) => {
                    return everything(&mut query);
                }
                page => page?,
            };
            cursor.next = page.next;
            let last = page.events.len() < Self::EVENTS as usize;
            events.extend(page.events.into_iter().map(|event| event.kind));
            if last {
                break;
            }
        }
        Ok(Moved {
            cursor,
            changes: Some(self.changes_moved(&events)?),
        })
    }

    /// Returns the changes `events` name, as [`Sync::moved`] describes. A
    /// statement is traced to its subject through the events, then through this
    /// node's records. A statement about a record this node doesn't know is
    /// about no change it knows.
    fn changes_moved(&self, events: &[EventKind]) -> Result<HashSet<ChangeId>, SyncError> {
        let mut changes = HashSet::new();
        let mut revisions = HashMap::new();
        let mut subjects = HashMap::new();
        for event in events {
            match *event {
                EventKind::RevisionCreated {
                    revision, change, ..
                } => {
                    changes.insert(change);
                    revisions.insert(revision, change);
                }
                EventKind::StatementIssued {
                    statement, subject, ..
                } => {
                    subjects.insert(statement, subject);
                }
                _ => {}
            }
        }
        for &subject in subjects.values() {
            let mut subject = subject;
            let change = loop {
                match subject {
                    RecordId::Revision(id) => match revisions.get(&id) {
                        Some(&change) => break Some(change),
                        None => break self.stored(id)?.map(|revision| revision.change),
                    },
                    RecordId::Statement(id) => match subjects.get(&id) {
                        Some(&next) if next != subject => subject = next,
                        _ => match self.stored(id)? {
                            Some(statement) => subject = statement.subject,
                            None => break None,
                        },
                    },
                    RecordId::Acceptance(_) | RecordId::Snapshot(_) => break None,
                }
            };
            changes.extend(change);
        }
        Ok(changes)
    }

    /// Returns the record `id` names, if this node has it.
    fn stored<I: origin_shared::TypedId>(&self, id: I) -> Result<Option<I::Record>, StoreError> {
        match self.store.get(id) {
            Ok(record) => Ok(Some(record)),
            Err(StoreError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Fetches the records of `changes` that the remote has and this node
    /// doesn't: their revisions and the statements about them, with the records
    /// they refer to. Then fetches the records of the changes those revisions
    /// belong to, so every change this node learns of is complete. Flags the
    /// changes that diverged.
    ///
    /// # Errors
    ///
    /// Fails if the remote or the store fails.
    pub fn fetch_changes(&self, changes: &[ChangeId]) -> Result<Fetched, SyncError> {
        let mut fetched = Fetched::default();
        let mut asked: BTreeSet<ChangeId> = changes.iter().copied().collect();
        let mut next: Vec<ChangeId> = asked.iter().copied().collect();
        let _held = self.store.hold_objects()?;
        while !next.is_empty() {
            let inventories = self.remote.inventory(&InventoryRequest {
                changes: mem::take(&mut next),
            })?;
            let ids = inventories.iter().flat_map(|inventory| {
                let revisions = inventory.revisions.iter().map(|&id| ObjectId::from(id));
                revisions.chain(inventory.statements.iter().map(|&id| id.into()))
            });
            let (received, statements) = self.fetch_records(ids)?;
            fetched.statements += statements;
            for change in received {
                fetched.revisions += 1;
                if asked.insert(change) {
                    next.push(change);
                }
            }
        }
        if !asked.is_empty() {
            let mut annotations = Annotations::open(self.store)?;
            for change in asked {
                annotations.flag_divergence(change, self.node.clone())?;
            }
        }
        Ok(fetched)
    }

    /// Fetches history records `ids` and the changes they bring without following
    /// another target. Holds the shared collection lock while writing records.
    ///
    /// # Errors
    ///
    /// Fails if the remote or the store fails.
    pub fn need_records(&self, ids: &[ObjectId]) -> Result<(), SyncError> {
        let (changes, _) = {
            let _held = self.store.hold_objects()?;
            self.fetch_records(ids.iter().copied())?
        };
        if !changes.is_empty() {
            self.fetch_changes(&changes)?;
        }
        Ok(())
    }

    /// Fetches the record `id` again, for what it carries that this node lacks.
    ///
    /// # Errors
    ///
    /// Fails if the remote or the store fails.
    pub fn fetch_again(&self, id: ObjectId) -> Result<(), SyncError> {
        let _held = self.store.hold_objects()?;
        let part = self.remote.records(&FetchRecords { ids: vec![id] })?;
        Ok(self.write(part.pack.objects)?)
    }

    /// Fetches missing records and their dependencies under the caller's
    /// collection lock. Returns one change ID per new revision and the number
    /// of new statements. Fails if the remote or the store fails.
    fn fetch_records(
        &self,
        ids: impl IntoIterator<Item = ObjectId>,
    ) -> Result<(Vec<ChangeId>, usize), SyncError> {
        let held = self.store.batch();
        let skip = HashSet::new();
        let mut wanted = Wanted::new(self.store, &held, &skip);
        for id in ids {
            wanted.want(id)?;
        }
        let records = self.closure(wanted)?;
        held.commit()?;
        let received = Self::revised(&records)?;
        self.remember_published(received.iter().copied().collect::<HashSet<_>>())?;
        let statements = records
            .iter()
            .filter(|record| record.kind().ok() == Some(ObjectKind::Statement))
            .count();
        self.write(records)?;
        Ok((received, statements))
    }

    /// Writes fetched `records` in [`Sync::layers`], each durable before the next.
    fn write(&self, records: Vec<EncodedObject>) -> Result<(), StoreError> {
        for layer in Self::layers(records) {
            if !layer.is_empty() {
                self.store.write_all(&layer)?;
            }
        }
        Ok(())
    }

    /// Splits fetched `records` into layers, as a push writes them: the records
    /// others need, then statements, then revisions. So a crash never publishes
    /// a revision without what it needs or its `core.conflict`.
    fn layers(records: Vec<EncodedObject>) -> [Vec<EncodedObject>; 3] {
        let mut layers = [Vec::new(), Vec::new(), Vec::new()];
        for record in records {
            let layer = match record.kind() {
                Ok(ObjectKind::Statement) => 1,
                Ok(ObjectKind::Revision) => 2,
                _ => 0,
            };
            layers[layer].push(record);
        }
        layers
    }

    /// Returns the change of each revision in `records`.
    fn revised(records: &[EncodedObject]) -> Result<Vec<ChangeId>, SyncError> {
        let mut changes = Vec::new();
        for record in records {
            if record.kind().ok() == Some(ObjectKind::Revision) {
                let revision: Revision =
                    record.decode_as().map_err(|source| SyncError::Malformed {
                        id: record.id(),
                        source,
                    })?;
                changes.push(revision.change);
            }
        }
        Ok(changes)
    }

    /// Fetches the records `wanted` queued, and the records they refer to,
    /// recursively: a revision's base and dependencies, and a statement's
    /// subject and the statements it supersedes or promotes, but not their
    /// snapshots. An acceptance queued by [`Wanted::land`] brings what it
    /// landed; a revision's base comes alone. Each record comes with the
    /// attachment it carries, and a revision with its recipe unless the remote
    /// withholds it. Records this node already has are made durable by the batch
    /// `wanted` holds, which must commit before anything refers to them.
    fn closure(&self, mut wanted: Wanted<'_, '_>) -> Result<Vec<EncodedObject>, SyncError> {
        let mut objects = Vec::new();
        while !wanted.ids.is_empty() {
            let mut request = FetchRecords {
                ids: mem::take(&mut wanted.ids),
            };
            while !request.ids.is_empty() {
                let Part { pack, more } = self.remote.records(&request)?;
                let rest = if more {
                    let position: HashMap<ObjectId, usize> = request
                        .ids
                        .iter()
                        .enumerate()
                        .map(|(position, &id)| (id, position))
                        .collect();
                    let last = pack
                        .objects
                        .iter()
                        .filter_map(|object| position.get(&object.id()))
                        .max();
                    last.map_or_else(Vec::new, |&last| request.ids.split_off(last + 1))
                } else {
                    Vec::new()
                };
                let now = self.store.now();
                for object in pack.objects {
                    if matches!(
                        object.kind(),
                        Ok(ObjectKind::Revision | ObjectKind::Statement | ObjectKind::Acceptance)
                    ) {
                        let decoded = object.decode().map_err(|source| SyncError::Malformed {
                            id: object.id(),
                            source,
                        })?;
                        if !decoded.admissible_at(now) {
                            return Err(SyncError::Future(object.id()));
                        }
                        wanted.fetched(object.id(), &decoded)?;
                    }
                    objects.push(object);
                }
                request.ids = rest;
            }
        }
        Ok(objects)
    }

    /// Fetches the trees and blobs of the snapshot of `record` (a revision or
    /// an acceptance this node has), unless the store already holds it whole.
    /// Skips what the snapshots `have` (which the store holds whole) hold at the
    /// same path. Returns whether it fetched.
    ///
    /// # Errors
    ///
    /// Fails if the record has no snapshot, the remote doesn't have it, or the
    /// remote or the store fails.
    pub fn need(&self, record: RecordId, have: &[TreeId]) -> Result<bool, SyncError> {
        let snapshot = self
            .store
            .snapshot_of(record)?
            .ok_or(SyncError::NoSnapshot(record))?;
        self.fetch_snapshot(record, snapshot, have)
    }

    /// Fetches the whole snapshot of `record` again, whatever the store holds.
    /// Used when reading a snapshot whose root the store has finds objects
    /// missing.
    ///
    /// # Errors
    ///
    /// Fails like [`Sync::need`].
    pub fn repair(&self, record: RecordId) -> Result<(), SyncError> {
        let snapshot = self
            .store
            .snapshot_of(record)?
            .ok_or(SyncError::NoSnapshot(record))?;
        self.fetch_parts(FetchSnapshot::whole(record), Some(snapshot))
    }

    /// Does what [`Sync::need`] does, given the snapshot of `record`.
    fn fetch_snapshot(
        &self,
        record: RecordId,
        snapshot: TreeId,
        have: &[TreeId],
    ) -> Result<bool, SyncError> {
        if self.store.holds(snapshot)? {
            return Ok(false);
        }
        let request = FetchSnapshot {
            of: record,
            have: self.store.held_whole(have.iter().copied())?,
            paths: Vec::new(),
            skip: 0,
        };
        self.fetch_parts(request, Some(snapshot))?;
        Ok(true)
    }

    /// Returns whether `revision` inherits all missing content at `paths`
    /// from its base. An empty list covers the whole snapshot. Returns
    /// false if a tree needed for comparison is missing. Fails if the
    /// base record cannot be read or another store error occurs.
    fn inherits_missing(
        &self,
        revision: &Revision,
        paths: &[RepoPath],
    ) -> Result<bool, StoreError> {
        let base = self.store.base_snapshot(revision.base)?;
        match self.store.missing_changes(revision.snapshot, base, paths) {
            Ok(missing) => Ok(missing.is_empty()),
            Err(StoreError::NotFound(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Fetches `paths` from shared records reachable from `checkout`.
    /// For a local checkout, tries its base first. Further down the
    /// stack, prefers predecessors for content the draft changed.
    /// An empty list requests whole snapshots. Each fetch holds a shared
    /// lock against garbage collection. Between fetches, stops on `Ok(true)`
    /// from `ready` and continues on `Ok(false)` or `StoreError::NotFound`.
    /// Succeeds when the candidates run out. Propagates other errors from
    /// `ready` and all lookup and fetch errors.
    pub(crate) fn repair_checkout(
        &self,
        checkout: RecordId,
        paths: &[RepoPath],
        ready: impl Fn() -> Result<bool, StoreError>,
    ) -> Result<(), SyncError> {
        let mut pending = VecDeque::from([checkout]);
        let mut current_base = checkout;
        let mut seen = HashSet::new();
        let mut queried = HashSet::new();
        let mut shared = HashSet::new();
        while let Some(record) = pending.pop_back() {
            if !seen.insert(record) {
                continue;
            }
            if let RecordId::Revision(id) = record {
                let revision = self.store.get(id)?;
                let change = revision.change;
                if queried.insert(change) && self.published(change)? {
                    let inventories = self.remote.inventory(&InventoryRequest {
                        changes: vec![change],
                    })?;
                    shared.extend(inventories.into_iter().flat_map(|entry| entry.revisions));
                }
                let local = !shared.contains(&id);
                let prefer_base = record == checkout
                    || (local
                        && record == current_base
                        && self.inherits_missing(&revision, paths)?);
                if local {
                    pending.extend(revision.predecessors.into_iter().map(RecordId::Revision));
                }
                if prefer_base {
                    current_base = revision.base.into();
                    pending.push_back(current_base);
                } else if local {
                    pending.push_front(revision.base.into());
                }
                if local {
                    continue;
                }
            }
            self.need_paths(record, paths.to_vec())?;
            if !pending.is_empty() {
                match ready() {
                    Ok(true) => break,
                    Ok(false) | Err(StoreError::NotFound(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }

    /// Fetches the whole readable snapshot of `record` if the store lacks
    /// it or `paths` is empty. Otherwise, fetches only the requested paths.
    /// Holds a shared lock against garbage collection during the fetch.
    ///
    /// # Errors
    ///
    /// Fails if the remote doesn't have the record, or the remote or the store
    /// fails.
    pub fn need_paths(&self, record: RecordId, paths: Vec<RepoPath>) -> Result<(), SyncError> {
        if paths.is_empty() {
            return self.repair(record);
        }
        if self.need(record, &[])? {
            return Ok(());
        }
        let request = FetchSnapshot {
            of: record,
            have: Vec::new(),
            paths,
            skip: 0,
        };
        self.fetch_parts(request, None)
    }

    /// Fetches what `request` asks for, part after part, in one batch. With
    /// `whole`, the snapshot is fetched whole and marked as being fetched until
    /// the batch is durable.
    fn fetch_parts(
        &self,
        mut request: FetchSnapshot,
        whole: Option<TreeId>,
    ) -> Result<(), SyncError> {
        let _held = self.store.hold_objects()?;
        let batch = self.store.batch();
        let fetching = whole
            .map(|snapshot| self.store.fetching(snapshot, &batch))
            .transpose()?;
        loop {
            let part = self.remote.snapshot(&request)?;
            batch.stage_all(&part.pack.objects)?;
            if !request.advance(&part) {
                break;
            }
        }
        batch.commit()?;
        if let Some(fetching) = fetching {
            fetching.done()?;
        }
        Ok(())
    }

    /// Returns the path of the local marker recording that `change` has been shared.
    fn published_path(&self, change: ChangeId) -> std::path::PathBuf {
        self.store.root().join("published").join(change.to_string())
    }

    fn published(&self, change: ChangeId) -> Result<bool, StoreError> {
        let path = self.published_path(change);
        path.try_exists()
            .map_err(|source| StoreError::Io { path, source })
    }

    fn remember_published(
        &self,
        changes: impl IntoIterator<Item = ChangeId>,
    ) -> Result<(), StoreError> {
        let write = self.store.durable_write();
        for change in changes {
            if !self.published(change)? {
                write.stage(self.published_path(change), &[])?;
            }
        }
        Ok(write.commit()?)
    }

    /// Copies the unshared stack at `head` and its statements for `author`.
    /// Returns `None` if `local` is `author` or wrote no revision in the stack.
    /// Fails if the stack has been shared, contains records that cannot be
    /// copied, or the store or remote cannot be read.
    pub(crate) fn adopt(
        &self,
        head: RevisionId,
        local: &Principal,
        author: &Principal,
    ) -> Result<Option<Adoption>, SyncError> {
        if local == author {
            return Ok(None);
        }
        let index = Index::open(self.store)?;
        let changes = self.stack(&index, &[self.store.get(head)?.change])?;
        let mut stack = Vec::new();
        for &change in &changes {
            for &id in index.revisions(change) {
                stack.push((id, self.store.get(id)?));
            }
        }
        if !stack.iter().any(|(_, revision)| revision.author == *local) {
            return Ok(None);
        }
        let inventory = self.remote.inventory(&InventoryRequest {
            changes: changes.clone(),
        })?;
        if inventory.len() != changes.len()
            || inventory
                .iter()
                .any(|change| !change.revisions.is_empty() || !change.statements.is_empty())
        {
            return Err(SyncError::NotPrivate);
        }
        let _lock = self.store.lock_pushes()?;
        let mapping = self.store.durable_write();
        let mut fresh = HashMap::new();
        for &change in &changes {
            if self.published(change)? {
                return Err(SyncError::NotPrivate);
            }
            let path = self.store.root().join("adopted").join(change.to_string());
            let adopted = match std::fs::read_to_string(&path) {
                Ok(saved) => {
                    let (owner, id) = saved
                        .trim_end()
                        .split_once(' ')
                        .ok_or_else(|| StoreError::Malformed(path.clone()))?;
                    if owner != author.to_string() {
                        return Err(SyncError::NotPrivate);
                    }
                    id.parse()
                        .map_err(|source| StoreError::MalformedId { path, source })?
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let id = ChangeId::random().map_err(StoreError::Random)?;
                    mapping
                        .stage(path, format!("{author} {id}\n").as_bytes())
                        .map_err(StoreError::from)?;
                    id
                }
                Err(source) => return Err(StoreError::Io { path, source }.into()),
            };
            fresh.insert(change, adopted);
        }
        let mut revisions = Vec::new();
        let mut ids = HashMap::new();
        for (id, mut revision) in Self::bottom_up(stack) {
            if revision.author != *local && revision.author != *author {
                return Err(SyncError::NotPrivate);
            }
            revision.author = author.clone();
            revision.change = fresh[&revision.change];
            let base = match &mut revision.base {
                Base::Revision(id) => Some(id),
                Base::Acceptance(_) => None,
            };
            for dependency in base
                .into_iter()
                .chain(&mut revision.predecessors)
                .chain(&mut revision.deps)
            {
                *dependency = *ids.get(dependency).ok_or(SyncError::NotPrivate)?;
            }
            let encoded = revision.encode();
            ids.insert(id, encoded.id().into());
            revisions.push(encoded);
        }

        let mut ready = ids.keys().copied().map(ObjectId::from).collect();
        let mut waiting = self.about(&index, &changes, &ready)?;
        waiting.retain(|(_, statement)| {
            statement.issuer != self.node || statement.kind != Kind::DIVERGENT
        });
        let mut ordered = Vec::new();
        Self::order(&mut waiting, &mut ordered, &mut ready);
        let local_promotion = |statement: &Statement| {
            statement.issuer == self.node && statement.promoted_from.is_some()
        };
        if waiting
            .iter()
            .any(|(_, statement)| !local_promotion(statement))
        {
            return Err(SyncError::NotPrivate);
        }
        let mut payloads = Vec::new();
        let mut statements = Vec::new();
        let mut copied = HashMap::new();
        for (id, mut statement) in ordered {
            if statement.issuer == *local {
                statement.issuer = author.clone();
            } else if statement.issuer != *author && !local_promotion(&statement) {
                return Err(SyncError::NotPrivate);
            }
            if statement.verdict.is_some()
                || statement.inputs.is_some()
                || statement.promoted_from.is_some()
                || statement
                    .supersedes
                    .is_some_and(|id| !copied.contains_key(&id))
            {
                continue;
            }
            statement.subject = match statement.subject {
                RecordId::Revision(id) => RecordId::Revision(ids[&id]),
                RecordId::Statement(id) => {
                    let Some(&subject) = copied.get(&id) else {
                        continue;
                    };
                    RecordId::Statement(subject)
                }
                _ => return Err(SyncError::NotPrivate),
            };
            statement.supersedes = statement.supersedes.map(|id| copied[&id]);
            if statement.kind == Kind::CONFLICT
                && let Some(payload) =
                    Conflicts::listed(self.store, &statement)?.remap_sources(&ids)
            {
                statement.payload = Some(payload.id().into());
                payloads.push(payload);
            }
            let encoded = statement.encode();
            copied.insert(id, encoded.id().into());
            statements.push(encoded);
        }
        mapping.commit().map_err(StoreError::from)?;
        Ok(Some(Adoption {
            head: ids[&head],
            changes: fresh.into_values().collect(),
            payloads,
            statements,
            revisions,
        }))
    }

    /// Shares `changes`, and the changes below them, with the remote, as the
    /// module docs describe.
    ///
    /// # Errors
    ///
    /// Fails if a change has no revision here, is stale, or is based on an
    /// acceptance the remote doesn't have, or if the remote or the store fails.
    /// Nothing is sent then, unless the change moved on the remote while the
    /// push was sending; then the snapshots and records already sent stay on
    /// the remote.
    pub fn push(&self, changes: &[ChangeId]) -> Result<Pushed, SyncError> {
        let index = Index::open(self.store)?;
        let changes = self.stack(&index, changes)?;
        let inventories = self.inventories(&index, &changes)?;
        let mut shared: HashSet<ObjectId> = HashSet::new();
        Self::share(&mut shared, &inventories);

        let mut revisions = Vec::new();
        for &change in &changes {
            for &id in index.revisions(change) {
                if !shared.contains(&id.into()) {
                    revisions.push((id, self.store.get(id)?));
                }
            }
        }
        let revisions = Self::bottom_up(revisions);
        let mut checked = HashSet::new();
        for (id, revision) in &revisions {
            if let Base::Acceptance(base) = revision.base
                && checked.insert(base)
            {
                self.check_shared(*id, revision, base)?;
            }
            self.check_writes(revision)?;
        }

        let mut content = Vec::new();
        let mut seen = HashSet::new();
        for (id, revision) in &revisions {
            let mut have = vec![self.store.base_snapshot(revision.base)?];
            for &predecessor in &revision.predecessors {
                if shared.contains(&predecessor.into()) {
                    have.push(self.store.get(predecessor)?.snapshot);
                }
            }
            let have = self.store.held_whole(have)?;
            for placed in self
                .store
                .added(revision.snapshot, &have, &[], None)?
                .into_iter()
                .rev()
            {
                if seen.insert(placed.entry.id) {
                    content.push(placed.entry.id);
                }
            }
            if seen.insert(revision.description.into()) {
                content.push(revision.description.into());
            }
            shared.insert((*id).into());
        }
        let Statements { statements, unsent } = self.statements(&index, &changes, &mut shared)?;
        for (_, statement) in &statements {
            if let Some(payload) = statement.payload
                && self.store.contains(payload.into())?
                && seen.insert(payload.into())
            {
                content.push(payload.into());
            }
        }
        let mut recipes = HashSet::new();
        for (_, revision) in &revisions {
            if let Work::Plan(recipe) = revision.work
                && self.store.contains(recipe.into())?
            {
                recipes.insert(recipe);
            }
        }
        let objects = content.len() + revisions.len() + recipes.len() + statements.len();
        let pushed_statements = statements.len();
        let mut transfer = Transfer {
            ids: content,
            heads: inventories
                .into_iter()
                .map(|inventory| (inventory.change, inventory.heads))
                .collect(),
            ..Transfer::default()
        };
        let statements = transfer.add_revisions(&revisions, recipes, statements);
        transfer.add_statements(&statements);
        if let Err(error) = self.send(transfer) {
            if let SyncError::Remote(remote) = &error
                && remote.code() == Some(ErrorCode::Conflict)
            {
                self.inventories(&Index::open(self.store)?, &changes)?;
            }
            return Err(error);
        }
        Ok(Pushed {
            revisions: revisions.len(),
            statements: pushed_statements,
            objects,
            unsent,
        })
    }

    /// Returns what the remote holds of `changes`. Fails if the remote has a
    /// head of one that this node lacks: the change is stale.
    fn inventories(
        &self,
        index: &Index,
        changes: &[ChangeId],
    ) -> Result<Vec<Inventory>, SyncError> {
        let inventories = self.remote.inventory(&InventoryRequest {
            changes: changes.to_vec(),
        })?;
        for inventory in &inventories {
            let local = index.revisions(inventory.change);
            if let Some(&head) = inventory.heads.iter().find(|head| !local.contains(head)) {
                return Err(SyncError::Stale {
                    change: inventory.change,
                    head,
                });
            }
        }
        Ok(inventories)
    }

    /// Returns `revisions` sorted so each comes after those of them it evolves
    /// from, is based on, or depends on.
    fn bottom_up(revisions: Vec<(RevisionId, Revision)>) -> Vec<(RevisionId, Revision)> {
        let position: HashMap<RevisionId, usize> = revisions
            .iter()
            .enumerate()
            .map(|(position, &(id, _))| (id, position))
            .collect();
        let mut placed = vec![false; revisions.len()];
        let mut order = Vec::with_capacity(revisions.len());
        for start in 0..revisions.len() {
            let mut stack = vec![(start, false)];
            while let Some((at, below_placed)) = stack.pop() {
                if placed[at] {
                    continue;
                }
                if below_placed {
                    placed[at] = true;
                    order.push(at);
                    continue;
                }
                stack.push((at, true));
                let revision = &revisions[at].1;
                let base = match revision.base {
                    Base::Revision(base) => Some(base),
                    Base::Acceptance(_) => None,
                };
                let below = base.iter().chain(&revision.deps);
                for below in below.chain(&revision.predecessors) {
                    if let Some(&below) = position.get(below)
                        && !placed[below]
                    {
                        stack.push((below, false));
                    }
                }
            }
        }
        let mut revisions: Vec<_> = revisions.into_iter().map(Some).collect();
        order
            .into_iter()
            .filter_map(|at| revisions[at].take())
            .collect()
    }

    /// Adds the records of `inventories`, which the remote has, to `shared`.
    fn share(shared: &mut HashSet<ObjectId>, inventories: &[Inventory]) {
        for inventory in inventories {
            shared.extend(inventory.revisions.iter().map(|&id| ObjectId::from(id)));
            shared.extend(inventory.statements.iter().map(|&id| ObjectId::from(id)));
        }
    }

    /// Collects the statements on a stack and on those statements, skipping
    /// the records in `shared`.
    fn about(
        &self,
        index: &Index,
        changes: &[ChangeId],
        shared: &HashSet<ObjectId>,
    ) -> Result<Vec<(StatementId, Statement)>, SyncError> {
        let mut subjects: Vec<RecordId> = changes
            .iter()
            .flat_map(|&change| index.revisions(change))
            .map(|&id| RecordId::Revision(id))
            .collect();
        let mut waiting = Vec::new();
        let mut seen = HashSet::new();
        while let Some(subject) = subjects.pop() {
            for &id in index.statements(subject) {
                if !seen.insert(id) {
                    continue;
                }
                subjects.push(RecordId::Statement(id));
                if shared.contains(&id.into()) {
                    continue;
                }
                waiting.push((id, self.store.get(id)?));
            }
        }
        Ok(waiting)
    }

    /// Returns the user's statements missing from the remote for `changes`,
    /// including replies, in dependency order. Adds sendable statements and
    /// known remote dependencies to `shared`. Returns the IDs of statements
    /// withheld by [`Sync::hold_back`] or missing dependencies in `unsent`.
    fn statements(
        &self,
        index: &Index,
        changes: &[ChangeId],
        shared: &mut HashSet<ObjectId>,
    ) -> Result<Statements, SyncError> {
        let mut waiting = self.about(index, changes, shared)?;
        waiting.retain(|(_, statement)| statement.issuer == self.user);
        let optional_plan =
            |s: &Statement| s.kind == Kind::PLAN && s.verdict.is_none() && s.supersedes.is_none();
        if waiting.iter().any(|(_, s)| optional_plan(s))
            && !self.remote.whoami()?.may_annotate(&Kind::PLAN)
        {
            waiting.retain(|(_, s)| !optional_plan(s));
        }
        let mut ordered = Vec::new();
        let mut asked: HashSet<ChangeId> = changes.iter().copied().collect();
        loop {
            Self::order(&mut waiting, &mut ordered, shared);
            let mut more = Vec::new();
            for (_, statement) in &waiting {
                for (needed, kind) in Dependencies::of_statement(statement).records {
                    if !shared.contains(&needed)
                        && let Some(change) = self.change_of(needed, kind)?
                        && asked.insert(change)
                    {
                        more.push(change);
                    }
                }
            }
            if more.is_empty() {
                break;
            }
            let inventories = self.remote.inventory(&InventoryRequest { changes: more })?;
            Self::share(shared, &inventories);
        }
        Self::hold_back(&mut ordered, &mut waiting, shared);
        Ok(Statements {
            statements: ordered,
            unsent: waiting.into_iter().map(|(id, _)| id).collect(),
        })
    }

    /// Moves each statement of `waiting` whose needs are all in `shared` to
    /// `ordered`, after those it needs, and adds it to `shared`.
    fn order(
        waiting: &mut Vec<(StatementId, Statement)>,
        ordered: &mut Vec<(StatementId, Statement)>,
        shared: &mut HashSet<ObjectId>,
    ) {
        loop {
            let before = waiting.len();
            waiting.retain(|(id, statement)| {
                let ready = Dependencies::of_statement(statement)
                    .records
                    .iter()
                    .all(|(needed, _)| shared.contains(needed));
                if ready {
                    shared.insert((*id).into());
                    ordered.push((*id, statement.clone()));
                }
                !ready
            });
            if waiting.len() == before {
                break;
            }
        }
    }

    /// Moves back from `ordered` to `waiting`, and out of `shared`, each
    /// statement that one of `waiting` supersedes, and each statement that
    /// needs one moved back. Otherwise the remote could take a result without
    /// the failure that replaces it, and land with it.
    fn hold_back(
        ordered: &mut Vec<(StatementId, Statement)>,
        waiting: &mut Vec<(StatementId, Statement)>,
        shared: &mut HashSet<ObjectId>,
    ) {
        loop {
            let held: HashSet<ObjectId> = waiting
                .iter()
                .flat_map(|(id, statement)| {
                    iter::once(ObjectId::from(*id)).chain(statement.supersedes.map(Into::into))
                })
                .collect();
            let before = waiting.len();
            ordered.retain(|(id, statement)| {
                let stays = held.contains(&(*id).into())
                    || Dependencies::of_statement(statement)
                        .records
                        .iter()
                        .any(|(needed, _)| held.contains(needed));
                if stays {
                    shared.remove(&(*id).into());
                    waiting.push((*id, statement.clone()));
                }
                !stays
            });
            if waiting.len() == before {
                break;
            }
        }
    }

    /// Returns the change of the record `id` of kind `kind`: a revision's
    /// change, or the change of what a statement is about, following statements
    /// about statements. Returns `None` for other records, or if this node
    /// lacks a record on the way.
    fn change_of(
        &self,
        mut id: ObjectId,
        mut kind: ObjectKind,
    ) -> Result<Option<ChangeId>, SyncError> {
        while kind == ObjectKind::Statement {
            let Some(statement) = self.stored(StatementId::from(id))? else {
                return Ok(None);
            };
            (id, kind) = (statement.subject.into(), statement.subject.kind());
        }
        if kind != ObjectKind::Revision {
            return Ok(None);
        }
        Ok(self
            .stored(RevisionId::from(id))?
            .map(|revision| revision.change))
    }

    /// Sends the objects of `transfer`, in order, in requests of at most
    /// [`Pack::LIMIT`] bytes, keeping joined objects in the same request.
    fn send(&self, mut transfer: Transfer) -> Result<(), SyncError> {
        let ids = mem::take(&mut transfer.ids);
        let mut packer = Packer::new(self.pack_limit);
        let mut together = Vec::new();
        let mut filling = Vec::new();
        self.store.read_each(&ids, |object| {
            if !transfer.joined.contains(&object.id()) {
                let objects = mem::take(&mut together);
                self.add(&mut packer, objects, &mut filling, &mut transfer)?;
            }
            together.push(object);
            Ok::<_, SyncError>(true)
        })?;
        self.add(&mut packer, together, &mut filling, &mut transfer)?;
        if !packer.is_empty() {
            self.put(packer.finish(), &filling, &mut transfer)?;
        }
        Ok(())
    }

    /// Adds `together` to `packer`, all in one pack. If they don't fit, first
    /// sends the full pack, whose revisions are `filling`.
    fn add(
        &self,
        packer: &mut Packer,
        together: Vec<EncodedObject>,
        filling: &mut Vec<ObjectId>,
        transfer: &mut Transfer,
    ) -> Result<(), SyncError> {
        let revisions: Vec<ObjectId> = together
            .iter()
            .map(EncodedObject::id)
            .filter(|id| transfer.revisions.contains_key(id))
            .collect();
        if let Some(full) = packer.add_together(together) {
            self.put(full, &mem::take(filling), transfer)?;
        }
        filling.extend(revisions);
        Ok(())
    }

    /// Sends `pack`, whose revisions are `revisions`, on condition that their
    /// changes have the heads `transfer` expects.
    fn put(
        &self,
        pack: Pack,
        revisions: &[ObjectId],
        transfer: &mut Transfer,
    ) -> Result<(), SyncError> {
        let query = PutQuery {
            expect: List(transfer.expect(revisions)),
        };
        self.remote.push(pack, &query)?;
        self.remember_published(query.expect.0.iter().map(|expected| expected.change))?;
        Ok(())
    }

    /// Checks that the user may make the changes `revision` makes (see
    /// [`Effects`]).
    fn check_writes(&self, revision: &Revision) -> Result<(), SyncError> {
        match Effects::new(self.store, self.store, &self.writes).check(revision)? {
            Some(forbidden) => Err(forbidden.into()),
            None => Ok(()),
        }
    }

    /// Returns `changes` and every change below their revisions, following
    /// their bases and dependencies.
    fn stack(&self, index: &Index, changes: &[ChangeId]) -> Result<Vec<ChangeId>, SyncError> {
        let mut stack = Vec::new();
        let mut seen = HashSet::new();
        let mut next = changes.to_vec();
        while let Some(change) = next.pop() {
            if !seen.insert(change) {
                continue;
            }
            let revisions = index.revisions(change);
            if revisions.is_empty() {
                return Err(SyncError::UnknownChange(change));
            }
            stack.push(change);
            for &id in revisions {
                let revision = self.store.get(id)?;
                let base = match revision.base {
                    Base::Revision(base) => Some(base),
                    Base::Acceptance(_) => None,
                };
                for below in base.into_iter().chain(revision.deps) {
                    if self.store.contains(below.into())? {
                        next.push(self.store.get(below)?.change);
                    }
                }
            }
        }
        Ok(stack)
    }

    /// Checks that the remote has `base`, the acceptance the revision `id` is
    /// based on.
    fn check_shared(
        &self,
        id: RevisionId,
        revision: &Revision,
        base: AcceptanceId,
    ) -> Result<(), SyncError> {
        let body = self.store.get(base)?.body().clone();
        let unshared = |target| SyncError::Unshared {
            change: revision.change,
            revision: id,
            target,
            seq: body.seq,
        };
        let Some(target) = self.store.target_name(body.target)? else {
            return Err(unshared(None));
        };
        match self.remote.landed(&target, base, body.seq) {
            Ok(true) => Ok(()),
            Ok(false) => Err(unshared(Some(target))),
            Err(error) if error.code() == Some(ErrorCode::NotFound) => Err(unshared(Some(target))),
            Err(error) => Err(error.into()),
        }
    }
}

/// A failure to sync with a remote.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    /// The stack has been shared or includes records that cannot be copied.
    #[error(
        "cannot re-author shared work, another principal's records or dependencies outside the stack"
    )]
    NotPrivate,
    /// An author claimed a time outside the allowed clock skew.
    #[error("record {0} is more than five minutes in the future")]
    Future(ObjectId),
    /// The remote has no such target.
    #[error("the remote has no target `{0}`")]
    UnknownTarget(TargetName),
    /// A snapshot was needed of a record that has none.
    #[error("{0} has no snapshot")]
    NoSnapshot(RecordId),
    /// A push would change something the user may not.
    #[error("the remote would refuse the push, as of your rights when you last fetched")]
    Forbidden(#[from] Forbidden),
    /// The change has no revision to push.
    #[error("change {} has no revisions", .0.short())]
    UnknownChange(ChangeId),
    /// A target's chain here isn't a prefix of the remote's.
    #[error("the history of `{0}` here differs from the remote's")]
    Diverged(TargetName),
    /// The remote's chain of a target starts after this node's last acceptance
    /// of it.
    #[error("the remote holds `{target}` only from after #{seq}, the last acceptance of it here")]
    Truncated {
        /// The target.
        target: TargetName,
        /// This node's last acceptance of it.
        seq: u64,
    },
    /// A fetched acceptance doesn't verify.
    #[error("acceptance #{seq} of `{target}` from the remote doesn't verify: {why}")]
    Unverified {
        /// Its target.
        target: Box<TargetName>,
        /// Its position on the chain.
        seq: u64,
        /// Why it doesn't verify.
        #[source]
        why: Unverified,
    },
    /// The remote has a revision of a change that this node lacks: the change
    /// moved on the remote.
    #[error(
        "change {} is stale: the remote has revision {} of it, which this repository doesn't. \
         Run `origin fetch`, then `origin converge {}`",
        change.short(),
        head.short(),
        change.short()
    )]
    Stale {
        /// The change.
        change: ChangeId,
        /// The remote's head that this node lacks.
        head: RevisionId,
    },
    /// A revision to push is based on an acceptance the remote doesn't have.
    #[error(
        "revision {} of change {} is based on {} #{seq}, which the remote doesn't have: \
         start the change on a target the remote has, with `origin new --on`",
        revision.short(),
        change.short(),
        target.as_ref().map_or_else(|| "a target".to_owned(), |target| format!("`{target}`"))
    )]
    Unshared {
        /// The change.
        change: ChangeId,
        /// The revision.
        revision: RevisionId,
        /// The base's target, if this node knows its name.
        target: Option<TargetName>,
        /// The base's position on its chain.
        seq: u64,
    },
    /// The remote sent an object that doesn't decode.
    #[error("cannot decode remote object {id}")]
    Malformed {
        /// The object.
        id: ObjectId,
        /// What is wrong.
        source: DecodeError,
    },
    /// The remote failed.
    #[error(transparent)]
    Remote(#[from] RemoteError),
    /// A fetched policy cannot be read.
    #[error(transparent)]
    Policy(#[from] PolicyError),
    /// Objects cannot be read or written.
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[cfg(test)]
mod tests;
