use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        handshake::server::create_response_with_body,
        protocol::{Role, WebSocketConfig},
    },
};

use crate::{
    boundary::{CancellationToken, ErrorKind, GatewayError, Result, session::SessionAccess},
    platform::ws::HandshakeAuth,
};

use super::{
    process::Size,
    service::{Create, Terminals},
    viewer,
};

/// Run by the HTTP connection owner after it has committed the WebSocket upgrade.
pub type UpgradeJob = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Per-request capability supplied by S0. Installing a job transfers ownership and the join obligation.
#[derive(Clone)]
pub struct UpgradeOwner {
    stop: CancellationToken,
    install: Arc<dyn Fn(UpgradeJob) -> Result<()> + Send + Sync>,
}

impl UpgradeOwner {
    pub fn new(
        stop: CancellationToken,
        install: impl Fn(UpgradeJob) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            stop,
            install: Arc::new(install),
        }
    }
}

#[derive(Clone)]
struct HttpState {
    terminals: Arc<Terminals>,
    sessions: Arc<dyn SessionAccess>,
}

pub(in crate::tools) fn http_routes(
    terminals: Arc<Terminals>,
    sessions: Arc<dyn SessionAccess>,
) -> Router {
    Router::new()
        .route("/api/terminal/create", post(create))
        .route("/api/terminal/list", get(list))
        .route("/api/terminal/close", post(close))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(HttpState {
            terminals,
            sessions,
        })
}

#[derive(Clone)]
struct WsState {
    terminals: Arc<Terminals>,
    authorize: HandshakeAuth,
}

pub(in crate::tools) fn ws_routes(terminals: Arc<Terminals>, authorize: HandshakeAuth) -> Router {
    Router::new()
        .route("/ws/term", get(upgrade))
        .with_state(WsState {
            terminals,
            authorize,
        })
}

async fn list(State(state): State<HttpState>) -> Json<Value> {
    Json(json!({"terminals":state.terminals.list()}))
}

async fn create(
    State(state): State<HttpState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> HttpResult<Json<Value>> {
    let body = document(&headers, &bytes, true)?;
    let (Some(cols), Some(rows)) = (
        viewer::dimension(body.get("cols")),
        viewer::dimension(body.get("rows")),
    ) else {
        return Err(bad("cols and rows must be integers in 1..500"));
    };
    let session_id = text(&body, "session_id")?;
    let mut cwd = text(&body, "cwd")?.map(PathBuf::from);
    let shell = text(&body, "shell")?.unwrap_or_else(|| {
        std::env::var("SHELL")
            .ok()
            .filter(|shell| !shell.is_empty())
            .unwrap_or_else(|| "/bin/zsh".into())
    });
    if let Some(ref id) = session_id {
        if !session_id_valid(id) {
            return Err(bad(format!(
                concat!(
                    "invalid session_id: {} (expect non-empty UTF-8 encodable id, ≤ 128 bytes, ",
                    "no path separator / '..' / control char / leading '.')"
                ),
                crate::tools::host::quoted(id)
            )));
        }
        let cancel = CancellationToken::new();
        let _cancel = cancel.clone().drop_guard();
        let workspace = state
            .sessions
            .resources(id, &cancel)
            .await?
            .workspace
            .ok_or_else(|| missing("session not found"))?;
        if cwd.is_none() {
            cwd = Some(workspace);
        }
    }
    if cwd.as_ref().is_some_and(|path| path.as_os_str().is_empty()) {
        return Err(bad("cwd must be a directory"));
    }
    let directory = directory(cwd).await?;
    let terminal = state
        .terminals
        .create(Create {
            cwd: directory,
            shell,
            session_id,
            size: Size { cols, rows },
        })
        .await?;
    Ok(Json(json!({"terminal":terminal})))
}

async fn directory(cwd: Option<PathBuf>) -> HttpResult<PathBuf> {
    // Keep cwd filesystem probes under a separate bounded blocking budget.
    static CHECKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    let permit = CHECKS.try_acquire().map_err(|_| {
        HttpError(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            "terminal filesystem capacity exhausted".into(),
        )
    })?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let cwd = match cwd {
            Some(path) => expand_home(&path)?,
            None => dirs::home_dir().ok_or_else(|| bad("could not determine home directory"))?,
        };
        let cwd = std::path::absolute(cwd).map_err(|error| bad(error.to_string()))?;
        if !cwd.is_dir() {
            return Err(bad(format!("cwd is not a directory: {}", cwd.display())));
        }
        Ok(cwd)
    })
    .await
    .map_err(|error| {
        tracing::error!(%error, "terminal directory probe failed");
        HttpError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal Server Error".into(),
        )
    })?
}

fn expand_home(path: &Path) -> HttpResult<PathBuf> {
    let Some(text) = path.to_str().and_then(|text| text.strip_prefix('~')) else {
        return Ok(path.to_owned());
    };
    if text.is_empty() || text.starts_with('/') {
        return dirs::home_dir()
            .map(|home| home.join(text.trim_start_matches('/')))
            .ok_or_else(|| bad("could not determine home directory"));
    }
    let (user, suffix) = text.split_once('/').unwrap_or((text, ""));
    #[cfg(unix)]
    if let Some(home) = user_home(user) {
        return Ok(home.join(suffix.trim_start_matches('/')));
    }
    Err(bad(format!(
        "Could not determine home directory for {user}"
    )))
}

#[cfg(unix)]
fn user_home(user: &str) -> Option<PathBuf> {
    use std::{
        ffi::{CStr, CString, OsStr},
        os::unix::ffi::OsStrExt,
    };
    let user = CString::new(user).ok()?;
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let mut buffer = vec![0; 4096];
    loop {
        let code = unsafe {
            libc::getpwnam_r(
                user.as_ptr(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut found,
            )
        };
        match code {
            0 if !found.is_null() => {
                let dir = unsafe { CStr::from_ptr((*found).pw_dir) };
                return Some(PathBuf::from(OsStr::from_bytes(dir.to_bytes())));
            }
            libc::ERANGE if buffer.len() < 1024 * 1024 => buffer.resize(buffer.len() * 2, 0),
            _ => return None,
        }
    }
}

async fn close(
    State(state): State<HttpState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> HttpResult<Json<Value>> {
    let body = document(&headers, &bytes, false)?;
    let id = text(&body, "id")?.ok_or_else(|| validation("Field required"))?;
    if !valid_id(&id) {
        return Err(bad("invalid terminal id"));
    }
    let closed = state.terminals.close(&id).await?;
    Ok(Json(json!({"ok":true,"closed":closed})))
}

async fn upgrade(
    State(state): State<WsState>,
    owner: Option<Extension<UpgradeOwner>>,
    mut request: Request,
) -> Response {
    match (state.authorize)(request.headers(), request.uri()) {
        Ok(false) => {}
        Ok(true) | Err(_) => return StatusCode::FORBIDDEN.into_response(),
    }
    let Some(Extension(owner)) = owner else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if owner.stop.is_cancelled() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let Ok(response) = create_response_with_body(&request, Body::empty) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(upgraded) = request
        .extensions_mut()
        .remove::<hyper::upgrade::OnUpgrade>()
    else {
        return StatusCode::UPGRADE_REQUIRED.into_response();
    };
    let Ok(slot) = state.terminals.viewers.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let query: std::collections::HashMap<_, _> =
        url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let id = query
        .get("id")
        .filter(|id| valid_id(id))
        .cloned()
        .unwrap_or_default();
    let size = query_dimension(query.get("cols"))
        .zip(query_dimension(query.get("rows")))
        .map(|(cols, rows)| Size { cols, rows });
    let stop = owner.stop;
    let job = Box::pin(async move {
        let _slot = slot;
        let io = tokio::select! {
            biased;
            () = stop.cancelled() => return,
            result = upgraded => match result { Ok(io) => io, Err(error) => { tracing::debug!(%error, "terminal upgrade failed"); return; } },
        };
        let config = WebSocketConfig::default()
            .read_buffer_size(16 * 1024)
            .max_write_buffer_size(9 * 1024 * 1024)
            .max_frame_size(Some(16 * 1024 * 1024))
            .max_message_size(Some(16 * 1024 * 1024));
        let socket =
            WebSocketStream::from_raw_socket(TokioIo::new(io), Role::Server, Some(config)).await;
        viewer::serve(socket, state.terminals, id, size, stop).await;
    });
    match (owner.install)(job) {
        Ok(()) => response,
        Err(error) => {
            tracing::warn!(%error, "terminal upgrade owner declined handoff");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("t-").is_some_and(|digits| {
        digits.len() == 8
            && digits
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn query_dimension(value: Option<&String>) -> Option<u16> {
    let value = value?;
    if !(1..=3).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|size| (1..=500).contains(size))
}

fn session_id_valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && !id.contains(['/', '\\'])
        && !id.contains("..")
        && !id.bytes().any(|b| b.is_ascii_control())
}

fn document(headers: &HeaderMap, input: &[u8], create: bool) -> HttpResult<Value> {
    if input.is_empty() {
        return Err(if create {
            bad("cols and rows must be integers in 1..500")
        } else {
            validation("Field required")
        });
    }
    let is_json = headers.get(header::CONTENT_TYPE).is_none_or(|value| {
        value
            .to_str()
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .strip_prefix("application/")
            .is_some_and(|sub| sub == "json" || sub.ends_with("+json"))
    });
    let invalid_object =
        || validation("Input should be a valid dictionary or object to extract fields from");
    if !is_json {
        return Err(invalid_object());
    }
    let value: Value =
        serde_json::from_slice(input).map_err(|_| validation("JSON decode error"))?;
    if !value.is_object() {
        return Err(invalid_object());
    }
    Ok(value)
}

fn text(body: &Value, name: &str) -> HttpResult<Option<String>> {
    match body.get(name) {
        None | Some(Value::Null) if name != "id" => Ok(None),
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(|text| Some(text.to_owned()))
            .ok_or_else(|| validation("Input should be a valid string")),
    }
}

type HttpResult<T> = std::result::Result<T, HttpError>;
struct HttpError(StatusCode, &'static str, String);

fn bad(message: impl Into<String>) -> HttpError {
    HttpError(StatusCode::BAD_REQUEST, "bad_request", message.into())
}
fn missing(message: impl Into<String>) -> HttpError {
    HttpError(StatusCode::NOT_FOUND, "not_found", message.into())
}
fn validation(message: impl Into<String>) -> HttpError {
    HttpError(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_error",
        message.into(),
    )
}

impl From<GatewayError> for HttpError {
    fn from(error: GatewayError) -> Self {
        match error.kind {
            ErrorKind::InvalidInput => bad(error.detail),
            ErrorKind::NotFound => missing("session not found"),
            ErrorKind::SessionArchived => {
                Self(StatusCode::NOT_FOUND, "session_archived", error.detail)
            }
            ErrorKind::Conflict => Self(StatusCode::CONFLICT, "error", error.detail),
            ErrorKind::Unavailable | ErrorKind::Overloaded | ErrorKind::Cancelled => Self(
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                error.detail,
            ),
            _ => {
                tracing::error!(%error, "terminal HTTP request failed");
                Self(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "Internal Server Error".into(),
                )
            }
        }
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1,"detail":self.2}))).into_response()
    }
}
