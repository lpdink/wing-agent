//! Fleet discovery and loopback proxying. Mount routes under the platform request policy.

mod discovery;
mod http;
mod ssh;
mod supervisor;
mod ws;

use std::sync::Arc;

use ::http::{HeaderValue, StatusCode, Uri, header};
use axum::{
    Json, Router,
    extract::{Request, State},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};

use crate::platform::{error_response, gateway_error};

pub use supervisor::Fleet;
use supervisor::{Host, Target};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FleetHealth {
    pub version: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub commit: Option<String>,
    pub uptime: f64,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostStatus {
    Unknown,
    Connecting,
    Online,
    Offline,
}

#[derive(Clone, Debug, Serialize)]
pub struct FleetHost {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub status: HostStatus,
    pub health: Option<FleetHealth>,
    pub last_probe: Option<f64>,
    pub error: Option<String>,
}

#[derive(Clone)]
struct Routes {
    fleet: Arc<Fleet>,
    local_health: Arc<dyn Fn() -> FleetHealth + Send + Sync>,
}

/// Merge into `platform::app_router` and provide the same identity and uptime as `/api/health`.
/// The outer platform policy applies hub auth, tool-runtime roles, origins and repair mode.
pub fn routes(
    fleet: Arc<Fleet>,
    local_health: impl Fn() -> FleetHealth + Send + Sync + 'static,
) -> Router {
    Router::new()
        .route("/api/fleet/hosts", get(hosts).head(hosts_method))
        .route("/api/fleet/hosts/", any(canonical))
        .route("/api/fleet/refresh", post(refresh))
        .route("/api/fleet/refresh/", any(canonical))
        .route("/m/{alias}", any(canonical))
        .route("/m/{alias}/", any(proxy))
        .route("/m/{alias}/{*path}", any(proxy))
        .with_state(Routes {
            fleet,
            local_health: Arc::new(local_health),
        })
}

#[derive(Serialize)]
struct HostList {
    hosts: Vec<FleetHost>,
}

fn list(routes: &Routes) -> Json<HostList> {
    let local = FleetHost {
        alias: discovery::LOCAL_ALIAS.into(),
        hostname: None,
        user: None,
        status: HostStatus::Online,
        health: Some((routes.local_health)()),
        last_probe: None,
        error: None,
    };
    let mut hosts = routes.fleet.hosts();
    hosts.insert(0, local);
    Json(HostList { hosts })
}

async fn hosts(State(routes): State<Routes>) -> Json<HostList> {
    list(&routes)
}

async fn hosts_method() -> Response {
    let mut response = error_response(
        StatusCode::METHOD_NOT_ALLOWED,
        None,
        Some("Method Not Allowed"),
    );
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("GET"));
    response
}

pub(super) async fn canonical(request: Request) -> Response {
    if ws::requested(request.headers()) {
        return error_response(StatusCode::FORBIDDEN, None, None);
    }
    let uri = request.uri();
    let mut location = String::new();
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|host| host.parse::<::http::uri::Authority>().ok());
    if let Some(authority) = host
        .as_ref()
        .or_else(|| uri.authority())
        .filter(|host| !host.as_str().contains('@'))
    {
        location.push_str(if uri.scheme_str() == Some("https") {
            "https://"
        } else {
            "http://"
        });
        location.push_str(authority.as_str());
    }
    let path = uri.path();
    if let Some(without_slash) = path.strip_suffix('/') {
        location.push_str(without_slash);
    } else {
        location.push_str(path);
        location.push('/');
    }
    if let Some(query) = uri.query() {
        location.push('?');
        location.push_str(query);
    }
    (
        StatusCode::TEMPORARY_REDIRECT,
        [(header::LOCATION, location)],
    )
        .into_response()
}

async fn refresh(State(routes): State<Routes>) -> Response {
    match routes.fleet.refresh().await {
        Ok(()) => list(&routes).into_response(),
        Err(error) => gateway_error(error),
    }
}

fn destination(uri: &Uri) -> Option<(String, Uri)> {
    let raw = uri.path_and_query()?.as_str();
    let (alias, rest) = raw.strip_prefix("/m/")?.split_once('/')?;
    let alias = percent_decode_str(alias).decode_utf8().ok()?;
    if alias.contains('/') || alias.is_empty() {
        return None;
    }
    Some((alias.into_owned(), format!("/{rest}").parse().ok()?))
}

async fn proxy(State(routes): State<Routes>, request: Request) -> Response {
    let Some((alias, raw)) = destination(request.uri()) else {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            None,
            Some("Could not resolve the Fleet proxy path"),
        );
    };
    let websocket = ws::requested(request.headers());
    if websocket && !matches!(raw.path(), "/ws" | "/ws/term") {
        return error_response(StatusCode::FORBIDDEN, None, None);
    }
    let Some(host) = routes.fleet.host(&alias) else {
        return error_response(
            StatusCode::NOT_FOUND,
            Some("fleet_unknown_host"),
            Some(&format!("Unknown Fleet host '{alias}'")),
        );
    };
    let Some(target) = host.target() else {
        return offline(&alias);
    };
    if websocket {
        let Ok(global) = routes.fleet.ws_limit.clone().try_acquire_owned() else {
            return capacity();
        };
        let Ok(local) = host.ws_limit.clone().try_acquire_owned() else {
            return capacity();
        };
        ws::proxy(request, raw, routes.fleet, host, target, (global, local)).await
    } else {
        let Ok(global) = routes.fleet.http_limit.clone().try_acquire_owned() else {
            return capacity();
        };
        let Ok(local) = host.http_limit.clone().try_acquire_owned() else {
            return capacity();
        };
        http::proxy(request, raw, host, target, (global, local)).await
    }
}

fn capacity() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        None,
        Some("Fleet proxy capacity exceeded"),
    )
}

fn offline(alias: &str) -> Response {
    error_response(
        StatusCode::BAD_GATEWAY,
        Some("fleet_host_offline"),
        Some(&format!(
            "Fleet host {alias:?} is offline. Check SSH and the remote Gateway."
        )),
    )
}

#[cfg(all(test, unix))]
mod tests;
