//! Values written as text in the HTTP API. Ids, names, paths, principals and
//! verdicts are JSON strings in the form they display as and parse from.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use utoipa::openapi::RefOr;
use utoipa::openapi::schema::{ObjectBuilder, Schema, Type};

use crate::access::{Capability, Targets};
use crate::api::At;
use crate::policy::{KindPattern, Principals};
use crate::{
    AcceptanceId, AttachmentId, BlobId, ChangeId, Digest, EntryKind, EntryName, Kind,
    NodePublicKey, ObjectId, Principal, PrincipalName, RecipeId, RecordId, RepoPath, RevisionId,
    StatementId, TargetId, TargetName, Timestamp, TreeId, Verdict,
};

/// Implements serialization for each type as the string it displays as, and
/// deserialization by parsing that string. Also describes it in the OpenAPI
/// document as a string, with an example.
macro_rules! as_text {
    ($($type:ty => $example:expr $(, $description:literal)?;)*) => {$(
        impl serde::Serialize for $type {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> serde::Deserialize<'de> for $type {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                text.parse().map_err(serde::de::Error::custom)
            }
        }

        impl utoipa::PartialSchema for $type {
            fn schema() -> RefOr<Schema> {
                ObjectBuilder::new()
                    .schema_type(Type::String)
                    $(.description(Some($description)))?
                    .examples([$example])
                    .into()
            }
        }

        impl utoipa::ToSchema for $type {}
    )*};
}

/// An example of a 32-byte id.
const ID: &str = "48fc721fbbc172e0925fa27af1671de225ba927134802998b10a1568a188652b";

as_text! {
    ObjectId => ID;
    BlobId => ID;
    AttachmentId => ID;
    TreeId => ID;
    RevisionId => ID;
    RecipeId => ID;
    StatementId => ID;
    AcceptanceId => ID;
    TargetId => ID;
    Digest => ID;
    ChangeId => "3fa2c1d0e9b84f6a7c5d2e1f0a9b8c7d";
    NodePublicKey => "ed25519:3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";
    RecordId => format!("revision:{ID}");
    Kind => "ci.test";
    TargetName => "main";
    PrincipalName => "alice";
    EntryName => "main.rs";
    RepoPath => "src/main.rs";
    Principal => "user:alice";
    Verdict => "pass";
    Principals => "group:runners";
    KindPattern => "ci.*";
    Period => "30s";
    Timestamp => "1735689600000", "Milliseconds since the Unix epoch in UTC, as a decimal string.";
    Capability => "write src";
    Targets => "main";
    At => "main";
    EntryKind => "file";
}

impl FromStr for Timestamp {
    type Err = std::num::ParseIntError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.parse().map(Self)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A length of time in whole seconds. It is written as a whole number of
/// seconds (`s`), minutes (`m`), hours (`h`) or days (`d`), such as `90d` or
/// `30s`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Period(u64);

impl Period {
    /// The units, largest first, so a period displays in the largest unit that
    /// divides it.
    const UNITS: [(char, u64); 4] = [('d', 24 * 60 * 60), ('h', 60 * 60), ('m', 60), ('s', 1)];

    /// Creates a period of `seconds`.
    #[must_use]
    pub const fn from_secs(seconds: u64) -> Self {
        Self(seconds)
    }

    /// Returns the period as a `Duration`.
    #[must_use]
    pub const fn duration(self) -> Duration {
        Duration::from_secs(self.0)
    }
}

impl FromStr for Period {
    type Err = InvalidPeriod;

    fn from_str(period: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidPeriod(period.to_owned());
        let unit = period.chars().last().ok_or_else(invalid)?;
        let &(_, seconds) = Self::UNITS
            .iter()
            .find(|(name, _)| *name == unit)
            .ok_or_else(invalid)?;
        #[cfg_attr(
            dylint_lib = "standard_lints",
            expect(
                map_err_ignore,
                reason = "The period's error names the input and the forms it may take, which \
                          says more than why its count doesn't parse."
            )
        )]
        let count: u64 = period[..period.len() - 1].parse().map_err(|_| invalid())?;
        count.checked_mul(seconds).map(Self).ok_or_else(invalid)
    }
}

/// Displays the period in the largest unit that divides it evenly.
impl fmt::Display for Period {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seconds = self.0;
        let (unit, size) = Self::UNITS
            .into_iter()
            .find(|&(_, size)| seconds.is_multiple_of(size) && seconds >= size)
            .unwrap_or(('s', 1));
        write!(f, "{}{unit}", seconds / size)
    }
}

/// A string that could not be parsed as a [`Period`].
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("`{0}` is not a period like `90d`, `12h`, `30m` or `45s`")]
pub struct InvalidPeriod(pub String);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_parse_as_they_display() {
        for (text, seconds) in [
            ("90d", 90 * 86_400),
            ("12h", 43_200),
            ("30m", 1800),
            ("45s", 45),
        ] {
            let period: Period = text.parse().expect("the text parses");
            assert_eq!(period.duration(), Duration::from_secs(seconds));
            assert_eq!(period.to_string(), text);
        }
        assert_eq!(Period::from_secs(120).to_string(), "2m");
        assert_eq!(Period::from_secs(0).to_string(), "0s");
        for invalid in ["", "d", "5", "5w", "-1s", "1.5h"] {
            assert!(invalid.parse::<Period>().is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn values_are_json_strings() {
        let maximum = Timestamp(u64::MAX);
        let json = serde_json::to_string(&maximum).expect("the time serializes");
        assert_eq!(json, format!("\"{}\"", u64::MAX));
        assert_eq!(
            serde_json::from_str::<Timestamp>(&json).expect("the time parses"),
            maximum
        );
        let record = RecordId::Revision(ID.parse().expect("the text parses"));
        let json = serde_json::to_string(&record).expect("the value serializes");
        assert_eq!(json, format!("\"revision:{ID}\""));
        assert_eq!(
            serde_json::from_str::<RecordId>(&json).expect("the JSON parses"),
            record
        );
        assert!(serde_json::from_str::<Kind>("\"Not A Kind\"").is_err());
    }
}
