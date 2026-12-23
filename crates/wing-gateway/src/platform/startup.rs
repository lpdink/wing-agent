use std::{
    ffi::OsString,
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{Json, Router, extract::State, middleware, routing::post};
use serde::Serialize;
use thiserror::Error;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::boundary::{self, Shutdown, config::Paths};

use super::{
    BindAddress, DEFAULT_HOST, DEFAULT_PORT, ShutdownSignal, cors, error, gzip, health_router,
    instance::{INSTANCE_LOCKED, InstanceLock, LockError},
    policy::{self, AccessMode, PolicySource, RequestPolicy, SetupProblem},
    serve,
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
    /// Standalone platform boot before the S7 service is installed.
    pub async fn unconfigured() -> Result<Self, StartupError> {
        let paths = resolve_paths()?;
        let config = paths.core.join("config.yaml");
        let endpoint = tokio::task::spawn_blocking(move || read_endpoint(&config))
            .await
            .map_err(io::Error::other)?;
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

pub struct PlatformContext {
    pub paths: Paths,
    pub listen_addr: SocketAddr,
    pub policy: RequestPolicy,
    pub stop: CancellationToken,
}

#[derive(Default)]
pub struct PlatformRoutes {
    pub routers: Vec<Router>,
    /// Handles in dependency order. Shutdown joins them in reverse order.
    pub shutdown: Vec<Arc<dyn Shutdown>>,
}

#[derive(Debug, Error)]
pub enum StartupError {
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Io(#[from] io::Error),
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
        Some(base) => expand_home(base, home.as_deref()),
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
        .unwrap_or_else(|| core.join("sessions"));
    Ok(Paths { core, sessions })
}

fn expand_home(value: OsString, home: Option<&Path>) -> PathBuf {
    let path = PathBuf::from(value);
    if let (Some(home), Ok(suffix)) = (home, path.strip_prefix("~")) {
        return home.join(suffix);
    }
    path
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
    routers
        .into_iter()
        .fold(health_router(), Router::merge)
        .route("/api/shutdown", post(shutdown).with_state(stop))
        .method_not_allowed_fallback(error::method_not_allowed)
        .layer(middleware::from_fn_with_state(
            Arc::new(Semaphore::new(8)),
            gzip::apply,
        ))
        .layer(middleware::from_fn_with_state(
            policy.clone(),
            policy::guard,
        ))
        .layer(middleware::from_fn_with_state(policy, cors::apply))
}

#[derive(Serialize)]
struct ShutdownResponse {
    status: &'static str,
}

async fn shutdown(State(stop): State<CancellationToken>) -> Json<ShutdownResponse> {
    stop.cancel();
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
    let signals = ShutdownSignal::install()?;
    raise_nofile();
    let endpoint = boot.endpoint.unwrap_or_default();
    let host = address.host.unwrap_or(endpoint.host);
    let port = address.port.unwrap_or(endpoint.port);
    let lock_paths = boot.paths.clone();
    let lock_host = host.clone();
    let lock =
        tokio::task::spawn_blocking(move || InstanceLock::acquire(&lock_paths, &lock_host, port))
            .await
            .map_err(io::Error::other)??;
    let listener = BindAddress {
        host: Some(host.clone()),
        port: Some(port),
    }
    .bind()
    .await?;
    let listen_addr = listener.local_addr()?;
    let _lock = if port == 0 {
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
    let stop = CancellationToken::new();
    let policy = RequestPolicy::new(host, boot.origins, boot.access);
    policy.warn_lockout();
    let context = PlatformContext {
        paths: boot.paths,
        listen_addr,
        policy: policy.clone(),
        stop: stop.clone(),
    };
    let routes = assemble(context).await?;
    let router = app_router(policy, stop.clone(), routes.routers);
    eprintln!("wing-gateway: listening on {listen_addr}");
    let server = serve(listener, router, stop.clone());
    tokio::pin!(server);
    let serve_result = tokio::select! {
        result = &mut server => result,
        signal = signals.wait() => {
            stop.cancel();
            let drained = server.await;
            signal.and(drained)
        }
    };
    stop.cancel();
    let mut result = serve_result.map_err(StartupError::from);
    for service in routes.shutdown.into_iter().rev() {
        if let Err(error) = service.shutdown().await {
            tracing::error!("gateway service shutdown failed");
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
        eprintln!(
            "wing-gateway: cannot read the fd limit: {}",
            io::Error::last_os_error()
        );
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
            eprintln!(
                "wing-gateway: cannot change the fd limit: {}",
                io::Error::last_os_error()
            );
        }
    }
    if limits.rlim_cur < NOFILE_FLOOR {
        eprintln!(
            "wing-gateway: fd soft limit {} is below {NOFILE_FLOOR} (hard limit {}); check ulimit -Hn",
            limits.rlim_cur, limits.rlim_max
        );
    }
}

#[cfg(not(unix))]
fn raise_nofile() {}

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
