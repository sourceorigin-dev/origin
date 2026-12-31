//! Operations that produced a revision, with file content in the snapshot.

use super::{DecodeError, EntryKind, Field, Reader, TreeEntry, fields, tagged};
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
                out.push(2);
                plan.write(out);
            }
        }
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match reader.u8()? {
            0 => Ok(Self::Snapshot),
            1 => Err(DecodeError::RetiredRecipe),
            2 => Ok(Self::Plan(Field::read(reader)?)),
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
    /// Transfer lines from one file to another.
    Move(Transfer),
    /// Replace a conflict with bytes in the result.
    Resolve(Choice),
    /// Write a file renamed from another path in the same batch, possibly with edits.
    WriteFrom(Paths),
    /// Delete lines without inserting or editing other text in this file.
    DeleteLines(Write),
}

tagged!(Step { Write = 1, Rename = 2, Move = 8, Resolve = 4, WriteFrom = 5, DeleteLines = 6, Delete = 7 });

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

impl Span {
    /// Returns the line just past this run, or `None` for an invalid or overflowing span.
    #[must_use]
    pub fn end(self) -> Option<u64> {
        (self.start != 0 && self.count != 0).then(|| self.start.checked_add(self.count))?
    }

    /// Returns the shared span, or `None` if either span is invalid, overflows or the spans do not overlap.
    #[must_use]
    pub fn intersection(self, other: Self) -> Option<Self> {
        let start = self.start.max(other.start);
        let end = self.end()?.min(other.end()?);
        (start < end).then(|| Self {
            start,
            count: end - start,
        })
    }

    /// Returns the byte range of these complete lines, or `None` for an invalid range.
    #[must_use]
    pub fn bytes(self, text: &[u8]) -> Option<std::ops::Range<usize>> {
        let mut ends = text
            .iter()
            .enumerate()
            .filter_map(|(i, b)| (*b == b'\n').then_some(i + 1))
            .chain((!text.ends_with(b"\n") && !text.is_empty()).then_some(text.len()));
        let start = if self.start == 1 {
            0
        } else {
            ends.nth(usize::try_from(self.start.checked_sub(2)?).ok()?)?
        };
        let end = ends.nth(usize::try_from(self.count.checked_sub(1)?).ok()?)?;
        Some(start..end)
    }
}

/// A move of whole lines between files. Positions start at one.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub struct Transfer {
    /// Files affected.
    pub paths: Paths,
    /// Paths in the plan input if the batch or a rebase renamed either file.
    pub original: Option<Box<Paths>>,
    /// First source line.
    pub start: u64,
    /// Number of source lines.
    pub count: u64,
    /// Destination line before which the lines were inserted.
    pub before: u64,
    /// Number of existing destination lines replaced immediately before
    /// the gap, or zero for an insertion.
    pub replaced: u64,
    /// The run in the output file, when the move still has a single known destination.
    pub output: Option<Span>,
}

impl Transfer {
    /// Lines selected in the input file.
    #[must_use]
    pub fn source(&self) -> Span {
        Span {
            start: self.start,
            count: self.count,
        }
    }

    /// The source and destination in the plan input.
    #[must_use]
    pub fn input_paths(&self) -> &Paths {
        self.original.as_deref().unwrap_or(&self.paths)
    }

    /// The paths in the result, followed by the original pair when present.
    pub fn path_pairs(&self) -> impl Iterator<Item = &Paths> {
        std::iter::once(&self.paths).chain(self.original.as_deref())
    }
}

fields!(Transfer {
    paths,
    original,
    start,
    count,
    before,
    replaced,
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
