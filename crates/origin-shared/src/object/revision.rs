use super::work::Work;
use super::{ObjectKind, Record, fields, tagged};
use crate::{AcceptanceId, AttachmentId, ChangeId, Principal, RecordId, RevisionId, TreeId};

/// One immutable version of a change.
///
/// Editing, rebasing or handing over a change creates a new revision of the
/// same change. Its predecessors are the revisions it evolves from.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct Revision {
    /// The change this is a version of.
    pub change: ChangeId,
    /// The revisions this one evolves from. A revision with two of them
    /// converges divergent heads.
    pub predecessors: Vec<RevisionId>,
    /// What the revision was made on top of.
    pub base: Base,
    /// The exact revisions this one requires, such as the changes below it
    /// in a stack.
    pub deps: Vec<RevisionId>,
    /// The root tree of the revision's files.
    pub snapshot: TreeId,
    /// The blob holding the change's description, written for humans and
    /// agents.
    pub description: AttachmentId,
    /// Who wrote the revision.
    pub author: Principal,
    /// When the author says they made this record.
    pub timestamp: super::Timestamp,
    /// Operations recorded for this snapshot, if any.
    pub work: Work,
}

fields!(Revision {
    change,
    predecessors,
    base,
    deps,
    snapshot,
    description,
    author,
    timestamp,
    work,
});

impl Record for Revision {
    const KIND: ObjectKind = ObjectKind::Revision;
}

/// What a revision was made on top of.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Base {
    /// The state of a target after one of its acceptances.
    Acceptance(AcceptanceId),
    /// Another revision, such as the one below in a stack.
    Revision(RevisionId),
}

tagged!(Base {
    Acceptance = 1,
    Revision = 2,
});

impl From<Base> for RecordId {
    fn from(base: Base) -> Self {
        match base {
            Base::Acceptance(id) => Self::Acceptance(id),
            Base::Revision(id) => Self::Revision(id),
        }
    }
}
