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
pub mod tree;

#[cfg(test)]
mod test_repo;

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
