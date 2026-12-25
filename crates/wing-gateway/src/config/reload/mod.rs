use std::{
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{Arc, RwLock, Weak},
};

use async_trait::async_trait;
use axum::Router;
use futures_util::{FutureExt, future::BoxFuture};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio_util::task::TaskTracker;

use super::{
    BootFailure, BootMode, ConfigService, Disk, Problem, ReloadReport, Snapshot, blocking,
    create_template,
    fleet::{self, Fleet, FleetHealth},
    input::config_fingerprint,
    io_failure, operational_warnings, reload_detail,
    resources::Commands,
    settings::SettingsFailure,
    snapshot::texts,
    state_error,
};
use crate::{
    boundary::{
        CancellationToken, Document, ErrorKind, GatewayError, Result, Shutdown,
        config::{ConfigSnapshot, ConfigSource, PromptSource, ProviderConfig},
        event::EventSink,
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

/// A prepared Provider generation that can be published without waiting for I/O.
pub type ProviderCommit = Box<dyn FnOnce() -> Result<usize> + Send>;

/// Runs effects on the actual owners of the operational runtime.
#[async_trait]
pub trait OperationalReload: Send + Sync {
    /// Seal internal delivery at the same ingress boundary used by the transport.
    fn stop_ingress(&self) {}

    /// Publish the configuration at the runtime's read-invalidation boundary.
    fn publish_configuration(&self, publish: Box<dyn FnOnce() -> Result<()> + '_>) -> Result<()> {
        publish()
    }

    /// Reconcile any other runtime-owned configuration before reporting success.
    async fn configuration_changed(
        &self,
        config: &Snapshot,
        stop: &CancellationToken,
    ) -> Result<()>;
    /// Builds a replacement pool and leaves the live pool intact until commit.
    async fn prepare_providers(
        &self,
        config: Arc<Snapshot>,
        stop: &CancellationToken,
    ) -> Result<ProviderCommit>;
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

/// Process-owned inputs supplied once in the platform's listener assembly callback.
pub struct RuntimeServices {
    pub events: Arc<dyn EventSink>,
    pub ssh_config: Option<PathBuf>,
    pub local_health: Arc<dyn Fn() -> FleetHealth + Send + Sync>,
}

struct Installed {
    assembler: Arc<dyn RuntimeAssembler>,
    fleet: Option<(Arc<Fleet>, Router)>,
    events: Option<Arc<dyn EventSink>>,
}

pub struct PendingRuntime {
    pub snapshot: Arc<Snapshot>,
    /// Reads this candidate while isolated, then follows the live configuration after publication.
    pub source: Arc<RuntimeConfigSource>,
    config: Weak<ConfigService>,
}

impl PendingRuntime {
    /// Mounts the configuration business routes alongside the other staged domains.
    pub fn config_routes(&self, tools: Arc<dyn crate::boundary::tools::ToolExecutor>) -> Router {
        super::routes::runtime_routes(self.config.clone(), tools)
    }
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
    providers: Arc<Snapshot>,
}

impl ActiveRuntime {
    /// Configuration accepted by the Provider pool, without acquiring a transport.
    /// Kept separate from the requested model directory when the Provider ticket fails.
    pub fn active_provider_config(&self, name: &str) -> Result<Arc<ProviderConfig>> {
        self.providers.provider(name)
    }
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
    drain_error: Option<GatewayError>,
}

impl RuntimeScope {
    fn new(stop: CancellationToken) -> Self {
        Self {
            gate: RuntimeGate {
                stop,
                published: CancellationToken::new(),
            },
            handles: Vec::new(),
            drain_error: None,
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
        self.handles.push(handle);
        check_stop(self.stop())
    }

    async fn close(&mut self) -> Result<Option<GatewayError>> {
        self.stop().cancel();
        while let Some(handle) = self.handles.last() {
            let drained = match handle {
                RuntimeHandle::Shutdown(handle) => invoke(handle.shutdown()).await.map(|()| None),
                RuntimeHandle::Drain(handle) => invoke(handle.drain()).await,
            };
            match drained {
                Ok(warning) => {
                    self.handles.pop();
                    if let Some(error) = warning {
                        self.drain_error.get_or_insert(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(self.drain_error.take())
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
    pub(super) mode: BootMode,
    pub(super) settings_failure: Option<SettingsFailure>,
    pub(super) settings_revision: u64,
    auth: Option<Arc<AuthPolicy>>,
    providers: Option<Arc<Snapshot>>,
    runtime: Option<PreparedRuntime>,
    scope: Option<RuntimeScope>,
    installed: Option<Arc<Installed>>,
    last_generation: u64,
}

impl State {
    pub(super) fn effective_snapshot(&self) -> Option<Arc<Snapshot>> {
        match self.mode {
            BootMode::Normal => self.snapshot.clone(),
            BootMode::Setup { .. } => None,
        }
    }

    pub(super) fn new(snapshot: Option<Arc<Snapshot>>, mode: BootMode) -> Self {
        let last_generation = snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.generation());
        Self {
            snapshot,
            mode,
            settings_failure: None,
            settings_revision: 0,
            runtime: None,
            auth: None,
            providers: None,
            scope: None,
            installed: None,
            last_generation,
        }
    }
}

pub(super) struct Control {
    transaction: Arc<Mutex<()>>,
    settlement: Arc<Mutex<()>>,
    pub(super) stop: CancellationToken,
    pub(super) tasks: TaskTracker,
}

impl Control {
    pub(super) fn new() -> Self {
        Self {
            transaction: Arc::new(Mutex::new(())),
            settlement: Arc::new(Mutex::new(())),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        }
    }
}

pub(super) struct Transaction {
    write: Option<OwnedMutexGuard<()>>,
    settlement: Option<OwnedMutexGuard<()>>,
}

impl Transaction {
    pub(super) async fn settle(&mut self, config: &ConfigService) {
        if self.write.is_none() {
            return;
        }
        // Enroll in publication order before another transaction can write or publish.
        let mut next = std::pin::pin!(config.control.settlement.clone().lock_owned());
        let ready = futures_util::poll!(&mut next);
        self.write.take();
        self.settlement = Some(match ready {
            std::task::Poll::Ready(guard) => guard,
            std::task::Poll::Pending => next.await,
        });
    }
}

pub struct RuntimeConfigSource {
    staged: RwLock<Option<Arc<Snapshot>>>,
    config: Weak<ConfigService>,
    stop: CancellationToken,
}

impl RuntimeConfigSource {
    #[cfg(test)]
    pub(crate) fn published_for_test(config: &Arc<ConfigService>) -> Arc<Self> {
        Arc::new(Self {
            staged: RwLock::new(None),
            config: Arc::downgrade(config),
            stop: config.control.stop.child_token(),
        })
    }

    pub fn current(&self) -> Result<Arc<Snapshot>> {
        self.read(ConfigService::request_snapshot)
    }

    fn read(
        &self,
        published: fn(&ConfigService) -> Result<Arc<Snapshot>>,
    ) -> Result<Arc<Snapshot>> {
        let staged = self.staged.read().map_err(|_| state_error())?.clone();
        match staged {
            Some(snapshot) => {
                check_stop(&self.stop)?;
                Ok(snapshot)
            }
            None => published(self.config.upgrade().ok_or_else(state_error)?.as_ref()),
        }
    }

    /// Expands the command from disk using the staged or published command registry.
    pub async fn expand_prompt(&self, name: String, arguments: String) -> Result<Option<String>> {
        let snapshot = self.current()?;
        self.service()?
            .expand_prompt_for(snapshot, name, arguments)
            .await
    }

    pub async fn load_resources(
        &self,
        workspace: Option<PathBuf>,
        skill_patterns: Vec<String>,
        rule_patterns: Vec<String>,
    ) -> Result<super::Resources> {
        self.service()?
            .load_resources(workspace, skill_patterns, rule_patterns)
            .await
    }

    fn service(&self) -> Result<Arc<ConfigService>> {
        check_stop(&self.stop)?;
        self.config.upgrade().ok_or_else(state_error)
    }
}

impl ConfigSource for RuntimeConfigSource {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(self.current()?)
    }

    fn latest_snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(self.read(ConfigService::current)?)
    }

    fn prompt_source(&self) -> Option<&dyn PromptSource> {
        Some(self)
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
    pub fn active_runtime(&self) -> Result<Option<ActiveRuntime>> {
        Ok(self.transport_view()?.1)
    }

    /// Read one publication for authorization and dispatch of the same request.
    pub fn transport_view(&self) -> Result<(AccessMode, Option<ActiveRuntime>)> {
        let state = self.state.read().map_err(|_| state_error())?;
        if let (Some(snapshot), Some(runtime), Some(auth)) =
            (&state.snapshot, &state.runtime, &state.auth)
        {
            return Ok((
                AccessMode::Operational(auth.clone()),
                Some(ActiveRuntime {
                    snapshot: snapshot.clone(),
                    auth: auth.clone(),
                    router: runtime.router.clone(),
                    providers: state.providers.as_ref().unwrap_or(snapshot).clone(),
                }),
            ));
        }
        if state.installed.is_none()
            && let (BootMode::Normal, Some(snapshot)) = (&state.mode, &state.snapshot)
        {
            let auth = Arc::new(AuthPolicy::from_effective(&snapshot.effective)?);
            return Ok((AccessMode::Operational(auth), None));
        }
        let problems = match &state.mode {
            BootMode::Setup { problems, .. } => problems
                .iter()
                .map(ConfigService::public_setup_problem)
                .collect::<Vec<_>>(),
            BootMode::Normal => vec![SetupProblem {
                path: String::new(),
                message: "运行态尚未装配".to_owned(),
            }],
        };
        Ok((AccessMode::Setup(problems.into()), None))
    }

    pub fn access_mode(&self) -> Result<AccessMode> {
        if let Some(access) = super::transport::request_access(self) {
            return Ok(access);
        }
        Ok(self.transport_view()?.0)
    }

    fn request_snapshot(&self) -> Result<Arc<Snapshot>> {
        if let Some(snapshot) = super::transport::request_snapshot(self) {
            return Ok(snapshot);
        }
        self.current()
    }

    fn installed(&self) -> Result<Option<Arc<Installed>>> {
        Ok(self
            .state
            .read()
            .map_err(|_| state_error())?
            .installed
            .clone())
    }

    pub(super) fn event_sink(&self) -> Result<Arc<dyn EventSink>> {
        self.installed()?
            .and_then(|installed| installed.events.clone())
            .ok_or_else(|| {
                GatewayError::new(
                    ErrorKind::Unavailable,
                    "settings event sink is not installed",
                )
            })
    }

    /// Install an assembler for callers that own their own transport.
    pub async fn install_runtime(
        self: &Arc<Self>,
        owner: Arc<dyn RuntimeAssembler>,
    ) -> Result<ActivationReport> {
        self.install(owner, None).await
    }

    /// Install the production runtime and share the platform registry and health source.
    pub async fn install_runtime_with(
        self: &Arc<Self>,
        owner: Arc<dyn RuntimeAssembler>,
        services: RuntimeServices,
    ) -> Result<ActivationReport> {
        self.install(owner, Some(services)).await
    }

    async fn install(
        self: &Arc<Self>,
        assembler: Arc<dyn RuntimeAssembler>,
        services: Option<RuntimeServices>,
    ) -> Result<ActivationReport> {
        self.serial(move |service, mut transaction| async move {
            if service.installed()?.is_some() {
                return Err(GatewayError::new(
                    ErrorKind::Conflict,
                    "runtime assembler is already installed",
                ));
            }
            let (fleet, events) = match services {
                Some(RuntimeServices {
                    events,
                    ssh_config,
                    local_health,
                }) => {
                    let owner = Fleet::with_config(
                        ssh_config,
                        service.control.stop.clone(),
                        Arc::downgrade(&service),
                    );
                    let router = fleet::routes(owner.clone(), move || local_health());
                    (Some((owner, router)), Some(events))
                }
                None => (None, None),
            };
            let bootstrap = {
                let mut state = service.state.write().map_err(|_| state_error())?;
                check_stop(&service.control.stop)?;
                state.installed = Some(Arc::new(Installed {
                    assembler,
                    fleet,
                    events,
                }));
                let snapshot = state.snapshot.take();
                if snapshot.is_some() {
                    state.mode = BootMode::Setup {
                        reason: BootFailure::Invalid,
                        problems: vec![Problem::document("配置服务正在装配运行态")],
                    };
                }
                snapshot
            };
            if let Some(snapshot) = bootstrap {
                let mut report = ReloadReport::new();
                report.step(CONFIG, Ok(None));
                let setup_mode_exited = service
                    .enter_setup(
                        SetupCandidate::Boot(snapshot),
                        None,
                        &mut report,
                        &mut transaction,
                    )
                    .await?;
                return Ok(ActivationReport {
                    reload: report,
                    setup_mode_exited,
                });
            }
            service.activate_inner(None, false, &mut transaction).await
        })
        .await
    }

    /// Runs the same activation steps used after a successful settings commit.
    pub async fn activate(self: &Arc<Self>) -> Result<ActivationReport> {
        self.serial(|service, mut transaction| async move {
            service.activate_inner(None, true, &mut transaction).await
        })
        .await
    }

    pub(super) async fn hot_reload(self: &Arc<Self>) -> Result<ReloadReport> {
        self.serial(|service, mut transaction| async move {
            service.current()?;
            Ok(service
                .activate_inner(None, true, &mut transaction)
                .await?
                .reload)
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

    /// Settle committed settings events in order after releasing the write transaction.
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
        self.serial(move |service, mut transaction| async move {
            let path = service.config_path.clone();
            check_stop(&service.control.stop)?;
            let saved = blocking((), move || write(&path)).await?;
            let (value, fingerprint, publish_commit) = match saved {
                SettingsWrite::Unchanged(value) => {
                    return Ok(SettingsActivation {
                        value,
                        activation: None,
                        publication_error: None,
                    });
                }
                SettingsWrite::Retry { value, fingerprint } => (value, fingerprint, false),
                SettingsWrite::Committed { value, fingerprint } => (value, fingerprint, true),
            };
            let activation = service
                .activate_inner(Some(fingerprint.clone()), true, &mut transaction)
                .await
                .unwrap_or_else(|error| ActivationReport {
                    reload: ReloadReport::failed(CONFIG, error.detail),
                    setup_mode_exited: false,
                });
            transaction.settle(&service).await;
            let publication_error = if publish_commit {
                invoke(publish(&value, &fingerprint, &activation))
                    .await
                    .err()
            } else {
                None
            };
            Ok(SettingsActivation {
                value,
                activation: Some(activation),
                publication_error,
            })
        })
        .await
    }

    pub(super) async fn serial<T, F, Fut>(self: &Arc<Self>, job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Self>, Transaction) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let transaction = tokio::select! {
            biased;
            () = self.control.stop.cancelled() => return Err(stopping()),
            guard = self.control.transaction.clone().lock_owned() => guard,
        };
        let task = {
            let _state = self.state.read().map_err(|_| state_error())?;
            check_stop(&self.control.stop)?;
            let service = self.clone();
            self.control.tasks.spawn(async move {
                job(
                    service,
                    Transaction {
                        write: Some(transaction),
                        settlement: None,
                    },
                )
                .await
            })
        };
        task.await.map_err(|_| state_error())?
    }

    async fn activate_inner(
        self: &Arc<Self>,
        expected: Option<String>,
        report_setup_failure: bool,
        transaction: &mut Transaction,
    ) -> Result<ActivationReport> {
        check_stop(&self.control.stop)?;
        let path = self.config_path.clone();
        let revision = expected.clone();
        let settings_revision = self
            .state
            .read()
            .map_err(|_| state_error())?
            .settings_revision;
        let read = blocking((), move || Ok(read_effective(&path, revision.as_deref()))).await?;
        match read {
            Ok((effective, fingerprint)) => {
                let activation = self
                    .activate_document(effective, expected.as_deref(), transaction)
                    .await?;
                if activation.reload.ok {
                    self.clear_activation_failure(&fingerprint, settings_revision)?;
                }
                Ok(activation)
            }
            Err(detail) => {
                let mut reload = ReloadReport::failed(CONFIG, detail);
                if matches!(self.mode()?, BootMode::Setup { .. }) {
                    if report_setup_failure {
                        self.record_setup_failure(&reload)?;
                    }
                    self.reconcile_fleet(None, &mut reload).await?;
                }
                Ok(ActivationReport {
                    reload,
                    setup_mode_exited: false,
                })
            }
        }
    }

    pub(super) async fn activate_document(
        self: &Arc<Self>,
        effective: Document,
        expected: Option<&str>,
        transaction: &mut Transaction,
    ) -> Result<ActivationReport> {
        check_stop(&self.control.stop)?;
        let mut report = ReloadReport::new();
        report.step(CONFIG, Ok(None));
        if let Err(error) = self.confirm_revision(expected).await {
            report.reject_revision(error);
            return Ok(ActivationReport {
                reload: report,
                setup_mode_exited: false,
            });
        }
        let (setup, generation) = {
            let state = self.state.read().map_err(|_| state_error())?;
            (
                matches!(state.mode, BootMode::Setup { .. }),
                state
                    .last_generation
                    .checked_add(1)
                    .ok_or_else(state_error)?,
            )
        };
        let setup_mode_exited = if setup {
            self.enter_setup(
                SetupCandidate::Disk {
                    effective,
                    generation,
                },
                expected,
                &mut report,
                transaction,
            )
            .await?
        } else {
            self.update_runtime(effective, generation, expected, &mut report, transaction)
                .await?;
            false
        };
        Ok(ActivationReport {
            reload: report,
            setup_mode_exited,
        })
    }

    async fn confirm_revision(&self, expected: Option<&str>) -> Result<()> {
        let Some(expected) = expected.map(str::to_owned) else {
            return Ok(());
        };
        let path = self.config_path.clone();
        blocking((), move || {
            let actual = config_fingerprint(&path)
                .map_err(|error| io_failure("verify the saved configuration revision", &error))?;
            if actual != expected {
                return Err(GatewayError::new(
                    ErrorKind::Conflict,
                    "config.yaml changed after the settings write",
                ));
            }
            Ok(())
        })
        .await
    }

    async fn update_runtime(
        &self,
        effective: Document,
        generation: u64,
        expected: Option<&str>,
        report: &mut ReloadReport,
        transaction: &mut Transaction,
    ) -> Result<()> {
        let auth = Arc::new(AuthPolicy::from_effective(&effective)?);
        let (cwd, home) = (self.cwd.clone(), self.home.clone());
        let (snapshot, command_result) = blocking((), move || {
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
        let runtime = self
            .state
            .read()
            .map_err(|_| state_error())?
            .runtime
            .clone();
        let provider = match &runtime {
            Some(runtime) => {
                effect(
                    stop,
                    runtime.reload.prepare_providers(snapshot.clone(), stop),
                )
                .await
            }
            None => Err(no_owner()),
        };
        if let Err(error) = self.confirm_revision(expected).await {
            report.reject_revision(error);
            return Ok(());
        }
        let mut publication = None;
        let publish = || {
            let mut state = self.state.write().map_err(|_| state_error())?;
            check_stop(stop)?;
            let provider_result = provider.and_then(|commit| commit());
            state.last_generation = generation;
            state.auth = Some(auth);
            let old_providers = if provider_result.is_ok() {
                state.providers.replace(snapshot.clone())
            } else {
                None
            };
            publication = Some((
                state.snapshot.replace(snapshot.clone()),
                old_providers,
                provider_result,
            ));
            Ok(())
        };
        match &runtime {
            Some(runtime) => runtime.reload.publish_configuration(Box::new(publish))?,
            None => publish()?,
        }
        let (old, old_providers, provider_result) =
            publication.expect("configuration publication must be synchronous");
        drop((old, old_providers));
        transaction.settle(self).await;
        auth_warning(&snapshot);
        self.reconcile_fleet(Some(&snapshot), report).await?;
        if let Some(runtime) = &runtime
            && let Err(error) =
                effect(stop, runtime.reload.configuration_changed(&snapshot, stop)).await
        {
            report.warn(error.detail, true);
        }
        report.step(COMMANDS, command_result);
        report.step(
            PROVIDER,
            provider_result.map(|count| Some(format!("rebuilt {count} provider(s)"))),
        );
        if let (Some(runtime), Some(owner)) = (runtime, self.installed()?) {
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
                    owner
                        .assembler
                        .configure_log(log_level(&snapshot.effective), stop),
                )
                .await
                .map(|()| None),
            );
        } else {
            for name in [RESOURCES, LOG] {
                report.step(name, Err(no_owner()));
            }
        }
        Ok(())
    }

    async fn enter_setup(
        self: &Arc<Self>,
        candidate: SetupCandidate,
        expected: Option<&str>,
        report: &mut ReloadReport,
        transaction: &mut Transaction,
    ) -> Result<bool> {
        let Some(installed) = self.installed()? else {
            report.step(LOG, Err(no_owner()));
            return Ok(false);
        };
        let mut scope = RuntimeScope::new(self.control.stop.child_token());
        let Some(prepared) = self
            .prepare(&installed, candidate, report, &mut scope)
            .await
        else {
            self.finish_failed_setup(scope, report).await?;
            return Ok(false);
        };
        if let Err(error) = self.confirm_revision(expected).await {
            report.reject_revision(error);
            self.finish_failed_setup(scope, report).await?;
            return Ok(false);
        }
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
                    .staged
                    .write()
                    .unwrap_or_else(|error| error.into_inner()) = None;
                let ready = scope.as_ref().expect("prepared scope").gate();
                state.scope = scope.take();
                state.snapshot = Some(snapshot.clone());
                state.providers = Some(snapshot.clone());
                state.auth = Some(auth);
                state.runtime = Some(runtime.clone());
                state.last_generation = snapshot.generation();
                state.mode = BootMode::Normal;
                ready.published.cancel();
            }
        }
        if let Some(scope) = scope {
            report.step(AUTH, check_stop(&self.control.stop).map(|()| None));
            self.finish_failed_setup(scope, report).await?;
            return Ok(false);
        }
        transaction.settle(self).await;
        report.step(AUTH, Ok(auth_warning(&snapshot)));
        self.reconcile_fleet(Some(&snapshot), report).await?;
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
        self.record_setup_failure(report)?;
        self.reconcile_fleet(None, report).await?;
        Ok(())
    }

    async fn prepare(
        self: &Arc<Self>,
        installed: &Installed,
        candidate: SetupCandidate,
        report: &mut ReloadReport,
        scope: &mut RuntimeScope,
    ) -> Option<Prepared> {
        let owner = installed.assembler.as_ref();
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
                match blocking((), move || {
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
            staged: RwLock::new(Some(snapshot.clone())),
            config: Arc::downgrade(self),
            stop: scope.stop().clone(),
        });
        let candidate = PendingRuntime {
            snapshot: snapshot.clone(),
            source: source.clone(),
            config: Arc::downgrade(self),
        };
        let runtime = match self.prepare_runtime(installed, &candidate, scope).await {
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
        installed: &Installed,
        candidate: &PendingRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<PreparedRuntime> {
        if let Some(warning) = self.close_scope().await? {
            super::warn_in_background(format!(
                "previous runtime drained with a flush error: {}",
                warning.detail
            ));
        }
        check_stop(scope.stop())?;
        invoke(async {
            let mut runtime = installed.assembler.assemble(candidate, scope).await?;
            if let Some((_, router)) = &installed.fleet {
                runtime.router = runtime.router.merge(router.clone());
            }
            Ok(runtime)
        })
        .await
    }

    fn record_setup_failure(&self, report: &ReloadReport) -> Result<()> {
        if let Some(step) = report.results.iter().rev().find(|item| !item.ok) {
            let detail = step.detail.as_deref().unwrap_or("failed");
            self.state.write().map_err(|_| state_error())?.mode = BootMode::Setup {
                reason: BootFailure::Invalid,
                problems: vec![Problem::document(format!("{}: {detail}", step.name))],
            };
        }
        Ok(())
    }

    async fn reconcile_fleet(
        &self,
        snapshot: Option<&Snapshot>,
        report: &mut ReloadReport,
    ) -> Result<()> {
        if let Some(installed) = self.installed()?
            && let Some((fleet, _)) = &installed.fleet
            && let Err(error) = fleet
                .reconcile_generation(snapshot.map(|snapshot| snapshot.generation()))
                .await
        {
            let detail = format!("Fleet reconciliation failed: {}", error.detail);
            report.warn(detail, true);
        }
        Ok(())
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
    /// Call at the ingress stop boundary, before cancelling transport or waiting for it.
    pub fn begin_shutdown(&self) -> Result<()> {
        let runtime = {
            let state = self.state.write().map_err(|_| state_error())?;
            self.control.stop.cancel();
            self.control.tasks.close();
            state.runtime.clone()
        };
        if let Some(runtime) = runtime {
            runtime.reload.stop_ingress();
        }
        Ok(())
    }

    /// Returns `Ok(Some(error))` when all owners joined but a final flush failed.
    /// `Err` means retained dependencies still require a drain retry.
    pub async fn drain_runtime(&self) -> Result<Option<GatewayError>> {
        self.begin_shutdown()?;
        self.control.tasks.wait().await;
        let _serial = self.control.transaction.lock().await;
        let old = {
            let mut state = self.state.write().map_err(|_| state_error())?;
            state.mode = BootMode::Setup {
                reason: BootFailure::Invalid,
                problems: vec![Problem::document("configuration service is stopping")],
            };
            (
                state.auth.take(),
                state.runtime.take(),
                state.providers.take(),
            )
        };
        drop(old);
        if let Some(installed) = self.installed()?
            && let Some((fleet, _)) = &installed.fleet
        {
            fleet.shutdown().await?;
        }
        let drained = self.close_scope().await?;
        let installed = {
            let mut state = self.state.write().map_err(|_| state_error())?;
            state.snapshot = None;
            state.installed.take()
        };
        drop(installed);
        Ok(drained)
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
        return Err(stopping());
    }
    Ok(())
}

fn stopping() -> GatewayError {
    GatewayError::new(ErrorKind::Unavailable, "configuration service is stopping")
}

pub(super) async fn invoke<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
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
        super::warn_in_background(message.clone());
    }
    warning
}

fn log_level(effective: &Document) -> &str {
    effective["log"]["level"].as_str().unwrap_or("WARNING")
}

fn read_effective(
    path: &Path,
    expected: Option<&str>,
) -> std::result::Result<(Document, String), String> {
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
        .map(|effective| (effective, disk.fingerprint))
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

#[cfg(test)]
mod scope_tests {
    use super::*;

    struct Owner(usize, Arc<std::sync::Mutex<Vec<usize>>>);

    #[async_trait]
    impl Shutdown for Owner {
        async fn shutdown(&self) -> Result<()> {
            self.1.lock().unwrap().push(self.0);
            Ok(())
        }
    }

    #[tokio::test]
    async fn runtime_drains_more_than_64_registered_owners_in_reverse_order() {
        let mut scope = RuntimeScope::new(CancellationToken::new());
        let closed = Arc::new(std::sync::Mutex::new(Vec::new()));
        for index in 0..68 {
            scope
                .register(Arc::new(Owner(index, closed.clone())))
                .unwrap();
        }
        assert!(scope.close().await.unwrap().is_none());
        assert!(scope.stop().is_cancelled());
        assert_eq!(*closed.lock().unwrap(), (0..68).rev().collect::<Vec<_>>());
    }
}
