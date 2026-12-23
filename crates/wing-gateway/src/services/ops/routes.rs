use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{RawQuery, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::boundary::{CancellationToken, ErrorKind, GatewayError};

use super::{ErrorSignal, MetricsSource, Ops, query, usage};

#[derive(Clone)]
struct Routes {
    ops: Arc<Ops>,
    source: Arc<dyn MetricsSource>,
    usage_slots: Arc<Semaphore>,
    scrape_slots: Arc<Semaphore>,
}

/// The composition root applies gateway auth and setup middleware to the merged router.
pub fn routes(ops: Arc<Ops>, source: Arc<dyn MetricsSource>) -> Router<()> {
    Router::new()
        .route(
            "/metrics",
            get(metrics)
                .head(method_not_allowed)
                .fallback(method_not_allowed),
        )
        .route(
            "/api/usage",
            get(usage)
                .head(method_not_allowed)
                .fallback(method_not_allowed),
        )
        .with_state(Routes {
            ops,
            source,
            usage_slots: Arc::new(Semaphore::new(4)),
            scrape_slots: Arc::new(Semaphore::new(2)),
        })
}

async fn metrics(State(state): State<Routes>) -> Response {
    if !state.source.in_setup_mode() {
        match state.ops.config.snapshot() {
            Ok(config)
                if config
                    .effective()
                    .get("gateway")
                    .and_then(|gateway| gateway.get("metrics"))
                    .and_then(|metrics| metrics.get("enabled"))
                    .and_then(Value::as_bool)
                    == Some(false) =>
            {
                return error(StatusCode::NOT_FOUND, "not_found", "Not Found");
            }
            Err(err) => return gateway_error(err),
            _ => {}
        }
    }
    let Ok(slot) = state.scrape_slots.try_acquire_owned() else {
        return overloaded();
    };
    let body = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        state.ops.metrics.render(state.source.as_ref())
    })
    .await;
    match body {
        Ok(body) => (
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            body,
        )
            .into_response(),
        Err(err) => {
            tracing::error!(%err, "metrics collector failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "metrics collector failed",
            )
        }
    }
}

async fn usage(State(state): State<Routes>, RawQuery(raw): RawQuery) -> Response {
    if state.source.in_setup_mode() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "setup_mode",
            "gateway is in setup mode",
        );
    }
    let request = match usage::Request::parse(raw) {
        Ok(request) => request,
        Err(usage::QueryError::Semantic(err)) => return gateway_error(err),
        Err(usage::QueryError::Shape(detail)) => {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation_error",
                &detail,
            );
        }
    };
    let Ok(slot) = state.usage_slots.try_acquire_owned() else {
        return overloaded();
    };
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let config = match state.ops.config.snapshot() {
        Ok(config) => config,
        Err(err) => return gateway_error(err),
    };
    let (report, slot) = if state.source.database_ready() == Some(false) {
        state.ops.metrics.error(ErrorSignal::DatabaseDegraded);
        let empty = tokio::task::spawn_blocking(move || (usage::empty(request), slot)).await;
        match empty {
            Ok(report) => report,
            Err(err) => return gateway_error(encoding_task_error(err)),
        }
    } else {
        if let Err(err) = state.ops.audit.flush(&cancel).await {
            return gateway_error(err);
        }
        if let Err(err) = state.ops.rollup.advance(8, &cancel).await {
            state.ops.metrics.error(ErrorSignal::UsageRollupFailed);
            tracing::warn!(?err, "usage rollup could not advance, querying audit facts");
        }
        let result = query(state.ops.database.as_ref(), &cancel, move |conn| {
            Ok((usage::report(conn, request, config.effective())?, slot))
        })
        .await;
        match result {
            Ok(report) => report,
            Err(err) => return gateway_error(err),
        }
    };
    let encoded = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        encode(&report)
    })
    .await
    .unwrap_or_else(|err| Err(encoding_task_error(err)));
    match encoded {
        Ok(body) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(err) => gateway_error(err),
    }
}

fn encoding_task_error(error: tokio::task::JoinError) -> GatewayError {
    GatewayError {
        kind: ErrorKind::Internal,
        detail: "usage response worker failed".into(),
        source: Some(error.into()),
    }
}

fn encode(report: &usage::Report) -> crate::boundary::Result<Vec<u8>> {
    serde_json::to_vec(report).map_err(|err| GatewayError {
        kind: ErrorKind::Internal,
        detail: "could not encode usage response".into(),
        source: Some(err.into()),
    })
}

async fn method_not_allowed() -> Response {
    (
        [(header::ALLOW, "GET")],
        error(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "Method Not Allowed",
        ),
    )
        .into_response()
}

fn overloaded() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
        "operational route is at capacity",
    )
}

fn gateway_error(err: GatewayError) -> Response {
    let (status, kind) = match err.kind {
        ErrorKind::InvalidInput => (StatusCode::BAD_REQUEST, "bad_request"),
        ErrorKind::NotFound => (StatusCode::NOT_FOUND, "not_found"),
        ErrorKind::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    };
    if status.is_server_error() {
        tracing::warn!(?err, "operational route failed");
    }
    error(status, kind, &err.detail)
}

fn error(status: StatusCode, kind: &str, detail: &str) -> Response {
    (status, Json(json!({ "error": kind, "detail": detail }))).into_response()
}
