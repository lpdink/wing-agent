use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRequest, FromRequestParts, Request, rejection::BytesRejection},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::DropGuard;

use super::HttpState;
use crate::boundary::{CancellationToken, ErrorKind, GatewayError};

pub(super) type HttpResult<T = Response> = Result<T, HttpError>;

#[derive(Debug)]
pub(super) struct HttpError {
    status: StatusCode,
    code: &'static str,
    detail: String,
}

impl HttpError {
    pub(super) fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        let code = match status {
            StatusCode::BAD_REQUEST => "bad_request",
            StatusCode::FORBIDDEN => "forbidden",
            StatusCode::NOT_FOUND => "not_found",
            StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
            StatusCode::UNPROCESSABLE_ENTITY => "validation_error",
            StatusCode::INTERNAL_SERVER_ERROR => "internal_error",
            StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
            StatusCode::GATEWAY_TIMEOUT => "gateway_timeout",
            _ => "error",
        };
        Self {
            status,
            code,
            detail: detail.into(),
        }
    }

    pub(super) fn bad(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, detail)
    }

    pub(super) fn validation(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, detail)
    }

    pub(super) fn missing(error: GatewayError, detail: &'static str) -> Self {
        if error.kind == ErrorKind::NotFound {
            return Self::new(StatusCode::NOT_FOUND, detail);
        }
        error.into()
    }

    pub(super) fn missing_session(error: GatewayError) -> Self {
        Self::missing(error, "session not found")
    }

    pub(super) fn session_read(error: GatewayError) -> Self {
        if Self::symbolic_session(&error) {
            return Self::new(StatusCode::NOT_FOUND, "session not found");
        }
        Self::missing_session(error)
    }

    fn symbolic_session(error: &GatewayError) -> bool {
        error.kind == ErrorKind::Conflict
            && error.detail == "storage directory is occupied by a symbolic link"
    }

    pub(super) fn snapshot_size() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "session snapshot exceeds its byte budget",
        )
    }

    pub(super) fn list_read(error: GatewayError) -> Self {
        match error.kind {
            ErrorKind::Unavailable | ErrorKind::Overloaded | ErrorKind::Conflict => {
                tracing::warn!(kind = ?error.kind, "Session list is temporarily unavailable");
                Self::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "session list temporarily unavailable",
                )
            }
            _ => error.into(),
        }
    }

    pub(super) fn create(error: GatewayError) -> Self {
        let occupied_entry = Self::symbolic_session(&error)
            || (error.kind == ErrorKind::Conflict
                && error.detail == "storage directory is occupied by a non-directory entry");
        let denied = error.kind == ErrorKind::Unavailable
            && error
                .source
                .as_ref()
                .and_then(|source| source.downcast_ref::<std::io::Error>())
                .is_some_and(|cause| cause.kind() == std::io::ErrorKind::PermissionDenied);
        if occupied_entry || denied {
            tracing::warn!(kind = ?error.kind, "Session storage rejected creation");
            return Self::new(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
        }
        error.into()
    }

    pub(super) fn connection(error: GatewayError) -> Self {
        match error.kind {
            ErrorKind::NotFound | ErrorKind::Cancelled | ErrorKind::Conflict => {
                Self::bad("client not connected")
            }
            _ => error.into(),
        }
    }

    pub(super) fn invalidated() -> Self {
        Self::new(StatusCode::CONFLICT, "session list snapshot invalidated")
    }
}

impl From<GatewayError> for HttpError {
    fn from(error: GatewayError) -> Self {
        let status = match error.kind {
            ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
            ErrorKind::NotFound | ErrorKind::SessionArchived => StatusCode::NOT_FOUND,
            ErrorKind::Forbidden => StatusCode::FORBIDDEN,
            ErrorKind::Conflict => StatusCode::CONFLICT,
            ErrorKind::Overloaded
            | ErrorKind::Unavailable
            | ErrorKind::Lagged
            | ErrorKind::Cancelled => StatusCode::SERVICE_UNAVAILABLE,
            ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
            ErrorKind::WriteUncertain
            | ErrorKind::HistoryChanged
            | ErrorKind::HistoryShrank
            | ErrorKind::HistoryTooLarge
            | ErrorKind::Internal => {
                tracing::error!(kind = ?error.kind, "Session HTTP operation failed");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        let mut response = if status == StatusCode::INTERNAL_SERVER_ERROR {
            Self::new(status, "Internal Server Error")
        } else {
            Self::new(status, error.detail)
        };
        if error.kind == ErrorKind::SessionArchived {
            response.code = "session_archived";
        }
        response
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({"error": self.code, "detail": self.detail})),
        )
            .into_response()
    }
}

pub(super) async fn method_not_allowed() -> HttpError {
    HttpError::new(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
}

pub(super) fn ok() -> Response {
    Json(serde_json::json!({"ok": true})).into_response()
}

pub(super) struct RequestCancel {
    pub(super) token: CancellationToken,
    _guard: DropGuard,
}

impl RequestCancel {
    pub(super) fn check(&self) -> HttpResult<()> {
        if self.token.is_cancelled() {
            return Err(HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "request cancelled",
            ));
        }
        Ok(())
    }
}

impl<S: Sync> FromRequestParts<S> for RequestCancel {
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> HttpResult<Self> {
        let token = parts
            .extensions
            .get::<CancellationToken>()
            .map_or_else(CancellationToken::new, CancellationToken::child_token);
        let guard = token.clone().drop_guard();
        let request = Self {
            token,
            _guard: guard,
        };
        request.check()?;
        Ok(request)
    }
}

pub(super) struct ClientId(pub(super) String);

impl<S: Sync> FromRequestParts<S> for ClientId {
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> HttpResult<Self> {
        let raw = parts
            .headers
            .get("x-client-id")
            .ok_or_else(|| HttpError::bad("missing X-Client-Id header"))?;
        let id = raw
            .to_str()
            .map_err(|_| HttpError::bad("client not connected"))?;
        Ok(Self(id.to_owned()))
    }
}

pub(super) struct Body<T>(pub(super) T);

fn is_json(headers: &HeaderMap) -> bool {
    headers.get(header::CONTENT_TYPE).is_none_or(|header| {
        header
            .to_str()
            .ok()
            .and_then(|value| value.split(';').next())
            .is_some_and(|mime| {
                let mime = mime.trim().to_ascii_lowercase();
                mime.strip_prefix("application/")
                    .is_some_and(|subtype| subtype == "json" || subtype.ends_with("+json"))
            })
    })
}

impl<T: super::dto::Input + Send + 'static> FromRequest<HttpState> for Body<T> {
    type Rejection = HttpError;

    async fn from_request(request: Request, state: &HttpState) -> HttpResult<Self> {
        let json = is_json(request.headers());
        let bytes = Bytes::from_request(request, state)
            .await
            .map_err(|error| match error {
                BytesRejection::FailedToBufferBody(ref body)
                    if body.status() == StatusCode::PAYLOAD_TOO_LARGE =>
                {
                    HttpError::new(StatusCode::PAYLOAD_TOO_LARGE, "Request body is too large")
                }
                _ => HttpError::bad("There was an error parsing the body"),
            })?;
        if bytes.is_empty() || bytes.as_ref() == b"null" {
            return Err(HttpError::validation("Field required"));
        }
        if !json {
            return Err(HttpError::validation(
                "Input should be a valid dictionary or object to extract fields from",
            ));
        }
        if bytes.len() > 64 * 1024 {
            return state
                .encoder
                .work(move || super::dto::decode(&bytes))
                .await?
                .map(Self);
        }
        super::dto::decode(&bytes).map(Self)
    }
}

#[derive(Clone)]
pub(super) struct Encoder {
    read: Arc<Semaphore>,
    work: Arc<Semaphore>,
    mutation: Arc<Semaphore>,
}

pub(super) struct Encoding {
    permit: OwnedSemaphorePermit,
    bounded: bool,
}

impl Default for Encoder {
    fn default() -> Self {
        Self {
            read: Arc::new(Semaphore::new(4)),
            work: Arc::new(Semaphore::new(4)),
            mutation: Arc::new(Semaphore::new(4)),
        }
    }
}

fn acquire(pool: &Arc<Semaphore>, bounded: bool) -> HttpResult<Encoding> {
    pool.clone()
        .try_acquire_owned()
        .map(|permit| Encoding { permit, bounded })
        .map_err(|_| {
            HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "session response encoder is busy",
            )
        })
}

impl Encoder {
    pub(super) fn reserve_read(&self) -> HttpResult<Encoding> {
        acquire(&self.read, true)
    }

    pub(super) fn reserve_mutation(&self) -> HttpResult<Encoding> {
        acquire(&self.mutation, false)
    }

    pub(super) async fn work<T, F>(&self, task: F) -> HttpResult<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        acquire(&self.work, false)?
            .work(task)
            .await
            .map(|(_, value)| value)
    }
}

impl Encoding {
    pub(super) async fn work<T, F>(self, task: F) -> HttpResult<(Self, T)>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        tokio::task::spawn_blocking(move || (self, task()))
            .await
            .map_err(|_| {
                tracing::error!("Session response encoder task failed");
                HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
            })
    }

    pub(super) async fn json<T: Serialize + Send + 'static>(self, value: T) -> HttpResult {
        self.encoded(move || value).await
    }

    pub(super) async fn encoded<T: Serialize, F: FnOnce() -> T + Send + 'static>(
        self,
        value: F,
    ) -> HttpResult {
        let bounded = self.bounded;
        let (encoding, json) = self
            .work(move || {
                let value = value();
                if bounded {
                    super::budget::encode(&value)
                } else {
                    serde_json::to_vec(&value).map_err(|error| {
                        tracing::error!(%error, "Session response could not be encoded");
                        HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
                    })
                }
            })
            .await?;
        Ok(encoding.respond(json?))
    }

    pub(super) fn respond(self, bytes: Vec<u8>) -> Response {
        struct ReadBody {
            bytes: Vec<u8>,
            _permit: OwnedSemaphorePermit,
        }

        impl AsRef<[u8]> for ReadBody {
            fn as_ref(&self) -> &[u8] {
                &self.bytes
            }
        }

        let bytes = if self.bounded {
            Bytes::from_owner(ReadBody {
                bytes,
                _permit: self.permit,
            })
        } else {
            Bytes::from(bytes)
        };
        ([(header::CONTENT_TYPE, "application/json")], bytes).into_response()
    }
}
