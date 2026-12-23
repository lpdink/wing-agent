use std::{io::Write, sync::Arc};

use axum::{
    BoxError,
    body::{Body, Bytes, HttpBody},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use flate2::{Compression, write::GzEncoder};
use futures_util::{Stream, StreamExt, stream};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use tokio::sync::Semaphore;

use super::cors::append_vary;

const MINIMUM: usize = 1024;
const INLINE_MAX: usize = 128 * 1024;
const STREAM_CHUNK: usize = 32 * 1024;

pub(super) async fn apply(
    State(workers): State<Arc<Semaphore>>,
    request: Request,
    next: Next,
) -> Response {
    let gzip = request
        .headers()
        .get(header::ACCEPT_ENCODING)
        .is_some_and(|value| value.as_bytes().windows(4).any(|token| token == b"gzip"));
    let head = request.method() == Method::HEAD;
    let response = next.run(request).await;
    if head
        || response.status().is_informational()
        || response.status() == StatusCode::PARTIAL_CONTENT
        || excluded(response.headers())
    {
        return response;
    }
    let (mut parts, mut body) = response.into_parts();
    let Some(first) = body.frame().await else {
        return Response::from_parts(parts, body);
    };
    let single =
        body.is_end_stream() && first.as_ref().is_ok_and(|frame| frame.data_ref().is_some());
    if single {
        let bytes = first
            .expect("single body frame")
            .into_data()
            .expect("single body data");
        if bytes.len() < MINIMUM || !gzip {
            if bytes.len() >= MINIMUM {
                append_vary(&mut parts.headers, "Accept-Encoding");
            }
            parts
                .headers
                .entry(header::CONTENT_LENGTH)
                .or_insert_with(|| HeaderValue::from(bytes.len()));
            return Response::from_parts(parts, Body::from(bytes));
        }
        prepare_gzip(&mut parts.headers);
        let packed = if bytes.len() < INLINE_MAX {
            compress(&bytes)
        } else if let Ok(permit) = workers.try_acquire_owned() {
            match tokio::task::spawn_blocking(move || {
                let _permit = permit;
                compress(&bytes)
            })
            .await
            {
                Ok(result) => result,
                Err(error) => Err(std::io::Error::other(error)),
            }
        } else {
            return Response::from_parts(
                parts,
                Body::new(StreamBody::new(gzip_stream(Ok(Frame::data(bytes)), body))),
            );
        };
        return match packed {
            Ok(bytes) => {
                parts
                    .headers
                    .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
                Response::from_parts(parts, Body::from(bytes))
            }
            Err(error) => {
                tracing::error!(%error, "failed to compress HTTP response");
                super::error::error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    None,
                    Some("Internal Server Error"),
                )
            }
        };
    }
    if first.is_err() || !gzip {
        if first.is_ok() {
            append_vary(&mut parts.headers, "Accept-Encoding");
        }
        return Response::from_parts(parts, replay(first, body));
    }
    prepare_gzip(&mut parts.headers);
    Response::from_parts(parts, Body::new(StreamBody::new(gzip_stream(first, body))))
}

fn prepare_gzip(headers: &mut HeaderMap) {
    append_vary(headers, "Accept-Encoding");
    headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    headers.remove(header::CONTENT_LENGTH);
}

fn excluded(headers: &HeaderMap) -> bool {
    if headers.contains_key(header::CONTENT_ENCODING) {
        return true;
    }
    let Some(kind) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let kind = kind
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        kind.as_str(),
        "application/grpc"
            | "application/gzip"
            | "application/x-gzip"
            | "application/zip"
            | "font/woff"
            | "font/woff2"
            | "image/avif"
            | "image/gif"
            | "image/jpeg"
            | "image/png"
            | "image/webp"
            | "text/event-stream"
    ) || kind.starts_with("audio/")
        || kind.starts_with("video/")
        || kind.starts_with("application/grpc+")
}

fn compress(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(6));
    encoder.write_all(bytes)?;
    encoder.finish()
}

fn replay(first: Result<Frame<Bytes>, axum::Error>, body: Body) -> Body {
    Body::new(StreamBody::new(frames(first, body)))
}

fn frames(
    first: Result<Frame<Bytes>, axum::Error>,
    body: Body,
) -> impl Stream<Item = Result<Frame<Bytes>, axum::Error>> {
    stream::iter([first]).chain(stream::unfold(body, |mut body| async move {
        body.frame().await.map(|frame| (frame, body))
    }))
}

fn gzip_stream(
    first: Result<Frame<Bytes>, axum::Error>,
    body: Body,
) -> impl Stream<Item = Result<Frame<Bytes>, BoxError>> {
    async_stream::try_stream! {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::new(6));
        let frames = frames(first, body);
        futures_util::pin_mut!(frames);
        let mut trailers = None;
        while let Some(frame) = frames.next().await {
            match frame?.into_data() {
                Ok(data) => for chunk in data.chunks(STREAM_CHUNK) {
                    encoder.write_all(chunk)?;
                    encoder.flush()?;
                    yield Frame::data(Bytes::from(std::mem::take(encoder.get_mut())));
                },
                Err(frame) => trailers = frame.into_trailers().ok(),
            }
        }
        yield Frame::data(Bytes::from(encoder.finish()?));
        if let Some(trailers) = trailers { yield Frame::trailers(trailers); }
    }
}
