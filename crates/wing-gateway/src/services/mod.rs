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
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result, provider::CacheLedger,
    services::ServiceDependencies, storage::SessionStore,
};

pub mod dream;
pub mod memory;
pub mod ops;
mod wake;

pub use memory::{open_memory, open_memory_with_dream, open_memory_with_handle};
pub use wake::{WakeService, new_wake};

use dream::{DreamMetrics, DreamService};
use memory::{MemoryHandle, TraceIndexer, TraceMetrics};
use ops::{Maintenance, MetricsSource, Ops, TerminalReaper};

use crate::storage::Storage;

pub struct Services {
    deps: ServiceDependencies,
    wake: Arc<WakeService>,
    operational: OnceLock<OperationalServices>,
    memory: Option<MemoryServices>,
}

pub struct OperationalServices {
    pub ops: Arc<Ops>,
    /// Stop and join maintenance and finish in-flight archives before stopping Wake.
    pub maintenance: Arc<Maintenance>,
    metrics_source: Arc<dyn MetricsSource>,
}

/// Real production owners needed after S3 construction. The sessions root must be the one opened by S2.
pub struct ServiceAssembly {
    pub storage: Arc<Storage>,
    pub sessions_root: PathBuf,
    pub memory: MemoryHandle,
    pub cache: Arc<dyn CacheLedger>,
    pub ops: Arc<Ops>,
    pub metrics_source: Arc<dyn MetricsSource>,
    pub terminals: Option<Arc<dyn TerminalReaper>>,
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
        Ok(())
    }

    pub(super) fn snapshot(&self) -> MemoryMetrics {
        MemoryMetrics {
            dream: self.dream.metrics(),
            trace: self.trace.as_ref().map(|trace| trace.metrics()),
            reads: self.memory.read_metrics(),
        }
    }
}

pub(super) struct MemoryMetrics {
    pub dream: DreamMetrics,
    pub trace: Option<TraceMetrics>,
    pub reads: [(&'static str, u64, u64); 3],
}

#[async_trait]
impl BackgroundService for MemoryServices {
    async fn run(&self, stop: CancellationToken) -> Result<()> {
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

/// Assembles every service without creating tasks. Failed setup leaves Wake available for retry.
pub async fn assemble(
    deps: ServiceDependencies,
    wake: Arc<WakeService>,
    assembly: ServiceAssembly,
) -> Result<Arc<Services>> {
    let ServiceAssembly {
        storage,
        sessions_root,
        memory,
        cache,
        ops,
        metrics_source,
        terminals,
    } = assembly;
    if !Arc::ptr_eq(&deps.database, &storage.db)
        || !Arc::ptr_eq(&deps.history, &storage.history)
        || !memory.matches(&deps.config, &storage.memory_db, &deps.memory)
    {
        return Err(GatewayError::new(
            ErrorKind::InvalidInput,
            "services must share storage and Memory owners",
        ));
    }
    let operational = OperationalServices::new(&deps, ops, storage.file.clone(), metrics_source)?;
    operational.maintenance.bind_storage(storage)?;
    if let Some(terminals) = terminals {
        operational.maintenance.bind_terminals(terminals)?;
    }
    let dream = DreamService::new(
        deps.config.as_ref(),
        memory.dream(),
        deps.provider.clone(),
        cache,
    )?;
    let trace = memory
        .history_index(deps.history.clone(), sessions_root)
        .await?;
    let memory = MemoryServices {
        memory,
        dream,
        trace,
        started: AtomicBool::new(false),
    };
    attach(deps, wake, Some(operational), Some(memory))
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
    Ok(Arc::new(Services {
        deps,
        wake,
        operational,
        memory,
    }))
}

/// Mount the complete service router. Ops checks its binding at request time.
pub fn routes(services: Arc<Services>) -> axum::Router {
    memory::routes(services.deps.memory.clone())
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

    pub fn operational(&self) -> Result<&OperationalServices> {
        self.operational.get().ok_or_else(|| {
            GatewayError::new(
                ErrorKind::Unavailable,
                "services ops dependencies are not bound",
            )
        })
    }

    /// Check admission readiness while S0 supervises both worker joins.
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
