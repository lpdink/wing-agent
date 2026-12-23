use std::{
    fmt::Write as _,
    net::SocketAddr,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    middleware::Next,
    response::Response,
};
use serde::Deserialize;
use subtle::ConstantTimeEq;

use crate::{
    boundary::{self, Document, ErrorKind, GatewayError},
    services::ops::Metrics,
};

use super::{cors, error::error_response, http::ListenerAddress};

const AUTH_REASONS: [&str; 5] = [
    "setup_non_loopback",
    "setup_non_loopback_bind",
    "missing_key",
    "invalid_key",
    "role_forbidden",
];

const HEALTH: &str = "/api/health";
const TOOL_REGISTER: &str = "/api/tools/register";
const SETUP_PATHS: &[&str] = &[
    HEALTH,
    "/api/health/",
    "/metrics",
    "/api/settings/schema",
    "/api/settings/get",
    "/api/settings/status",
    "/api/settings/set",
    "/api/shutdown",
    "/openapi.json",
    "/docs",
    "/redoc",
];

pub type PolicySource = Arc<dyn Fn() -> boundary::Result<AccessMode> + Send + Sync>;
pub type WsAuthorizer = Arc<dyn Fn(&HeaderMap, &Uri) -> boundary::Result<bool> + Send + Sync>;

#[derive(Clone)]
pub enum AccessMode {
    Operational(Arc<AuthPolicy>),
    Setup(Arc<[SetupProblem]>),
}

pub struct SetupProblem {
    pub path: String,
    pub message: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct AuthPolicy {
    enabled: bool,
    keys: Vec<KeyEntry>,
}

#[derive(Deserialize)]
struct KeyEntry {
    key: String,
    #[serde(default = "admin")]
    role: String,
}

fn admin() -> String {
    "admin".into()
}

impl AuthPolicy {
    /// Reads only `gateway.auth` from S7's validated effective document.
    pub fn from_effective(config: &Document) -> boundary::Result<Self> {
        let Some(gateway) = config.get("gateway") else {
            return Ok(Self::default());
        };
        let gateway = gateway.as_object().ok_or_else(config_unavailable)?;
        let Some(auth) = gateway.get("auth") else {
            return Ok(Self::default());
        };
        let policy: Self =
            serde_json::from_value(auth.clone()).map_err(|_| config_unavailable())?;
        if policy.keys.iter().any(|entry| {
            entry.key.is_empty() || !entry.key.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        }) {
            return Err(config_unavailable());
        }
        Ok(policy)
    }

    fn tool_runtime(&self, supplied: Option<&str>) -> Option<bool> {
        if !self.enabled {
            return Some(false);
        }
        let bytes = supplied?.as_bytes();
        self.keys
            .iter()
            .find(|entry| bool::from(entry.key.as_bytes().ct_eq(bytes)))
            .map(|entry| entry.role == "tool_runtime")
    }
}

#[derive(Clone)]
pub struct RequestPolicy {
    installed: Arc<OnceLock<InstalledPolicy>>,
    host: Arc<str>,
    http_metrics: Arc<Mutex<Weak<Metrics>>>,
    rejects: Arc<[AtomicU64; AUTH_REASONS.len()]>,
}

struct InstalledPolicy {
    source: PolicySource,
    origins: Vec<String>,
}

#[derive(Clone, Copy)]
pub(super) struct AuthorizedUpgrade(pub bool);

#[derive(Clone, Copy)]
enum WsDenied {
    Setup,
    Unavailable,
    Unauthorized,
    Role,
    Origin,
}

impl WsDenied {
    fn detail(self) -> &'static str {
        match self {
            Self::Setup => "setup_mode",
            Self::Unavailable => "Gateway policy unavailable",
            Self::Unauthorized => "Unauthorized",
            Self::Role => "Role not permitted to access this endpoint",
            Self::Origin => "Origin forbidden",
        }
    }

    fn response(self, fleet: bool) -> Response {
        if !fleet {
            return error_response(StatusCode::FORBIDDEN, None, Some(self.detail()));
        }
        match self {
            Self::Setup => {
                error_response(StatusCode::SERVICE_UNAVAILABLE, Some("setup_mode"), None)
            }
            Self::Unavailable => error_response(StatusCode::SERVICE_UNAVAILABLE, None, None),
            Self::Unauthorized => error_response(StatusCode::UNAUTHORIZED, None, None),
            Self::Role => error_response(StatusCode::FORBIDDEN, None, None),
            Self::Origin => error_response(StatusCode::FORBIDDEN, None, Some(self.detail())),
        }
    }
}

impl RequestPolicy {
    pub fn new(host: String, origins: Vec<String>, source: PolicySource) -> Self {
        let policy = Self::pending(host);
        policy.activate(origins, source);
        policy
    }

    pub(super) fn pending(host: String) -> Self {
        Self {
            installed: Arc::new(OnceLock::new()),
            host: host.into(),
            http_metrics: Arc::default(),
            rejects: Arc::default(),
        }
    }

    pub(super) fn activate(&self, origins: Vec<String>, source: PolicySource) {
        let operational = matches!(source(), Ok(AccessMode::Operational(_)));
        self.install(origins, source, operational);
    }

    pub(super) fn install(
        &self,
        mut origins: Vec<String>,
        source: PolicySource,
        operational: bool,
    ) {
        if !operational {
            origins.clear();
        }
        assert!(
            self.installed
                .set(InstalledPolicy { source, origins })
                .is_ok(),
            "policy already active"
        );
    }

    fn access(&self) -> boundary::Result<AccessMode> {
        (self.installed.get().ok_or_else(config_unavailable)?.source)()
    }

    pub(super) fn stage_metrics(&self, metrics: &Arc<Metrics>) {
        *self.http_metrics.lock().unwrap() = Arc::downgrade(metrics);
    }

    pub(super) fn metrics(&self) -> Option<Arc<Metrics>> {
        self.http_metrics.lock().unwrap().upgrade()
    }

    fn reject_http(&self, reason: &str, status: StatusCode, detail: &str) -> Response {
        let index = AUTH_REASONS
            .iter()
            .position(|known| *known == reason)
            .expect("fixed HTTP rejection reason");
        self.rejects[index].fetch_add(1, Ordering::Relaxed);
        error_response(status, None, Some(detail))
    }

    pub(super) fn auth_samples(&self, body: &mut String) {
        const FAMILY: &str = "# TYPE wing_auth_rejections_total counter\n";
        let mut samples = String::new();
        for (reason, value) in AUTH_REASONS.into_iter().zip(self.rejects.iter()) {
            let count = value.load(Ordering::Relaxed);
            if count > 0 {
                let _ = writeln!(
                    samples,
                    "wing_auth_rejections_total{{reason=\"{reason}\"}} {count}"
                );
            }
        }
        if let Some(index) = body.find(FAMILY) {
            body.insert_str(index + FAMILY.len(), &samples);
        }
    }

    pub(super) fn origins(&self) -> &[String] {
        self.installed.get().map_or(&[], |policy| &policy.origins)
    }

    pub(super) fn bound_loopback(&self, request: &Request) -> bool {
        is_loopback(&self.host)
            && request
                .extensions()
                .get::<ListenerAddress>()
                .is_none_or(|address| address.0.ip().is_loopback())
    }

    pub fn ws_authorizer(&self) -> WsAuthorizer {
        let policy = self.clone();
        Arc::new(move |headers, uri| policy.authorize_ws(headers, uri))
    }

    pub fn authorize_ws(&self, headers: &HeaderMap, uri: &Uri) -> boundary::Result<bool> {
        self.check_ws(headers, uri)
            .map_err(|denial| GatewayError::new(ErrorKind::Forbidden, denial.detail()))
    }

    fn check_ws(&self, headers: &HeaderMap, uri: &Uri) -> Result<bool, WsDenied> {
        let AccessMode::Operational(auth) = self.access().map_err(|_| WsDenied::Unavailable)?
        else {
            return Err(WsDenied::Setup);
        };
        let key = header_key(headers).or_else(|| query_key(uri));
        let tool_runtime = auth
            .tool_runtime(key.as_deref())
            .ok_or(WsDenied::Unauthorized)?;
        if tool_runtime && uri.path() != "/ws" {
            return Err(WsDenied::Role);
        }
        if !cors::ws_origin_allowed(headers, self.origins()) {
            tracing::warn!("rejected WebSocket handshake: origin forbidden");
            return Err(WsDenied::Origin);
        }
        Ok(tool_runtime)
    }
}

fn config_unavailable() -> GatewayError {
    GatewayError::new(
        ErrorKind::Unavailable,
        "Gateway authentication configuration is unavailable",
    )
}

pub(super) fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

fn header_key(headers: &HeaderMap) -> Option<String> {
    if let Some(value) = headers.get(header::AUTHORIZATION) {
        let bytes = value.as_bytes();
        if bytes
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bearer "))
        {
            let value: String = bytes[7..].iter().copied().map(char::from).collect();
            if !value.trim().is_empty() {
                return Some(value.trim().to_owned());
            }
        }
    }
    headers
        .get("x-api-key")
        .filter(|header| !header.is_empty())
        .map(|header| header.as_bytes().iter().copied().map(char::from).collect())
}

fn query_key(uri: &Uri) -> Option<String> {
    let form = url::form_urlencoded::parse(uri.query()?.as_bytes());
    form.filter(|(key, _)| key == "api_key")
        .map(|(_, value)| value)
        .last()
        .filter(|value| !value.is_empty())
        .map(|value| value.into_owned())
}

fn fleet_suffix(path: &str) -> Option<&str> {
    let tail = path.strip_prefix("/m/")?;
    let (alias, suffix) = tail.split_once('/').unwrap_or((tail, ""));
    (!alias.is_empty()).then_some(suffix)
}

fn allows_query_key(path: &str) -> bool {
    matches!(path, "/api/session/media" | "/api/workspace/read")
        || matches!(
            fleet_suffix(path),
            Some("api/session/media" | "api/workspace/read")
        )
}

pub(super) fn is_ws_upgrade(request: &Request) -> bool {
    let path = request.uri().path();
    request.method() == Method::GET
        && (matches!(path, "/ws" | "/ws/term") || fleet_suffix(path).is_some())
        && request
            .headers()
            .get(header::UPGRADE)
            .is_some_and(|header| header.as_bytes().eq_ignore_ascii_case(b"websocket"))
        && request
            .headers()
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|value| value.trim().eq_ignore_ascii_case("upgrade"))
}

pub(super) async fn guard(
    State(policy): State<RequestPolicy>,
    mut request: Request,
    next: Next,
) -> Response {
    if is_ws_upgrade(&request) {
        if let Some(suffix) = fleet_suffix(request.uri().path())
            && !matches!(suffix, "ws" | "ws/term")
        {
            return WsDenied::Role.response(true);
        }
        let tool_only = match policy.check_ws(request.headers(), request.uri()) {
            Ok(tool_only) => tool_only,
            Err(denial) => return denial.response(fleet_suffix(request.uri().path()).is_some()),
        };
        request
            .extensions_mut()
            .insert(AuthorizedUpgrade(tool_only));
        return next.run(request).await;
    }
    let mode = match policy.access() {
        Ok(mode) => mode,
        Err(_) => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                None,
                Some("Gateway policy unavailable"),
            );
        }
    };
    let path = request.uri().path();
    match mode {
        AccessMode::Setup(problems) => {
            let peer = request.extensions().get::<ConnectInfo<SocketAddr>>();
            if !peer.is_some_and(|peer| {
                matches!(
                    peer.0.ip(),
                    std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
                        | std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
                )
            }) {
                return policy.reject_http(
                    "setup_non_loopback", StatusCode::FORBIDDEN,
                    "gateway is in setup mode: only loopback clients may read or repair the configuration",
                );
            }
            if !policy.bound_loopback(&request) {
                let detail = "gateway is in setup mode: it is bound to a non-loopback address \
                    — keyless repair access is not offered; set gateway.host back to 127.0.0.1 \
                    and restart, or edit config.yaml directly";
                return policy.reject_http(
                    "setup_non_loopback_bind",
                    StatusCode::FORBIDDEN,
                    detail,
                );
            }
            if !SETUP_PATHS.contains(&path) {
                return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("setup_mode"),
                    Some(&setup_detail(&problems)),
                );
            }
        }
        AccessMode::Operational(auth) if auth.enabled && path != HEALTH => {
            let key = header_key(request.headers()).or_else(|| {
                allows_query_key(path)
                    .then(|| query_key(request.uri()))
                    .flatten()
            });
            match auth.tool_runtime(key.as_deref()) {
                None => {
                    let reason = if key.is_some() {
                        "invalid_key"
                    } else {
                        "missing_key"
                    };
                    return policy.reject_http(
                        reason,
                        StatusCode::UNAUTHORIZED,
                        "Invalid or missing API key",
                    );
                }
                Some(true) if path != TOOL_REGISTER => {
                    return policy.reject_http(
                        "role_forbidden",
                        StatusCode::FORBIDDEN,
                        "Role not permitted to access this endpoint",
                    );
                }
                Some(_) => {}
            }
        }
        AccessMode::Operational(_) => {}
    }
    next.run(request).await
}

pub(super) fn setup_detail(problems: &[SetupProblem]) -> String {
    use std::fmt::Write;
    const LIMIT: usize = 10;
    let mut text = format!(
        "网关处于修复模式（配置不可用，共 {} 条问题）：\n",
        problems.len()
    );
    for problem in problems.iter().take(LIMIT) {
        let path = if problem.path.is_empty() {
            "<document>"
        } else {
            &problem.path
        };
        let _ = writeln!(text, "- {path}: {}", problem.message);
    }
    if problems.len() > LIMIT {
        let _ = writeln!(text, "……另有 {} 条问题。", problems.len() - LIMIT);
    }
    text.push_str("运行 `wing` 打开设置面板修复，或 `wing config doctor` 查看详情。");
    text
}
