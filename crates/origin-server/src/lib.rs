//! Serve Origin repositories with [`http::Api::router`].

pub mod auth;
pub mod http;
pub mod server;

/// A host operation that can borrow its adapter and the request until it finishes.
pub type HostFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;
