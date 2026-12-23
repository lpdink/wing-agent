use std::{
    panic::AssertUnwindSafe,
    path::Path,
    sync::{Arc, OnceLock, RwLock, Weak},
};

use async_trait::async_trait;
use axum::Router;
use futures_util::{FutureExt, future::BoxFuture};
use tokio::sync::Semaphore;

use super::{
    BootFailure, BootMode, ConfigService, Disk, Problem, ReloadReport, Snapshot, blocking,
    create_template, io_failure, operational_warnings, reload_detail, resources::Commands,
    snapshot::texts, state_error,
};
use crate::{
    boundary::{
        CancellationToken, Document, ErrorKind, GatewayError, Result, Shutdown,
        config::{ConfigSnapshot, ConfigSource},
    },
    platform::{AccessMode, AuthPolicy, SetupProblem},
};

const CONFIG: &str = "config.yaml";
const LOG: &str = "log level";
const COMMANDS: &str = "prompt commands";
const RUNTIME: &str = "runtime";
const JOBS: &str = "background jobs";
const AUTH: &str = "auth";
const PROVIDER: &str = "provider";
const RESOURCES: &str = "skills & rules";

/// Runs effects on the actual owners of the operational runtime.
#[async_trait]
pub trait OperationalReload: Send + Sync {
    /// Reconcile dependent configuration (such as Fleet) before reporting success.
    async fn configuration_changed(
        &self,
        config: &Snapshot,
        stop: &CancellationToken,
    ) -> Result<()>;
    /// Prepare a replacement pool before exchanging it and retire old in-flight leases.
    async fn rebuild_providers(&self, config: &Snapshot, stop: &CancellationToken)
    -> Result<usize>;
    /// Re-read files for live sessions using each session's existing resource patterns.
    async fn refresh_resources(&self, stop: &CancellationToken) -> Result<()>;
}

/// Assembly steps own their side effects and return public-safe diagnostics on failure.
#[async_trait]
pub trait RuntimeAssembler: Send + Sync {
    async fn configure_log(&self, level: &str, stop: &CancellationToken) -> Result<()>;
    async fn assemble(
        &self,
        candidate: &PendingRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<PreparedRuntime>;
    async fn prepare_background(
        &self,
        candidate: &PendingRuntime,
        runtime: &PreparedRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<()>;
}

pub struct PendingRuntime {
    pub snapshot: Arc<Snapshot>,
    /// Reads this candidate while isolated, then follows the live configuration after publication.
    pub source: Arc<RuntimeConfigSource>,
}

#[derive(Clone)]
pub struct PreparedRuntime {
    pub router: Router,
    pub reload: Arc<dyn OperationalReload>,
}

/// A same-publication view for transport routing, admission and runtime access.
#[derive(Clone)]
pub struct ActiveRuntime {
    pub snapshot: Arc<Snapshot>,
    pub auth: Arc<AuthPolicy>,
    pub router: Router,
}

#[derive(Clone)]
pub struct RuntimeGate {
    stop: CancellationToken,
    published: CancellationToken,
}

impl RuntimeGate {
    pub fn stop(&self) -> &CancellationToken {
        &self.stop
    }

    /// Must succeed before staged jobs accept work or mutate live state.
    pub async fn wait(&self) -> Result<()> {
        tokio::select! {
            biased;
            () = self.stop.cancelled() => check_stop(&self.stop),
            () = self.published.cancelled() => check_stop(&self.stop),
        }
    }
}

/// `Err` reserves the owner and all of its dependencies for a shutdown retry.
#[async_trait]
pub trait RuntimeDrain: Send + Sync {
    /// Once joined, return `Ok` even for a final flush error and report it as `Some`.
    async fn drain(&self) -> Result<Option<GatewayError>>;
}

enum RuntimeHandle {
    Shutdown(Arc<dyn Shutdown>),
    Drain(Arc<dyn RuntimeDrain>),
}

pub struct RuntimeScope {
    gate: RuntimeGate,
    handles: Vec<RuntimeHandle>,
}

impl RuntimeScope {
    fn new(stop: CancellationToken) -> Self {
        Self {
            gate: RuntimeGate {
                stop,
                published: CancellationToken::new(),
            },
            handles: Vec::new(),
        }
    }

    pub fn stop(&self) -> &CancellationToken {
        self.gate.stop()
    }

    pub fn gate(&self) -> RuntimeGate {
        self.gate.clone()
    }

    /// Register each owner before it can accept work. Handles close in reverse order.
    pub fn register(&mut self, handle: Arc<dyn Shutdown>) -> Result<()> {
        self.push(RuntimeHandle::Shutdown(handle))
    }

    pub fn register_drain(&mut self, handle: Arc<dyn RuntimeDrain>) -> Result<()> {
        self.push(RuntimeHandle::Drain(handle))
    }

    fn push(&mut self, handle: RuntimeHandle) -> Result<()> {
        check_stop(self.stop())?;
        if self.handles.len() >= 64 {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "runtime shutdown registration is full",
            ));
        }
        self.handles.push(handle);
        Ok(())
    }

    async fn close(&mut self) -> Result<Option<GatewayError>> {
        self.stop().cancel();
        let mut flush_error = None;
        while let Some(handle) = self.handles.last() {
            let drained = match handle {
                RuntimeHandle::Shutdown(handle) => invoke(handle.shutdown()).await.map(|()| None),
                RuntimeHandle::Drain(handle) => invoke(handle.drain()).await,
            };
            match drained {
                Ok(warning) => {
                    self.handles.pop();
                    if let Some(error) = warning {
                        flush_error.get_or_insert(error);
                    }
                }
                Err(error) => {
                    if let Some(prior) = flush_error {
                        tracing::warn!(detail = %prior, "runtime owner drained with a flush error");
                    }
                    return Err(error);
                }
            }
        }
        Ok(flush_error)
    }
}

pub struct ActivationReport {
    pub reload: ReloadReport,
    pub setup_mode_exited: bool,
}

pub enum SettingsWrite<T> {
    /// No durable write and no activation is required.
    Unchanged(T),
    /// Retry setup against the same validated bytes without a new durable write.
    Retry {
        value: T,
        fingerprint: String,
    },
    Committed {
        value: T,
        fingerprint: String,
    },
}

pub struct SettingsActivation<T> {
    pub value: T,
    pub activation: Option<ActivationReport>,
    pub publication_error: Option<GatewayError>,
}

pub(super) struct State {
    pub(super) snapshot: Option<Arc<Snapshot>>,
    auth: Option<Arc<AuthPolicy>>,
    runtime: Option<PreparedRuntime>,
    scope: Option<RuntimeScope>,
    last_generation: u64,
}

impl State {
    pub(super) fn new(snapshot: Option<Arc<Snapshot>>) -> Self {
        let last_generation = snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.generation());
        Self {
            snapshot,
            runtime: None,
            auth: None,
            scope: None,
            last_generation,
        }
    }
}

pub(super) struct Control {
    pub(super) admission: Arc<Semaphore>,
    pub(super) stop: CancellationToken,
    owner: OnceLock<Arc<dyn RuntimeAssembler>>,
    failure: OnceLock<BootMode>,
    pending: BootMode,
}

impl Control {
    pub(super) fn new() -> Self {
        Self {
            admission: Arc::new(Semaphore::new(1)),
            stop: CancellationToken::new(),
            owner: OnceLock::new(),
            failure: OnceLock::new(),
            pending: BootMode::Setup {
                reason: BootFailure::Invalid,
                problems: vec![Problem::document("配置服务正在装配运行态")],
            },
        }
    }
}

enum CandidateBinding {
    Prepared(Arc<Snapshot>),
    Live(Weak<ConfigService>),
}

pub struct RuntimeConfigSource {
    binding: RwLock<CandidateBinding>,
    stop: CancellationToken,
}

impl RuntimeConfigSource {
    pub fn current(&self) -> Result<Arc<Snapshot>> {
        check_stop(&self.stop)?;
        let service = match &*self.binding.read().map_err(|_| state_error())? {
            CandidateBinding::Prepared(staged) => return Ok(staged.clone()),
            CandidateBinding::Live(service) => service.upgrade().ok_or_else(state_error)?,
        };
        service.current()
    }
}

impl ConfigSource for RuntimeConfigSource {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(self.current()?)
    }
}

struct ScopeDrain<'a> {
    state: &'a RwLock<State>,
    scope: RuntimeScope,
}

impl Drop for ScopeDrain<'_> {
    fn drop(&mut self) {
        if !self.scope.handles.is_empty() {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(|error| error.into_inner());
            let replacement = RuntimeScope::new(self.scope.stop().clone());
            state.scope = Some(std::mem::replace(&mut self.scope, replacement));
        }
    }
}

impl ConfigService {
    pub(super) fn current_mode(&self) -> &BootMode {
        if self
            .state
            .read()
            .is_ok_and(|state| state.snapshot.is_some())
        {
            return &BootMode::Normal;
        }
        self.control.failure.get().unwrap_or(match &self.boot_mode {
            BootMode::Normal => &self.control.pending,
            setup => setup,
        })
    }

    pub fn active_runtime(&self) -> Result<Option<ActiveRuntime>> {
        let state = self.state.read().map_err(|_| state_error())?;
        Ok(state
            .snapshot
            .as_ref()
            .zip(state.runtime.as_ref())
            .zip(state.auth.as_ref())
            .map(|((snapshot, runtime), auth)| ActiveRuntime {
                snapshot: snapshot.clone(),
                auth: auth.clone(),
                router: runtime.router.clone(),
            }))
    }

    /// Use this source in the platform's HTTP and WS authorization.
    pub fn access_mode(&self) -> Result<AccessMode> {
        let state = self.state.read().map_err(|_| state_error())?;
        if state.runtime.is_some()
            && let Some(auth) = &state.auth
        {
            return Ok(AccessMode::Operational(auth.clone()));
        }
        let inactive = self.control.failure.get().unwrap_or(match &self.boot_mode {
            BootMode::Normal => &self.control.pending,
            setup => setup,
        });
        let BootMode::Setup { problems, .. } = inactive else {
            unreachable!()
        };
        Ok(AccessMode::Setup(
            problems
                .iter()
                .map(|p| SetupProblem {
                    path: p.path.clone().unwrap_or_default(),
                    message: p.message.clone(),
                })
                .collect::<Vec<_>>()
                .into(),
        ))
    }

    /// Install one assembler before exposing network entry points, then attempt startup in place.
    pub async fn install_runtime(
        self: &Arc<Self>,
        owner: Arc<dyn RuntimeAssembler>,
    ) -> Result<ActivationReport> {
        self.serial(move |service| async move {
            service.control.owner.set(owner).map_err(|_| {
                GatewayError::new(
                    ErrorKind::Conflict,
                    "runtime assembler is already installed",
                )
            })?;
            let bootstrap = service
                .state
                .write()
                .map_err(|_| state_error())?
                .snapshot
                .take();
            if let Some(snapshot) = bootstrap {
                let mut report = ReloadReport::new();
                report.step(CONFIG, Ok(None));
                let setup_mode_exited = service
                    .enter_setup(SetupCandidate::Boot(snapshot), &mut report)
                    .await?;
                return Ok(ActivationReport {
                    reload: report,
                    setup_mode_exited,
                });
            }
            service.activate_inner(None).await
        })
        .await
    }

    /// Runs the same activation steps used after a successful settings commit.
    pub async fn activate(self: &Arc<Self>) -> Result<ActivationReport> {
        self.serial(|service| async move { service.activate_inner(None).await })
            .await
    }

    pub(super) async fn hot_reload(self: &Arc<Self>) -> Result<ReloadReport> {
        self.serial(|service| async move {
            service.current()?;
            Ok(service.activate_inner(None).await?.reload)
        })
        .await
    }

    /// Perform a synchronous settings write and activate its exact disk revision.
    pub async fn save_and_activate<T, F>(
        self: &Arc<Self>,
        write: F,
    ) -> Result<SettingsActivation<T>>
    where
        T: Send + 'static,
        F: FnOnce(&Path) -> Result<SettingsWrite<T>> + Send + 'static,
    {
        self.save_and_activate_with(write, |_, _, _| Box::pin(async { Ok(()) }))
            .await
    }

    /// Publish the committed settings event before releasing the activation permit.
    /// The publication callback runs even if activation failed or the HTTP waiter disappeared.
    pub async fn save_and_activate_with<T, F, P>(
        self: &Arc<Self>,
        write: F,
        publish: P,
    ) -> Result<SettingsActivation<T>>
    where
        T: Send + 'static,
        F: FnOnce(&Path) -> Result<SettingsWrite<T>> + Send + 'static,
        P: for<'a> FnOnce(&'a T, &'a str, &'a ActivationReport) -> BoxFuture<'a, Result<()>>
            + Send
            + 'static,
    {
        self.serial(move |service| async move {
            let path = service.config_path.clone();
            check_stop(&service.control.stop)?;
            let (value, fingerprint, publish_commit) = match blocking(move || write(&path)).await? {
                SettingsWrite::Unchanged(value) => return Ok(SettingsActivation { value, activation: None, publication_error: None }),
                SettingsWrite::Retry { value, fingerprint } => (value, fingerprint, false),
                SettingsWrite::Committed { value, fingerprint } => (value, fingerprint, true),
            };
            let activation = service.activate_inner(Some(fingerprint.clone())).await.unwrap_or_else(|error| ActivationReport {
                reload: ReloadReport::failed(CONFIG, error.detail), setup_mode_exited: false,
            });
            let publication_error = if publish_commit { invoke(publish(&value, &fingerprint, &activation)).await.err() } else { None };
            if let Some(error) = &publication_error { tracing::error!(detail = %error, "settings change committed but event publication failed"); }
            Ok(SettingsActivation { value, activation: Some(activation), publication_error })
        }).await
    }

    async fn serial<T, F, Fut>(self: &Arc<Self>, job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Self>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        check_stop(&self.control.stop)?;
        let permit = self
            .control
            .admission
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                GatewayError::new(
                    ErrorKind::Overloaded,
                    "configuration activation is already in progress",
                )
            })?;
        check_stop(&self.control.stop)?;
        let service = self.clone();
        tokio::spawn(async move {
            let _permit = permit;
            job(service).await
        })
        .await
        .map_err(|_| state_error())?
    }

    async fn activate_inner(
        self: &Arc<Self>,
        expected: Option<String>,
    ) -> Result<ActivationReport> {
        check_stop(&self.control.stop)?;
        let (setup, generation) = {
            let state = self.state.read().map_err(|_| state_error())?;
            (
                state.snapshot.is_none(),
                state
                    .last_generation
                    .checked_add(1)
                    .ok_or_else(state_error)?,
            )
        };
        let path = self.config_path.clone();
        let document = blocking(move || Ok(read_effective(&path, expected.as_deref()))).await?;
        let mut report = ReloadReport::new();
        let effective = match document {
            Ok(document) => {
                report.step(CONFIG, Ok(None));
                document
            }
            Err(detail) => {
                let reload = ReloadReport::failed(CONFIG, detail);
                if setup {
                    self.record_setup_failure(&reload);
                }
                return Ok(ActivationReport {
                    reload,
                    setup_mode_exited: false,
                });
            }
        };
        let setup_mode_exited = if setup {
            self.enter_setup(
                SetupCandidate::Disk {
                    effective,
                    generation,
                },
                &mut report,
            )
            .await?
        } else {
            self.update_runtime(effective, generation, &mut report)
                .await?;
            false
        };
        Ok(ActivationReport {
            reload: report,
            setup_mode_exited,
        })
    }

    async fn update_runtime(
        &self,
        effective: Document,
        generation: u64,
        report: &mut ReloadReport,
    ) -> Result<()> {
        let auth = Arc::new(AuthPolicy::from_effective(&effective)?);
        let (cwd, home) = (self.cwd.clone(), self.home.clone());
        let (snapshot, command_result) = blocking(move || {
            let (commands, result) = match load_commands(&effective, &cwd, &home) {
                Ok(commands) => (commands, Ok(None)),
                Err(error) => (Commands::default(), Err(error)),
            };
            Ok((
                Arc::new(Snapshot::new(effective, commands, generation)),
                result,
            ))
        })
        .await?;
        let stop = &self.control.stop;
        let (old, runtime) = {
            let mut state = self.state.write().map_err(|_| state_error())?;
            check_stop(stop)?;
            state.last_generation = generation;
            state.auth = Some(auth);
            (
                state.snapshot.replace(snapshot.clone()),
                state.runtime.clone(),
            )
        };
        drop(old);
        auth_warning(&snapshot);
        if let Some(runtime) = &runtime
            && let Err(error) =
                effect(stop, runtime.reload.configuration_changed(&snapshot, stop)).await
        {
            report.warn(error.detail, true);
        }
        report.step(COMMANDS, command_result);
        if let (Some(runtime), Some(owner)) = (runtime, self.control.owner.get()) {
            report.step(
                PROVIDER,
                effect(stop, runtime.reload.rebuild_providers(&snapshot, stop))
                    .await
                    .map(|count| Some(format!("rebuilt {count} provider(s)"))),
            );
            report.step(
                RESOURCES,
                effect(stop, runtime.reload.refresh_resources(stop))
                    .await
                    .map(|()| None),
            );
            report.step(
                LOG,
                effect(
                    stop,
                    owner.configure_log(log_level(&snapshot.effective), stop),
                )
                .await
                .map(|()| None),
            );
        } else {
            for name in [PROVIDER, RESOURCES, LOG] {
                report.step(name, Err(no_owner()));
            }
        }
        Ok(())
    }

    async fn enter_setup(
        self: &Arc<Self>,
        candidate: SetupCandidate,
        report: &mut ReloadReport,
    ) -> Result<bool> {
        let Some(owner) = self.control.owner.get() else {
            report.step(LOG, Err(no_owner()));
            return Ok(false);
        };
        let mut scope = RuntimeScope::new(self.control.stop.child_token());
        let Some(prepared) = self
            .prepare(owner.as_ref(), candidate, report, &mut scope)
            .await
        else {
            self.finish_failed_setup(scope, report).await?;
            return Ok(false);
        };
        let Prepared {
            snapshot,
            source,
            runtime,
            auth,
        } = prepared;
        let mut scope = Some(scope);
        {
            let mut state = self.state.write().map_err(|_| state_error())?;
            if !self.control.stop.is_cancelled() {
                *source
                    .binding
                    .write()
                    .unwrap_or_else(|error| error.into_inner()) =
                    CandidateBinding::Live(Arc::downgrade(self));
                let ready = scope.as_ref().expect("prepared scope").gate();
                state.scope = scope.take();
                state.snapshot = Some(snapshot.clone());
                state.auth = Some(auth);
                state.runtime = Some(runtime.clone());
                state.last_generation = snapshot.generation();
                ready.published.cancel();
            }
        }
        if let Some(scope) = scope {
            report.step(AUTH, check_stop(&self.control.stop).map(|()| None));
            self.finish_failed_setup(scope, report).await?;
            return Ok(false);
        }
        report.step(AUTH, Ok(auth_warning(&snapshot)));
        if let Err(error) = effect(
            &self.control.stop,
            runtime
                .reload
                .configuration_changed(&snapshot, &self.control.stop),
        )
        .await
        {
            report.warn(error.detail, true);
        }
        Ok(true)
    }

    async fn finish_failed_setup(
        &self,
        mut scope: RuntimeScope,
        report: &mut ReloadReport,
    ) -> Result<()> {
        match scope.close().await {
            Ok(Some(error)) => report.warn(
                format!(
                    "runtime cleanup drained with a flush error: {}",
                    error.detail
                ),
                true,
            ),
            Ok(None) => {}
            Err(error) => {
                self.state.write().map_err(|_| state_error())?.scope = Some(scope);
                report.warn(format!("runtime cleanup failed: {}", error.detail), true);
            }
        }
        self.record_setup_failure(report);
        Ok(())
    }

    async fn prepare(
        &self,
        owner: &dyn RuntimeAssembler,
        candidate: SetupCandidate,
        report: &mut ReloadReport,
        scope: &mut RuntimeScope,
    ) -> Option<Prepared> {
        if !report.step(
            LOG,
            effect(
                scope.stop(),
                owner.configure_log(log_level(candidate.effective()), scope.stop()),
            )
            .await
            .map(|()| None),
        ) {
            return None;
        }
        let snapshot = match candidate {
            SetupCandidate::Boot(snapshot) => snapshot,
            SetupCandidate::Disk {
                effective,
                generation,
            } => {
                let (cwd, home) = (self.cwd.clone(), self.home.clone());
                match blocking(move || {
                    let commands = load_commands(&effective, &cwd, &home)?;
                    Ok(Arc::new(Snapshot::new(effective, commands, generation)))
                })
                .await
                {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        report.step(COMMANDS, Err(error));
                        return None;
                    }
                }
            }
        };
        report.step(COMMANDS, Ok(None));
        let source = Arc::new(RuntimeConfigSource {
            binding: RwLock::new(CandidateBinding::Prepared(snapshot.clone())),
            stop: scope.stop().clone(),
        });
        let candidate = PendingRuntime {
            snapshot: snapshot.clone(),
            source: source.clone(),
        };
        let runtime = match self.prepare_runtime(owner, &candidate, scope).await {
            Ok(runtime) => {
                report.step(RUNTIME, Ok(None));
                runtime
            }
            Err(error) => {
                report.step(RUNTIME, Err(error));
                return None;
            }
        };
        let jobs = match check_stop(scope.stop()) {
            Ok(()) => invoke(owner.prepare_background(&candidate, &runtime, scope)).await,
            Err(error) => Err(error),
        };
        if !report.step(JOBS, jobs.map(|()| None)) {
            return None;
        }
        let auth = match AuthPolicy::from_effective(&snapshot.effective) {
            Ok(auth) => Arc::new(auth),
            Err(error) => {
                report.step(AUTH, Err(error));
                return None;
            }
        };
        Some(Prepared {
            snapshot,
            source,
            runtime,
            auth,
        })
    }

    async fn prepare_runtime(
        &self,
        owner: &dyn RuntimeAssembler,
        candidate: &PendingRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<PreparedRuntime> {
        if let Some(warning) = self.close_scope().await? {
            tracing::warn!(detail = %warning, "previous runtime drained with a flush error");
        }
        check_stop(scope.stop())?;
        invoke(owner.assemble(candidate, scope)).await
    }

    fn record_setup_failure(&self, report: &ReloadReport) {
        if let Some(step) = report.results.iter().rev().find(|item| !item.ok) {
            let detail = step.detail.as_deref().unwrap_or("failed");
            tracing::error!(step = step.name, detail, "runtime remains in setup mode");
            let _ = self.control.failure.set(BootMode::Setup {
                reason: BootFailure::Invalid,
                problems: vec![Problem::document(format!(
                    "运行时装配失败：{}: {detail}",
                    step.name
                ))],
            });
        }
    }

    async fn close_scope(&self) -> Result<Option<GatewayError>> {
        let scope = self.state.write().map_err(|_| state_error())?.scope.take();
        if let Some(scope) = scope {
            let mut guard = ScopeDrain {
                state: &self.state,
                scope,
            };
            return guard.scope.close().await;
        }
        Ok(None)
    }
}

enum SetupCandidate {
    Boot(Arc<Snapshot>),
    Disk {
        effective: Document,
        generation: u64,
    },
}

impl SetupCandidate {
    fn effective(&self) -> &Document {
        match self {
            Self::Boot(snapshot) => &snapshot.effective,
            Self::Disk { effective, .. } => effective,
        }
    }
}

struct Prepared {
    snapshot: Arc<Snapshot>,
    source: Arc<RuntimeConfigSource>,
    runtime: PreparedRuntime,
    auth: Arc<AuthPolicy>,
}

impl ConfigService {
    /// Returns `Ok(Some(error))` when all owners joined but a final flush failed.
    /// `Err` means retained dependencies still require a drain retry.
    pub async fn drain_runtime(&self) -> Result<Option<GatewayError>> {
        {
            let _state = self.state.write().map_err(|_| state_error())?;
            self.control.stop.cancel();
        }
        let _serial = self
            .control
            .admission
            .acquire()
            .await
            .map_err(|_| state_error())?;
        let _workers = self
            .workers
            .acquire_many(super::MAX_BLOCKING_JOBS as u32)
            .await
            .map_err(|_| state_error())?;
        let old = {
            let mut state = self.state.write().map_err(|_| state_error())?;
            (
                state.snapshot.take(),
                state.auth.take(),
                state.runtime.take(),
            )
        };
        drop(old);
        self.close_scope().await
    }
}

#[async_trait]
impl Shutdown for ConfigService {
    async fn shutdown(&self) -> Result<()> {
        self.drain_runtime().await?.map_or(Ok(()), Err)
    }
}

pub(super) fn check_stop(stop: &CancellationToken) -> Result<()> {
    if stop.is_cancelled() {
        return Err(GatewayError::new(
            ErrorKind::Unavailable,
            "configuration service is stopping",
        ));
    }
    Ok(())
}

async fn invoke<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    AssertUnwindSafe(operation)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| {
            Err(GatewayError::new(
                ErrorKind::Internal,
                "runtime owner failed unexpectedly",
            ))
        })
}

async fn effect<T>(
    stop: &CancellationToken,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    check_stop(stop)?;
    invoke(operation).await
}

fn no_owner() -> GatewayError {
    GatewayError::new(
        ErrorKind::Unavailable,
        "configuration step has no runtime owner",
    )
}

fn auth_warning(snapshot: &Snapshot) -> Option<String> {
    let warning = operational_warnings(&snapshot.effective).into_iter().next();
    if let Some(message) = &warning {
        tracing::warn!("{message}");
    }
    warning
}

fn log_level(effective: &Document) -> &str {
    effective["log"]["level"].as_str().unwrap_or("WARNING")
}

fn read_effective(path: &Path, expected: Option<&str>) -> std::result::Result<Document, String> {
    let mut disk = Disk::read(path);
    if let Some(expected) = expected
        && disk.fingerprint != expected
    {
        return Err("config.yaml changed after the settings write".into());
    }
    if disk.is_missing() {
        match create_template(path) {
            Ok(true) => {
                return Err(format!(
                    "Config file not found, created template: {}",
                    path.display()
                ));
            }
            Ok(false) => disk = Disk::read(path),
            Err(error) => return Err(io_failure("create config.yaml template", &error).detail),
        }
    }
    disk.effective
        .ok_or_else(|| reload_detail(disk.reason, disk.empty, path, &disk.problems))
}

fn load_commands(effective: &Document, cwd: &Path, home: &Path) -> Result<Commands> {
    let paths = texts(
        effective
            .get("commands")
            .and_then(|section| section.get("paths")),
    );
    Commands::load(&paths, cwd, home)
}
