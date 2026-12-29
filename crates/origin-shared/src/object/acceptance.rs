use std::fmt;
use std::str::FromStr;

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};

use super::{DecodeError, Field, ObjectKind, Reader, Record, fields, tagged};
use crate::id::hex;
use crate::{AcceptanceId, ObjectId, ParseIdError, RevisionId, StatementId, TargetId, TreeId};

pub use ed25519_dalek::Signature;

pub(crate) const ED25519: u8 = 1;
const PREFIX: &str = "ed25519:";

/// One landing on a target, signed by the target's authority.
///
/// Each acceptance names the one before it on the target, forming a hash
/// chain, and its sequence number is its position in the target's log.
///
/// In JSON, its signature is `ed25519:` followed by lowercase hex.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct Acceptance {
    #[serde(flatten)]
    body: AcceptanceBody,
    #[serde(with = "signature_hex")]
    #[schema(value_type = String)]
    signature: Signature,
}

fields!(Acceptance { body, signature });

impl Record for Acceptance {
    const KIND: ObjectKind = ObjectKind::Acceptance;
}

impl Acceptance {
    /// The body: what landed, and where.
    #[must_use]
    pub fn body(&self) -> &AcceptanceBody {
        &self.body
    }

    /// The authority's signature of the body.
    #[must_use]
    pub fn signature(&self) -> &Signature {
        &self.signature
    }

    /// Checks that `authority` signed this acceptance.
    ///
    /// # Errors
    ///
    /// Fails if the signature is not `authority`'s signature of the body.
    pub fn verify(&self, authority: &NodePublicKey) -> Result<(), BadSignature> {
        authority
            .0
            .verify_strict(&self.body.signed_bytes(), &self.signature)
            .map_err(BadSignature)
    }
}

/// An acceptance without its signature.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct AcceptanceBody {
    /// The target landed on.
    pub target: TargetId,
    /// The position in the target's log, from 0.
    pub seq: u64,
    /// The acceptance before this one, absent only for the first.
    pub prev: Option<AcceptanceId>,
    /// The target's snapshot after this landing.
    pub state: TreeId,
    /// How file names changed relative to `prev`, as checked by the authority.
    pub path_changes: PathChanges,
    /// What landed.
    pub landed: Vec<Source>,
    /// The statements the policy relied on to accept the landing.
    pub evidence: Vec<StatementId>,
    /// The acceptance of the `policy` target in force when this one landed.
    /// Absent only for the first acceptance of `policy` itself.
    pub policy: Option<AcceptanceId>,
    /// The authority’s time, at least the preceding acceptance’s.
    pub timestamp: super::Timestamp,
}

fields!(AcceptanceBody {
    target,
    seq,
    prev,
    state,
    path_changes,
    landed,
    evidence,
    policy,
    timestamp,
});

impl AcceptanceBody {
    /// Signs the body as `authority`, returning the acceptance.
    #[must_use]
    pub fn sign(self, authority: &NodeKey) -> Acceptance {
        let signature = authority.0.sign(&self.signed_bytes());
        Acceptance {
            body: self,
            signature,
        }
    }

    /// The bytes the authority signs: the acceptance's encoding without the
    /// signature. They start with the object kind, so the signature can't be
    /// reused for an object of another kind.
    fn signed_bytes(&self) -> Vec<u8> {
        let mut bytes = vec![ObjectKind::Acceptance as u8];
        self.write(&mut bytes);
        bytes.push(ED25519);
        bytes
    }
}

/// Changes to the set of paths, excluding possible file exchanges.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum PathChanges {
    /// Compare the snapshots to identify renames and exchanges.
    Unknown = 0,
    /// Names and entry kinds stayed the same.
    Stable = 1,
    /// Only additions changed the set of paths.
    Added = 2,
    /// Only removals changed the set of paths.
    Removed = 3,
}

impl Field for PathChanges {
    fn write(&self, out: &mut Vec<u8>) {
        out.push(*self as u8);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match reader.u8()? {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Stable),
            2 => Ok(Self::Added),
            3 => Ok(Self::Removed),
            tag => Err(DecodeError::UnknownTag {
                field: "PathChanges",
                tag,
            }),
        }
    }
}

/// What an acceptance landed.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A revision of a change.
    Revision(RevisionId),
    /// Another target, as of one of its acceptances.
    Target(AcceptanceId),
}

tagged!(Source {
    Revision = 1,
    Target = 2,
});

impl Source {
    /// Returns the id of the record the source names: a revision, or another
    /// target's acceptance.
    #[must_use]
    pub fn id(self) -> ObjectId {
        match self {
            Self::Revision(id) => id.into(),
            Self::Target(id) => id.into(),
        }
    }
}

impl Field for Signature {
    fn write(&self, out: &mut Vec<u8>) {
        out.push(ED25519);
        out.extend_from_slice(&self.to_bytes());
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let tag = reader.u8()?;
        if tag != ED25519 {
            return Err(DecodeError::UnknownTag {
                field: "signature algorithm",
                tag,
            });
        }
        reader.array().map(|bytes| Self::from_bytes(&bytes))
    }
}

/// Serializes signatures with their algorithm prefix in JSON.
mod signature_hex {
    use serde::{Deserialize, Deserializer, Serializer, de};

    use super::{PREFIX, Signature, hex};

    pub fn serialize<S: Serializer>(
        signature: &Signature,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("{PREFIX}{}", hex::string(&signature.to_bytes())))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Signature, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.strip_prefix(PREFIX)
            .and_then(hex::decode)
            .map(|bytes| Signature::from_bytes(&bytes))
            .ok_or_else(|| de::Error::custom(format!("invalid signature `{text}`")))
    }
}

/// A node's ed25519 key pair. A node signs the acceptances of the targets
/// it is the authority of.
pub struct NodeKey(SigningKey);

impl NodeKey {
    /// Generates a new key pair.
    ///
    /// # Errors
    ///
    /// Fails if the operating system has no randomness to give.
    pub fn generate() -> Result<Self, getrandom::Error> {
        let mut secret = [0; ed25519_dalek::SECRET_KEY_LENGTH];
        getrandom::fill(&mut secret)?;
        Ok(Self::from_bytes(&secret))
    }

    /// Rebuilds a key pair from its secret key.
    #[must_use]
    pub fn from_bytes(secret: &[u8; ed25519_dalek::SECRET_KEY_LENGTH]) -> Self {
        Self(SigningKey::from_bytes(secret))
    }

    /// The secret key, for storing the key pair.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; ed25519_dalek::SECRET_KEY_LENGTH] {
        self.0.to_bytes()
    }

    /// The public key, which verifies the node's signatures.
    #[must_use]
    pub fn public(&self) -> NodePublicKey {
        NodePublicKey(self.0.verifying_key())
    }
}

/// Prints only the public key, never the secret key.
impl NodeKey {
    /// Signs `bytes`. They must start with a domain prefix of their own, so the
    /// signature can't pass for anything else this key signs.
    pub(crate) fn sign(&self, bytes: &[u8]) -> Signature {
        self.0.sign(bytes)
    }
}

impl NodePublicKey {
    /// The algorithm tag and the public key's raw bytes.
    #[must_use]
    pub fn to_bytes(self) -> [u8; 1 + ed25519_dalek::PUBLIC_KEY_LENGTH] {
        let mut bytes = [ED25519; 1 + ed25519_dalek::PUBLIC_KEY_LENGTH];
        bytes[1..].copy_from_slice(self.0.as_bytes());
        bytes
    }

    /// Returns whether `signature` is this key's signature of `bytes`.
    pub(crate) fn verifies(&self, bytes: &[u8], signature: &Signature) -> bool {
        self.0.verify_strict(bytes, signature).is_ok()
    }
}

impl fmt::Debug for NodeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("NodeKey").field(&self.public()).finish()
    }
}

/// A node's public key, displayed as `ed25519:` and lowercase hex.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodePublicKey(VerifyingKey);

impl fmt::Display for NodePublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{PREFIX}{}", hex::string(self.0.as_bytes()))
    }
}

/// Parses the hex [`NodePublicKey`] displays as.
impl FromStr for NodePublicKey {
    type Err = ParseIdError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        input
            .strip_prefix(PREFIX)
            .and_then(hex::decode)
            .and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok())
            .map(Self)
            .ok_or_else(|| ParseIdError {
                what: "node public key",
                input: input.to_owned(),
            })
    }
}

/// A signature the claimed signer did not make.
#[derive(Debug, thiserror::Error)]
#[error("the signature does not match the signer's key")]
pub struct BadSignature(#[source] ed25519_dalek::SignatureError);
