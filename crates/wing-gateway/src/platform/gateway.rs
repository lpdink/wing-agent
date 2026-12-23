use std::{panic::AssertUnwindSafe, path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use futures_util::FutureExt;
use tokio::{sync::Mutex, task::JoinHandle};

use crate::{
    boundary::{
        BackgroundService, CancellationToken, ErrorKind, GatewayError, Result, Shutdown,
        agent::AgentDependencies, services::ServiceDependencies,
    },
    config::{self, Boot, BootMode, Problem},
    provider,
    services::{
        self, Services,
        ops::{self, MetricsSource, Ops, RuntimeMetrics},
    },
    session,
    storage::{self, database::DatabaseReadiness},
    tools,
};

use super::{
    BindAddress, PlatformBoot, PlatformContext, PlatformRoutes, StartupError, WebSocketServices,
    logging, run_gateway, ws,
};

const READY_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn run(address: BindAddress) -> std::result::Result<(), StartupError> {
    let boot = config::boot().await.map_err(StartupError::Configuration)?;
    let platform = PlatformBoot::from_config(&boot, address)?;
    run_gateway(BindAddress::default(), platform, |context| {
        assemble(boot, context)
    })
    .await
}

async fn assemble(boot: Boot, context: PlatformContext) -> Result<PlatformRoutes> {
    logging::install(boot.source.as_ref(), &context)?;
    let config = boot.service.clone();
    let source = boot.source.clone();
    if matches!(boot.mode, BootMode::Setup { .. }) {
        return Ok(PlatformRoutes {
            routers: vec![
                config::settings_routes(config, None),
                ops::setup_routes(source, context.paths.core.clone()),
            ],
            ..PlatformRoutes::default()
        });
    }
    match operational(boot, &context).await {
        Ok(routes) => Ok(routes),
        Err((_, failure)) if context.stop.is_cancelled() => Err(failure),
        Err((step, failure)) => {
            let runtime = format!("runtime: {step}: {:?}", failure.kind);
            let mut routes = PlatformRoutes::repair(step, &failure);
            routes.routers.push(config::settings_routes(
                config,
                Some(Problem {
                    path: None,
                    kind: "invalid_value",
                    message: runtime,
                    hint: None,
                }),
            ));
            routes
                .routers
                .push(ops::setup_routes(source, context.paths.core.clone()));
            Ok(routes)
        }
    }
}

async fn operational(
    boot: Boot,
    context: &PlatformContext,
) -> std::result::Result<PlatformRoutes, (&'static str, GatewayError)> {
    let startup_stop = context.assembly_stop();
    let storage_stop = CancellationToken::new();
    let opening = storage::open(context.paths.clone(), storage_stop.clone());
    tokio::pin!(opening);
    let storage = tokio::select! {
        result = &mut opening => result,
        () = startup_stop.cancelled() => {
            storage_stop.cancel();
            opening.await
        }
    }
    .map_err(|error| ("storage", error))?;
    let register = |handle| {
        context
            .register_shutdown(handle)
            .map_err(|error| ("lifecycle", error))
    };
    let storage = Arc::new(storage);
    register(storage.shutdown.clone())?;

    let config = boot.source;
    let memory = services::open_memory(config.clone(), storage.memory_db.clone())
        .await
        .map_err(|error| ("memory", error))?;
    register(memory.shutdown)?;
    let ops = Ops::new(
        config.clone(),
        storage.db.clone(),
        storage.usage_reads.clone(),
    )
    .map_err(|error| ("operations", error))?;
    let database_readiness = storage.database_readiness();
    let provider = provider::new(config.clone()).map_err(|error| ("provider", error))?;
    register(provider.shutdown)?;
    let cache = provider::cache_ledger(storage.db.clone());
    let tools =
        tools::new(config.clone(), storage.spills.clone()).map_err(|error| ("tools", error))?;
    register(tools.clone())?;
    let wake =
        services::new_wake(config.clone(), storage.db.clone()).map_err(|error| ("wake", error))?;
    let sessions = session::new_integrated(
        storage.clone(),
        boot.service.clone(),
        AgentDependencies {
            config: config.clone(),
            provider: provider.port.clone(),
            tools: tools.clone(),
            cache,
            spills: storage.spills.clone(),
        },
        Some(memory.port.clone()),
        wake.clone(),
        ops.clone(),
    )
    .map_err(|error| ("sessions", error))?;
    let services = services::new(
        ServiceDependencies {
            config,
            database: storage.db.clone(),
            history: storage.history.clone(),
            provider: provider.port,
            wake_sessions: sessions.clone(),
            maintenance: sessions.clone(),
            memory: memory.port,
        },
        wake.clone(),
    )
    .map_err(|error| ("services", error))?;
    let mut routes = PlatformRoutes::default();
    let registry = routes.mount_websocket(
        context,
        WebSocketServices {
            sessions: Some(sessions.clone()),
            tool_hosts: Some(tools.clone()),
        },
    );
    services
        .bind_ops(
            ops.clone(),
            storage.file.clone(),
            Arc::new(LiveMetrics {
                websocket: registry.clone(),
                sessions: sessions.clone(),
                core: context.paths.core.clone(),
                database_readiness,
            }),
        )
        .map_err(|error| ("operations", error))?;
    let operational = services
        .operational()
        .map_err(|error| ("operations", error))?;

    // Reverse order keeps the database open while admitted producers and audit finish.
    let audit = Worker::start(
        "audit",
        ops.audit.clone(),
        CancellationToken::new(),
        context.background_failed.clone(),
    );
    register(Arc::new(AuditWorker {
        worker: audit,
        audit: ops.audit.clone(),
    }))?;
    register(sessions.clone())?;
    register(Worker::start(
        "wake",
        wake,
        CancellationToken::new(),
        context.background_failed.clone(),
    ))?;
    register(Arc::new(ArchiveDrain(sessions.clone())))?;
    wait_ready(&services, context)
        .await
        .map_err(|error| ("worker readiness", error))?;
    register(Worker::start(
        "maintenance",
        operational.maintenance.clone(),
        context.stop.child_token(),
        context.background_failed.clone(),
    ))?;

    let _ = context.http_metrics.set(ops.metrics.clone());
    routes.routers.extend([
        config::routes(boot.service, tools.clone()),
        session::routes(sessions.clone(), registry),
        tools::routes(tools, sessions),
        services::routes(services),
    ]);
    Ok(routes)
}

struct LiveMetrics {
    websocket: Arc<ws::Registry>,
    sessions: Arc<session::Sessions>,
    core: PathBuf,
    database_readiness: DatabaseReadiness,
}

impl MetricsSource for LiveMetrics {
    fn snapshot(&self) -> RuntimeMetrics {
        let ws = self.websocket.metrics();
        let (live, asks) = self.sessions.live_counts();
        RuntimeMetrics {
            ws_clients: Some(ws.visible_clients),
            ws_backlog: Some((ws.pending_bytes as u64, ws.largest_pending_bytes as u64)),
            core_path: Some(self.core.clone()),
            live_sessions: Some(live),
            open_asks: Some(asks),
            ..RuntimeMetrics::default()
        }
    }

    fn in_setup_mode(&self) -> bool {
        false // The operational router is only admitted in operational mode.
    }

    fn database_ready(&self) -> Option<bool> {
        Some(self.database_readiness.is_ready())
    }
}

async fn wait_ready(services: &Services, context: &PlatformContext) -> Result<()> {
    let stop = context.assembly_stop();
    tokio::select! {
        biased;
        () = stop.cancelled() => Err(cancelled()),
        () = context.background_failed.cancelled() => Err(GatewayError::new(ErrorKind::Unavailable, "background worker exited during startup")),
        result = tokio::time::timeout(READY_TIMEOUT, services.wait_ready(&stop)) => result.map_err(|_| GatewayError::new(ErrorKind::TimedOut, "background readiness timed out"))?,
    }
}

struct Worker {
    name: &'static str,
    stop: CancellationToken,
    task: Mutex<Option<JoinHandle<Result<()>>>>,
}

impl Worker {
    fn start(
        name: &'static str,
        worker: Arc<dyn BackgroundService>,
        stop: CancellationToken,
        failed: CancellationToken,
    ) -> Arc<Self> {
        let token = stop.clone();
        let task = tokio::spawn(async move {
            let outcome = AssertUnwindSafe(worker.run(token.clone()))
                .catch_unwind()
                .await;
            let result = match outcome {
                Ok(Ok(())) if !token.is_cancelled() => Err(GatewayError::new(
                    ErrorKind::Unavailable,
                    "background worker exited before shutdown",
                )),
                Ok(result) => result,
                Err(_) => Err(GatewayError::new(
                    ErrorKind::Internal,
                    "background worker panicked",
                )),
            };
            if let Err(error) = &result {
                tracing::error!(worker = name, kind = ?error.kind, "gateway background worker failed");
                if !token.is_cancelled() {
                    // Startup and serving own unexpected exits; shutdown still joins the task.
                    failed.cancel();
                    return Ok(());
                }
            }
            result
        });
        Arc::new(Self {
            name,
            stop,
            task: Mutex::new(Some(task)),
        })
    }
}

#[async_trait]
impl Shutdown for Worker {
    fn shutdown_name(&self) -> &'static str {
        self.name
    }

    async fn shutdown(&self) -> Result<()> {
        self.stop.cancel();
        if let Some(task) = self.task.lock().await.take() {
            task.await.map_err(|_| {
                GatewayError::new(ErrorKind::Internal, "background worker join failed")
            })??;
        }
        Ok(())
    }
}

struct ArchiveDrain(Arc<session::Sessions>);

#[async_trait]
impl Shutdown for ArchiveDrain {
    async fn shutdown(&self) -> Result<()> {
        self.0.drain_archives().await;
        Ok(())
    }
}

struct AuditWorker {
    worker: Arc<Worker>,
    audit: Arc<services::ops::Audit>,
}

#[async_trait]
impl Shutdown for AuditWorker {
    fn shutdown_name(&self) -> &'static str {
        self.worker.name
    }

    async fn shutdown(&self) -> Result<()> {
        let result = self.worker.shutdown().await;
        result.and(self.audit.shutdown().await)
    }
}

fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "gateway assembly cancelled")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Exits(Option<ErrorKind>);

    #[async_trait]
    impl BackgroundService for Exits {
        async fn run(&self, _: CancellationToken) -> Result<()> {
            self.0.map_or(Ok(()), |kind| {
                Err(GatewayError::new(kind, "test worker failed"))
            })
        }
    }

    #[tokio::test]
    async fn early_exit_is_a_failure_even_when_worker_returns_ok() {
        for outcome in [None, Some(ErrorKind::Internal)] {
            let failed = CancellationToken::new();
            let worker = Worker::start(
                "test",
                Arc::new(Exits(outcome)),
                CancellationToken::new(),
                failed.clone(),
            );
            tokio::time::timeout(Duration::from_secs(1), failed.cancelled())
                .await
                .unwrap();
            worker.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn orderly_stop_joins_and_reports_errors_during_shutdown() {
        struct Draining(ErrorKind);

        #[async_trait]
        impl BackgroundService for Draining {
            async fn run(&self, stop: CancellationToken) -> Result<()> {
                stop.cancelled().await;
                Err(GatewayError::new(self.0, "test worker drain failed"))
            }
        }

        let failed = CancellationToken::new();
        let worker = Worker::start(
            "test",
            Arc::new(Draining(ErrorKind::WriteUncertain)),
            CancellationToken::new(),
            failed.clone(),
        );
        assert_eq!(
            worker.shutdown().await.unwrap_err().kind,
            ErrorKind::WriteUncertain
        );
        assert!(!failed.is_cancelled());
        worker.shutdown().await.unwrap();
    }
}
