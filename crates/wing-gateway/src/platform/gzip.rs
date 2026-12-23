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

#[derive(Clone)]
pub(super) struct Workers {
    admitting: Arc<Semaphore>,
    running: Arc<Semaphore>,
}

impl Workers {
    pub(super) fn new(admitted: usize, workers: usize) -> Self {
        Self {
            admitting: Arc::new(Semaphore::new(admitted)),
            running: Arc::new(Semaphore::new(workers)),
        }
    }

    async fn compress(self, bytes: Bytes) -> Result<Vec<u8>, StatusCode> {
        let admitted = self
            .admitting
            .try_acquire_owned()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let running = self
            .running
            .acquire_owned()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        tokio::task::spawn_blocking(move || {
            let (_admitted, _running) = (admitted, running);
            compress(&bytes)
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
}

impl Default for Workers {
    fn default() -> Self {
        Self::new(16, 8)
    }
}

pub(super) async fn apply(
    State(workers): State<Workers>,
    request: Request,
    next: Next,
) -> Response {
    let gzip = request
        .headers()
        .get(header::ACCEPT_ENCODING)
        .is_some_and(|value| value.as_bytes().windows(4).any(|token| token == b"gzip"));
    let identity = identity_allowed(request.headers());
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
        let packed = if bytes.len() < INLINE_MAX {
            compress(&bytes).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
        } else {
            workers.compress(bytes.clone()).await
        };
        append_vary(&mut parts.headers, "Accept-Encoding");
        return match packed {
            Ok(bytes) => {
                prepare_gzip(&mut parts.headers);
                parts
                    .headers
                    .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
                Response::from_parts(parts, Body::from(bytes))
            }
            Err(_) if identity => {
                parts
                    .headers
                    .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
                Response::from_parts(parts, Body::from(bytes))
            }
            Err(_) => {
                prepare_gzip(&mut parts.headers);
                Response::from_parts(
                    parts,
                    Body::new(StreamBody::new(gzip_stream(
                        Ok(Frame::data(bytes)),
                        Body::empty(),
                    ))),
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

fn identity_allowed(headers: &HeaderMap) -> bool {
    let mut wildcard = true;
    for coding in headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|value| value.split(','))
    {
        let mut parts = coding.split(';');
        let name = parts.next().unwrap_or_default().trim();
        let allowed = parts
            .find_map(|param| {
                let (key, value) = param.trim().split_once('=')?;
                key.eq_ignore_ascii_case("q")
                    .then(|| value.trim().parse::<f32>().unwrap_or(1.0) > 0.0)
            })
            .unwrap_or(true);
        if name.eq_ignore_ascii_case("identity") {
            return allowed;
        }
        if name == "*" {
            wildcard = allowed;
        }
    }
    wildcard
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

#[cfg(test)]
mod tests {
    use std::task::Poll;

    use axum::{Router, middleware, routing::get};
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn large_buffer_waits_in_bounded_queue_and_cancellation_frees_slot() {
        let workers = Workers::new(1, 1);
        let held = workers.running.clone().acquire_owned().await.unwrap();
        let router = Router::new()
            .route("/large", get(|| async { "a".repeat(INLINE_MAX) }))
            .layer(middleware::from_fn_with_state(workers.clone(), apply));
        let request = || {
            Request::builder()
                .uri("/large")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap()
        };
        let mut waiting = Box::pin(router.clone().oneshot(request()));
        assert!(matches!(futures_util::poll!(&mut waiting), Poll::Pending));
        assert_eq!(workers.admitting.available_permits(), 0);
        let identity = router.clone().oneshot(request()).await.unwrap();
        assert_eq!(identity.status(), StatusCode::OK);
        assert!(!identity.headers().contains_key(header::CONTENT_ENCODING));
        assert_eq!(identity.headers()[header::VARY], "Accept-Encoding");
        assert_eq!(
            identity
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .len(),
            INLINE_MAX
        );
        let mut exclusive = request();
        exclusive.headers_mut().insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip, identity;q=0"),
        );
        let streamed = router.clone().oneshot(exclusive).await.unwrap();
        assert_eq!(streamed.status(), StatusCode::OK);
        assert_eq!(streamed.headers()[header::CONTENT_ENCODING], "gzip");
        let payload = streamed.into_body().collect().await.unwrap().to_bytes();
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::GzDecoder::new(payload.as_ref()),
            &mut decoded,
        )
        .unwrap();
        assert_eq!(decoded, vec![b'a'; INLINE_MAX]);
        drop(waiting);
        assert_eq!(workers.admitting.available_permits(), 1);
        let mut waiting = Box::pin(router.oneshot(request()));
        assert!(matches!(futures_util::poll!(&mut waiting), Poll::Pending));
        drop(held);
        let compressed = waiting.await.unwrap();
        assert_eq!(compressed.status(), 200);
        assert_eq!(compressed.headers()[header::CONTENT_ENCODING], "gzip");
        let size = compressed.headers()[header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert_eq!(
            compressed
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .len(),
            size
        );
    }
}
