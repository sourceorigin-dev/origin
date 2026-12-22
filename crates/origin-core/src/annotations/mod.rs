//! Statements: issuing them, reading them, promoting them by input digest,
//! and dropping their payloads once their retention ends.
//!
//! Core acts only on the reserved kinds, [`Kind::ABANDON`], [`Kind::BLOCKED`],
//! [`Kind::CONFLICT`] and [`Kind::DIVERGENT`], and only when they come from
//! the issuers [`RevisionView::authorizes`] allows. Any other kind means
//! whatever its issuer means by it. Supersession only counts within one
//! issuer: if a statement names another issuer's statement as the one it
//! supersedes, that statement still stands. [`Annotations::supersede`]
//! supersedes an issuer's current statement atomically, so two calls at
//! once on one store never supersede the same statement.

mod promotion;
mod retention;

use std::collections::HashSet;

use origin_platform::{Native, Platform};
use origin_shared::api::Annotation;
use origin_shared::{
    ChangeId, EncodedObject, Kind, Principal, Record, RecordId, Revision, RevisionId, Statement,
    StatementId,
};

use crate::index::Index;
use crate::store::{Store, StoreError};

pub use promotion::{Claim, InvalidPromotion};
pub use retention::Dropped;

/// The statements in a store, found through its index.
#[derive(Debug)]
pub struct Annotations<'a, P = Native> {
    store: &'a Store<P>,
    index: Index,
}

impl<'a, P: Platform> Annotations<'a, P> {
    /// Reads the statements of `store` through `index`.
    pub fn new(store: &'a Store<P>, index: Index) -> Self {
        Self { store, index }
    }

    /// Reads the statements of `store`, opening its index.
    ///
    /// # Errors
    ///
    /// Fails if the index cannot be opened, like [`Index::open`].
    pub fn open(store: &'a Store<P>) -> Result<Self, StoreError> {
        Ok(Self::new(store, Index::open(store)?))
    }

    /// Returns the index the statements are found through.
    #[must_use]
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// Returns the index, so the next user can reuse it.
    #[must_use]
    pub fn into_index(self) -> Index {
        self.index
    }

    /// Brings the index up to date with the records written since it was read.
    /// See [`Index::refresh`].
    ///
    /// # Errors
    ///
    /// Fails like [`Index::refresh`].
    pub fn refresh(&mut self) -> Result<(), StoreError> {
        self.index.refresh(self.store)
    }

    /// Checks and writes a statement and its payload, returning the
    /// statement's id. Issuing a statement the store already has writes
    /// nothing new.
    ///
    /// # Errors
    ///
    /// Fails if the statement supersedes one from another issuer, is a
    /// promotion that [`Store::claim`] refuses, or is of a reserved kind its
    /// issuer may not issue, or if records cannot be read or written.
    pub fn issue(
        &self,
        statement: &Statement,
        payload: Option<EncodedObject>,
    ) -> Result<StatementId, AnnotateError> {
        if !self.store.authorizes(statement)? {
            return Err(AnnotateError::Reserved {
                kind: statement.kind.clone(),
                issuer: statement.issuer.clone(),
            });
        }
        if statement.promoted_from.is_some() {
            self.store
                .claim(statement.encode().id().into(), statement.clone())??;
        }
        if let Some(superseded) = statement.supersedes {
            let issuer = self.store.get(superseded)?.issuer;
            if issuer != statement.issuer {
                return Err(AnnotateError::ForeignSupersession {
                    superseded,
                    issuer,
                    by: statement.issuer.clone(),
                });
            }
        }
        Ok(self.write(statement, payload)?)
    }

    /// Issues `statement` so that it supersedes its issuer's
    /// [current](Self::current) statement of the same kind about the same
    /// subject, and returns it with its id. A statement without a verdict, of a
    /// kind that isn't reserved, withdraws the current one. It issues under a
    /// lock, so two issued at once in this store never supersede the same one;
    /// afterwards, these annotations' index lacks the new statement.
    ///
    /// # Errors
    ///
    /// Fails like [`Annotations::issue`], or with
    /// [`AnnotateError::NothingToWithdraw`] if a withdrawal finds no current
    /// statement with a verdict.
    pub fn supersede(
        &mut self,
        mut statement: Statement,
        payload: Option<EncodedObject>,
    ) -> Result<(StatementId, Statement), AnnotateError> {
        let _lock = self.store.lock_supersession()?;
        self.index = Index::open(self.store)?;
        statement.supersedes =
            self.current(statement.subject, &statement.kind, &statement.issuer)?;
        if statement.verdict.is_none() && !statement.kind.is_reserved() {
            let withdrawable = match statement.supersedes {
                Some(current) => !self.store.get(current)?.withdraws(),
                None => false,
            };
            if !withdrawable {
                return Err(AnnotateError::NothingToWithdraw {
                    kind: statement.kind,
                    subject: statement.subject,
                });
            }
        }
        let id = self.issue(&statement, payload)?;
        Ok((id, statement))
    }

    /// Writes `payload`, then `statement`, and returns the statement's id. The
    /// payload is durable before anything refers to it. It holds objects while
    /// writing, so garbage collection cannot delete the payload before the
    /// statement refers to it.
    fn write(
        &self,
        statement: &Statement,
        payload: Option<EncodedObject>,
    ) -> Result<StatementId, StoreError> {
        let _held = self.store.hold_objects()?;
        if let Some(payload) = payload {
            self.store.write_all(&[payload])?;
        }
        let encoded = statement.encode();
        self.store.write_all(std::slice::from_ref(&encoded))?;
        Ok(encoded.id().into())
    }

    /// Returns the first statement that supersedes `statement`, whose id is
    /// `id`, and comes from the same issuer.
    fn superseded_by(
        &self,
        id: StatementId,
        statement: &Statement,
    ) -> Result<Option<StatementId>, StoreError> {
        for &superseder in self.index.superseders(id) {
            if self.store.get(superseder)?.issuer == statement.issuer {
                return Ok(Some(superseder));
            }
        }
        Ok(None)
    }

    /// Returns the statements about `subject`, in arrival order, each marked
    /// with whether its claim holds, as [`Annotations::claims`] decides. This
    /// lets readers such as CI runners count results the same way the landing
    /// queue does.
    ///
    /// # Errors
    ///
    /// Fails if a statement, or a record or tree needed to check the claims,
    /// cannot be read.
    pub fn about(&self, subject: RecordId) -> Result<Vec<Annotation>, StoreError> {
        let mut listed = self.listed(subject)?;
        let holding: HashSet<StatementId> =
            self.claims_of(&listed)?.iter().map(Claim::id).collect();
        for annotation in &mut listed {
            annotation.holds = holding.contains(&annotation.id);
        }
        Ok(listed)
    }

    /// Returns the statements about `subject`, in arrival order, without
    /// checking which ones hold.
    ///
    /// # Errors
    ///
    /// Fails if a statement cannot be read.
    fn listed(&self, subject: RecordId) -> Result<Vec<Annotation>, StoreError> {
        self.index
            .statements(subject)
            .iter()
            .map(|&id| {
                let statement = self.store.get(id)?;
                Ok(Annotation {
                    id,
                    superseded_by: self.superseded_by(id, &statement)?,
                    statement,
                    holds: false,
                })
            })
            .collect()
    }

    /// Returns the latest statement of `kind` from `issuer` about `subject`
    /// that nothing superseded. A new statement of that kind from that issuer
    /// supersedes this one.
    ///
    /// # Errors
    ///
    /// Fails if a statement cannot be read.
    pub fn current(
        &self,
        subject: RecordId,
        kind: &Kind,
        issuer: &Principal,
    ) -> Result<Option<StatementId>, StoreError> {
        Ok(self
            .listed(subject)?
            .into_iter()
            .rev()
            .find(|annotation| {
                annotation.superseded_by.is_none()
                    && annotation.statement.kind == *kind
                    && annotation.statement.issuer == *issuer
            })
            .map(|annotation| annotation.id))
    }

    /// Returns `None` if `change` has fewer than two heads. Otherwise, under
    /// the supersession lock, returns the ID of `issuer`'s `core.divergent`
    /// statement for these heads, issuing it if absent. Its subject is the
    /// head with the smallest ID and its payload lists every head, one per line.
    /// Issuing a new statement also takes the shared collection lock.
    ///
    /// # Errors
    ///
    /// Fails if locking, refreshing the index, reading a statement, or writing
    /// the flag fails.
    pub fn flag_divergence(
        &mut self,
        change: ChangeId,
        issuer: Principal,
    ) -> Result<Option<StatementId>, StoreError> {
        if !self.index.is_divergent(change) {
            return Ok(None);
        }
        let _lock = self.store.lock_supersession()?;
        self.refresh()?;
        let mut heads = self.index.heads(change);
        if heads.len() < 2 {
            return Ok(None);
        }
        heads.sort_unstable();
        let list = heads
            .iter()
            .map(|head| head.to_hex() + "\n")
            .collect::<String>();
        let payload = EncodedObject::attachment(list.as_bytes());
        let subject = RecordId::Revision(heads[0]);
        if let Some(flag) = self.listed(subject)?.into_iter().find(|entry| {
            entry.statement.kind == Kind::DIVERGENT
                && entry.statement.issuer == issuer
                && entry.statement.payload == Some(payload.id().into())
        }) {
            return Ok(Some(flag.id));
        }
        let statement = Statement {
            timestamp: self.store.now(),
            subject,
            kind: Kind::DIVERGENT,
            verdict: None,
            issuer,
            inputs: None,
            payload: Some(payload.id().into()),
            supersedes: None,
            promoted_from: None,
        };
        self.write(&statement, Some(payload)).map(Some)
    }
}

/// Reads the revisions that decide who may issue a reserved kind. A store
/// implements it, and so does a batch being put together with its store, so
/// a statement can be about a revision in the same batch.
pub trait RevisionView {
    /// Returns the revision `id`.
    ///
    /// # Errors
    ///
    /// Fails if it cannot be found or read.
    fn revision(&self, id: RevisionId) -> Result<Revision, StoreError>;

    /// Whether `statement`'s issuer may issue a statement of its kind: anyone may
    /// issue a kind that is not reserved. `core.abandon` takes the change's creator
    /// or an `admin` ([`Policy::authorizes`](crate::policy::Policy::authorizes)
    /// checks that), `core.conflict` the revision's author, `core.blocked` and
    /// `core.divergent` a node. A promoted statement of a reserved kind is never allowed.
    ///
    /// # Errors
    ///
    /// Fails if the revision it is about cannot be read.
    fn authorizes(&self, statement: &Statement) -> Result<bool, StoreError> {
        let issuer = &statement.issuer;
        if !statement.kind.is_reserved() {
            return Ok(true);
        }
        if statement.promoted_from.is_some() {
            return Ok(false);
        }
        let is_node = matches!(issuer, Principal::Node(_));
        let RecordId::Revision(subject) = statement.subject else {
            return Ok(statement.kind == Kind::BLOCKED && is_node);
        };
        let kind = &statement.kind;
        Ok(if *kind == Kind::ABANDON {
            self.created(subject, issuer)?
        } else if *kind == Kind::CONFLICT {
            self.revision(subject)?.author == *issuer
        } else {
            [Kind::BLOCKED, Kind::DIVERGENT].contains(kind) && is_node
        })
    }

    /// Whether `author` created the change of `revision`, that is, wrote every
    /// revision it evolves from that has no predecessors. Returns `false` if
    /// this view lacks part of that history.
    ///
    /// # Errors
    ///
    /// Fails if a revision cannot be read.
    fn created(&self, revision: RevisionId, author: &Principal) -> Result<bool, StoreError> {
        let mut seen = HashSet::new();
        let mut next = vec![revision];
        while let Some(id) = next.pop() {
            if !seen.insert(id) {
                continue;
            }
            let revision = match self.revision(id) {
                Ok(revision) => revision,
                Err(StoreError::NotFound(_)) => return Ok(false),
                Err(error) => return Err(error),
            };
            if revision.predecessors.is_empty() && revision.author != *author {
                return Ok(false);
            }
            next.extend(revision.predecessors);
        }
        Ok(true)
    }
}

impl<P: Platform> RevisionView for Store<P> {
    fn revision(&self, id: RevisionId) -> Result<Revision, StoreError> {
        self.get(id)
    }
}

/// A failure to issue a statement.
#[derive(Debug, thiserror::Error)]
pub enum AnnotateError {
    /// The statement supersedes one from another issuer.
    #[error("{by} cannot supersede statement {}, which {issuer} issued", superseded.short())]
    ForeignSupersession {
        /// The statement it supersedes.
        superseded: StatementId,
        /// Who issued the superseded statement.
        issuer: Principal,
        /// Who issues the new statement.
        by: Principal,
    },
    /// A promotion doesn't match its original.
    #[error("invalid promotion")]
    InvalidPromotion(#[from] InvalidPromotion),
    /// The statement is of a reserved kind that its issuer may not issue.
    #[error("{issuer} may not issue `{kind}` statements about this record")]
    Reserved {
        /// The kind.
        kind: Kind,
        /// Who issued it.
        issuer: Principal,
    },
    /// A withdrawal found no statement from its issuer to take back.
    #[error(
        "you have no `{kind}` statement about {} to withdraw",
        subject.describe()
    )]
    NothingToWithdraw {
        /// The kind.
        kind: Kind,
        /// The record the withdrawn statement would be about.
        subject: RecordId,
    },
    /// Records cannot be read or written.
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[cfg(test)]
mod tests;
