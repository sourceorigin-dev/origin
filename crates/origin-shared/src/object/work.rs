//! Operations that produced a revision, with file content in the snapshot.

use super::{DecodeError, Field, Reader, fields, tagged};
use crate::{Digest, RepoPath, TreeId};

/// Operations recorded with a revision.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Work {
    /// No recorded operations.
    Snapshot,
    /// Recorded edits relative to the plan's original input tree.
    Plan(Box<Recipe>),
}

impl Field for Work {
    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Snapshot => out.push(0),
            Self::Plan(plan) => {
                out.push(1);
                plan.write(out);
            }
        }
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match reader.u8()? {
            0 => Ok(Self::Snapshot),
            1 => Ok(Self::Plan(Box::new(Recipe::read(reader)?))),
            version => Err(DecodeError::UnsupportedRecipeVersion(version)),
        }
    }
}

/// A plan applied to an exact input. Paths are identified by their digests.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct Recipe {
    /// Root immediately before applying the edits.
    pub input: TreeId,
    /// Digest of the submitted plan.
    pub digest: Digest,
    /// Edits relative to the input tree.
    pub steps: Vec<Step>,
}

fields!(Recipe {
    input,
    digest,
    steps
});

impl Recipe {
    /// Returns whether the plan moves lines or renames a file.
    #[must_use]
    pub fn has_transfers(&self) -> bool {
        self.steps
            .iter()
            .any(|s| matches!(s, Step::Move(_) | Step::Rename(_) | Step::WriteFrom(_)))
    }

    /// Identify a manual save by its output tree instead of a submitted plan.
    #[must_use]
    pub fn snapshot_digest(tree: TreeId) -> Digest {
        Digest::of(tree.as_bytes())
    }

    /// Returns the key for a repository-relative path.
    #[must_use]
    pub fn key(path: &RepoPath) -> Digest {
        Digest::of(path.as_str().as_bytes())
    }
}

/// One edit in a recipe.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// Install or remove the entry at this path as in the result.
    Write(Digest),
    /// Change a path without changing its content.
    Rename(Paths),
    /// Transfer lines from one file to another.
    Move(Transfer),
    /// Replace a conflict with bytes in the result.
    Resolve(Choice),
    /// Write a file renamed from another path in the same batch, possibly with edits.
    WriteFrom(Paths),
    /// Delete lines without inserting or editing other text in this file.
    DeleteLines(Digest),
}

tagged!(Step { Write = 1, Rename = 2, Move = 3, Resolve = 4, WriteFrom = 5, DeleteLines = 6 });

/// Source and destination path keys.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub struct Paths {
    /// Original path.
    pub from: Digest,
    /// New path.
    pub to: Digest,
}

fields!(Paths { from, to });

/// A move of whole lines between files. Positions start at one.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub struct Transfer {
    /// Files affected.
    pub paths: Paths,
    /// Paths in the plan input if the batch or a rebase renamed either file.
    pub original: Option<Paths>,
    /// First source line.
    pub start: u64,
    /// Number of source lines.
    pub count: u64,
    /// Destination line before which the lines were inserted.
    pub before: u64,
    /// Number of existing destination lines replaced immediately before
    /// the gap, or zero for an insertion.
    pub replaced: u64,
}

fields!(Transfer {
    paths,
    original,
    start,
    count,
    before,
    replaced
});

/// A decision and the byte range containing its replacement in the result.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct Choice {
    /// Path key in the result.
    pub path: Digest,
    /// Conflict identity.
    pub id: Digest,
    /// Digest of the unresolved input.
    pub expected: Digest,
    /// Zero-based byte offset.
    pub offset: u64,
    /// Number of bytes, zero for deletion.
    pub length: u64,
}

fields!(Choice {
    path,
    id,
    expected,
    offset,
    length
});
