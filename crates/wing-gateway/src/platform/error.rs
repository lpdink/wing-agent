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

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;
    use serde_json::Value;

    use super::*;

    #[tokio::test]
    async fn domain_errors_keep_machine_codes_and_redact_internal_details() {
        let expected = [
            (ErrorKind::InvalidInput, 400, "bad_request"),
            (ErrorKind::Forbidden, 403, "forbidden"),
            (ErrorKind::NotFound, 404, "not_found"),
            (ErrorKind::SessionArchived, 404, "session_archived"),
            (ErrorKind::Conflict, 409, "error"),
            (ErrorKind::Cancelled, 409, "error"),
            (ErrorKind::Overloaded, 503, "service_unavailable"),
            (ErrorKind::Unavailable, 503, "service_unavailable"),
            (ErrorKind::Lagged, 503, "service_unavailable"),
            (ErrorKind::TimedOut, 504, "gateway_timeout"),
            (ErrorKind::WriteUncertain, 500, "internal_error"),
            (ErrorKind::HistoryChanged, 500, "internal_error"),
            (ErrorKind::HistoryShrank, 500, "internal_error"),
            (ErrorKind::HistoryTooLarge, 500, "internal_error"),
            (ErrorKind::Internal, 500, "internal_error"),
        ];
        for (kind, status, code) in expected {
            let response = gateway_error(GatewayError::new(kind, "detail"));
            assert_eq!(response.status(), status);
            let body = json(response).await;
            assert_eq!(body["error"], code);
            assert_eq!(
                body["detail"],
                if status == 500 {
                    "Internal Server Error"
                } else {
                    "detail"
                }
            );
        }
        let detail = "no active feedback waiter for this tool_call_id";
        let mut error = GatewayError::new(ErrorKind::InvalidInput, detail);
        error.source = Some(std::io::Error::other("private cause").into());
        let error = error.with_code("feedback_waiter_inactive");
        let src = error.source.as_ref().unwrap();
        assert!(src.downcast_ref::<std::io::Error>().is_some());
        assert_eq!(error.code(), Some("feedback_waiter_inactive"));
        let response = gateway_error(error);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json(response).await,
            serde_json::json!({"error":"bad_request","detail":detail})
        );
        assert_eq!(
            json(error_response(StatusCode::UNPROCESSABLE_ENTITY, None, None)).await,
            serde_json::json!({"error":"validation_error"})
        );
    }

    async fn json(response: Response) -> Value {
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }
}
