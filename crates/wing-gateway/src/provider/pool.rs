use std::{
    collections::{BTreeMap, HashMap},
    io,
    sync::{Arc, Mutex, Weak},
};

use serde_json::Value;
use tokio_util::{sync::DropGuard, task::task_tracker::TaskTrackerToken};

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result,
    config::{ConfigSnapshot, ProviderConfig},
};

use crate::platform::blocking;

use super::{
    FailureClass, ImagePolicy, Provider, RetryPolicy, SelectedTransport, cancelled,
    transport::{Transport, classified_error},
    worker_failed,
};

type Transports = HashMap<String, SelectedTransport>;
type Build = Result<Transports>;

#[derive(Default)]
pub(super) struct Registry {
    pub(super) current: Option<Arc<dyn ConfigSnapshot>>,
    pub(super) generation: Option<u64>,
    rejected: Option<Arc<dyn ConfigSnapshot>>,
    prepared: Vec<PendingReload>,
    transports: Transports,
    active: HashMap<String, u64>,
}

impl Registry {
    pub(super) fn new(current: Arc<dyn ConfigSnapshot>, generation: u64) -> Self {
        Self {
            current: Some(current),
            generation: Some(generation),
            ..Self::default()
        }
    }

    pub(super) fn transport(&mut self, name: &str) -> Result<SelectedTransport> {
        if let Some(transport) = self.transports.get(name) {
            return Ok(transport.clone());
        }
        let snapshot = self
            .current
            .as_deref()
            .expect("provider configuration initialized");
        let transport = Arc::new(Transport::new(
            snapshot.provider(name)?,
            preset(snapshot),
            self.generation,
        )?);
        let selected = SelectedTransport {
            transport,
            images: ImagePolicy::from_config(snapshot.effective()),
        };
        self.transports.insert(name.into(), selected.clone());
        Ok(selected)
    }

    pub(super) fn view(&self, name: &str) -> Result<super::ProviderView> {
        if let Some(transport) = self.transports.get(name) {
            return Ok(super::provider_view(&transport.transport));
        }
        let snapshot = self
            .current
            .as_deref()
            .expect("provider configuration initialized");
        let configured =
            Transport::new(snapshot.provider(name)?, preset(snapshot), self.generation)?;
        Ok(super::provider_view(&configured))
    }

    fn replace(
        &mut self,
        snapshot: Arc<dyn ConfigSnapshot>,
        replacements: Transports,
    ) -> Vec<SelectedTransport> {
        self.current = Some(snapshot);
        self.rejected = None;
        replacements
            .into_iter()
            .filter_map(|(name, transport)| self.transports.insert(name, transport))
            .collect()
    }

    pub(super) fn stop(&mut self) -> (Transports, Vec<PendingReload>) {
        self.current = None;
        self.rejected = None;
        (
            std::mem::take(&mut self.transports),
            std::mem::take(&mut self.prepared),
        )
    }

    fn take_ticket(&mut self, id: &Arc<()>) -> Option<PendingReload> {
        let index = self
            .prepared
            .iter()
            .position(|ticket| Arc::ptr_eq(&ticket.id, id))?;
        Some(self.prepared.swap_remove(index))
    }

    pub(super) fn admit(&mut self, registry: Arc<Mutex<Self>>, name: String) -> Inflight {
        *self.active.entry(name.clone()).or_default() += 1;
        Inflight { registry, name }
    }
}

pub(super) struct Inflight {
    registry: Arc<Mutex<Registry>>,
    name: String,
}

impl Drop for Inflight {
    fn drop(&mut self) {
        let mut registry = self.registry.lock().expect("provider pool lock");
        let active = registry
            .active
            .get_mut(&self.name)
            .expect("admitted provider call");
        *active -= 1;
        if *active == 0 {
            registry.active.remove(&self.name);
        }
    }
}

pub(super) struct PendingReload {
    id: Arc<()>,
    expected: u64,
    generation: u64,
    snapshot: Arc<dyn ConfigSnapshot>,
    replacements: Transports,
    _published_or_revoked: DropGuard,
}

/// A fully prepared generation. Dropping it leaves the resident pool untouched.
pub struct PreparedReload {
    owner: Weak<Provider>,
    id: Arc<()>,
    cancel: CancellationToken,
}

impl PreparedReload {
    /// Publishes the complete pool in one step and returns the rebuilt provider count.
    pub fn commit(self) -> Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(cancelled());
        }
        let owner = self.owner.upgrade().ok_or_else(closed)?;
        let (rebuilt, retired, superseded) = {
            let mut registry = owner.registry.lock().expect("provider pool lock");
            owner.check_open()?;
            if self.cancel.is_cancelled() {
                return Err(cancelled());
            }
            let ticket = registry.take_ticket(&self.id).ok_or_else(stale)?;
            if registry.generation != Some(ticket.expected) {
                return Err(stale());
            }
            let rebuilt = ticket.replacements.len();
            let retired = registry.replace(ticket.snapshot, ticket.replacements);
            registry.generation = Some(ticket.generation);
            (rebuilt, retired, std::mem::take(&mut registry.prepared))
        };
        drop((retired, superseded));
        Ok(rebuilt)
    }
}

impl Drop for PreparedReload {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            owner.revoke(&self.id);
        }
    }
}

impl Provider {
    fn revoke(&self, id: &Arc<()>) {
        let revoked = self
            .registry
            .lock()
            .expect("provider pool lock")
            .take_ticket(id);
        drop(revoked);
    }

    /// Builds all configured transports without publishing them.
    pub async fn prepare_reload(
        self: &Arc<Self>,
        expected: u64,
        generation: u64,
        snapshot: Arc<dyn ConfigSnapshot>,
        cancel: &CancellationToken,
    ) -> Result<PreparedReload> {
        let build_cancel = cancel.child_token();
        let _abandoned = build_cancel.clone().drop_guard();
        let lifetime = {
            let registry = self.registry.lock().expect("provider pool lock");
            self.check_open()?;
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            if generation <= expected || registry.generation != Some(expected) {
                return Err(stale());
            }
            self.workers.token()
        };
        let job = self.build_job(lifetime, snapshot.clone(), build_cancel, Some(generation));
        let replacements = self.await_build(job, cancel).await?;
        let closed = CancellationToken::new();
        let id = Arc::new(());
        let mut registry = self.registry.lock().expect("provider pool lock");
        self.check_open()?;
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if registry.generation != Some(expected) {
            return Err(stale());
        }
        registry.prepared.push(PendingReload {
            id: id.clone(),
            expected,
            generation,
            snapshot,
            replacements,
            _published_or_revoked: closed.clone().drop_guard(),
        });
        let owner = Arc::downgrade(self);
        let pending = PreparedReload {
            owner: owner.clone(),
            id: id.clone(),
            cancel: cancel.clone(),
        };
        let cancel = cancel.clone();
        self.workers.spawn(async move {
            tokio::select! {
                () = closed.cancelled() => (),
                () = cancel.cancelled() => {
                    if let Some(owner) = owner.upgrade() { owner.revoke(&id); }
                }
            }
        });
        Ok(pending)
    }

    pub(crate) fn runtime_config(&self, name: &str) -> Result<Arc<ProviderConfig>> {
        let mut registry = self.registry.lock().expect("provider pool lock");
        self.check_open()?;
        match registry.transport(name) {
            Ok(selected) => Ok(selected.transport.config.clone()),
            Err(error) if error.kind == ErrorKind::InvalidInput => registry
                .current
                .as_ref()
                .expect("provider configuration initialized")
                .provider(name),
            Err(error) => Err(error),
        }
    }

    /// Generation validation uses the same policy as a resident transport.
    pub fn retry_policy(&self, provider: &str) -> Result<RetryPolicy> {
        let registry = self.registry.lock().expect("provider pool lock");
        self.check_open()?;
        if let Some(transport) = registry.transports.get(provider) {
            return Ok(transport.transport.retry_policy.clone());
        }
        let snapshot = registry
            .current
            .as_ref()
            .expect("explicit provider configuration initialized");
        let config = snapshot.provider(provider)?;
        RetryPolicy::from_config(&config)
    }

    /// Counts logical calls including preparation, connection queueing, and retry backoff.
    pub fn inflight(&self) -> BTreeMap<String, u64> {
        let registry = self.registry.lock().expect("provider pool lock");
        registry
            .transports
            .keys()
            .map(|name| (name.clone(), 0))
            .chain(
                registry
                    .active
                    .iter()
                    .map(|(name, active)| (name.clone(), *active)),
            )
            .collect()
    }

    pub(super) fn check_open(&self) -> Result<()> {
        if self.stopping.is_cancelled() {
            Err(closed())
        } else {
            Ok(())
        }
    }

    pub(super) async fn follow_source(&self, cancel: &CancellationToken) -> Result<()> {
        let Some(source) = &self.source else {
            return Ok(());
        };
        loop {
            let build_cancel = cancel.child_token();
            let _abandoned = build_cancel.clone().drop_guard();
            let (target, lifetime) = {
                let mut registry = self.registry.lock().expect("provider pool lock");
                self.check_open()?;
                let target = source.snapshot()?;
                if registry.current.is_none() {
                    registry.current = Some(target);
                    return Ok(());
                }
                if same(registry.current.as_ref(), &target)
                    || same(registry.rejected.as_ref(), &target)
                {
                    return Ok(());
                }
                (target, self.workers.token())
            };
            let job = self.build_job(lifetime, target.clone(), build_cancel, None);
            let prepared = self.await_build(job, cancel).await;
            let mut registry = self.registry.lock().expect("provider pool lock");
            self.check_open()?;
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            if !Arc::ptr_eq(&source.snapshot()?, &target) {
                continue;
            }
            if same(registry.current.as_ref(), &target) || same(registry.rejected.as_ref(), &target)
            {
                return Ok(());
            }
            match prepared {
                Ok(replacements) => {
                    let rebuilt = replacements.len();
                    let retired = registry.replace(target, replacements);
                    drop(registry);
                    tracing::info!(rebuilt, retired = retired.len(), "provider pool reset");
                }
                Err(error) => {
                    registry.rejected = Some(target);
                    drop(registry);
                    tracing::warn!(kind = ?error.kind, "provider reload failed; resident pool retained");
                }
            }
            return Ok(());
        }
    }

    fn build_job(
        &self,
        lifetime: TaskTrackerToken,
        snapshot: Arc<dyn ConfigSnapshot>,
        cancel: CancellationToken,
        generation: Option<u64>,
    ) -> impl Future<Output = io::Result<Build>> + use<> {
        let stopping = self.stopping.clone();
        blocking::spawn(lifetime, move || {
            let entries = snapshot
                .effective()
                .get("providers")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    GatewayError::new(
                        ErrorKind::InvalidInput,
                        "configuration is missing the provider catalog",
                    )
                })?;
            let images = ImagePolicy::from_config(snapshot.effective());
            let mut prepared = HashMap::with_capacity(entries.len());
            for entry in entries {
                if stopping.is_cancelled() || cancel.is_cancelled() {
                    return Err(cancelled());
                }
                let name = entry["name"].as_str().ok_or_else(|| {
                    GatewayError::new(
                        ErrorKind::InvalidInput,
                        "configuration has an unnamed provider",
                    )
                })?;
                let config = snapshot.provider(name)?;
                if config.name != name || prepared.contains_key(name) {
                    return Err(GatewayError::new(
                        ErrorKind::InvalidInput,
                        "inconsistent provider catalog",
                    ));
                }
                let transport = Transport::prepared(config, preset(snapshot.as_ref()), generation)?;
                prepared.insert(
                    name.to_owned(),
                    SelectedTransport {
                        transport: Arc::new(transport),
                        images,
                    },
                );
            }
            Ok(prepared)
        })
    }

    async fn await_build(
        &self,
        job: impl Future<Output = io::Result<Build>>,
        cancel: &CancellationToken,
    ) -> Build {
        tokio::select! {
            biased;
            () = self.stopping.cancelled() => Err(closed()),
            () = cancel.cancelled() => Err(cancelled()),
            result = job => result.map_err(|error| worker_failed("provider reload worker failed", error))?,
        }
    }
}

fn same(previous: Option<&Arc<dyn ConfigSnapshot>>, next: &Arc<dyn ConfigSnapshot>) -> bool {
    previous.is_some_and(|previous| Arc::ptr_eq(previous, next))
}

fn preset(snapshot: &dyn ConfigSnapshot) -> &str {
    snapshot
        .effective()
        .get("user_agent")
        .and_then(|config| config["preset"].as_str())
        .unwrap_or("qwen-code")
}

fn closed() -> GatewayError {
    classified_error(
        ErrorKind::Unavailable,
        "model provider has shut down",
        FailureClass::Closed,
    )
}

fn stale() -> GatewayError {
    GatewayError::new(ErrorKind::Conflict, "provider reload generation is stale")
}
