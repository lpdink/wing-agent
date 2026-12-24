use std::{
    io::{self, Write},
    sync::Arc,
};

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
const WORKERS: usize = 40;

#[derive(Clone)]
pub(super) struct Workers(Arc<Semaphore>);

impl Workers {
    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let permit = self
            .0
            .clone()
            .acquire_owned()
            .await
            .expect("gzip worker semaphore is open");
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(io::Error::other)?
    }
}

impl Default for Workers {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(WORKERS)))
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
            compress(&bytes)
        } else {
            workers.run(move || compress(&bytes)).await
        };
        return match packed {
            Ok(bytes) => {
                prepare_gzip(&mut parts.headers);
                parts
                    .headers
                    .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
                Response::from_parts(parts, Body::from(bytes))
            }
            Err(error) => {
                tracing::error!(%error, "gzip compression failed");
                super::error_response(StatusCode::INTERNAL_SERVER_ERROR, None, None)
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
    Response::from_parts(
        parts,
        Body::new(StreamBody::new(gzip_stream(first, body, workers))),
    )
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
    workers: Workers,
) -> impl Stream<Item = Result<Frame<Bytes>, BoxError>> {
    async_stream::try_stream! {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::new(6));
        let frames = frames(first, body);
        futures_util::pin_mut!(frames);
        let mut trailers = None;
        while let Some(frame) = frames.next().await {
            match frame?.into_data() {
                Ok(data) => {
                    let offload = data.len() >= INLINE_MAX;
                    let pack = move || {
                        encoder.write_all(&data)?;
                        encoder.flush()?;
                        let packed = Bytes::from(std::mem::take(encoder.get_mut()));
                        Ok((encoder, packed))
                    };
                    let packed;
                    (encoder, packed) = if offload { workers.run(pack).await? } else { pack()? };
                    yield Frame::data(packed);
                }
                Err(frame) => trailers = frame.into_trailers().ok(),
            }
        }
        yield Frame::data(Bytes::from(encoder.finish()?));
        if let Some(trailers) = trailers { yield Frame::trailers(trailers); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, middleware, routing::get};
    use std::io::Read;
    use tower::ServiceExt;

    fn request() -> Request {
        Request::builder()
            .uri("/large")
            .header(header::ACCEPT_ENCODING, "gzip, identity;q=0")
            .body(Body::empty())
            .unwrap()
    }

    async fn decoded(response: Response) -> Vec<u8> {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(response.headers()[header::VARY], "Accept-Encoding");
        let size = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .map(|header| header.to_str().unwrap().parse::<usize>().unwrap());
        let payload = response.into_body().collect().await.unwrap().to_bytes();
        if let Some(size) = size {
            assert_eq!(size, payload.len());
        }
        let mut bytes = Vec::new();
        flate2::read::GzDecoder::new(payload.as_ref())
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    }

    #[tokio::test]
    async fn gzip_waiters_keep_negotiation_and_stream_encoding() {
        let workers = Workers::default();
        assert_eq!(workers.0.available_permits(), 40);
        let held = workers.0.acquire_many(40).await.unwrap();
        let router = Router::new()
            .route("/large", get(|| async { "a".repeat(INLINE_MAX) }))
            .route(
                "/stream",
                get(|| async {
                    Body::from_stream(stream::iter([
                        Ok::<_, io::Error>(Bytes::from(vec![b'b'; INLINE_MAX])),
                        Ok(Bytes::from_static(b"tail")),
                    ]))
                }),
            )
            .layer(middleware::from_fn_with_state(workers.clone(), apply));
        let futures = (0..18).map(|_| router.clone().oneshot(request()));
        let mut waiting = Box::pin(futures_util::future::join_all(futures));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        let mut abandoned = Box::pin(router.clone().oneshot(request()));
        assert!(futures_util::poll!(&mut abandoned).is_pending());
        drop(abandoned);
        let mut stream = request();
        *stream.uri_mut() = "/stream".parse().unwrap();
        let response = router.oneshot(stream).await.unwrap();
        assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
        let mut streamed = Box::pin(decoded(response));
        assert!(futures_util::poll!(&mut streamed).is_pending());
        drop(held);
        for response in waiting.await {
            assert_eq!(decoded(response.unwrap()).await, vec![b'a'; INLINE_MAX]);
        }
        let bytes = streamed.await;
        assert_eq!(&bytes[..INLINE_MAX], vec![b'b'; INLINE_MAX]);
        assert_eq!(&bytes[INLINE_MAX..], b"tail");
        assert_eq!(workers.0.available_permits(), 40);
    }

    #[tokio::test]
    async fn cancelled_request_keeps_its_permit_until_running_compression_returns() {
        let workers = Workers::default();
        let held = workers.0.acquire_many(39).await.unwrap();
        let (entered, inside) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let pool = workers.clone();
        let running = tokio::spawn(async move {
            pool.run(move || {
                entered.send(()).unwrap();
                blocked.recv().unwrap();
                Ok(())
            })
            .await
            .unwrap();
        });
        inside.await.unwrap();
        running.abort();
        assert!(running.await.unwrap_err().is_cancelled());
        assert_eq!(workers.0.available_permits(), 0);
        release.send(()).unwrap();
        let next = workers.0.acquire().await.unwrap();
        drop(next);
        drop(held);
        assert_eq!(workers.0.available_permits(), 40);
    }
}
