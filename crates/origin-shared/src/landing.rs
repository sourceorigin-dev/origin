//! Landings: what a target's queue is asked to land, and the outcome.

use std::collections::BTreeMap;
use std::fmt;

use crate::policy::Requirement;
use crate::{ChangeId, Head, RecordId, RepoPath, Source, StatementId, TargetName};

/// What a landing lands.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Proposal {
    /// A change, as of its head.
    Change(ChangeId),
    /// Another target, as of its tip.
    Target(TargetName),
}

/// The outcome of a landing.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Landing {
    /// It landed.
    Landed {
        /// What landed.
        proposal: Proposal,
        /// The revision or acceptance the acceptance names.
        source: Source,
        /// The acceptance.
        acceptance: Head,
    },
    /// The target already has it, so nothing landed.
    Unchanged(Proposal),
    /// It waits, and the queue keeps it.
    Pending(Pending),
}

/// A landing that waits, kept in the queue to be listed and retried.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct Pending {
    /// The target it lands on.
    pub onto: TargetName,
    /// What lands.
    pub proposal: Proposal,
    /// The record the evidence must be about: the revision that would land, or
    /// for a target, the revision of the merge on the tip it lands on. For a
    /// conflict, the revision or acceptance that didn't merge.
    pub subject: RecordId,
    /// Why it waits.
    pub blocked: Blocked,
    /// When the submitter's token expires, in seconds since the Unix epoch, if
    /// it is a scoped token. The queue retries the landing on the submitter's
    /// behalf until then. After that, the landing waits until it is submitted
    /// again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<u64>,
}

/// A span of lines in a merge input or the marked working copy.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub struct LineRange {
    /// The first line, numbered from one.
    pub start: usize,
    /// How many lines. Zero denotes the gap before `start`.
    pub count: usize,
}

impl From<std::ops::Range<usize>> for LineRange {
    fn from(lines: std::ops::Range<usize>) -> Self {
        Self {
            start: lines.start + 1,
            count: lines.len(),
        }
    }
}

impl fmt::Display for LineRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.count {
            0 => write!(f, "before line {}", self.start),
            1 => write!(f, "line {}", self.start),
            n => write!(
                f,
                "lines {}-{}",
                self.start,
                self.start.saturating_add(n - 1)
            ),
        }
    }
}

/// Inputs and working-copy location of a marker-free overlap.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub struct Projection {
    /// Revision before the pull.
    pub source: crate::RevisionId,
    /// Target tip merged into the revision.
    pub target: crate::AcceptanceId,
    /// Provisional lines. Absent after manual edits to the file.
    pub span: Option<LineRange>,
}

/// One overlap that a three-way text merge could not resolve.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub struct ConflictHunk {
    /// Identifies this overlap across edits. Absent on older revisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<crate::Digest>,
    /// Lines in the common ancestor.
    pub base: LineRange,
    /// Lines on the first side. For a landing, the proposed change or source target.
    pub ours: LineRange,
    /// Lines on the second side. For a landing, the destination target.
    pub theirs: LineRange,
    /// The marked block in a working copy, including both marker lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marked: Option<LineRange>,
    /// A pending explicit decision in a marker-free working copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection: Option<Projection>,
}

/// Why a landing waits.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Blocked {
    /// The subject lacks these statements, which the target requires.
    Evidence(Vec<Requirement>),
    /// The merge left these paths unresolved.
    Conflict {
        /// The statement.
        statement: StatementId,
        /// The paths, sorted.
        paths: Vec<RepoPath>,
        /// The conflicting line ranges for paths that could be compared as text.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        hunks: BTreeMap<RepoPath, Vec<ConflictHunk>>,
    },
}

impl Pending {
    /// Returns whether the submitter's token expired, so the landing is no
    /// longer retried.
    #[must_use]
    pub fn expired(&self) -> bool {
        self.expires
            .is_some_and(|expires| expires <= crate::access::Token::now())
    }
}

impl Landing {
    /// Returns what the landing lands.
    #[must_use]
    pub fn proposal(&self) -> &Proposal {
        match self {
            Self::Landed { proposal, .. }
            | Self::Unchanged(proposal)
            | Self::Pending(Pending { proposal, .. }) => proposal,
        }
    }
}

impl fmt::Display for Proposal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Change(change) => write!(f, "change {}", change.short()),
            Self::Target(target) => write!(f, "`{target}`"),
        }
    }
}
