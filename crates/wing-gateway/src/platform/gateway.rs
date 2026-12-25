use std::{
    future::Future,
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{
        Arc, Mutex as SyncMutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use axum::{
    Router,
    extract::{Request, State},
    middleware::{self, Next},
    response::Response,
    routing::any,
};
use futures_util::FutureExt;
use http_body_util::BodyExt;
use tokio::{sync::Mutex, task::JoinHandle};
use tower::ServiceExt;

use crate::{
    boundary::{
        BackgroundService, CancellationToken, ErrorKind, GatewayError, Result, ResultStream,
        Shutdown,
        agent::AgentDependencies,
        services::ServiceDependencies,
        storage::{StorageArea, StoredSummary},
    },
    config::{
        self, ActiveRuntime, Boot, OperationalReload, PendingRuntime, PreparedRuntime,
        RuntimeAssembler, RuntimeDrain, RuntimeGate, RuntimeScope, RuntimeServices, Snapshot,
        fleet::FleetHealth, reload::ProviderCommit,
    },
    provider::{self, CallIdentity, CallObservation, Provider, ProviderObserver},
    services::{
        self, Services,
        ops::{self, ErrorSignal, Metrics, MetricsSource, Ops, RuntimeMetrics},
    },
    session,
    storage::{SessionBackend, Storage, database::DatabaseReadiness},
    tools,
};

use super::{
    BindAddress, PlatformBoot, PlatformContext, PlatformRoutes, ShutdownReason, StartupError,
    gateway_error,
    health::{build_commit, build_version},
    logging,
    startup::{dispatch_runtime, identify_http_route, report_nofile, run_gateway_with_config},
    ws,
};

pub async fn run(address: BindAddress) -> std::result::Result<(), StartupError> {
    run_with_shutdown_reason(address).await.map(drop)
}

/// Run the production gateway and report its shutdown origin after resource cleanup.
pub async fn run_with_shutdown_reason(
    address: BindAddress,
) -> std::result::Result<ShutdownReason, StartupError> {
    let result = run_native(address).await;
    if let Err(error) = &result {
        logging::report(format_args!("{error}"));
    }
    logging::flush_console().await;
    result
}

async fn run_native(address: BindAddress) -> std::result::Result<ShutdownReason, StartupError> {
    let boot = config::boot().await.map_err(StartupError::Configuration)?;
    let platform = PlatformBoot::from_config(&boot, address)?;
    run_gateway_with_config(
        BindAddress::default(),
        platform,
        Some(boot.service.clone()),
        |context| assemble(boot, context),
    )
    .await
}

async fn assemble(boot: Boot, context: PlatformContext) -> Result<PlatformRoutes> {
    let log = logging::install(&context)?;
    report_nofile();
    context.register_process_shutdown(super::default_executor::current())?;
    let registry = ws::process_registry();
    context.register_process_shutdown(registry.clone())?;
    let started = context.started;
    let policy = context.policy.clone();
    let log_metrics = log.clone();
    let transport_metrics = context.transport_counts.clone();
    let ws_metrics = registry.clone();
    let setup = ops::setup_routes(boot.source, context.paths.core.clone());
    let assembler = Arc::new(Assembler {
        context,
        log,
        registry: registry.clone(),
        staged: SyncMutex::default(),
    });
    let config = boot.service;
    config
        .install_runtime_with(
            assembler,
            RuntimeServices {
                events: registry,
                ssh_config: None,
                local_health: Arc::new(move || FleetHealth {
                    version: build_version().into(),
                    commit: build_commit().map(str::to_owned),
                    uptime: started.elapsed().as_secs() as f64,
                }),
            },
        )
        .await?;
    if let super::AccessMode::Setup(problems) = config.access_mode()? {
        logging::report(format_args!("{}", super::policy::setup_detail(&problems)));
    }
    let metrics = Router::new().route(
        "/metrics",
        any(move |request: Request| async move {
            let response = if request.extensions().get::<ActiveRuntime>().is_some() {
                dispatch_runtime(request).await
            } else {
                setup
                    .oneshot(request)
                    .await
                    .unwrap_or_else(|never| match never {})
            };
            add_platform_metrics(
                response,
                &policy,
                &log_metrics,
                &transport_metrics,
                &ws_metrics,
            )
            .await
        }),
    );
    Ok(PlatformRoutes {
        routers: vec![config::settings_routes(config), metrics],
        ..PlatformRoutes::default()
    })
}

async fn add_platform_metrics(
    response: Response,
    policy: &super::RequestPolicy,
    logs: &logging::ConsoleLevel,
    http: &super::http::TransportCounts,
    websocket: &ws::Registry,
) -> Response {
    use axum::{
        body::Body,
        http::{StatusCode, header},
    };
    if response.status() != StatusCode::OK
        || !response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| value.as_bytes().starts_with(b"text/plain"))
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    let bytes = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(error) => {
            return Response::from_parts(
                parts,
                Body::from_stream(futures_util::stream::iter([Err::<bytes::Bytes, _>(error)])),
            );
        }
    };
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    policy.auth_samples(&mut text);
    logs.samples(&mut text);
    http.samples(&mut text);
    websocket.queue_samples(&mut text);
    Response::from_parts(parts, Body::from(text))
}

struct Assembler {
    context: PlatformContext,
    log: logging::ConsoleLevel,
    registry: Arc<ws::Registry>,
    staged: SyncMutex<Weak<Runtime>>,
}

struct SessionConfig {
    source: Arc<config::RuntimeConfigSource>,
    provider: Arc<Provider>,
}

impl crate::boundary::config::ConfigSource for SessionConfig {
    fn snapshot(&self) -> Result<Arc<dyn crate::boundary::config::ConfigSnapshot>> {
        super::provider_metadata::pinned_models().map_or_else(|| self.source.snapshot(), Ok)
    }

    fn latest_snapshot(&self) -> Result<Arc<dyn crate::boundary::config::ConfigSnapshot>> {
        self.source.latest_snapshot()
    }

    fn prompt_source(&self) -> Option<&dyn crate::boundary::config::PromptSource> {
        self.source.prompt_source()
    }

    fn runtime_provider(&self, name: &str) -> Result<Arc<crate::boundary::config::ProviderConfig>> {
        super::provider_metadata::pinned_provider(name).unwrap_or_else(|| {
            self.provider
                .runtime_config(name)
                .map(super::provider_metadata::public_config)
        })
    }
}

#[async_trait]
impl RuntimeAssembler for Assembler {
    async fn configure_log(&self, level: &str, stop: &CancellationToken) -> Result<()> {
        if stop.is_cancelled() {
            return Err(cancelled());
        }
        self.log.set(level);
        Ok(())
    }

    async fn assemble(
        &self,
        candidate: &PendingRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<PreparedRuntime> {
        let config = candidate.source.clone();
        let paths = self
            .context
            .storage_paths()
            .await
            .map_err(|error| assembly_failure("storage", error))?;
        let storage_stop = CancellationToken::new();
        let opening = services::open_service_storage(config.clone(), paths, storage_stop.clone());
        tokio::pin!(opening);
        let opened = tokio::select! {
            result = &mut opening => result,
            () = scope.stop().cancelled() => {
                storage_stop.cancel();
                opening.await
            }
        }
        .map_err(|error| assembly_failure("storage", error))?;
        let storage = opened.storage();
        let memory = opened.memory();
        scope.register_drain(Arc::new(SettledShutdown(storage.shutdown.clone())))?;
        scope.register_drain(Arc::new(SettledShutdown(memory.shutdown.clone())))?;
        self.context
            .storage_paths()
            .await
            .map_err(|error| assembly_failure("storage", error))?;

        let ops = Ops::new(
            config.clone(),
            storage.db.clone(),
            storage.usage_reads.clone(),
            storage.audit_writer.clone(),
            storage.audit_witness.clone(),
        )
        .map_err(|error| assembly_failure("operations", error))?;
        ops.catalog
            .bind_source(Arc::new(CatalogStorage(storage.clone())))
            .map_err(|error| assembly_failure("operations", error))?;
        let database_readiness = storage.database_readiness();
        if !database_readiness.is_ready() {
            ops.metrics.error(ErrorSignal::DatabaseDegraded);
            let path = self.context.paths.core.join("wing.db");
            tracing::error!(
                "wing.db disabled at {}: main database unavailable",
                path.display()
            );
        }
        let generation = candidate.snapshot.generation();
        let provider = provider::new_with_admin(
            candidate.snapshot.clone(),
            generation,
            Some(Arc::new(ProviderMetrics(ops.metrics.clone()))),
        );
        let managed = provider.managed();
        scope.register(managed.shutdown)?;
        let cache = provider::cache_ledger(storage.db.clone());
        let tools = tools::new(config.clone(), storage.spills.clone())
            .map_err(|error| assembly_failure("tools", error))?;
        scope.register_drain(tools.clone())?;
        let metrics_source = Arc::new(LiveMetrics {
            websocket: self.registry.clone(),
            sessions: OnceLock::new(),
            aside: Arc::default(),
            core: self.context.paths.core.clone(),
            database_readiness,
            provider: provider.clone(),
            tools: tools.clone(),
        });
        let prepared = services::ServiceAssembly {
            storage: opened.clone(),
            cache: cache.clone(),
            ops: ops.clone(),
            metrics_source: metrics_source.clone(),
            terminals: None,
        }
        .prepare(managed.port.clone())
        .await
        .map_err(|error| assembly_failure("operations", error))?;
        let wake = services::new_wake(config.clone(), storage.db.clone())
            .map_err(|error| assembly_failure("wake", error))?;
        let audit = Worker::gated(
            "audit",
            ops.audit.clone(),
            scope.gate(),
            self.context.background_failed.clone(),
        );
        scope.register_drain(Arc::new(AuditWorker {
            worker: audit,
            audit: ops.audit.clone(),
        }))?;
        let sessions = session::new_integrated(
            storage.clone(),
            config.clone(),
            AgentDependencies {
                config: Arc::new(SessionConfig {
                    source: config.clone(),
                    provider: provider.clone(),
                }),
                provider: managed.port.clone(),
                tools: tools.clone(),
                cache,
                spills: storage.spills.clone(),
            },
            session::IntegratedServices {
                memory: Some(memory.port.clone()),
                wake: wake.clone(),
                ops: ops.clone(),
                tools: tools.clone(),
                dream: prepared.dream().clone(),
                aside_metrics: metrics_source.aside.clone(),
            },
        )
        .map_err(|error| assembly_failure("sessions", error))?;
        sessions
            .install_wake_rejection(wake.clone())
            .map_err(|error| assembly_failure("wake", error))?;
        sessions.install_done_loss_reporter({
            let wake = wake.clone();
            move |event| wake.report_rejected_done(event)
        })?;
        sessions.install_archive_wake(wake.clone())?;
        let _ = metrics_source.sessions.set(Arc::downgrade(&sessions));
        let wake_worker = Arc::new(WakeWorker::default());
        scope.register_drain(wake_worker.clone())?;
        scope.register_drain(Arc::new(SessionDrain {
            sessions: sessions.clone(),
            tools: tools.clone(),
            wake: wake.clone(),
            task: Mutex::new(SessionDrainTask::NotStarted),
        }))?;
        let services = prepared
            .attach_for_runtime(
                ServiceDependencies {
                    config,
                    database: storage.db.clone(),
                    history: storage.history.clone(),
                    provider: managed.port,
                    wake_sessions: sessions.clone(),
                    maintenance: sessions.clone(),
                    memory: memory.port.clone(),
                },
                wake,
            )
            .map_err(|(step, error)| assembly_failure(step, error))?;
        // The terminal owner starts its reaper with the first admitted PTY and joins it at shutdown.

        let ready = Readiness {
            ready: CancellationToken::new(),
            stop: scope.stop().clone(),
        };
        let router = candidate
            .config_routes(tools.clone())
            .merge(session::routes(sessions.clone(), self.registry.clone()))
            .merge(tools::routes(tools.clone(), sessions.clone()))
            .merge(services::routes(services.clone()))
            .merge(ws::runtime_route(
                ws::Dependencies {
                    authenticate: self.context.policy.ws_authorizer(),
                    sessions: Some(sessions.clone()),
                    tool_hosts: Some(tools),
                },
                self.registry.clone(),
                ops.metrics.clone(),
            ))
            .fallback(super::error::not_found)
            .method_not_allowed_fallback(super::error::method_not_allowed)
            .layer(middleware::from_fn(identify_http_route))
            .layer(middleware::from_fn_with_state(
                ready.clone(),
                wait_for_workers,
            ));
        let metadata = super::provider_metadata::Publications::new(candidate.snapshot.clone());
        let router = router.layer(middleware::from_fn_with_state(
            metadata.clone(),
            super::provider_metadata::pin_info,
        ));
        let runtime = Arc::new(Runtime {
            metadata,
            provider,
            generation: Arc::new(AtomicU64::new(generation)),
            sessions,
            services,
            wake_worker,
            ready,
            metrics: ops.metrics.clone(),
        });
        *self.staged.lock().unwrap() = Arc::downgrade(&runtime);
        Ok(PreparedRuntime {
            router,
            reload: runtime,
        })
    }

    async fn prepare_background(
        &self,
        _: &PendingRuntime,
        _: &PreparedRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<()> {
        let runtime = std::mem::take(&mut *self.staged.lock().unwrap())
            .upgrade()
            .ok_or_else(|| {
                GatewayError::new(ErrorKind::Unavailable, "staged runtime is unavailable")
            })?;
        let services = runtime.services.clone();
        let operational = services.operational()?;
        operational.ops.audit.verify_start()?;
        let maintenance = operational.maintenance.clone();
        let wake = services.wake().clone();
        let preflight_stop = scope.stop().child_token();
        let startup = wake.prepare_start(&preflight_stop).await?;
        runtime.sessions.recover_storage(&preflight_stop).await?;
        let failed = self.context.background_failed.clone();
        let wake_stop = CancellationToken::new();
        let work_stop = wake_stop.clone();
        let wake_run = wake.clone();
        let worker = Worker::spawn(
            "wake",
            wake_stop,
            failed.clone(),
            Some(scope.gate()),
            async move { wake_run.run_prepared(work_stop, startup).await },
        );
        let installed = runtime.wake_worker.0.set(worker);
        debug_assert!(installed.is_ok());
        let memory_stop = CancellationToken::new();
        let work_stop = memory_stop.clone();
        let memory_services = services.clone();
        scope.register_drain(Worker::spawn(
            "memory",
            memory_stop,
            failed.clone(),
            Some(scope.gate()),
            async move {
                let workers = memory_services.memory_workers().ok_or_else(|| {
                    GatewayError::new(ErrorKind::Internal, "Memory workers are unbound")
                })?;
                workers.run(work_stop).await
            },
        ))?;
        scope.register(Arc::new(ArchiveDrain(runtime.sessions.clone(), wake)))?;
        let readiness = runtime.ready.clone();
        let gate = scope.gate();
        let stop = scope.stop().child_token();
        let work_stop = stop.clone();
        scope.register_drain(Worker::spawn(
            "maintenance",
            stop,
            failed,
            Some(gate),
            async move {
                readiness
                    .publish_when_ready(services.wait_ready(&work_stop))
                    .await?;
                maintenance.run(work_stop).await
            },
        ))?;
        // Request transport pins the published mode before the policy reads this collector.
        self.context.policy.stage_metrics(&runtime.metrics);
        Ok(())
    }
}

struct Runtime {
    metadata: super::provider_metadata::Published,
    provider: Arc<Provider>,
    generation: Arc<AtomicU64>,
    sessions: Arc<session::Sessions>,
    services: Arc<Services>,
    wake_worker: Arc<WakeWorker>,
    ready: Readiness,
    metrics: Arc<Metrics>,
}

#[async_trait]
impl OperationalReload for Runtime {
    fn stop_ingress(&self) {
        self.services.wake().stop_dispatch();
    }

    fn publish_configuration(&self, publish: Box<dyn FnOnce() -> Result<()> + '_>) -> Result<()> {
        self.sessions.publish_list_reload(|| {
            // The request can already hold the new S7 snapshot when it reaches the read view.
            let mut metadata = self.metadata.lock().unwrap();
            publish()?;
            metadata.publish(self.generation.load(Ordering::Relaxed), &self.provider);
            Ok(())
        })
    }

    async fn configuration_changed(&self, _: &Snapshot, _: &CancellationToken) -> Result<()> {
        Ok(())
    }

    async fn prepare_providers(
        &self,
        snapshot: Arc<Snapshot>,
        stop: &CancellationToken,
    ) -> Result<ProviderCommit> {
        let generation = snapshot.generation();
        self.metadata.lock().unwrap().stage(snapshot.clone());
        let expected = self.generation.load(Ordering::Relaxed);
        let ticket = self
            .provider
            .prepare_reload(expected, generation, snapshot, stop)
            .await?;
        let current = self.generation.clone();
        Ok(Box::new(move || {
            let count = ticket.commit()?;
            current.store(generation, Ordering::Relaxed);
            Ok(count)
        }))
    }

    async fn refresh_resources(&self, stop: &CancellationToken) -> Result<()> {
        self.sessions.refresh_resources(stop).await
    }
}

#[derive(Clone)]
struct Readiness {
    ready: CancellationToken,
    stop: CancellationToken,
}

impl Readiness {
    async fn publish_when_ready(&self, startup: impl Future<Output = Result<()>>) -> Result<()> {
        startup.await?;
        self.ready.cancel();
        Ok(())
    }
}

async fn wait_for_workers(
    State(state): State<Readiness>,
    request: Request,
    next: Next,
) -> Response {
    tokio::select! {
        biased;
        () = state.stop.cancelled() => gateway_error(GatewayError::new(ErrorKind::Unavailable, "gateway is shutting down")),
        () = state.ready.cancelled() => next.run(request).await,
    }
}

struct ProviderMetrics(Arc<Metrics>);

impl ProviderObserver for ProviderMetrics {
    fn observe(&self, call: &CallIdentity, observation: CallObservation<'_>) {
        match observation {
            CallObservation::Retry(_) => self.0.llm_retry("transport"),
            CallObservation::Failed { class, .. } => self.0.llm_failed(class.as_str()),
            CallObservation::Usage { usage, elapsed } if call.main => {
                self.0
                    .llm_usage(&call.provider, &call.model, usage, elapsed);
            }
            CallObservation::Completed {
                usage,
                usage_elapsed: Some(_),
                ..
            } if call.main => {
                self.0
                    .llm_finished(usage.stop_reason.as_deref().unwrap_or_default());
            }
            _ => {}
        }
    }
}

struct LiveMetrics {
    websocket: Arc<ws::Registry>,
    sessions: OnceLock<Weak<session::Sessions>>,
    aside: Arc<crate::agent::aside::Metrics>,
    core: PathBuf,
    database_readiness: DatabaseReadiness,
    provider: Arc<Provider>,
    tools: Arc<tools::Tools>,
}

impl MetricsSource for LiveMetrics {
    fn snapshot(&self) -> RuntimeMetrics {
        let ws = self.websocket.metrics();
        let sessions = self.sessions.get().and_then(Weak::upgrade);
        let session_metrics = sessions.as_deref().map(session::Sessions::live_counts);
        let terminals = self.tools.terminals();
        let reaped = terminals.reaped();
        let media = self.tools.media_upload_counts();
        RuntimeMetrics {
            ws_clients: Some(ws.visible_clients),
            ws_backlog: Some((ws.pending_bytes as u64, ws.largest_pending_bytes as u64)),
            ws_recycled: Some([ws.backlog_exceeded, ws.write_timeout, ws.send_failed]),
            remote_tool_hosts: Some(self.tools.remote_tool_host_count() as u64),
            terminals: Some(terminals.count() as u64),
            terminals_reaped: Some([reaped.exited, reaped.idle]),
            media_uploads: Some((media.uploads, media.bytes)),
            core_path: Some(self.core.clone()),
            provider_inflight: self.provider.inflight().into_iter().collect(),
            live_sessions: session_metrics.map(|(live, _)| live),
            open_asks: session_metrics.map(|(_, asks)| asks),
            event_subscribers: Some(ws.global_subscribers),
            ..RuntimeMetrics::default()
        }
    }

    fn aside_counts(&self) -> Option<[ops::AsideCounts; 2]> {
        Some(["btw", "other"].map(|purpose| {
            let counts = self.aside.snapshot(purpose);
            ops::AsideCounts {
                started: counts.started,
                success: counts.success,
                error: counts.error,
                cancelled: counts.cancelled,
            }
        }))
    }

    fn in_setup_mode(&self) -> bool {
        false
    }

    fn database_ready(&self) -> Option<bool> {
        Some(self.database_readiness.is_ready())
    }
}

fn assembly_failure(step: &'static str, error: GatewayError) -> GatewayError {
    tracing::error!(step, kind = ?error.kind, "runtime assembly failed");
    GatewayError::new(error.kind, format!("{step}: {:?}", error.kind))
}

struct Worker {
    name: &'static str,
    stop: CancellationToken,
    task: Mutex<Option<JoinHandle<Result<()>>>>,
}

impl Worker {
    #[cfg(test)]
    fn start(
        name: &'static str,
        worker: Arc<dyn BackgroundService>,
        stop: CancellationToken,
        failed: CancellationToken,
    ) -> Arc<Self> {
        Self::spawn(name, stop.clone(), failed, None, async move {
            worker.run(stop).await
        })
    }

    fn gated(
        name: &'static str,
        worker: Arc<dyn BackgroundService>,
        gate: RuntimeGate,
        failed: CancellationToken,
    ) -> Arc<Self> {
        let stop = CancellationToken::new();
        let worker_stop = stop.clone();
        Self::spawn(name, stop, failed, Some(gate), async move {
            worker.run(worker_stop).await
        })
    }

    fn spawn(
        name: &'static str,
        stop: CancellationToken,
        failed: CancellationToken,
        gate: Option<RuntimeGate>,
        work: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Arc<Self> {
        let token = stop.clone();
        let task = tokio::spawn(async move {
            if let Some(gate) = gate {
                tokio::select! {
                    biased;
                    () = token.cancelled() => return Ok(()),
                    result = gate.wait() => if result.is_err() { return Ok(()); },
                }
            }
            let outcome = AssertUnwindSafe(work).catch_unwind().await;
            let result = match outcome {
                Ok(Ok(())) if !token.is_cancelled() => Err(GatewayError::new(
                    ErrorKind::Unavailable,
                    "background worker exited before shutdown",
                )),
                Ok(Err(error)) if token.is_cancelled() && error.kind == ErrorKind::Cancelled => {
                    Ok(())
                }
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
        let mut task = self.task.lock().await;
        if let Some(running) = task.as_mut() {
            let result = running.await;
            task.take();
            result.map_err(|_| {
                GatewayError::new(ErrorKind::Internal, "background worker join failed")
            })??;
        }
        Ok(())
    }
}

#[async_trait]
impl RuntimeDrain for Worker {
    async fn drain(&self) -> Result<Option<GatewayError>> {
        Ok(self.shutdown().await.err())
    }
}

// Storage joins its owners before reporting a final error.
struct SettledShutdown(Arc<dyn Shutdown>);

#[async_trait]
impl RuntimeDrain for SettledShutdown {
    async fn drain(&self) -> Result<Option<GatewayError>> {
        Ok(self.0.shutdown().await.err())
    }
}

#[derive(Default)]
struct WakeWorker(OnceLock<Arc<Worker>>);

#[async_trait]
impl RuntimeDrain for WakeWorker {
    async fn drain(&self) -> Result<Option<GatewayError>> {
        match self.0.get() {
            Some(worker) => worker.drain().await,
            None => Ok(None),
        }
    }
}

struct SessionDrain {
    sessions: Arc<session::Sessions>,
    tools: Arc<tools::Tools>,
    wake: Arc<services::WakeService>,
    task: Mutex<SessionDrainTask>,
}

enum SessionDrainTask {
    NotStarted,
    Running(JoinHandle<Result<Option<GatewayError>>>),
    Finished,
    Unconfirmed(String),
}

#[async_trait]
impl RuntimeDrain for SessionDrain {
    async fn drain(&self) -> Result<Option<GatewayError>> {
        let mut task = self.task.lock().await;
        if matches!(*task, SessionDrainTask::NotStarted) {
            self.wake.stop_dispatch();
            self.tools.begin_shutdown_reporting();
            let sessions = self.sessions.clone();
            *task =
                SessionDrainTask::Running(tokio::spawn(
                    async move { sessions.stop_sessions().await },
                ));
        }
        task.wait(self.tools.wait_for_pending_cleanup()).await
    }
}

impl SessionDrainTask {
    async fn wait(
        &mut self,
        pending: impl Future<Output = GatewayError>,
    ) -> Result<Option<GatewayError>> {
        let running = match self {
            Self::Running(running) => running,
            Self::Unconfirmed(detail) => {
                return Err(GatewayError::new(ErrorKind::Internal, detail.clone()));
            }
            Self::Finished => return Ok(None),
            Self::NotStarted => unreachable!(),
        };
        let result = tokio::select! {
            biased;
            result = running => result,
            pending = pending => return Err(pending),
        };
        let detail = match result {
            Ok(Ok(warning)) => {
                *self = Self::Finished;
                return Ok(warning);
            }
            Ok(Err(error)) => error.detail,
            Err(error) => format!("session shutdown task failed: {error}"),
        };
        *self = Self::Unconfirmed(detail.clone());
        Err(GatewayError::new(ErrorKind::Internal, detail))
    }
}

struct ArchiveDrain(Arc<session::Sessions>, Arc<services::WakeService>);

#[async_trait]
impl Shutdown for ArchiveDrain {
    async fn shutdown(&self) -> Result<()> {
        self.1.stop_dispatch();
        self.0.drain_archives().await;
        Ok(())
    }
}

struct CatalogStorage(Arc<Storage>);

#[async_trait]
impl ops::CatalogSource for CatalogStorage {
    async fn confirmed_sessions(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        self.0.creations(SessionBackend::File, area, cancel).await
    }
}

struct AuditWorker {
    worker: Arc<Worker>,
    audit: Arc<services::ops::Audit>,
}

#[async_trait]
impl RuntimeDrain for AuditWorker {
    async fn drain(&self) -> Result<Option<GatewayError>> {
        let result = self.worker.shutdown().await;
        Ok(result.and(self.audit.shutdown().await).err())
    }
}

fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "gateway assembly cancelled")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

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

    #[tokio::test]
    async fn session_drain_retains_the_join_across_pending_and_cancelled_waits() {
        let finish = CancellationToken::new();
        let mut drain = SessionDrainTask::Running(tokio::spawn({
            let finish = finish.clone();
            async move {
                finish.cancelled().await;
                Ok(Some(GatewayError::new(
                    ErrorKind::Unavailable,
                    "late flush failed",
                )))
            }
        }));
        let pending =
            std::future::ready(GatewayError::new(ErrorKind::Unavailable, "tools pending"));
        assert_eq!(
            drain.wait(pending).await.unwrap_err().detail,
            "tools pending"
        );
        {
            let wait = drain.wait(std::future::pending());
            tokio::pin!(wait);
            assert!(futures_util::poll!(&mut wait).is_pending());
        }
        finish.cancel();
        assert_eq!(
            drain
                .wait(std::future::pending())
                .await
                .unwrap()
                .unwrap()
                .detail,
            "late flush failed"
        );
        assert!(drain.wait(std::future::pending()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn session_drain_keeps_unconfirmed_dependencies_after_task_failure() {
        let mut abandoned =
            SessionDrainTask::Running(tokio::spawn(async { panic!("lost session task") }));
        let mut incomplete = SessionDrainTask::Running(tokio::spawn(async {
            Err(GatewayError::new(
                ErrorKind::Internal,
                "unconfirmed session owner",
            ))
        }));
        for (task, detail) in [
            (&mut abandoned, "session shutdown task failed"),
            (&mut incomplete, "unconfirmed session owner"),
        ] {
            let first = task.wait(std::future::pending()).await.unwrap_err();
            assert!(first.detail.contains(detail));
            assert_eq!(
                task.wait(std::future::pending()).await.unwrap_err().detail,
                first.detail
            );
        }
    }

    #[tokio::test]
    async fn slow_worker_readiness_stays_pending_and_then_publishes() {
        let readiness = Readiness {
            ready: CancellationToken::new(),
            stop: CancellationToken::new(),
        };
        let (release, blocked) = tokio::sync::oneshot::channel();
        let mut startup = Box::pin(readiness.publish_when_ready(async {
            blocked.await.unwrap();
            Ok(())
        }));
        assert!(
            tokio::time::timeout(Duration::from_millis(5100), &mut startup)
                .await
                .is_err()
        );
        assert!(!readiness.ready.is_cancelled());
        release.send(()).unwrap();
        startup.await.unwrap();
        assert!(readiness.ready.is_cancelled());
    }

    #[tokio::test]
    async fn failed_worker_readiness_does_not_publish() {
        let readiness = Readiness {
            ready: CancellationToken::new(),
            stop: CancellationToken::new(),
        };
        let error = readiness
            .publish_when_ready(async {
                Err(GatewayError::new(ErrorKind::Unavailable, "worker failed"))
            })
            .await
            .unwrap_err();
        assert_eq!(error.detail, "worker failed");
        assert!(!readiness.ready.is_cancelled());
    }
}
