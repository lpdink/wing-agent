use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::boundary::{ErrorKind, GatewayError};

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a str>,
}

pub fn error_response(status: StatusCode, code: Option<&str>, detail: Option<&str>) -> Response {
    let error = code.unwrap_or(match status.as_u16() {
        400 => "bad_request",
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not_found",
        405 => "method_not_allowed",
        422 => "validation_error",
        500 => "internal_error",
        503 => "service_unavailable",
        504 => "gateway_timeout",
        _ => "error",
    });
    (status, Json(ErrorBody { error, detail })).into_response()
}

pub fn gateway_error(error: GatewayError) -> Response {
    let (status, code) = match error.kind {
        ErrorKind::InvalidInput => (StatusCode::BAD_REQUEST, None),
        ErrorKind::Forbidden => (StatusCode::FORBIDDEN, None),
        ErrorKind::NotFound => (StatusCode::NOT_FOUND, None),
        ErrorKind::SessionArchived => (StatusCode::NOT_FOUND, Some("session_archived")),
        ErrorKind::Conflict | ErrorKind::Cancelled => (StatusCode::CONFLICT, None),
        ErrorKind::Overloaded | ErrorKind::Unavailable | ErrorKind::Lagged => {
            (StatusCode::SERVICE_UNAVAILABLE, None)
        }
        ErrorKind::TimedOut => (StatusCode::GATEWAY_TIMEOUT, None),
        ErrorKind::WriteUncertain
        | ErrorKind::HistoryChanged
        | ErrorKind::HistoryShrank
        | ErrorKind::HistoryTooLarge
        | ErrorKind::Internal => (StatusCode::INTERNAL_SERVER_ERROR, None),
    };
    let detail = if status == StatusCode::INTERNAL_SERVER_ERROR {
        "Internal Server Error"
    } else {
        &error.detail
    };
    error_response(status, code, Some(detail))
}

pub(super) async fn not_found() -> Response {
    error_response(StatusCode::NOT_FOUND, None, Some("Not Found"))
}

pub(super) async fn method_not_allowed() -> Response {
    error_response(
        StatusCode::METHOD_NOT_ALLOWED,
        None,
        Some("Method Not Allowed"),
    )
}
