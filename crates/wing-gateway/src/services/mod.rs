//! Cross-session service assembly. The composition root starts and joins each worker.

use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Managed, Result,
    config::{ConfigSource, Paths},
    provider::{CacheLedger, ModelProvider},
    services::{MemoryAccess, ServiceDependencies},
    storage::SessionStore,
};

pub mod dream;
pub mod memory;
pub mod ops;
mod wake;

pub use memory::{open_memory, open_memory_with_dream, open_memory_with_handle};
pub use wake::{WakeService, new_wake};

use dream::{DreamMetrics, DreamService};
use memory::{MemoryHandle, ReadCounters, ReadMetrics, TraceIndexer, TraceMetrics};
use ops::{Maintenance, MetricsSource, Ops, TerminalReaper};

use crate::storage::Storage;

pub struct Services {
    deps: ServiceDependencies,
    wake: Arc<WakeService>,
    operational: OnceLock<OperationalServices>,
    memory: Option<MemoryServices>,
    http_memory: Option<Arc<ReadCounters>>,
}

pub struct OperationalServices {
    pub ops: Arc<Ops>,
    /// Stop and join maintenance and finish in-flight archives before stopping Wake.
    pub maintenance: Arc<Maintenance>,
    metrics_source: Arc<dyn MetricsSource>,
}

/// Storage and Memory opened once for the same session root under S0's instance lock.
pub struct ServiceStorage {
    storage: Arc<Storage>,
    config: Arc<dyn ConfigSource>,
    sessions_root: PathBuf,
    managed: Managed<dyn MemoryAccess>,
    memory: MemoryHandle,
}

pub async fn open_service_storage(
    config: Arc<dyn ConfigSource>,
    mut paths: Paths,
    stop: CancellationToken,
) -> Result<Arc<ServiceStorage>> {
    if stop.is_cancelled() {
        return Err(GatewayError::new(
            ErrorKind::Cancelled,
            "services storage startup cancelled",
        ));
    }
    let path_error = |error: std::io::Error| GatewayError {
        kind: ErrorKind::Unavailable,
        detail: "Cannot prepare the services sessions root.".into(),
        source: Some(error.into()),
    };
    tokio::fs::create_dir_all(&paths.sessions)
        .await
        .map_err(path_error)?;
    paths.sessions = tokio::fs::canonicalize(&paths.sessions)
        .await
        .map_err(path_error)?;
    let sessions_root = paths.sessions.clone();
    let storage = crate::storage::open(paths, stop.clone()).await?;
    let result = open_memory_with_handle(
        config.clone(),
        storage.memory_db.clone(),
        storage.memory_reads.clone(),
    )
    .await;
    let (managed, memory) = match result {
        Ok(memory) => memory,
        Err(error) => {
            if let Err(shutdown) = storage.shutdown.shutdown().await {
                tracing::error!(%shutdown, "services storage rollback failed");
            }
            return Err(error);
        }
    };
    if stop.is_cancelled() {
        let memory = managed.shutdown.shutdown().await;
        let storage = storage.shutdown.shutdown().await;
        memory.and(storage)?;
        return Err(GatewayError::new(
            ErrorKind::Cancelled,
            "services storage startup cancelled",
        ));
    }
    Ok(Arc::new(ServiceStorage {
        storage: Arc::new(storage),
        config,
        sessions_root,
        managed,
        memory,
    }))
}

impl ServiceStorage {
    pub fn storage(&self) -> &Arc<Storage> {
        &self.storage
    }

    pub fn memory(&self) -> &Managed<dyn MemoryAccess> {
        &self.managed
    }
}

/// Production owners available before S3/S4 construction.
pub struct ServiceAssembly {
    pub storage: Arc<ServiceStorage>,
    pub cache: Arc<dyn CacheLedger>,
    pub ops: Arc<Ops>,
    pub metrics_source: Arc<dyn MetricsSource>,
    pub terminals: Option<Arc<dyn TerminalReaper>>,
}

pub struct PreparedServices {
    assembly: ServiceAssembly,
    provider: Arc<dyn ModelProvider>,
    memory: MemoryServices,
}

impl ServiceAssembly {
    /// Validates the SQLite owners and prepares Memory workers without running them.
    pub async fn prepare(self, provider: Arc<dyn ModelProvider>) -> Result<PreparedServices> {
        let storage = &self.storage;
        if !self
            .ops
            .matches_dependencies(&storage.config, &storage.storage.db)
        {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "services and ops must share the config and main database ports",
            ));
        }
        // The main DB can fail independently of file sessions and Memory.
        if storage.storage.database_ready() {
            self.ops.verify_database_ports().await?;
        }
        let memory = storage.memory.clone();
        let dream = DreamService::new(
            storage.config.as_ref(),
            memory.dream(),
            provider.clone(),
            self.cache.clone(),
        )?;
        let trace = memory
            .observed_history_index(
                storage.storage.trace_history(),
                storage.sessions_root.clone(),
                Some(self.ops.metrics.clone()),
            )
            .await?;
        let memory = MemoryServices {
            memory,
            dream,
            trace,
            started: AtomicBool::new(false),
        };
        Ok(PreparedServices {
            assembly: self,
            provider,
            memory,
        })
    }
}

impl PreparedServices {
    pub fn dream(&self) -> &Arc<DreamService> {
        self.memory.dream()
    }

    /// Completes one-time attachment after the real S3 owner exists.
    pub fn attach(
        self,
        deps: ServiceDependencies,
        wake: Arc<WakeService>,
    ) -> Result<Arc<Services>> {
        self.attach_for_runtime(deps, wake)
            .map_err(|(_, error)| error)
    }

    pub(crate) fn attach_for_runtime(
        self,
        deps: ServiceDependencies,
        wake: Arc<WakeService>,
    ) -> std::result::Result<Arc<Services>, (&'static str, GatewayError)> {
        let Self {
            assembly,
            provider,
            memory,
        } = self;
        let ServiceAssembly {
            storage,
            ops,
            metrics_source,
            terminals,
            ..
        } = assembly;
        let stores = storage.storage();
        if !Arc::ptr_eq(&deps.database, &stores.db)
            || !Arc::ptr_eq(&deps.history, &stores.history)
            || !Arc::ptr_eq(&deps.provider, &provider)
            || !memory.memory.matches(
                &deps.config,
                &stores.memory_db,
                &stores.memory_reads,
                &deps.memory,
            )
        {
            return Err((
                "services",
                GatewayError::new(
                    ErrorKind::InvalidInput,
                    "services must share storage, provider and Memory owners",
                ),
            ));
        }
        if !wake.uses_database(&stores.db) {
            return Err((
                "services",
                GatewayError::new(
                    ErrorKind::InvalidInput,
                    "Wake must share the main database port",
                ),
            ));
        }
        wake.bind_reads(stores.usage_reads.clone())
            .map_err(|error| ("services", error))?;
        let operations = |error| ("operations", error);
        let operational = OperationalServices::new(&deps, ops, stores.file.clone(), metrics_source)
            .map_err(operations)?;
        operational
            .maintenance
            .bind_storage(stores.clone())
            .map_err(operations)?;
        if let Some(terminals) = terminals {
            operational
                .maintenance
                .bind_terminals(terminals)
                .map_err(operations)?;
        }
        attach(deps, wake, Some(operational), Some(memory)).map_err(|error| ("services", error))
    }
}

pub struct MemoryServices {
    memory: MemoryHandle,
    dream: Arc<DreamService>,
    trace: Option<Arc<TraceIndexer>>,
    started: AtomicBool,
}

impl MemoryServices {
    pub fn dream(&self) -> &Arc<DreamService> {
        &self.dream
    }

    pub fn trace(&self) -> Option<&Arc<TraceIndexer>> {
        self.trace.as_ref()
    }

    async fn wait_ready(&self, stop: &CancellationToken) -> Result<()> {
        let dream = async {
            if self.dream.enabled() {
                self.dream.wait_started(stop).await?;
            }
            Ok(())
        };
        let trace = async {
            if let Some(trace) = &self.trace {
                trace.wait_started(stop).await?;
            }
            Ok(())
        };
        tokio::try_join!(dream, trace)?;
        self.check_running()
    }

    fn check_running(&self) -> Result<()> {
        if self.dream.enabled() {
            self.dream.check_running()?;
        }
        if let Some(trace) = &self.trace {
            trace.check_running()?;
        }
        Ok(())
    }

    pub(super) fn snapshot(&self) -> MemoryMetrics {
        MemoryMetrics {
            dream: self.dream.metrics(),
            trace: self.trace.as_ref().map(|trace| trace.metrics()),
        }
    }
}

pub(super) struct MemoryMetrics {
    pub dream: DreamMetrics,
    pub trace: Option<TraceMetrics>,
}

impl MemoryServices {
    async fn supervise(&self, stop: CancellationToken) -> Result<()> {
        if self.started.swap(true, Ordering::AcqRel) {
            return Err(already_bound("Memory workers already started"));
        }
        if !self.dream.enabled() && self.trace.is_none() {
            stop.cancelled().await;
            return Ok(());
        }
        let group = stop.child_token();
        let dream = self
            .dream
            .enabled()
            .then_some(self.dream.as_ref() as &dyn BackgroundService);
        let trace = self
            .trace
            .as_deref()
            .map(|trace| trace as &dyn BackgroundService);
        let (dream, trace) = tokio::join!(
            run_memory_worker("Dream", dream, &group),
            run_memory_worker("Trace", trace, &group),
        );
        if let (Err(_), Err(error)) = (&dream, &trace) {
            tracing::error!(%error, "Trace also failed during Memory worker shutdown");
        }
        dream.and(trace)
    }
}

#[async_trait]
impl BackgroundService for MemoryServices {
    async fn run(&self, stop: CancellationToken) -> Result<()> {
        self.supervise(stop).await
    }
}

async fn run_memory_worker(
    name: &str,
    worker: Option<&dyn BackgroundService>,
    stop: &CancellationToken,
) -> Result<()> {
    let Some(worker) = worker else {
        return Ok(());
    };
    let result = worker.run(stop.clone()).await;
    let unexpectedly_stopped = result.is_ok() && !stop.is_cancelled();
    stop.cancel();
    if unexpectedly_stopped {
        return Err(GatewayError::new(
            ErrorKind::Unavailable,
            format!("{name} worker stopped"),
        ));
    }
    result
}

/// Assembles every service after S3 exists. `prepare` exposes Dream for earlier wiring.
pub async fn assemble(
    deps: ServiceDependencies,
    wake: Arc<WakeService>,
    assembly: ServiceAssembly,
) -> Result<Arc<Services>> {
    assembly
        .prepare(deps.provider.clone())
        .await?
        .attach(deps, wake)
}

/// Attach the same Wake already passed to the session domain. This starts no workers.
pub fn new(deps: ServiceDependencies, wake: Arc<WakeService>) -> Result<Arc<Services>> {
    attach(deps, wake, None, None)
}

fn attach(
    deps: ServiceDependencies,
    wake: Arc<WakeService>,
    operational: Option<OperationalServices>,
    memory: Option<MemoryServices>,
) -> Result<Arc<Services>> {
    if !wake.uses_database(&deps.database) {
        return Err(GatewayError::new(
            ErrorKind::InvalidInput,
            "services and wake must share the main database port",
        ));
    }
    if let Some(memory) = &memory {
        memory.memory.reserve_assembly()?;
    }
    if let Err(error) = wake.attach_sessions(deps.wake_sessions.clone()) {
        if let Some(memory) = &memory {
            memory.memory.undo_assembly();
        }
        return Err(error);
    }
    let operational = operational.map_or_else(OnceLock::new, OnceLock::from);
    let http_memory = memory.is_none().then(|| Arc::new(ReadCounters::default()));
    Ok(Arc::new(Services {
        deps,
        wake,
        operational,
        memory,
        http_memory,
    }))
}

/// Mount the complete service router. Ops checks its binding at request time.
pub fn routes(services: Arc<Services>) -> axum::Router {
    memory::observed_routes(services.deps.memory.clone(), services.http_memory.clone())
        .merge(services.wake.routes())
        .merge(ops::gateway_routes(services))
}

impl Services {
    pub fn wake(&self) -> &Arc<WakeService> {
        &self.wake
    }

    /// Take the same Ops used by the producers, with S2's file store and S0's live metrics source.
    pub fn bind_ops(
        &self,
        ops: Arc<Ops>,
        file_store: Arc<dyn SessionStore>,
        metrics_source: Arc<dyn MetricsSource>,
    ) -> Result<()> {
        let conflict = || already_bound("services ops already bound");
        if self.operational.get().is_some() {
            return Err(conflict());
        }
        self.operational
            .set(OperationalServices::new(
                &self.deps,
                ops,
                file_store,
                metrics_source,
            )?)
            .map_err(|_| conflict())
    }

    pub fn memory_workers(&self) -> Option<&MemoryServices> {
        self.memory.as_ref()
    }

    pub(super) fn memory_read_metrics(&self) -> ReadMetrics {
        if let Some(memory) = &self.memory {
            return memory.memory.read_metrics();
        }
        self.http_memory
            .as_ref()
            .expect("compatibility Memory counters")
            .snapshot()
    }

    pub fn operational(&self) -> Result<&OperationalServices> {
        self.operational.get().ok_or_else(|| {
            GatewayError::new(
                ErrorKind::Unavailable,
                "services ops dependencies are not bound",
            )
        })
    }

    /// Check admission readiness while S0 supervises the worker joins.
    /// Wake may settle in BASE degraded mode.
    pub async fn wait_ready(&self, stop: &CancellationToken) -> Result<()> {
        let operational = self.operational()?;
        let memory = async {
            if let Some(memory) = &self.memory {
                memory.wait_ready(stop).await?;
            }
            Ok(())
        };
        let ready = async {
            tokio::try_join!(
                self.wake.wait_started(stop),
                operational.ops.audit.wait_ready(stop),
                memory
            )?;
            self.wake.check_running()?;
            if let Some(memory) = &self.memory {
                memory.check_running()?;
            }
            operational.ops.audit.check_ready()
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(GatewayError::new(ErrorKind::Cancelled, "services startup cancelled")),
            result = ready => result,
        }
    }
}

impl OperationalServices {
    fn new(
        deps: &ServiceDependencies,
        ops: Arc<Ops>,
        file_store: Arc<dyn SessionStore>,
        metrics_source: Arc<dyn MetricsSource>,
    ) -> Result<Self> {
        if !ops.matches_dependencies(&deps.config, &deps.database) {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "services and ops must share the config and main database ports",
            ));
        }
        let maintenance = Maintenance::new(ops.clone(), deps, vec![file_store])?;
        Ok(Self {
            ops,
            maintenance,
            metrics_source,
        })
    }
}

fn already_bound(detail: &'static str) -> GatewayError {
    GatewayError::new(ErrorKind::Conflict, detail)
}

#[cfg(test)]
mod tests;
