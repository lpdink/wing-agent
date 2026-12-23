use std::{
    io::{self, BufWriter, Write},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::Body,
    extract::{RawQuery, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::boundary::{CancellationToken, ErrorKind, GatewayError};

use crate::services::Services;

use super::{ErrorSignal, MetricsSource, Ops, query, usage};

#[derive(Clone)]
struct Routes {
    binding: Binding,
    usage_slots: Arc<Semaphore>,
    scrape_slots: Arc<Semaphore>,
}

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
        .with_state(Routes {
            binding,
            usage_slots: Arc::new(Semaphore::new(4)),
            scrape_slots: Arc::new(Semaphore::new(2)),
        })
}

async fn metrics(State(state): State<Routes>) -> Response {
    let (ops, source) = match state.binding.resolve() {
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
    let Ok(slot) = state.scrape_slots.try_acquire_owned() else {
        return overloaded();
    };
    let metrics = ops.metrics.clone();
    let source = source.clone();
    let body = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let mut output = metrics.render(source.as_ref());
        if let Binding::Gateway(services) = state.binding {
            services.wake().write_metrics(&mut output);
        }
        output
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
    let (ops, source) = match state.binding.resolve() {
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
    let Ok(slot) = state.usage_slots.try_acquire_owned() else {
        return overloaded();
    };
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let config = match ops.config.snapshot() {
        Ok(config) => config,
        Err(err) => return gateway_error(err),
    };
    let (report, slot) = if source.database_ready() == Some(false) {
        ops.metrics.error(ErrorSignal::DatabaseDegraded);
        let empty = tokio::task::spawn_blocking(move || (usage::empty(request), slot)).await;
        match empty {
            Ok(report) => report,
            Err(err) => return gateway_error(encoding_task_error(err)),
        }
    } else {
        if let Err(err) = ops.audit.flush(&cancel).await {
            return gateway_error(err);
        }
        let rebuild = cancel.child_token();
        let _rebuild_guard = rebuild.clone().drop_guard();
        let advance = ops.rollup.advance(8, &rebuild);
        tokio::pin!(advance);
        let result = tokio::select! {
            result = &mut advance => result,
            () = tokio::time::sleep(Duration::from_millis(500)) => {
                rebuild.cancel();
                advance.await
            }
        };
        match result {
            Err(err) if err.kind == ErrorKind::Cancelled && rebuild.is_cancelled() => {
                tracing::debug!("usage rollup still pending, querying audit facts");
            }
            Err(err) => {
                ops.metrics.error(ErrorSignal::UsageRollupFailed);
                tracing::warn!(?err, "usage rollup could not advance, querying audit facts");
            }
            Ok(_) => {}
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let reader_cancel = cancel.clone();
        let read = query(ops.usage_reads.as_ref(), &cancel, move |conn| {
            let report = usage::read_until(conn, reader_cancel, deadline, |conn| {
                usage::report(conn, request, config.effective())
            })?;
            Ok((report, slot))
        });
        let result = tokio::time::timeout_at(deadline.into(), read)
            .await
            .unwrap_or_else(|_| Err(usage::read_timeout()));
        match result {
            Ok(report) => report,
            Err(err) => return gateway_error(err),
        }
    };
    if report.needs_streaming() {
        return stream_usage(report, slot);
    }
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

fn stream_usage(report: usage::Report, slot: OwnedSemaphorePermit) -> Response {
    let (send, chunks) = mpsc::channel(2);
    let worker = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let mut buffer = BufWriter::with_capacity(32 * 1024, UsageChunks(send));
        serde_json::to_writer(&mut buffer, &report).map_err(io::Error::other)?;
        buffer.flush()
    });
    let settled = futures_util::stream::once(async move {
        match worker.await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(error) => Some(io::Error::other(encoding_task_error(error))),
        }
        .map(|error| {
            tracing::warn!(%error, "streaming usage response failed");
            Err(error)
        })
    })
    .filter_map(std::future::ready);
    let body = Body::from_stream(ReceiverStream::new(chunks).map(Ok).chain(settled));
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

struct UsageChunks(mpsc::Sender<Bytes>);

impl Write for UsageChunks {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(Bytes::copy_from_slice(bytes))
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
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
