//! The queue's tests, grouped by topic, and the test repository they share.

mod changes;
mod conflicts;
mod evidence;
mod policy;
mod targets;

use origin_shared::access::{Level, PathAccess};
use origin_shared::landing::{Blocked, Landing, Pending, Proposal};
use origin_shared::policy::Requirement;
use origin_shared::{
    AcceptanceBody, Base, ChangeId, EncodedObject, Kind, NodeKey, PrincipalName, Record, RecordId,
    RepoPath, Revision, RevisionId, Source, StatementId, TargetName, Tree,
};

use super::*;
use crate::annotations::Annotations;
use crate::conflict::Conflicts;
use crate::permissions::{Caller, Scope};
use crate::policy::{Policy, PolicyError};
pub(crate) use crate::test_repo::{Repo, ci_test};

fn change(id: u8) -> Proposal {
    Proposal::Change(ChangeId::from_bytes([id; 16]))
}

/// Returns the revision a landing landed. Panics if it landed no revision.
fn landed(landing: &Landing) -> RevisionId {
    match landing {
        Landing::Landed {
            source: Source::Revision(revision),
            ..
        } => *revision,
        other => panic!("expected a landed revision, got {other:?}"),
    }
}

/// Returns a repository whose `main` requires a passing `ci.test` from
/// `user:ci`.
fn requiring_ci() -> Repo {
    Repo::new(
        "[targets.main]\nauthority = \"node:queue\"\n\
         require = [{ kind = \"ci.test\", verdict = \"pass\", issuer = \"user:ci\" }]\n",
    )
}
