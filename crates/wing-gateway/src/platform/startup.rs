use std::{
    ffi::OsString,
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{MatchedPath, Request, State},
    middleware::{self, Next},
    response::Response,
    routing::post,
};
use serde::Serialize;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::{
    boundary::{
        self, Shutdown,
        config::{Paths, PromptSource, ResourceSource},
        session::SessionPort,
        tools::ToolHosts,
    },
    config::{
        ActiveRuntime, Boot, BootFailure, BootMode, ConfigService, Resources, RuntimeConfigSource,
    },
};

use super::{
    BindAddress, DEFAULT_HOST, DEFAULT_PORT, ShutdownReason, ShutdownSignal, cors, error, gzip,
    health::health_router_since,
    instance::{INSTANCE_LOCKED, InstanceLock, LockError},
    logging::report,
    policy::{self, AccessMode, PolicySource, RequestPolicy, SetupProblem},
    ws,
};

#[derive(Clone)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

impl Default for Endpoint {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.into(),
            port: DEFAULT_PORT,
        }
    }
}

pub struct PlatformBoot {
    pub paths: Paths,
    pub endpoint: Option<Endpoint>,
    pub origins: Vec<String>,
    pub access: PolicySource,
}

impl PlatformBoot {
    /// Resolves CLI overrides against the real Boot and captures the restart-only CORS configuration.
    pub fn from_config(boot: &Boot, address: BindAddress) -> Result<Self, StartupError> {
        let endpoint = boot
            .bind_endpoint(address.host, address.port)
            .map_err(|_| StartupError::InvalidEndpoint)?;
        for warning in &boot.warnings {
            report(format_args!(
                "{warning}. Edit config.yaml and restart to fix."
            ));
        }
        let origins = match &boot.mode {
            BootMode::Normal => boot.source.snapshot()?.effective()["gateway"]["cors"]["origins"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect(),
            BootMode::Setup { reason, .. } => {
                report(format_args!(
                    "配置不可用（{}），进入修复模式",
                    boot_reason(*reason)
                ));
                Vec::new()
            }
        };
        let service = Arc::downgrade(&boot.service);
        let access: PolicySource = Arc::new(move || {
            service
                .upgrade()
                .ok_or_else(|| {
                    boundary::GatewayError::new(
                        boundary::ErrorKind::Unavailable,
                        "configuration service is closed",
                    )
                })?
                .access_mode()
        });
        Ok(Self {
            paths: boot.paths.clone(),
            endpoint: Some(Endpoint {
                host: endpoint.host,
                port: endpoint.port,
            }),
            origins,
            access,
        })
    }

    /// Standalone platform boot before the S7 service is installed.
    pub async fn unconfigured() -> Result<Self, StartupError> {
        let (paths, endpoint) = tokio::task::spawn_blocking(|| {
            let paths = resolve_paths()?;
            let endpoint = read_endpoint(&paths.core.join("config.yaml"));
            Ok::<_, io::Error>((paths, endpoint))
        })
        .await
        .map_err(io::Error::other)??;
        let problems: Arc<[SetupProblem]> = vec![SetupProblem {
            path: String::new(),
            message: "配置服务尚未装配".into(),
        }]
        .into();
        Ok(Self {
            paths,
            endpoint,
            origins: Vec::new(),
            access: Arc::new(move || Ok(AccessMode::Setup(problems.clone()))),
        })
    }
}

#[async_trait::async_trait]
impl PromptSource for ConfigService {
    async fn expand_prompt(
        &self,
        name: String,
        arguments: String,
    ) -> boundary::Result<Option<String>> {
        ConfigService::expand_prompt(self, name, arguments).await
    }
}

#[async_trait::async_trait]
impl ResourceSource for ConfigService {
    type Resources = Resources;

    async fn load_resources(
        self: Arc<Self>,
        workspace: Option<PathBuf>,
        skill_patterns: Vec<String>,
        rule_patterns: Vec<String>,
    ) -> boundary::Result<Self::Resources> {
        ConfigService::load_resources(&self, workspace, skill_patterns, rule_patterns).await
    }
}

#[async_trait::async_trait]
impl PromptSource for RuntimeConfigSource {
    async fn expand_prompt(
        &self,
        name: String,
        arguments: String,
    ) -> boundary::Result<Option<String>> {
        RuntimeConfigSource::expand_prompt(self, name, arguments).await
    }
}

#[async_trait::async_trait]
impl ResourceSource for RuntimeConfigSource {
    type Resources = Resources;

    async fn load_resources(
        self: Arc<Self>,
        workspace: Option<PathBuf>,
        skill_patterns: Vec<String>,
        rule_patterns: Vec<String>,
    ) -> boundary::Result<Self::Resources> {
        RuntimeConfigSource::load_resources(&self, workspace, skill_patterns, rule_patterns).await
    }
}

fn boot_reason(reason: BootFailure) -> &'static str {
    match reason {
        BootFailure::MissingFile => "missing_file",
        BootFailure::ParseError => "parse_error",
        BootFailure::Invalid => "invalid",
        BootFailure::TemplateCreated => "template_created",
    }
}

pub struct PlatformContext {
    pub paths: Paths,
    pub listen_addr: SocketAddr,
    pub(super) started: Instant,
    pub policy: RequestPolicy,
    pub stop: CancellationToken,
    attempt_stop: CancellationToken,
    pub(super) background_failed: CancellationToken,
    data_lock: Weak<Mutex<InstanceLock>>,
    pub(super) log_cleanup: Arc<StartupCleanup>,
    pub(super) transport_counts: Arc<super::http::TransportCounts>,
    attempt_cleanup: Arc<StartupCleanup>,
    process_cleanup: Arc<StartupCleanup>,
}

impl PlatformContext {
    pub(super) async fn storage_paths(&self) -> boundary::Result<Paths> {
        use boundary::{ErrorKind, GatewayError};
        let lock = self
            .data_lock
            .upgrade()
            .ok_or_else(|| GatewayError::new(ErrorKind::Unavailable, "instance lock is closed"))?;
        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move || lock.lock().unwrap().storage_paths(&paths))
            .await
            .map_err(|error| GatewayError::new(ErrorKind::Internal, error.to_string()))?
            .map_err(|error| GatewayError {
                kind: ErrorKind::Unavailable,
                detail: "locked storage directory unavailable".into(),
                source: Some(error.into()),
            })
    }

    /// Cancels on gateway shutdown or before a failed operational attempt is drained for repair.
    pub fn assembly_stop(&self) -> CancellationToken {
        self.attempt_stop.clone()
    }

    /// Registers a driver for the current operating attempt before it can start work.
    pub fn register_shutdown(&self, handle: Arc<dyn Shutdown>) -> boundary::Result<()> {
        self.attempt_cleanup.register(handle)
    }

    /// Registers a gateway-level owner that remains available in repair mode.
    pub fn register_process_shutdown(&self, handle: Arc<dyn Shutdown>) -> boundary::Result<()> {
        self.process_cleanup.register(handle)
    }
}

pub(super) struct StartupCleanup {
    handles: Mutex<Option<Vec<Arc<dyn Shutdown>>>>,
}

impl StartupCleanup {
    fn new() -> Self {
        Self {
            handles: Mutex::new(Some(Vec::new())),
        }
    }

    pub(super) fn register(&self, handle: Arc<dyn Shutdown>) -> boundary::Result<()> {
        let mut handles = self.handles.lock().expect("startup cleanup poisoned");
        let handles = handles.as_mut().ok_or_else(|| {
            boundary::GatewayError::new(
                boundary::ErrorKind::Cancelled,
                "gateway startup cleanup already began",
            )
        })?;
        handles.push(handle);
        Ok(())
    }

    fn take(&self) -> Vec<Arc<dyn Shutdown>> {
        self.handles
            .lock()
            .expect("startup cleanup poisoned")
            .take()
            .unwrap_or_default()
    }
}

#[derive(Default)]
pub struct PlatformRoutes {
    pub routers: Vec<Router>,
    /// Replacement access source if service assembly selects repair mode.
    pub access: Option<PolicySource>,
    /// Handles in dependency order. Shutdown joins them in reverse order.
    pub shutdown: Vec<Arc<dyn Shutdown>>,
}

#[derive(Default)]
pub struct WebSocketServices {
    pub sessions: Option<Arc<dyn SessionPort>>,
    pub tool_hosts: Option<Arc<dyn ToolHosts>>,
}

impl PlatformRoutes {
    /// Describes a recoverable assembly failure without publishing its underlying error detail.
    pub fn repair(step: &'static str, failure: &boundary::GatewayError) -> Self {
        let problems: Arc<[SetupProblem]> = [SetupProblem {
            path: String::new(),
            message: format!("配置合法但运行时装配失败：{step}: {:?}", failure.kind),
        }]
        .into();
        Self {
            access: Some(Arc::new(move || Ok(AccessMode::Setup(problems.clone())))),
            ..Self::default()
        }
    }

    /// Mount the WebSocket route once and return the registry used by domain routes.
    /// Add the domain shutdown handles first so the registry closes before its dependencies.
    pub fn mount_websocket(
        &mut self,
        context: &PlatformContext,
        services: WebSocketServices,
    ) -> Arc<ws::Registry> {
        let (router, registry) = ws::with_request_policy(ws::Dependencies {
            authenticate: context.policy.ws_authorizer(),
            sessions: services.sessions,
            tool_hosts: services.tool_hosts,
        });
        self.routers.push(router);
        self.shutdown.push(registry.clone());
        registry
    }
}

#[derive(Debug, Error)]
pub enum StartupError {
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("gateway configuration failed: {0}")]
    Configuration(boundary::GatewayError),
    #[error("gateway.port must be in 0..=65535 to bind")]
    InvalidEndpoint,
    #[error("gateway services failed")]
    Services(#[from] boundary::GatewayError),
}

impl StartupError {
    pub fn exit_code(&self) -> u8 {
        if matches!(self, Self::Lock(LockError::Occupied(_))) {
            INSTANCE_LOCKED
        } else {
            1
        }
    }
}

pub fn resolve_paths() -> io::Result<Paths> {
    resolve_paths_from(
        std::env::var_os("WING_HOME"),
        std::env::var_os("WING_SESSIONS_PATH"),
        dirs::home_dir(),
    )
}

fn resolve_paths_from(
    wing: Option<OsString>,
    sessions: Option<OsString>,
    home: Option<PathBuf>,
) -> io::Result<Paths> {
    let base = match wing.filter(|value| !value.is_empty()) {
        Some(base) => expand_home(base, home.as_deref())?,
        None => home
            .as_ref()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "could not locate the home directory",
                )
            })?
            .join(".wing"),
    };
    let core = base.join("core");
    let sessions = sessions
        .filter(|value| !value.is_empty())
        .map(|path| expand_home(path, home.as_deref()))
        .transpose()?
        .unwrap_or_else(|| core.join("sessions"));
    Ok(Paths { core, sessions })
}

fn expand_home(value: OsString, home: Option<&Path>) -> io::Result<PathBuf> {
    let path = PathBuf::from(value);
    let Some(std::path::Component::Normal(first)) = path.components().next() else {
        return Ok(path);
    };
    let Some(user) = first.as_encoded_bytes().strip_prefix(b"~") else {
        return Ok(path);
    };
    let base = if user.is_empty() {
        home.map(Path::to_owned).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "could not locate the home directory",
            )
        })?
    } else {
        user_home(user)?
    };
    let suffix = path.strip_prefix(first).expect("first path component");
    Ok(if suffix.as_os_str().is_empty() {
        base
    } else {
        base.join(suffix)
    })
}

#[cfg(unix)]
fn user_home(user: &[u8]) -> io::Result<PathBuf> {
    use std::{
        ffi::{CStr, CString},
        mem::MaybeUninit,
        os::unix::ffi::OsStrExt,
        ptr,
    };

    let username = CString::new(user)?;
    let mut scratch = vec![0u8; 4096];
    loop {
        let mut pwd = MaybeUninit::<libc::passwd>::uninit();
        let mut entry = ptr::null_mut();
        // libc writes to these owned buffers and returns a pointer valid until scratch changes.
        let result = unsafe {
            libc::getpwnam_r(
                username.as_ptr(),
                pwd.as_mut_ptr(),
                scratch.as_mut_ptr().cast(),
                scratch.len(),
                &mut entry,
            )
        };
        if result == libc::ERANGE {
            let size = scratch
                .len()
                .checked_mul(2)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EOVERFLOW))?;
            scratch
                .try_reserve_exact(size - scratch.len())
                .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
            scratch.resize(size, 0);
            continue;
        }
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        if entry.is_null() {
            break;
        }
        // A populated passwd result may contain an empty home; treat that as unavailable.
        let directory = unsafe { (*entry).pw_dir };
        if !directory.is_null() {
            let path = unsafe { CStr::from_ptr(directory) }.to_bytes();
            if !path.is_empty() {
                return Ok(PathBuf::from(std::ffi::OsStr::from_bytes(path)));
            }
        }
        break;
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "could not expand the specified user's home directory",
    ))
}

#[cfg(not(unix))]
fn user_home(_: &[u8]) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "named home directory lookup requires POSIX accounts",
    ))
}

fn read_endpoint(path: &Path) -> Option<Endpoint> {
    use serde_yaml_ng::Value;
    let file = std::fs::File::open(path).ok()?;
    let document: Value = serde_yaml_ng::from_reader(file).ok()?;
    let document = document.as_mapping()?;
    let Some(gateway) = document.get("gateway").filter(|value| !value.is_null()) else {
        return Some(Endpoint::default());
    };
    let gateway = gateway.as_mapping()?;
    let host = match gateway.get("host") {
        Some(Value::String(host)) if !host.is_empty() => host.clone(),
        Some(_) => return None,
        None => DEFAULT_HOST.to_owned(),
    };
    let port = match gateway.get("port") {
        Some(port) => u16::try_from(port.as_u64()?).ok()?,
        None => DEFAULT_PORT,
    };
    Some(Endpoint { host, port })
}

pub fn app_router(policy: RequestPolicy, stop: CancellationToken, routers: Vec<Router>) -> Router {
    app_router_at(
        policy,
        ShutdownIntent {
            stop,
            config: None,
            reason: Arc::default(),
        },
        routers,
        Instant::now(),
    )
}

fn app_router_at(
    policy: RequestPolicy,
    intent: ShutdownIntent,
    routers: Vec<Router>,
    started: Instant,
) -> Router {
    let mut router = routers.into_iter().fold(
        health_router_since(started).merge(super::diagnostics::routes()),
        Router::merge,
    );
    if intent.config.is_some() {
        router = router.fallback(dispatch_runtime);
    }
    router
        .route("/api/shutdown", post(shutdown).with_state(intent))
        .method_not_allowed_fallback(error::method_not_allowed)
        .layer(middleware::from_fn_with_state(
            gzip::Workers::default(),
            gzip::apply,
        ))
        .layer(middleware::from_fn_with_state(
            policy.clone(),
            policy::guard,
        ))
        .layer(middleware::from_fn_with_state(policy, cors::apply))
}

pub(super) async fn dispatch_runtime(request: Request) -> Response {
    let Some(runtime) = request.extensions().get::<ActiveRuntime>() else {
        return error::not_found().await;
    };
    let path = request.uri().path();
    let fleet = path
        .strip_prefix("/m/")
        .filter(|tail| !tail.is_empty())
        .map(|tail| match tail.split_once('/') {
            None => "/m/{alias}",
            Some((_, "")) => "/m/{alias}/",
            Some(_) => "/m/{alias}/{*path}",
        });
    let mut response = runtime
        .router
        .clone()
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {});
    if let Some(fleet) = fleet {
        response.extensions_mut().insert(FleetRoute(fleet));
    }
    response
}

#[derive(Clone, Copy)]
struct FleetRoute(&'static str);

pub(super) async fn identify_http_route(request: Request, next: Next) -> Response {
    let route = request.extensions().get::<MatchedPath>().cloned();
    let mut response = next.run(request).await;
    if let Some(route) = route {
        response.extensions_mut().insert(route);
    }
    response
}

#[derive(Serialize)]
struct ShutdownResponse {
    status: &'static str,
}

#[derive(Clone)]
struct ShutdownIntent {
    stop: CancellationToken,
    config: Option<Arc<ConfigService>>,
    reason: Arc<OnceLock<ShutdownReason>>,
}

impl ShutdownIntent {
    fn begin(&self, reason: ShutdownReason) {
        let _ = self.reason.set(reason);
        if let Some(config) = &self.config
            && let Err(error) = config.begin_shutdown()
        {
            tracing::error!(kind = ?error.kind, "configuration shutdown could not begin");
        }
        self.stop.cancel();
    }
}

async fn shutdown(State(intent): State<ShutdownIntent>) -> Json<ShutdownResponse> {
    intent.begin(ShutdownReason::Http);
    Json(ShutdownResponse {
        status: "shutting_down",
    })
}

pub async fn run_gateway<F, Fut>(
    address: BindAddress,
    boot: PlatformBoot,
    assemble: F,
) -> Result<(), StartupError>
where
    F: FnOnce(PlatformContext) -> Fut,
    Fut: Future<Output = boundary::Result<PlatformRoutes>>,
{
    run_gateway_with_config(address, boot, None, assemble)
        .await
        .map(drop)
}

pub(super) async fn run_gateway_with_config<F, Fut>(
    address: BindAddress,
    boot: PlatformBoot,
    config: Option<Arc<ConfigService>>,
    assemble: F,
) -> Result<ShutdownReason, StartupError>
where
    F: FnOnce(PlatformContext) -> Fut,
    Fut: Future<Output = boundary::Result<PlatformRoutes>>,
{
    let signals = ShutdownSignal::install()?;
    raise_nofile();
    run_with_signal(
        address,
        boot,
        assemble,
        signals.wait_reason(),
        Duration::from_secs(5),
        config,
    )
    .await
}

async fn run_with_signal<F, Fut, S>(
    address: BindAddress,
    boot: PlatformBoot,
    assemble: F,
    signal: S,
    startup_grace: Duration,
    config: Option<Arc<ConfigService>>,
) -> Result<ShutdownReason, StartupError>
where
    F: FnOnce(PlatformContext) -> Fut,
    Fut: Future<Output = boundary::Result<PlatformRoutes>>,
    S: Future<Output = io::Result<ShutdownReason>>,
{
    let intent = ShutdownIntent {
        stop: CancellationToken::new(),
        config,
        reason: Arc::default(),
    };
    let running = run_until_stopped(address, boot, assemble, intent.clone(), startup_grace);
    tokio::pin!(running);
    let result = tokio::select! {
        result = &mut running => result,
        signal = signal => {
            intent.begin(signal.as_ref().copied().unwrap_or(ShutdownReason::StartupOrTransport));
            let settled = running.await;
            signal.map_err(StartupError::from).and(settled)
        }
    };
    result.map(|()| {
        intent
            .reason
            .get()
            .copied()
            .unwrap_or(ShutdownReason::StartupOrTransport)
    })
}

async fn run_until_stopped<F, Fut>(
    address: BindAddress,
    boot: PlatformBoot,
    assemble: F,
    intent: ShutdownIntent,
    startup_grace: Duration,
) -> Result<(), StartupError>
where
    F: FnOnce(PlatformContext) -> Fut,
    Fut: Future<Output = boundary::Result<PlatformRoutes>>,
{
    let started = Instant::now();
    let stop = &intent.stop;
    let endpoint = boot.endpoint.unwrap_or_default();
    let host = address.host.unwrap_or(endpoint.host);
    let port = address.port.unwrap_or(endpoint.port);
    let lock_paths = boot.paths.clone();
    let lock_host = host.clone();
    let lock = tokio::task::spawn_blocking(move || {
        InstanceLock::acquire_startup(&lock_paths, &lock_host, port)
    })
    .await
    .map_err(io::Error::other)??;
    let resolver_jobs = tokio_util::task::TaskTracker::new();
    let listener = {
        let bind = BindAddress {
            host: Some(host.clone()),
            port: Some(port),
        }
        .bind_tracked(&resolver_jobs);
        tokio::select! {
            biased;
            () = stop.cancelled() => None,
            bound = bind => Some(bound?),
        }
    };
    let Some(listener) = listener else {
        resolver_jobs.close();
        resolver_jobs.wait().await;
        return Ok(());
    };
    let listen_addr = listener.local_addr()?;
    let lock = if port == 0 {
        let host = host.clone();
        tokio::task::spawn_blocking(move || {
            let mut lock = lock;
            lock.publish(&host, listen_addr.port())?;
            Ok::<_, LockError>(lock)
        })
        .await
        .map_err(io::Error::other)??
    } else {
        lock
    };
    if stop.is_cancelled() {
        return Ok(());
    }

    let lock = Arc::new(Mutex::new(lock));
    let policy = RequestPolicy::pending(host);
    let attempt_stop = stop.child_token();
    let attempt_cleanup = Arc::new(StartupCleanup::new());
    let process_cleanup = Arc::new(StartupCleanup::new());
    let background_failed = CancellationToken::new();
    let log_cleanup = Arc::new(StartupCleanup::new());
    let transport_counts = Arc::new(super::http::TransportCounts::default());
    let context = PlatformContext {
        paths: boot.paths,
        listen_addr,
        started,
        policy: policy.clone(),
        stop: stop.clone(),
        attempt_stop: attempt_stop.clone(),
        background_failed: background_failed.clone(),
        data_lock: Arc::downgrade(&lock),
        log_cleanup: log_cleanup.clone(),
        transport_counts: transport_counts.clone(),
        attempt_cleanup: attempt_cleanup.clone(),
        process_cleanup: process_cleanup.clone(),
    };
    let assembled = {
        let future = assemble(context);
        tokio::pin!(future);
        tokio::select! {
            outcome = &mut future => outcome.map_err(StartupError::from),
            () = stop.cancelled() => match tokio::time::timeout(startup_grace, &mut future).await {
                Ok(outcome) => outcome.map_err(StartupError::from),
                Err(_) => {
                    report(format_args!("startup assembly is still draining after shutdown"));
                    future.await.map_err(StartupError::from)
                }
            }
        }
    };
    let mut attempt = attempt_cleanup.take();
    let mut shutdown = process_cleanup.take();
    let result = match assembled {
        Ok(routes) => {
            let selected_access = routes.access.is_some();
            let access = routes.access.unwrap_or(boot.access);
            let startup_access = access();
            let drained =
                if selected_access && let Ok(AccessMode::Setup(problems)) = &startup_access {
                    attempt_stop.cancel();
                    let outcome = close_services(std::mem::take(&mut attempt), Ok(())).await;
                    report(format_args!("{}", policy::setup_detail(problems)));
                    outcome
                } else {
                    Ok(())
                };
            shutdown.extend(attempt);
            shutdown.extend(routes.shutdown);
            if stop.is_cancelled() || drained.is_err() {
                drop(listener);
                drained
            } else {
                let operational = matches!(startup_access, Ok(AccessMode::Operational(_)));
                policy.install(boot.origins, access, operational);
                let mut router =
                    app_router_at(policy.clone(), intent.clone(), routes.routers, started);
                if let Some(config) = &intent.config {
                    router =
                        router.layer(middleware::from_fn_with_state(policy, observe_process_http));
                    router = config.pin_transport(router);
                }
                report(format_args!("listening on {listen_addr}"));
                let on_stop = intent.clone();
                let serving = super::http::serve_with_shutdown(
                    listener,
                    router,
                    stop.clone(),
                    transport_counts,
                    move || on_stop.begin(ShutdownReason::Listener),
                );
                tokio::pin!(serving);
                tokio::select! {
                    biased;
                    () = background_failed.cancelled() => {
                        intent.begin(ShutdownReason::BackgroundFailure);
                        if let Err(error) = serving.await {
                            tracing::error!(%error, "HTTP shutdown after background failure");
                        }
                        Err(boundary::GatewayError::new(
                            boundary::ErrorKind::Unavailable,
                            "gateway background worker stopped unexpectedly",
                        ).into())
                    }
                    result = &mut serving => result.map_err(StartupError::from),
                }
            }
        }
        Err(error) => {
            drop(listener);
            shutdown.extend(attempt);
            if stop.is_cancelled()
                && matches!(&error, StartupError::Services(error) if error.kind == boundary::ErrorKind::Cancelled)
            {
                Ok(())
            } else {
                Err(error)
            }
        }
    };
    intent.begin(ShutdownReason::StartupOrTransport);
    let result = if let Some(config) = &intent.config {
        result.and(drain_config(config).await)
    } else {
        result
    };
    let result = close_services(shutdown, result).await;
    drop(lock);
    let result = close_services(log_cleanup.take(), result).await;
    let reason = intent.reason.get().expect("shutdown has begun").label();
    report(format_args!(
        "shutdown finished (reason={reason}, settled={})",
        result.is_ok()
    ));
    result
}

async fn drain_config(config: &ConfigService) -> Result<(), StartupError> {
    loop {
        match config.drain_runtime().await {
            Ok(drained) => return drained.map_or(Ok(()), |error| Err(error.into())),
            Err(error) => {
                tracing::error!(kind = ?error.kind, "runtime still owns dependencies; retaining the instance lock");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn observe_process_http(
    State(policy): State<RequestPolicy>,
    request: Request,
    next: Next,
) -> Response {
    if request.uri().path() == "/metrics" {
        return next.run(request).await;
    }
    let started = Instant::now();
    let method = request.method().clone();
    let outer = request.extensions().get::<MatchedPath>().cloned();
    let response = next.run(request).await;
    let Some(metrics) = policy.metrics() else {
        return response;
    };
    let route = response
        .extensions()
        .get::<MatchedPath>()
        .cloned()
        .or(outer);
    let fleet = response.extensions().get::<FleetRoute>().copied();
    let status = response.status().as_u16();
    let completed = move || {
        metrics.http_completed(
            method.as_str(),
            route
                .as_ref()
                .map(MatchedPath::as_str)
                .or(fleet.map(|route| route.0)),
            status,
            started.elapsed(),
        )
    };
    response.map(|body| super::http::on_body_complete(body, completed))
}

async fn close_services(
    handles: Vec<Arc<dyn Shutdown>>,
    mut result: Result<(), StartupError>,
) -> Result<(), StartupError> {
    for service in handles.into_iter().rev() {
        let name = service.shutdown_name();
        let shutdown = service.shutdown();
        tokio::pin!(shutdown);
        let outcome = match tokio::time::timeout(Duration::from_secs(5), &mut shutdown).await {
            Ok(result) => result,
            Err(_) => {
                report(format_args!(
                    "{name} shutdown exceeded five seconds; waiting for cleanup"
                ));
                shutdown.await
            }
        };
        if let Err(error) = outcome {
            tracing::error!(service = name, kind = ?error.kind, "gateway service shutdown failed");
            if result.is_ok() {
                result = Err(error.into());
            }
        }
    }
    result
}

#[cfg(unix)]
const NOFILE_FLOOR: libc::rlim_t = 16384;

#[cfg(unix)]
fn raise_nofile() {
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // These calls use an initialized rlimit and affect only this process.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) } != 0 {
        report(format_args!(
            "cannot read the fd limit: {}",
            io::Error::last_os_error()
        ));
        return;
    }
    let target = NOFILE_FLOOR.min(limits.rlim_max);
    if limits.rlim_cur == libc::RLIM_INFINITY || limits.rlim_cur < target {
        let new = libc::rlimit {
            rlim_cur: target,
            rlim_max: limits.rlim_max,
        };
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &new) } == 0 {
            limits = new;
            if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) } != 0 {
                limits = new;
            }
        } else {
            report(format_args!(
                "cannot change the fd limit: {}",
                io::Error::last_os_error()
            ));
        }
    }
    if limits.rlim_cur < NOFILE_FLOOR {
        report(format_args!(
            "fd soft limit {} is below {NOFILE_FLOOR} (hard limit {}); check ulimit -Hn",
            limits.rlim_cur, limits.rlim_max
        ));
    }
}

#[cfg(unix)]
pub(super) fn report_nofile() {
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) } == 0 {
        tracing::info!(
            "fd soft limit: {} (hard={}, floor={NOFILE_FLOOR})",
            limits.rlim_cur,
            limits.rlim_max
        );
    }
}

#[cfg(not(unix))]
fn raise_nofile() {}

#[cfg(not(unix))]
pub(super) fn report_nofile() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_overrides_follow_base_order() {
        let home = Some(PathBuf::from("/fixture/home"));
        let paths = resolve_paths_from(None, None, home.clone()).unwrap();
        assert_eq!(paths.core, Path::new("/fixture/home/.wing/core"));
        assert_eq!(paths.sessions, paths.core.join("sessions"));
        let override_ =
            resolve_paths_from(Some("~/wing".into()), Some("~/external".into()), home).unwrap();
        assert_eq!(override_.core, Path::new("/fixture/home/wing/core"));
        assert_eq!(override_.sessions, Path::new("/fixture/home/external"));
        assert!(resolve_paths_from(Some("".into()), Some("".into()), None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn named_home_is_resolved_or_rejected() {
        let root_home = user_home(b"root").unwrap();
        let paths = resolve_paths_from(
            Some("~root/wing".into()),
            Some("~root/sessions".into()),
            None,
        )
        .unwrap();
        assert_eq!(paths.core, root_home.join("wing/core"));
        assert_eq!(paths.sessions, root_home.join("sessions"));
        let invalid = resolve_paths_from(
            Some("~wing-fixture-no-such-account/sandbox".into()),
            None,
            None,
        );
        assert_eq!(invalid.unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_assembly_and_assembly_failure_join_registered_services() {
        for (cancel_by_signal, stalled) in [(true, false), (false, false), (true, true)] {
            use std::sync::atomic::{AtomicBool, Ordering};
            use tokio::sync::oneshot;

            struct Handle {
                stop: CancellationToken,
                paths: Paths,
                called: Arc<AtomicBool>,
            }
            #[async_trait::async_trait]
            impl Shutdown for Handle {
                async fn shutdown(&self) -> boundary::Result<()> {
                    assert!(self.stop.is_cancelled());
                    assert!(matches!(
                        InstanceLock::acquire(&self.paths, DEFAULT_HOST, 0),
                        Err(LockError::Occupied(_))
                    ));
                    self.called.store(true, Ordering::SeqCst);
                    Ok(())
                }
            }

            let tmp = tempfile::tempdir().unwrap();
            let paths = Paths {
                core: tmp.path().join("core"),
                sessions: tmp.path().join("sessions"),
            };
            let (signal, received) = oneshot::channel();
            let (finish_assembly, can_finish) = oneshot::channel();
            let (bound, port) = oneshot::channel();
            let called = Arc::new(AtomicBool::new(false));
            let cleanup = called.clone();
            let env = PlatformBoot {
                paths: paths.clone(),
                endpoint: None,
                origins: Vec::new(),
                access: Arc::new(|| Ok(AccessMode::Setup(Vec::new().into()))),
            };
            let mut server = tokio::spawn(run_with_signal(
                BindAddress {
                    host: None,
                    port: Some(0),
                },
                env,
                move |context| async move {
                    context.register_shutdown(Arc::new(Handle {
                        stop: context.stop.clone(),
                        paths: context.paths.clone(),
                        called: cleanup,
                    }))?;
                    bound.send(context.listen_addr).unwrap();
                    if cancel_by_signal {
                        context.stop.cancelled().await;
                        if stalled {
                            can_finish.await.unwrap();
                            assert!(matches!(
                                InstanceLock::acquire(&context.paths, DEFAULT_HOST, 0),
                                Err(LockError::Occupied(_))
                            ));
                        }
                        return Err(boundary::GatewayError::new(
                            boundary::ErrorKind::Cancelled,
                            "cancelled",
                        ));
                    }
                    Err(boundary::GatewayError::new(
                        boundary::ErrorKind::Internal,
                        "assembly failed",
                    ))
                },
                async {
                    let _ = received.await;
                    Ok(ShutdownReason::Terminate)
                },
                if stalled {
                    Duration::ZERO
                } else {
                    Duration::from_secs(1)
                },
                None,
            ));
            let address = port.await.unwrap();
            if cancel_by_signal {
                signal.send(()).unwrap();
            }
            if stalled {
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), &mut server)
                        .await
                        .is_err()
                );
                assert!(!called.load(Ordering::SeqCst));
                finish_assembly.send(()).unwrap();
            }
            let result = tokio::time::timeout(Duration::from_secs(4), server)
                .await
                .unwrap()
                .unwrap();
            if cancel_by_signal {
                assert_eq!(result.unwrap(), ShutdownReason::Terminate);
            } else {
                assert!(result.is_err());
            }
            assert!(called.load(Ordering::SeqCst));
            assert!(tokio::net::TcpListener::bind(address).await.is_ok());
            assert!(InstanceLock::acquire(&paths, DEFAULT_HOST, 0).is_ok());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unexpected_worker_exit_closes_listener_and_drains_before_releasing_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths {
            core: tmp.path().join("core"),
            sessions: tmp.path().join("sessions"),
        };
        let (bound, ready) = tokio::sync::oneshot::channel();
        let boot = PlatformBoot {
            paths: paths.clone(),
            endpoint: None,
            origins: Vec::new(),
            access: Arc::new(|| {
                Ok(AccessMode::Operational(Arc::new(
                    crate::platform::AuthPolicy::default(),
                )))
            }),
        };
        let serving = tokio::spawn(run_with_signal(
            BindAddress {
                host: None,
                port: Some(0),
            },
            boot,
            |context| async move {
                bound
                    .send((context.listen_addr, context.background_failed))
                    .unwrap();
                Ok(PlatformRoutes::default())
            },
            std::future::pending(),
            Duration::from_secs(1),
            None,
        ));
        let (address, failed) = ready.await.unwrap();
        let response = reqwest::get(format!("http://{address}/api/health"))
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert!(matches!(
            InstanceLock::acquire(&paths, DEFAULT_HOST, 0),
            Err(LockError::Occupied(_))
        ));
        failed.cancel();
        assert!(
            matches!(serving.await.unwrap(), Err(StartupError::Services(error)) if error.kind == boundary::ErrorKind::Unavailable)
        );
        assert!(tokio::net::TcpListener::bind(address).await.is_ok());
        assert!(InstanceLock::acquire(&paths, DEFAULT_HOST, 0).is_ok());
    }

    #[test]
    fn endpoint_reads_only_its_segment_and_falls_back_atomically() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.yaml");
        assert!(read_endpoint(&config).is_none());
        std::fs::write(
            &config,
            "providers: []\ngateway: {host: '::1', port: 45555, auth: ignored}\n",
        )
        .unwrap();
        let endpoint = read_endpoint(&config).unwrap();
        assert_eq!((endpoint.host.as_str(), endpoint.port), ("::1", 45555));
        for bad in [
            "gateway: {host: '::1', port: true}",
            "gateway: {host: 9, port: 7}",
            "gateway: []",
        ] {
            std::fs::write(&config, bad).unwrap();
            assert!(read_endpoint(&config).is_none());
        }
        std::fs::write(&config, "gateway: {port: 34567}").unwrap();
        let endpoint = read_endpoint(&config).unwrap();
        assert_eq!(
            (endpoint.host.as_str(), endpoint.port),
            (DEFAULT_HOST, 34567)
        );
    }
}

#[cfg(all(test, unix))]
mod boot_tests {
    use std::{path::Path, process::Command};

    use axum::http::{HeaderMap, StatusCode};
    use tower::ServiceExt;

    use super::*;

    const CHILD: &str = "WING_PLATFORM_BOOT_TEST_ROOT";
    const MINIMAL: &str = include_str!("../config/fixtures/minimal.yaml");

    fn config(key: &str, origin: &str, commands: &Path) -> String {
        format!(
            "{MINIMAL}\ngateway: {{host: '::1', port: 23456, auth: {{enabled: true, keys: [{{key: '{key}'}}]}}, cors: {{origins: ['{origin}']}}}}\ncommands: {{paths: ['{}']}}\n",
            commands.display()
        )
    }

    #[tokio::test]
    async fn config_generations_drive_requests_and_commands_with_startup_cors() {
        if let Some(root) = std::env::var_os(CHILD) {
            check_config_reload_and_ports(Path::new(&root)).await;
            return;
        }
        isolated_boot_test("config_generations_drive_requests_and_commands_with_startup_cors");
    }

    fn isolated_boot_test(name: &str) {
        let root = tempfile::tempdir().unwrap();
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("platform::startup::boot_tests::{name}"),
                "--nocapture",
            ])
            .env(CHILD, root.path())
            .env("HOME", root.path())
            .env("WING_HOME", root.path().join("wing"))
            .env("WING_SESSIONS_PATH", root.path().join("sessions"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[tokio::test]
    async fn session_info_retains_accepted_metadata_across_reload() {
        let Some(root) = std::env::var_os(CHILD) else {
            isolated_boot_test("session_info_retains_accepted_metadata_across_reload");
            return;
        };
        let file = Path::new(&root).join("wing/core/config.yaml");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let initial = MINIMAL.replace(
            "  - name: probe/default",
            "  - name: probe/default\n    display_name: Original",
        );
        std::fs::write(&file, &initial).unwrap();
        let reserved = std::net::TcpListener::bind((DEFAULT_HOST, 0)).unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        let serving = tokio::spawn(super::super::run_with_shutdown_reason(BindAddress {
            host: Some(DEFAULT_HOST.into()),
            port: Some(address.port()),
        }));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = |path: &str| format!("http://{address}{path}");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if client
                    .get(url("/api/tools"))
                    .send()
                    .await
                    .is_ok_and(|res| res.status().is_success())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let post = |path: &str| client.post(url(path)).json(&serde_json::json!({}));
        let opened: serde_json::Value = post("/api/session/create")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = opened["session_id"].as_str().unwrap();
        let info = || async {
            client
                .get(url("/api/session/info"))
                .query(&[("session_id", id)])
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        };
        let reload = |document: String| async {
            std::fs::write(&file, document).unwrap();
            post("/api/system/reload")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        };
        let original = info().await;
        assert_eq!(original["model_display_name"], "Original");
        assert_eq!(original["api_url"], "http://127.0.0.1:38441/v1");
        let next = initial
            .replace("Original", "Accepted")
            .replace("38441/v1", "38441/v2?key=synthetic#private");
        assert_eq!(reload(next.clone()).await["ok"], true);
        let accepted = info().await;
        assert_eq!(accepted["model_display_name"], "Accepted");
        assert_eq!(accepted["api_url"], "http://127.0.0.1:38441/v2");
        let invalid = next
            .replace("Accepted", "Rejected")
            .replace("http://127.0.0.1:38441/v2?key=synthetic#private", "':::'");
        assert_eq!(reload(invalid).await["ok"], false);
        let retained = info().await;
        assert_eq!(
            retained["model_display_name"],
            accepted["model_display_name"]
        );
        assert_eq!(retained["api_url"], accepted["api_url"]);
        let replacement = initial
            .replace("name: probe\n", "name: replacement\n")
            .replace("probe/default", "other/model");
        assert_eq!(reload(replacement).await["ok"], true);
        let removed = info().await;
        assert_eq!(removed["provider_name"], "probe");
        assert_eq!(removed["api_url"], accepted["api_url"]);
        post("/api/shutdown")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(serving.await.unwrap().unwrap(), ShutdownReason::Http);
    }

    async fn check_config_reload_and_ports(root: &Path) {
        let file = root.join("wing/core/config.yaml");
        let cmd = root.join("cmd.md");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&cmd, "---\nname: live\n---\ninitial $ARGUMENTS\n").unwrap();
        std::fs::write(&file, config("original", "https://startup.test", &cmd)).unwrap();
        let legacy = PlatformBoot::unconfigured().await.unwrap();
        assert_eq!(legacy.paths.sessions, root.join("sessions"));
        assert!(matches!((legacy.access)().unwrap(), AccessMode::Setup(_)));
        let boot = crate::config::boot().await.unwrap();
        let ops = PlatformBoot::from_config(
            &boot,
            BindAddress {
                host: None,
                port: Some(0),
            },
        )
        .unwrap();
        assert_eq!(ops.paths.sessions, root.join("sessions"));
        let binding = ops.endpoint.unwrap();
        assert_eq!((binding.host.as_str(), binding.port), ("::1", 0));
        let host = PlatformBoot::from_config(
            &boot,
            BindAddress {
                host: Some("127.0.0.1".into()),
                port: None,
            },
        )
        .unwrap()
        .endpoint
        .unwrap();
        assert_eq!((host.host.as_str(), host.port), ("127.0.0.1", 23456));
        let policy = RequestPolicy::new(binding.host, ops.origins, ops.access);
        let router = app_router(policy.clone(), CancellationToken::new(), vec![]);
        let http = |key: &str, origin: &str| {
            let request = axum::http::Request::builder()
                .uri("/api/missing")
                .header("X-API-Key", key)
                .header("Origin", origin)
                .body(axum::body::Body::empty())
                .unwrap();
            router.clone().oneshot(request)
        };
        let ws = |key: &'static str, origin: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert("x-api-key", key.parse().unwrap());
            headers.insert("origin", origin.parse().unwrap());
            policy.authorize_ws(&headers, &"/ws".parse().unwrap())
        };
        assert_eq!(
            http("original", "https://startup.test")
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert!(ws("original", "https://startup.test").is_ok());
        let pinned = boot.source.snapshot().unwrap();
        let commands: Arc<dyn PromptSource> = boot.service.clone();
        assert!(
            commands
                .expand_prompt("missing".into(), "x".into())
                .await
                .unwrap()
                .is_none()
        );
        std::fs::write(&cmd, "---\nname: live\n---\nupdated $ARGUMENTS\n").unwrap();
        assert!(
            commands
                .expand_prompt("live".into(), "x".into())
                .await
                .unwrap()
                .unwrap()
                .starts_with("updated x")
        );
        let resources: Arc<dyn ResourceSource<Resources = Resources>> = boot.service.clone();
        let rule = root.join("RULE.md");
        std::fs::write(&rule, "current rules").unwrap();
        let loaded = resources
            .load_resources(Some(root.to_path_buf()), vec![], vec!["RULE.md".into()])
            .await
            .unwrap();
        assert!(loaded.system_prompt("base", "").contains("current rules"));

        std::fs::write(&file, config("rotated", "https://changed.test", &cmd)).unwrap();
        let reload = boot.service.reload().await.unwrap();
        assert_eq!(
            reload
                .results
                .iter()
                .map(|step| (step.name, step.ok))
                .collect::<Vec<_>>(),
            [
                ("config.yaml", true),
                ("prompt commands", true),
                ("provider", false),
                ("skills & rules", false),
                ("log level", false),
            ]
        );
        assert!(!Arc::ptr_eq(&pinned, &boot.source.snapshot().unwrap()));
        assert_eq!(
            http("original", "https://startup.test")
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(ws("original", "https://startup.test").is_err());
        let authorized = http("rotated", "https://startup.test").await.unwrap();
        assert_eq!(authorized.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            authorized.headers()["access-control-allow-origin"],
            "https://startup.test"
        );
        assert!(ws("rotated", "https://startup.test").is_ok());
        assert!(ws("rotated", "https://changed.test").is_err());
        assert!(
            !http("rotated", "https://changed.test")
                .await
                .unwrap()
                .headers()
                .contains_key("access-control-allow-origin")
        );
        std::fs::write(&file, "gateway: [invalid").unwrap();
        assert!(!boot.service.reload().await.unwrap().ok);
        assert!(ws("rotated", "https://startup.test").is_ok());
        std::fs::write(file, config("original", "https://startup.test", &cmd)).unwrap();
        verify_configured_shutdown_retains_lock().await;
    }

    async fn verify_configured_shutdown_retains_lock() {
        use crate::config::{
            PendingRuntime, PreparedRuntime, RuntimeAssembler, RuntimeDrain, RuntimeScope,
            Snapshot,
            reload::{OperationalReload, ProviderCommit},
        };
        use tokio::sync::Notify;

        #[derive(Default)]
        struct Owner {
            refused: Notify,
            allow: CancellationToken,
        }

        #[async_trait::async_trait]
        impl RuntimeDrain for Owner {
            async fn drain(&self) -> boundary::Result<Option<boundary::GatewayError>> {
                if self.allow.is_cancelled() {
                    return Ok(None);
                }
                self.refused.notify_one();
                Err(boundary::GatewayError::new(
                    boundary::ErrorKind::Unavailable,
                    "drain still pending",
                ))
            }
        }

        #[async_trait::async_trait]
        impl OperationalReload for Owner {
            async fn configuration_changed(
                &self,
                _: &Snapshot,
                _: &CancellationToken,
            ) -> boundary::Result<()> {
                Ok(())
            }
            async fn prepare_providers(
                &self,
                _: Arc<Snapshot>,
                _: &CancellationToken,
            ) -> boundary::Result<ProviderCommit> {
                Ok(Box::new(|| Ok(0)))
            }
            async fn refresh_resources(&self, _: &CancellationToken) -> boundary::Result<()> {
                Ok(())
            }
        }

        #[async_trait::async_trait]
        impl RuntimeAssembler for Arc<Owner> {
            async fn configure_log(&self, _: &str, _: &CancellationToken) -> boundary::Result<()> {
                Ok(())
            }
            async fn assemble(
                &self,
                _: &PendingRuntime,
                scope: &mut RuntimeScope,
            ) -> boundary::Result<PreparedRuntime> {
                scope.register_drain(self.clone())?;
                let router = Router::new().route(
                    "/runtime-proof",
                    axum::routing::get(|| async { "runtime router" }),
                );
                Ok(PreparedRuntime {
                    router,
                    reload: self.clone(),
                })
            }
            async fn prepare_background(
                &self,
                _: &PendingRuntime,
                _: &PreparedRuntime,
                _: &mut RuntimeScope,
            ) -> boundary::Result<()> {
                Ok(())
            }
        }

        let boot = crate::config::boot().await.unwrap();
        let paths = boot.paths.clone();
        let config = boot.service.clone();
        let platform = PlatformBoot::from_config(
            &boot,
            BindAddress {
                host: Some(DEFAULT_HOST.into()),
                port: Some(0),
            },
        )
        .unwrap();
        let owner = Arc::new(Owner::default());
        let (publish, published) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(run_with_signal(
            BindAddress::default(),
            platform,
            {
                let config = config.clone();
                let owner = owner.clone();
                move |context| async move {
                    config.install_runtime(Arc::new(owner)).await?;
                    publish.send(context.listen_addr).unwrap();
                    Ok(PlatformRoutes::default())
                }
            },
            std::future::pending(),
            Duration::from_secs(1),
            Some(config.clone()),
        ));
        let address = published.await.unwrap();
        let client = reqwest::Client::new();
        let root = format!("http://{address}");
        assert_eq!(
            client
                .get(format!("{root}/runtime-proof"))
                .header("X-API-Key", "original")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "runtime router"
        );
        let response = client
            .post(format!("{root}/api/shutdown"))
            .header("X-API-Key", "original")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        tokio::time::timeout(Duration::from_secs(2), owner.refused.notified())
            .await
            .unwrap();
        assert!(config.activate().await.is_err());
        assert!(matches!(
            InstanceLock::acquire(&paths, DEFAULT_HOST, 0),
            Err(LockError::Occupied(_))
        ));
        owner.allow.cancel();
        tokio::time::timeout(Duration::from_secs(3), serving)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(InstanceLock::acquire(&paths, DEFAULT_HOST, 0).is_ok());
    }
}
