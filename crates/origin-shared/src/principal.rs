//! Principals: who wrote a record.

use std::fmt;
use std::str::FromStr;

use crate::InvalidName;
use crate::name::names;
use crate::object::tagged;

names! {
    /// A stable user or node ID encoded by [`PrincipalName::from_subject`].
    PrincipalName("principal name");
}

impl PrincipalName {
    const LIMIT: usize = 255;

    fn literal(byte: u8, first: bool) -> bool {
        byte.is_ascii_alphanumeric() || byte == b'-' || (!first && byte == b'.')
    }

    /// Encodes an identity provider's opaque UTF-8 subject as a principal ID.
    ///
    /// # Errors
    ///
    /// Fails for an empty subject or an encoding longer than 255 bytes.
    pub fn from_subject(subject: &str) -> Result<Self, InvalidName> {
        let mut name = String::new();
        for byte in subject.bytes() {
            if Self::literal(byte, name.is_empty()) {
                name.push(char::from(byte));
            } else {
                name.push('_');
                name.push_str(&crate::id::hex::string(&[byte]));
            }
            if name.len() > Self::LIMIT {
                break;
            }
        }
        Self::new(name)
    }

    fn is_valid(name: &str) -> bool {
        if name.is_empty() || name.len() > Self::LIMIT {
            return false;
        }
        let mut decoded = [0; Self::LIMIT];
        let mut bytes = name.bytes();
        let mut len = 0;
        while let Some(byte) = bytes.next() {
            decoded[len] = if byte == b'_' {
                let (Some(high), Some(low)) = (bytes.next(), bytes.next()) else {
                    return false;
                };
                if high.is_ascii_uppercase() || low.is_ascii_uppercase() {
                    return false;
                }
                let Some([escaped]) = std::str::from_utf8(&[high, low])
                    .ok()
                    .and_then(crate::id::hex::decode)
                else {
                    return false;
                };
                if Self::literal(escaped, len == 0) {
                    return false;
                }
                escaped
            } else if Self::literal(byte, len == 0) {
                byte
            } else {
                return false;
            };
            len += 1;
        }
        std::str::from_utf8(&decoded[..len]).is_ok()
    }
}

/// The author of a revision or the issuer of a statement, written
/// `user:<name>` or `node:<name>`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Principal {
    /// A person, or an agent acting under a user's name.
    User(PrincipalName),
    /// A running copy of a repository: a laptop, a CI runner or a server.
    Node(PrincipalName),
}

tagged!(Principal { User = 1, Node = 2 });

impl Principal {
    /// The prefix written before the name: `user` or `node`.
    fn prefix(&self) -> &'static str {
        match self {
            Self::User(_) => "user",
            Self::Node(_) => "node",
        }
    }

    /// The user's or node's name.
    #[must_use]
    pub fn name(&self) -> &PrincipalName {
        match self {
            Self::User(name) | Self::Node(name) => name,
        }
    }
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.prefix(), self.name())
    }
}

impl fmt::Debug for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.to_string(), f)
    }
}

impl FromStr for Principal {
    type Err = InvalidName;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidName {
            what: "principal",
            name: input.to_owned(),
        };
        let (prefix, name) = input.split_once(':').ok_or_else(invalid)?;
        let name = PrincipalName::new(name)?;
        match prefix {
            "user" => Ok(Self::User(name)),
            "node" => Ok(Self::Node(name)),
            _ => Err(invalid()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_have_one_spelling() {
        for (subject, encoded) in [
            ("123-ABC.def", "123-ABC.def"),
            (".a_|:/é", "_2ea_5f_7c_3a_2f_c3_a9"),
            ("_2e", "_5f2e"),
        ] {
            assert_eq!(
                PrincipalName::from_subject(subject)
                    .expect("a short subject")
                    .as_str(),
                encoded
            );
        }
        for invalid in ["", "_", "_2E", "_61", "a_2e", "_ff", "_c3", "a_b"] {
            assert!(PrincipalName::new(invalid).is_err(), "{invalid}");
        }
        assert!(PrincipalName::from_subject(&"/".repeat(85)).is_ok());
        assert!(PrincipalName::from_subject(&"/".repeat(86)).is_err());
    }

    #[test]
    fn parses_and_displays() {
        for valid in ["user:alice", "node:ci-1", "user:a.b_5fc"] {
            assert_eq!(
                valid
                    .parse::<Principal>()
                    .expect("the text parses")
                    .to_string(),
                valid
            );
        }
        for invalid in [
            "alice", "group:x", "user:", "user:.x", "node:a b", "user:a:b",
        ] {
            assert!(invalid.parse::<Principal>().is_err(), "{invalid:?}");
        }
    }
}
