//! Serve Origin repositories with [`http::Api::router`].

pub mod auth;
pub mod http;
pub mod server;

/// A host operation that can borrow its adapter and the request until it finishes.
pub type HostFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An unavailable catalog or authentication provider. The server logs the cause and returns HTTP 503.
#[derive(Debug, thiserror::Error)]
#[error("host unavailable")]
pub struct HostError(#[source] Box<dyn std::error::Error + Send + Sync>);

impl HostError {
    /// Preserves the host's error for diagnostics without exposing it to clients.
    pub fn new(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self(source.into())
    }
}
