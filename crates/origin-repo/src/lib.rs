//! Repository storage, policy, permissions and the landing queue behind [`service::OriginService`].

use std::error::Error;
use std::fmt;

pub mod ancestry;
pub mod annotations;
pub mod config;
pub mod conflict;
pub mod events;
mod frames;
pub mod index;
pub mod oplog;
pub mod permissions;
pub mod policy;
pub mod queue;
pub mod service;
pub mod store;
pub mod targets;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_repo;
pub mod tree;

/// Displays an error followed by each of its causes.
pub struct ErrorChain<'a>(pub &'a dyn Error);

impl fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(error) = source {
            write!(f, ": {error}")?;
            source = error.source();
        }
        Ok(())
    }
}
