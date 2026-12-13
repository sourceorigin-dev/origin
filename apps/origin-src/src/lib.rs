//! The origin command line and stock server configuration.

pub use origin_core::*;
pub use origin_server::{auth, http};

pub mod cli;
#[cfg(feature = "fixture")]
pub mod fixture;
pub mod output;
pub mod plugin;
pub mod remote;
pub mod server;
pub mod sync;
pub mod workspace;
pub mod worktree;

#[cfg(test)]
#[path = "../../../crates/origin-core/src/test_repo.rs"]
mod test_repo;
