//! Repository storage, policy, permissions and the landing queue behind [`service::OriginService`].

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
