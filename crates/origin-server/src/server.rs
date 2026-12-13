//! Repository hosting, background compaction and event long-poll limits.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use origin_core::service::{Caller, Node, OriginService, ServiceError};
use origin_core::store::Store;
use origin_shared::Period;
use origin_shared::api::{EventsQuery, RepoName, RepoSummary};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::auth::Credentials;

/// The repositories a server hosts, each served by the server's node and kept
/// open while the server runs, with the credentials that identify callers and
/// the slots event long-polls wait in.
#[derive(Debug)]
pub struct Repositories {
    repos: BTreeMap<RepoName, OriginService>,
    credentials: Credentials,
    polls: Arc<Semaphore>,
}

impl Repositories {
    /// How often [`Repositories::compact_in_background`] checks.
    const COMPACT_EVERY: Duration = Duration::from_mins(1);

    /// How many event long-polls may wait at once. Each holds a thread of the
    /// blocking pool, which has 512, so the rest stay free for other calls.
    const MAX_POLLS: usize = 256;

    /// Creates a server with no repositories yet, whose callers `credentials`
    /// identifies.
    #[must_use]
    pub fn new(credentials: Credentials) -> Self {
        Self {
            repos: BTreeMap::new(),
            credentials,
            polls: Arc::new(Semaphore::new(Self::MAX_POLLS)),
        }
    }

    /// If `query` waits, takes one of the [`Repositories::MAX_POLLS`] slots for
    /// event long-polls, which the poll holds until it ends. If none is free, waits
    /// for one without holding a thread, for at most as long as `query` would wait
    /// for events, and shortens that wait by as much. Returns `None` if `query`
    /// doesn't wait, or if no slot freed up in time: then its wait is zero, so the
    /// poll answers at once.
    pub async fn poll(&self, query: &mut EventsQuery) -> Option<OwnedSemaphorePermit> {
        let wait = query.wait?.duration().min(OriginService::MAX_WAIT);
        if wait.is_zero() {
            return None;
        }
        if let Ok(permit) = Arc::clone(&self.polls).try_acquire_owned() {
            return Some(permit);
        }
        let start = Instant::now();
        let permit = tokio::time::timeout(wait, Arc::clone(&self.polls).acquire_owned()).await;
        let left = wait.saturating_sub(start.elapsed());
        query.wait = Some(Period::from_secs(left.as_secs()));
        permit.ok().and_then(Result::ok)
    }

    /// Opens the repositories at the given paths, served by `node`, and
    /// retries the landings waiting for evidence in each (see
    /// [`OriginService::resume_waiting`]).
    ///
    /// # Errors
    ///
    /// Fails if one has no repository, or its waiting landings cannot be
    /// read.
    pub fn open(
        repos: BTreeMap<RepoName, PathBuf>,
        node: &Node,
        credentials: Credentials,
    ) -> Result<Self, OpenError> {
        let mut repositories = Self::new(credentials);
        for (name, path) in repos {
            let service = OriginService::open(path, node.clone()).map_err(|source| OpenError {
                name: name.clone(),
                source,
            })?;
            service.resume_waiting().map_err(|source| OpenError {
                name: name.clone(),
                source,
            })?;
            repositories.insert(name, service);
        }
        Ok(repositories)
    }

    /// Returns the credentials that identify the server's callers.
    #[must_use]
    pub fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// Starts a thread that compacts each repository once enough loose objects pile
    /// up in it (see [`Store::compact_if_due`]), checking every
    /// [`Repositories::COMPACT_EVERY`] for as long as the process runs. A failed
    /// compaction loses nothing: it is logged, and the next check tries again.
    pub fn compact_in_background(&self) {
        let stores: Vec<(RepoName, Store)> = self
            .repos
            .iter()
            .map(|(name, service)| (name.clone(), service.store().clone()))
            .collect();
        thread::spawn(move || {
            loop {
                thread::sleep(Self::COMPACT_EVERY);
                for (repo, store) in &stores {
                    match store.compact_if_due() {
                        Ok(Some(compaction)) => tracing::info!(
                            %repo,
                            packed = compaction.packed,
                            merged = compaction.merged,
                            "compacted"
                        ),
                        Ok(None) => {}
                        Err(error) => tracing::error!(
                            %repo,
                            ?error,
                            "compaction failed"
                        ),
                    }
                }
            }
        });
    }

    /// Hosts `service` as `name`.
    pub fn insert(&mut self, name: RepoName, service: OriginService) {
        self.repos.insert(name, service);
    }

    /// Lists the repositories the caller sees, by name.
    ///
    /// # Errors
    ///
    /// Fails if a repository's policy cannot be read.
    pub fn list(&self, caller: &Caller) -> Result<Vec<RepoSummary>, ServiceError> {
        let mut seen = Vec::new();
        for (name, service) in &self.repos {
            if service.sees_repository(caller)? {
                seen.push(RepoSummary { name: name.clone() });
            }
        }
        Ok(seen)
    }

    /// Returns the repository `name`, if the caller sees it. A repository the
    /// caller doesn't see is treated as if it didn't exist.
    ///
    /// # Errors
    ///
    /// Fails if the server hosts no repository by that name that the caller sees,
    /// or if its policy cannot be read.
    pub fn get(&self, caller: &Caller, name: &RepoName) -> Result<&OriginService, ServiceError> {
        match self.repos.get(name) {
            Some(service) if service.sees_repository(caller)? => Ok(service),
            _ => Err(ServiceError::UnknownRepository(name.clone())),
        }
    }
}

/// A configured repository could not be opened.
#[derive(Debug, thiserror::Error)]
#[error("cannot serve repository `{name}`")]
pub struct OpenError {
    name: RepoName,
    source: ServiceError,
}
