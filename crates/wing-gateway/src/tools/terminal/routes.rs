use std::{
    collections::HashMap,
    path::{Path, PathBuf},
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
use serde_json::{Value, json, value::RawValue};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        handshake::server::create_response_with_body,
        protocol::{Role, WebSocketConfig},
    },
};

use crate::{
    boundary::{CancellationToken, ErrorKind, GatewayError, session::SessionAccess},
    platform::UpgradeOwner,
};

use super::{
    process::Size,
    service::{Create, Terminals},
    viewer,
    wire::{BatchIo, READ_CHUNK},
};

#[derive(Clone)]
struct HttpState {
    terminals: Arc<Terminals>,
    sessions: Arc<dyn SessionAccess>,
}

pub(in crate::tools) fn routes(
    terminals: Arc<Terminals>,
    sessions: Arc<dyn SessionAccess>,
) -> Router {
    let http = Router::new()
        .route("/api/terminal/create", post(create))
        .route("/api/terminal/list", get(list))
        .route("/api/terminal/close", post(close))
        .layer(DefaultBodyLimit::disable())
        .with_state(HttpState {
            terminals: terminals.clone(),
            sessions,
        });
    http.route("/ws/term", get(upgrade).with_state(terminals))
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
        viewer::dimension(body.get("cols").copied()),
        viewer::dimension(body.get("rows").copied()),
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
    let directory = state
        .terminals
        .probe_directory(move || directory(cwd))
        .await?;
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

fn directory(cwd: Option<PathBuf>) -> std::io::Result<PathBuf> {
    let cwd = match cwd {
        Some(path) => expand_home(&path)?,
        None => home_directory()
            .ok_or_else(|| std::io::Error::other("could not determine home directory"))?,
    };
    let cwd = std::path::absolute(cwd)?;
    if !cwd.is_dir() {
        return Err(std::io::Error::other(format!(
            "cwd is not a directory: {}",
            cwd.display()
        )));
    }
    Ok(cwd)
}

pub(super) fn expand_home(path: &Path) -> std::io::Result<PathBuf> {
    let Some(text) = path.to_str().and_then(|text| text.strip_prefix('~')) else {
        return Ok(path.to_owned());
    };
    if text.is_empty() || text.starts_with('/') {
        return home_directory()
            .map(|home| home.join(text.trim_start_matches('/')))
            .ok_or_else(|| std::io::Error::other("could not determine home directory"));
    }
    let (user, suffix) = text.split_once('/').unwrap_or((text, ""));
    #[cfg(unix)]
    if let Ok(user) = std::ffi::CString::new(user)
        && let Some(home) = account_home(Some(&user))
    {
        return Ok(home.join(suffix.trim_start_matches('/')));
    }
    Err(std::io::Error::other(format!(
        "Could not determine home directory for {user}"
    )))
}

fn home_directory() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        std::env::var_os("HOME")
            .map(|home| {
                if home.is_empty() {
                    PathBuf::from("/")
                } else {
                    home.into()
                }
            })
            .or_else(|| account_home(None))
    }
    #[cfg(not(unix))]
    dirs::home_dir()
}

#[cfg(unix)]
pub(in crate::tools) fn account_home(user: Option<&std::ffi::CStr>) -> Option<PathBuf> {
    use std::{
        ffi::{CStr, OsStr},
        os::unix::ffi::OsStrExt,
    };
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let mut buffer = vec![0; 4096];
    loop {
        let code = unsafe {
            match user {
                Some(user) => libc::getpwnam_r(
                    user.as_ptr(),
                    entry.as_mut_ptr(),
                    buffer.as_mut_ptr(),
                    buffer.len(),
                    &mut found,
                ),
                None => libc::getpwuid_r(
                    libc::getuid(),
                    entry.as_mut_ptr(),
                    buffer.as_mut_ptr(),
                    buffer.len(),
                    &mut found,
                ),
            }
        };
        match code {
            0 if !found.is_null() => {
                let dir = unsafe { CStr::from_ptr((*found).pw_dir) };
                return Some(PathBuf::from(OsStr::from_bytes(dir.to_bytes())));
            }
            libc::ERANGE => {
                let additional = buffer.len();
                buffer.try_reserve_exact(additional).ok()?;
                buffer.resize(buffer.len() + additional, 0);
            }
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
    State(terminals): State<Arc<Terminals>>,
    owner: Option<Extension<UpgradeOwner>>,
    mut request: Request,
) -> Response {
    let Some(Extension(owner)) = owner else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if let Some(response) = crate::platform::ws::downstream_handshake_rejection(&request) {
        return response;
    }
    let Ok(response) = create_response_with_body(&request, Body::empty) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let query: HashMap<_, _> =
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
    let registered = owner.register(&mut request, move |io, stop| async move {
        let config = WebSocketConfig::default()
            .read_buffer_size(READ_CHUNK)
            .max_frame_size(Some(16 * 1024 * 1024))
            .max_message_size(Some(16 * 1024 * 1024));
        let socket = WebSocketStream::from_raw_socket(
            BatchIo::new(TokioIo::new(io)),
            Role::Server,
            Some(config),
        )
        .await;
        viewer::serve(socket, terminals, id, size, stop).await;
    });
    registered.map_or_else(IntoResponse::into_response, |()| response)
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

type Fields<'a> = HashMap<String, &'a RawValue>;

fn document<'a>(headers: &HeaderMap, input: &'a [u8], create: bool) -> HttpResult<Fields<'a>> {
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
    let raw: &RawValue =
        serde_json::from_slice(input).map_err(|_| validation("JSON decode error"))?;
    if !raw.get().starts_with('{') {
        return Err(invalid_object());
    }
    serde_json::from_str(raw.get()).map_err(|_| validation("JSON decode error"))
}

fn text(body: &Fields<'_>, name: &str) -> HttpResult<Option<String>> {
    match body.get(name) {
        None => Ok(None),
        Some(value) if value.get() == "null" && name != "id" => Ok(None),
        Some(value) => serde_json::from_str(value.get())
            .map(Some)
            .map_err(|_| validation("Input should be a valid string")),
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
