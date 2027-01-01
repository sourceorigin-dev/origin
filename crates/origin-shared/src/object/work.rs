//! Operations that produced a revision, with file content in the snapshot.

use std::ops::Range;

use super::{DecodeError, EntryKind, Field, ObjectKind, Reader, Record, TreeEntry, fields, tagged};
use crate::{Digest, RecipeId, RepoPath, TreeId};

/// Operations recorded with a revision.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Work {
    /// No recorded operations.
    Snapshot,
    /// The id of the recipe that holds the recorded edits, relative to the plan's
    /// original input tree. Only callers who read every path the recipe names
    /// receive the recipe.
    Plan(RecipeId),
}

impl Field for Work {
    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Snapshot => out.push(0),
            Self::Plan(plan) => {
                out.push(3);
                plan.write(out);
            }
        }
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match reader.u8()? {
            0 => Ok(Self::Snapshot),
            version @ (1 | 2) => Err(DecodeError::RetiredRecipe(version)),
            3 => Ok(Self::Plan(Field::read(reader)?)),
            version => Err(DecodeError::UnsupportedRecipeVersion(version)),
        }
    }
}

/// A plan applied to an exact input.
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

impl Record for Recipe {
    const KIND: ObjectKind = ObjectKind::Recipe;
}

impl Recipe {
    /// Returns every path the steps name.
    pub fn paths(&self) -> impl Iterator<Item = &RepoPath> {
        self.steps.iter().flat_map(|step| {
            let (path, source) = match step {
                Step::Write(write) => (&write.path, None),
                Step::Delete(path) => (path, None),
                Step::Resolve(choice) => (&choice.path, None),
                Step::Rename(paths) | Step::WriteFrom(paths) => (&paths.to, Some(&paths.from)),
                Step::Move(moved) => (&moved.paths.to, Some(&moved.paths.from)),
            };
            std::iter::once(path).chain(source)
        })
    }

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
}

/// One edit in a recipe.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// Install the resulting file entry.
    Write(Write),
    /// Remove the file at this path.
    Delete(RepoPath),
    /// Change a path without changing its content.
    Rename(Paths),
    /// Move lines between files, or within one.
    Move(Transfer),
    /// Replace a conflict with bytes in the result.
    Resolve(Choice),
    /// Write a file renamed from another path in the same batch, possibly with edits.
    WriteFrom(Paths),
}

tagged!(Step { Write = 1, Rename = 2, Move = 8, Resolve = 4, WriteFrom = 5, Delete = 7 });

impl Step {
    /// Record the file at `path` after an edit, or its removal.
    #[must_use]
    pub fn change(path: RepoPath, entry: Option<TreeEntry>) -> Self {
        match entry.and_then(TreeEntry::file) {
            Some(entry) => Self::Write(Write { path, entry }),
            None => Self::Delete(path),
        }
    }
}

/// A file and its entry in the resulting snapshot.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct Write {
    /// Repository-relative file name.
    pub path: RepoPath,
    /// File kind and blob ID after the edit.
    pub entry: TreeEntry,
}

fields!(Write { path, entry });

impl Field for TreeEntry {
    fn write(&self, out: &mut Vec<u8>) {
        out.push(self.kind as u8);
        self.id.write(out);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let kind = EntryKind::from_byte(reader.u8()?)?;
        if kind.is_tree() {
            return Err(DecodeError::NonCanonical("directory write"));
        }
        Ok(Self {
            kind,
            id: Field::read(reader)?,
        })
    }
}

/// Source and destination paths.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub struct Paths {
    /// Original path.
    pub from: RepoPath,
    /// New path.
    pub to: RepoPath,
}

fields!(Paths { from, to });

/// A nonempty run of lines in one file, starting at line one or later.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    utoipa::ToSchema,
)]
pub struct Span {
    /// One-based line number where the run starts.
    pub start: u64,
    /// Number of lines in the run.
    pub count: u64,
}

fields!(Span { start, count });

impl From<Range<usize>> for Span {
    fn from(lines: Range<usize>) -> Self {
        Self {
            start: lines.start as u64 + 1,
            count: lines.len() as u64,
        }
    }
}

impl Span {
    /// Returns the zero-based lines, or `None` if the span is empty, starts
    /// before line one or overflows.
    #[must_use]
    pub fn lines(self) -> Option<Range<usize>> {
        let start = usize::try_from(self.start).ok()?.checked_sub(1)?;
        let end = start.checked_add(usize::try_from(self.count).ok()?)?;
        (start < end).then_some(start..end)
    }
}

/// Lines moved between files, or within one, and possibly edited since.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub struct Transfer {
    /// The file in the plan's input, and the file in the result.
    pub paths: Paths,
    /// The lines in the plan's input.
    pub source: Span,
    /// The same lines in the result.
    pub output: Span,
}

fields!(Transfer {
    paths,
    source,
    output
});

/// A decision and the byte range containing its replacement in the result.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct Choice {
    /// Path in the result.
    pub path: RepoPath,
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
