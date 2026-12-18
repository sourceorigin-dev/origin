//! Repository hosting, background compaction and event long-poll limits.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use origin_core::policy::Unverified;
use origin_core::service::{Caller, OriginService};
use origin_core::store::Store;
use origin_shared::api::{EventsQuery, RepoName};
use origin_shared::{AcceptanceId, Period};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::auth::Credentials;
use crate::{HostError, HostFuture};

/// The operations a host currently permits on a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoState {
    /// Allow operations under the repository's policy.
    Active,
    /// Allow reads only.
    ReadOnly,
    /// Hide the repository from all callers.
    Suspended,
}

/// One live catalog answer. Reuse the open service by stable ID across
/// renames. Supply the catalog's current state on every lookup.
#[derive(Clone, Debug)]
pub struct Repository {
    /// The host's stable identifier, independent of the route.
    pub id: Arc<str>,
    /// Current hosting state.
    pub state: RepoState,
    /// The open repository, shared by concurrent requests and event readers.
    pub(crate) service: Arc<OriginService>,
    pub(crate) identity: AcceptanceId,
}

impl Repository {
    /// Binds a catalog entry to an open store with the expected identity.
    ///
    /// # Errors
    ///
    /// Fails if the store has a different identity or cannot verify it.
    pub fn new(
        id: impl Into<Arc<str>>,
        identity: AcceptanceId,
        state: RepoState,
        service: Arc<OriginService>,
    ) -> Result<Self, Unverified> {
        Unverified::check_identity(identity, service.repository_id()?)?;
        Ok(Self {
            id: id.into(),
            identity,
            state,
            service,
        })
    }
}

/// Resolves current names and hosting state. The router never caches an answer.
/// Keep a name bound to the same repository while a worker uses it. Stop
/// workers and drain their requests before assigning that name to another store.
pub trait RepoCatalog: Send + Sync {
    /// Looks up `name` for `caller`, returning `None` if absent or hidden.
    fn resolve<'a>(
        &'a self,
        name: &'a RepoName,
        caller: &'a Caller,
    ) -> HostFuture<'a, Result<Option<Repository>, HostError>>;

    /// Lists candidates for `caller` by name. The server filters them by state and policy.
    fn list<'a>(
        &'a self,
        caller: &'a Caller,
    ) -> HostFuture<'a, Result<BTreeMap<RepoName, Repository>, HostError>>;
}

/// A fixed set of open repositories, as used by `origin serve`.
#[derive(Default)]
pub struct StaticCatalog {
    repos: BTreeMap<RepoName, Repository>,
}

impl RepoCatalog for StaticCatalog {
    fn resolve<'a>(
        &'a self,
        name: &'a RepoName,
        _caller: &'a Caller,
    ) -> HostFuture<'a, Result<Option<Repository>, HostError>> {
        Box::pin(async move { Ok(self.repos.get(name).cloned()) })
    }

    fn list<'a>(
        &'a self,
        _caller: &'a Caller,
    ) -> HostFuture<'a, Result<BTreeMap<RepoName, Repository>, HostError>> {
        Box::pin(async { Ok(self.repos.clone()) })
    }
}

impl StaticCatalog {
    const COMPACT_EVERY: Duration = Duration::from_mins(1);

    /// Hosts `service` under `name`.
    ///
    /// # Errors
    ///
    /// Fails if the repository cannot establish its identity.
    pub fn insert(
        &mut self,
        name: RepoName,
        service: OriginService,
    ) -> Result<&OriginService, Unverified> {
        let entry = Repository {
            id: service.store().root().to_string_lossy().into(),
            identity: service.repository_id()?,
            state: RepoState::Active,
            service: Arc::new(service),
        };
        Ok(&self
            .repos
            .entry(name)
            .insert_entry(entry)
            .into_mut()
            .service)
    }

    /// Starts a thread that calls [`Store::compact_if_due`] on each store
    /// every minute for the life of the process. It logs failures and
    /// retries on the next pass.
    pub fn compact_in_background(&self) {
        let stores: Vec<(RepoName, Store)> = self
            .repos
            .iter()
            .map(|(name, entry)| (name.clone(), entry.service.store().clone()))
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
                            error = %origin_core::ErrorChain(&error),
                            "compaction failed"
                        ),
                    }
                }
            }
        });
    }
}

/// The catalog and credentials shared by requests, with a bound on event waits.
pub struct Repositories {
    pub(crate) catalog: Box<dyn RepoCatalog>,
    pub(crate) credentials: Credentials,
    polls: Arc<Semaphore>,
}

impl Repositories {
    /// Maximum number of event long-polls that may wait concurrently.
    const MAX_POLLS: usize = 256;

    /// Serves repositories from `catalog` to callers identified by `credentials`.
    #[must_use]
    pub fn new(catalog: impl RepoCatalog + 'static, credentials: Credentials) -> Self {
        Self {
            catalog: Box::new(catalog),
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
    pub(crate) async fn poll(&self, query: &mut EventsQuery) -> Option<OwnedSemaphorePermit> {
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
}
