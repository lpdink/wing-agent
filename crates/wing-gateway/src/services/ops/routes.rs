use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{RawQuery, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};

use crate::{
    boundary::{CancellationToken, ErrorKind, GatewayError, config::ConfigSource},
    platform::blocking,
    services::Services,
};

use super::{Metrics, MetricsSource, Ops, RuntimeMetrics, query, usage};

#[derive(Clone)]
enum Binding {
    Standalone(Arc<Ops>, Arc<dyn MetricsSource>),
    Gateway(Arc<Services>),
}

impl Binding {
    fn resolve(&self) -> crate::boundary::Result<(&Arc<Ops>, &Arc<dyn MetricsSource>)> {
        match self {
            Self::Standalone(ops, source) => Ok((ops, source)),
            Self::Gateway(services) => {
                let bound = services.operational()?;
                Ok((&bound.ops, &bound.metrics_source))
            }
        }
    }
}

/// The composition root applies gateway auth and setup middleware to the merged router.
pub fn routes(ops: Arc<Ops>, source: Arc<dyn MetricsSource>) -> Router<()> {
    register_routes(Binding::Standalone(ops, source))
}

pub(in crate::services) fn gateway_routes(services: Arc<Services>) -> Router<()> {
    register_routes(Binding::Gateway(services))
}

struct SetupMetrics(PathBuf);

impl MetricsSource for SetupMetrics {
    fn snapshot(&self) -> RuntimeMetrics {
        RuntimeMetrics {
            setup_mode: true,
            core_path: Some(self.0.clone()),
            ..RuntimeMetrics::default()
        }
    }

    fn in_setup_mode(&self) -> bool {
        true
    }

    fn database_ready(&self) -> Option<bool> {
        None
    }
}

pub(crate) fn setup_routes(config: Arc<dyn ConfigSource>, core: PathBuf) -> Router {
    let metrics = Arc::new(Metrics::new(config));
    let source = Arc::new(SetupMetrics(core));
    Router::new().route(
        "/metrics",
        get(move || async move {
            scrape(move || metrics.render_gateway(source.as_ref(), None)).await
        })
        .head(method_not_allowed)
        .fallback(method_not_allowed),
    )
}

fn register_routes(binding: Binding) -> Router<()> {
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
        .with_state(binding)
}

async fn metrics(State(binding): State<Binding>) -> Response {
    let (ops, source) = match binding.resolve() {
        Ok(binding) => binding,
        Err(err) => return gateway_error(err),
    };
    if !source.in_setup_mode() {
        match ops.config.snapshot() {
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
    let metrics = ops.metrics.clone();
    let source = source.clone();
    scrape(move || match &binding {
        Binding::Gateway(services) => metrics.render_gateway(source.as_ref(), Some(services)),
        Binding::Standalone(_, _) => metrics.render(source.as_ref()),
    })
    .await
}

async fn scrape(render: impl FnOnce() -> String + Send + 'static) -> Response {
    let body = blocking::spawn((), render).await;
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

async fn usage(State(binding): State<Binding>, RawQuery(raw): RawQuery) -> Response {
    let (ops, source) = match binding.resolve() {
        Ok(binding) => binding,
        Err(err) => return gateway_error(err),
    };
    if source.in_setup_mode() {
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
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let config = match ops.config.snapshot() {
        Ok(config) => config,
        Err(err) => return gateway_error(err),
    };
    let report = if source.database_ready() == Some(false) {
        let empty = tokio::task::spawn_blocking(move || usage::empty(request)).await;
        match empty {
            Ok(report) => report,
            Err(err) => return gateway_error(encoding_task_error(err)),
        }
    } else {
        if let Err(err) = ops.audit.wait_for_usage(&cancel).await {
            return gateway_error(err);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let reader_cancel = cancel.clone();
        let read = query(ops.usage_reads.as_ref(), &cancel, move |conn| {
            usage::read_until(conn, reader_cancel, deadline, |conn| {
                usage::report(conn, request, config.effective())
            })
        });
        let result = tokio::time::timeout_at(deadline.into(), read)
            .await
            .unwrap_or_else(|_| Err(usage::read_timeout()));
        match result {
            Ok(report) => report,
            Err(err) => return gateway_error(err),
        }
    };
    if report.cold {
        ops.rollup.requested.notify_one();
    }
    let encoded = blocking::spawn((), move || encode(&report))
        .await
        .unwrap_or_else(|err| Err(encoding_task_error(err)));
    match encoded {
        Ok(body) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(err) => gateway_error(err),
    }
}

fn encoding_task_error(error: impl Into<anyhow::Error>) -> GatewayError {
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
