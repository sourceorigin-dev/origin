use std::str::Utf8Error;

use super::ObjectKind;
use crate::{InvalidName, ObjectId};

/// Bytes that do not hash to the id they were claimed to have.
#[derive(Debug, thiserror::Error)]
#[error("object {expected} is corrupt: its content hashes to {actual}")]
pub struct IdMismatch {
    /// The claimed id.
    pub expected: ObjectId,
    /// The hash of the bytes.
    pub actual: ObjectId,
}

/// Bytes that are not a canonical encoding of an object, or of anything
/// else read with a [`Reader`](super::Reader).
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    /// The encoding ended early.
    #[error("the encoding is truncated")]
    Truncated,
    /// Bytes remained after the value was decoded.
    #[error("the encoding has trailing bytes")]
    TrailingBytes,
    /// The first byte is not an object kind.
    #[error("unknown object kind {0}")]
    UnknownObjectKind(u8),
    /// The revision carries a newer version of the operation recipe.
    #[error("unsupported revision recipe version {0}, please update your Origin client")]
    UnsupportedRecipeVersion(u8),
    /// The revision uses the retired pre-0.1 path digest format.
    #[error("revision recipe version 1 used path digests and is no longer supported")]
    RetiredRecipe,
    /// A recorded write or deletion targets the root or disagrees with the snapshot.
    #[error("invalid file change for the revision's snapshot")]
    RecipeMismatch,
    /// The object is not of the expected kind.
    #[error("expected a {expected}, found a {actual}")]
    WrongKind {
        /// The kind the caller asked for.
        expected: ObjectKind,
        /// The kind of the object.
        actual: ObjectKind,
    },
    /// A tag byte (of an enum variant, an option or a boolean) has no
    /// meaning.
    #[error("unknown {field} tag {tag}")]
    UnknownTag {
        /// What the tag encodes.
        field: &'static str,
        /// The tag byte.
        tag: u8,
    },
    /// A name is invalid.
    #[error(transparent)]
    InvalidName(#[from] InvalidName),
    /// A value is valid but not in its canonical form. Holds what the value
    /// is, such as "path".
    #[error("{0} is not in canonical form")]
    NonCanonical(&'static str),
    /// Tree entries are not strictly sorted by name.
    #[error("tree entries are not sorted")]
    UnsortedTree,
    /// A string is not UTF-8.
    #[error("the encoding contains invalid UTF-8")]
    InvalidUtf8(#[from] Utf8Error),
    /// A capability is invalid. Holds why.
    #[error("{0}")]
    InvalidCapability(String),
}
