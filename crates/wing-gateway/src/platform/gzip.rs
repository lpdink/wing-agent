use std::{
    io::{self, Write},
    sync::Arc,
    thread,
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
use tokio::sync::{Semaphore, oneshot};
use tokio_util::task::TaskTracker;

use super::cors::append_vary;

const MINIMUM: usize = 1024;
const INLINE_MAX: usize = 128 * 1024;
const WORKERS: usize = 40;

#[derive(Clone)]
pub(super) struct GzipJobs(pub(super) TaskTracker);

#[derive(Clone)]
pub(super) struct Workers {
    active: Arc<Semaphore>,
    #[cfg(test)]
    fail_to_start: bool,
}

impl Workers {
    async fn run<T: Send + 'static>(
        &self,
        jobs: Option<&GzipJobs>,
        work: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let permit = self
            .active
            .clone()
            .acquire_owned()
            .await
            .expect("gzip worker semaphore is open");
        #[cfg(test)]
        if self.fail_to_start {
            return Err(io::Error::other("gzip test worker could not start"));
        }
        let job = jobs.map(|jobs| jobs.0.token());
        let (send, receive) = oneshot::channel();
        // Starlette's gzip workers are independent of the default blocking executor.
        thread::Builder::new()
            .name("gateway gzip".into())
            .spawn(move || {
                let _job = job;
                let result = work();
                drop(permit);
                let _ = send.send(result);
            })?;
        receive.await.map_err(io::Error::other)?
    }
}

impl Default for Workers {
    fn default() -> Self {
        Self {
            active: Arc::new(Semaphore::new(WORKERS)),
            #[cfg(test)]
            fail_to_start: false,
        }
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
    let jobs = request.extensions().get::<GzipJobs>().cloned();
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
            workers.run(jobs.as_ref(), move || compress(&bytes)).await
        };
        return match packed {
            Ok(bytes) => {
                prepare_gzip(&mut parts.headers);
                parts
                    .headers
                    .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
                Response::from_parts(parts, Body::from(bytes))
            }
            Err(error) => compression_failed(error),
        };
    }
    if !gzip {
        if first.is_ok() {
            append_vary(&mut parts.headers, "Accept-Encoding");
        }
        return Response::from_parts(parts, replay(first, body));
    }
    let mut compressed = Box::pin(gzip_stream(first, body, workers, jobs));
    let frame = match compressed
        .next()
        .await
        .expect("gzip stream emits a frame or error")
    {
        Ok(frame) => frame,
        Err(error) => return compression_failed(error),
    };
    prepare_gzip(&mut parts.headers);
    let frames = stream::iter([Ok(frame)]).chain(compressed);
    Response::from_parts(parts, Body::new(StreamBody::new(frames)))
}

fn compression_failed(error: impl std::fmt::Display) -> Response {
    tracing::error!(%error, "gzip compression failed");
    super::error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        None,
        Some("Internal Server Error"),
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
    jobs: Option<GzipJobs>,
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
                    (encoder, packed) = if offload { workers.run(jobs.as_ref(), pack).await? } else { pack()? };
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
        assert_eq!(workers.active.available_permits(), 40);
        let held = workers.active.acquire_many(40).await.unwrap();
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
        let mut streamed = Box::pin(router.oneshot(stream));
        assert!(futures_util::poll!(&mut streamed).is_pending());
        drop(held);
        for response in waiting.await {
            assert_eq!(decoded(response.unwrap()).await, vec![b'a'; INLINE_MAX]);
        }
        let response = streamed.await.unwrap();
        assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
        let bytes = decoded(response).await;
        assert_eq!(&bytes[..INLINE_MAX], vec![b'b'; INLINE_MAX]);
        assert_eq!(&bytes[INLINE_MAX..], b"tail");
        assert_eq!(workers.active.available_permits(), 40);
    }

    #[test]
    fn tcp_gzip_awaits_its_first_frame_and_progresses_with_shared_pool_occupied() {
        use std::time::Duration;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::{TcpListener, TcpStream},
            time::timeout,
        };
        use tokio_util::sync::CancellationToken;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let wait = Duration::from_secs(5);
            let (pool_entered, inside_pool) = oneshot::channel();
            let (release_pool, blocked_pool) = std::sync::mpsc::channel();
            let blocking = tokio::task::spawn_blocking(move || {
                pool_entered.send(()).unwrap();
                blocked_pool.recv().ok();
            });
            timeout(wait, inside_pool).await.unwrap().unwrap();
            let workers = Workers::default();
            let permits = workers.active.acquire_many(40).await.unwrap();
            let (body_entered, inside_body) = oneshot::channel();
            let body_entered = Arc::new(std::sync::Mutex::new(Some(body_entered)));
            let router = Router::new().route("/stream", get(move || async move {
                let entered = body_entered.lock().unwrap().take().unwrap();
                Body::from_stream(async_stream::stream! {
                    entered.send(()).unwrap();
                    yield Ok::<_, io::Error>(Bytes::from(vec![b'a'; INLINE_MAX]));
                })
            })).layer(middleware::from_fn_with_state(workers.clone(), apply));
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let address = listener.local_addr().unwrap();
            let stop = CancellationToken::new();
            let server = tokio::spawn(crate::platform::serve(listener, router, stop.clone()));
            let mut socket = TcpStream::connect(address).await.unwrap();
            socket.write_all(b"GET /stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAccept-Encoding: gzip\r\n\r\n").await.unwrap();
            timeout(wait, inside_body).await.unwrap().unwrap();
            assert!(timeout(Duration::from_millis(50), socket.read_u8()).await.is_err());
            drop(permits);
            let mut response = Vec::new();
            timeout(wait, socket.read_to_end(&mut response)).await.unwrap().unwrap();
            assert!(response.starts_with(b"HTTP/1.1 200"));
            assert!(response.windows(b"content-encoding: gzip".len()).any(|part| part == b"content-encoding: gzip"));
            assert!(response.ends_with(b"0\r\n\r\n"));
            assert!(!blocking.is_finished());
            release_pool.send(()).unwrap();
            blocking.await.unwrap();
            stop.cancel();
            server.await.unwrap().unwrap();
        });
    }

    #[tokio::test]
    async fn first_gzip_job_failure_returns_500_and_a_later_failure_ends_the_body() {
        let workers = Workers {
            fail_to_start: true,
            ..Workers::default()
        };
        let router = Router::new()
            .route(
                "/{first}",
                get(
                    |axum::extract::Path(first): axum::extract::Path<bool>| async move {
                        let large = Ok::<_, io::Error>(Bytes::from(vec![b'a'; INLINE_MAX]));
                        let frames = if first {
                            vec![large]
                        } else {
                            vec![Ok(Bytes::from_static(b"first")), large]
                        };
                        Body::from_stream(stream::iter(frames))
                    },
                ),
            )
            .layer(middleware::from_fn_with_state(workers, apply));
        for first in [true, false] {
            let mut request = request();
            *request.uri_mut() = format!("/{first}").parse().unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            if first {
                assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
                assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
            } else {
                assert_eq!(response.status(), StatusCode::OK);
                let mut body = response.into_body();
                assert!(body.frame().await.unwrap().unwrap().is_data());
                assert!(body.frame().await.unwrap().is_err());
            }
        }
    }

    #[tokio::test]
    async fn cancelled_request_keeps_its_permit_until_running_compression_returns() {
        let workers = Workers::default();
        let held = workers.active.acquire_many(39).await.unwrap();
        let (entered, inside) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let pool = workers.clone();
        let jobs = GzipJobs(TaskTracker::new());
        let tracked = jobs.clone();
        let running = tokio::spawn(async move {
            pool.run(Some(&tracked), move || {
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
        assert_eq!(workers.active.available_permits(), 0);
        jobs.0.close();
        let mut drained = Box::pin(jobs.0.wait());
        assert!(futures_util::poll!(&mut drained).is_pending());
        release.send(()).unwrap();
        drained.await;
        let next = workers.active.acquire().await.unwrap();
        drop(next);
        drop(held);
        assert_eq!(workers.active.available_permits(), 40);
    }
}
