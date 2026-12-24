//! Authenticates HTTP callers through the host's [`Authenticator`] and,
//! optionally, scoped tokens signed by the server.

use std::collections::BTreeMap;
use std::fmt;

use origin_shared::access::{InvalidToken, Token};
use origin_shared::{NodePublicKey, Principal};
use serde::Deserialize;

use origin_repo::permissions::Scope;
use origin_repo::service::Caller;

use crate::{HostError, HostFuture};

/// Why a host could not identify the caller.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// The caller supplied an invalid or expired credential.
    #[error(transparent)]
    Invalid(#[from] InvalidToken),
    /// The host could not check the credential. The caller can retry.
    #[error(transparent)]
    Unavailable(#[from] HostError),
}

/// Checks bearer tokens and returns the principal, scope and expiry they grant.
pub trait Authenticator: Send + Sync {
    /// Returns a [`Caller::Principal`] or rejects the token. Include a
    /// [`Scope`] for tokens with limited rights or an expiry.
    fn authenticate<'a>(&'a self, token: &'a str) -> HostFuture<'a, Result<Caller, AuthError>>;
}

/// Static tokens, from the server configuration:
///
/// ```toml
/// [tokens]
/// "user:alice" = "a long random secret"
/// "node:ci-1"  = "another one"
/// ```
#[derive(Default, Deserialize)]
pub struct StaticTokens(BTreeMap<Principal, String>);

impl fmt::Debug for StaticTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        origin_repo::config::debug_keys(&self.0, f)
    }
}

impl Authenticator for StaticTokens {
    fn authenticate<'a>(&'a self, token: &'a str) -> HostFuture<'a, Result<Caller, AuthError>> {
        Box::pin(async move {
            // INVARIANT: hashes compare in constant time, so response times don't reveal how much of a token matched.
            let token = blake3::hash(token.as_bytes());
            self.0
                .iter()
                .find(|(_, known)| blake3::hash(known.as_bytes()) == token)
                .map(|(principal, _)| Caller::Principal {
                    principal: principal.clone(),
                    scope: None,
                })
                .ok_or_else(|| InvalidToken::Unknown.into())
        })
    }
}

/// How a server identifies its callers: its node's public key, which verifies
/// the tokens it signed, and the host authenticator.
pub struct Credentials {
    key: Option<NodePublicKey>,
    authenticator: Box<dyn Authenticator>,
}

impl Credentials {
    /// Creates the credentials for callers of the node whose public key is `key`;
    /// `authenticator` checks other bearer tokens.
    #[must_use]
    pub fn new(key: NodePublicKey, authenticator: Box<dyn Authenticator>) -> Self {
        Self {
            key: Some(key),
            authenticator,
        }
    }

    /// Sends every bearer token to the host authenticator and disables issuance.
    #[must_use]
    pub fn external(authenticator: Box<dyn Authenticator>) -> Self {
        Self {
            key: None,
            authenticator,
        }
    }

    pub(crate) fn verification_key(&self) -> Option<NodePublicKey> {
        self.key
    }

    /// Returns the caller an `Authorization` header's value stands for, or an
    /// anonymous caller without one.
    ///
    /// # Errors
    ///
    /// Fails if the value isn't a bearer token, the token is invalid or the provider is unavailable.
    pub async fn caller(&self, authorization: Option<&str>) -> Result<Caller, AuthError> {
        let Some(authorization) = authorization else {
            return Ok(Caller::Anonymous);
        };
        let token = authorization
            .strip_prefix("Bearer ")
            .ok_or(InvalidToken::Malformed)?;
        if let Some(key) = &self.key
            && Token::is_signed(token)
        {
            let token = Token::verify(token, key)?;
            return Ok(Caller::Principal {
                principal: token.principal,
                scope: Some(Scope {
                    capabilities: token.scope,
                    expires: token.expires,
                }),
            });
        }
        let caller = self.authenticator.authenticate(token).await?;
        if !matches!(caller, Caller::Principal { .. }) {
            return Err(InvalidToken::Unknown.into());
        }
        if caller
            .expires()
            .is_some_and(|expires| expires <= Token::now())
        {
            return Err(InvalidToken::Expired.into());
        }
        Ok(caller)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use origin_shared::NodeKey;

    use super::*;

    #[tokio::test]
    async fn tells_callers_apart_by_token() {
        let tokens: StaticTokens =
            toml::from_str("\"user:alice\" = \"a-secret\"\n\"node:ci\" = \"c-secret\"\n")
                .expect("the text parses");
        let key = NodeKey::from_bytes(&[5; 32]);
        let token = Token::new(
            "user:bob".parse().expect("the text parses"),
            vec!["write src".parse().expect("the text parses")],
            Duration::from_mins(1),
        );
        let signed = token.sign(&key);
        let credentials = Credentials::new(key.public(), Box::new(tokens));
        assert!(matches!(
            credentials.caller(None).await,
            Ok(Caller::Anonymous)
        ));
        for (bearer, expected) in [
            ("Bearer a-secret", "user:alice"),
            ("Bearer c-secret", "node:ci"),
        ] {
            let caller = credentials
                .caller(Some(bearer))
                .await
                .expect("the token is known");
            assert_eq!(
                caller.principal().expect("authenticated").to_string(),
                expected
            );
        }
        let Ok(Caller::Principal { principal, scope }) =
            credentials.caller(Some(&format!("Bearer {signed}"))).await
        else {
            panic!("a signed token");
        };
        assert_eq!(principal.to_string(), "user:bob");
        let scope = scope.expect("the scope exists");
        assert_eq!(scope.capabilities[0].to_string(), "write src");
        assert_eq!(scope.expires, token.expires, "it carries its expiry");
        assert!(credentials.caller(Some("Bearer a-secre")).await.is_err());
        assert!(
            credentials.caller(Some("a-secret")).await.is_err(),
            "not a bearer token"
        );
    }
}
