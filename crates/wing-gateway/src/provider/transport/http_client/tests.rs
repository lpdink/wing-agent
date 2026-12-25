use std::pin::pin;

use flate2::{Compression, write::GzEncoder};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpSocket, TcpStream},
};

use super::*;

const WAIT: Duration = Duration::from_secs(5);
const CLOCKS: Clocks = Clocks {
    connect: WAIT,
    read: WAIT,
    write: WAIT,
    pool: WAIT,
};

fn client(listener: &TcpListener, clocks: Clocks) -> Client {
    let url = Url::parse(&format!(
        "http://{}/upstream?q=yes",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    Client::new(&url, Some(1), clocks).unwrap()
}

async fn request(stream: &mut BufReader<TcpStream>) -> usize {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        assert_ne!(stream.read_until(b'\n', &mut head).await.unwrap(), 0);
    }
    let head = std::str::from_utf8(&head).unwrap();
    assert!(head.starts_with("POST /upstream?q=yes HTTP/1.1\r\n"));
    head.lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn many_short_headers_chunk_trailers_and_gzip_keep_the_same_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = client(&listener, CLOCKS);
    let peer = tokio::spawn(async move {
        let (io, _) = listener.accept().await.unwrap();
        let mut io = BufReader::new(io);
        assert_eq!(request(&mut io).await, 0);
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(b"compressed body").unwrap();
        let compressed = gzip.finish().unwrap();
        let mut reply = format!("HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 200 OK\r\n{}Content-Encoding: GZip\r\nTransfer-Encoding: chunked\r\nx-request-id: wide\r\n\r\n{:x}\r\n", "x: y\r\n".repeat(200), compressed.len()).into_bytes();
        reply.extend_from_slice(&compressed);
        reply.extend_from_slice(b"\r\n0\r\n");
        reply.extend_from_slice(&b"x: y\r\n".repeat(200));
        reply.extend_from_slice(b"x-folded: first\r\n second\r\n\r\n");
        io.write_all(&reply).await.unwrap();
        assert_eq!(request(&mut io).await, 0);
        io.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(io.read(&mut [0]).await.unwrap(), 0);
    });
    let response = client
        .post(&HeaderMap::new(), &Bytes::new(), &TaskTracker::new())
        .await
        .unwrap();
    assert_eq!(response.head.x_request_id.as_ref().unwrap(), "wide");
    assert_eq!(response.bytes().await.unwrap(), "compressed body");
    let response = client
        .post(&HeaderMap::new(), &Bytes::new(), &TaskTracker::new())
        .await
        .unwrap();
    assert_eq!(response.head.status, http::StatusCode::NO_CONTENT);
    assert!(response.bytes().await.unwrap().is_empty());
    drop(client);
    timeout(WAIT, peer).await.unwrap().unwrap();
}

#[tokio::test]
async fn head_budget_applies_only_when_the_event_needs_another_read() {
    let padding = "x".repeat(105 * 1024);
    let complete = format!("HTTP/1.1 200 OK\r\nx-padding: {padding}\r\n\r\n");
    let mut input = Input::default();
    let mut wire = complete.as_bytes();
    assert_eq!(input.head(&mut wire, WAIT).await.unwrap().status, 200);
    let mut wire = complete.trim_end().as_bytes();
    assert!(matches!(
        Input::default().head(&mut wire, WAIT).await,
        Err(Error::Protocol("receive buffer too long"))
    ));
    let mut wire =
        b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab".as_slice();
    assert!(matches!(
        Input::default().head(&mut wire, WAIT).await,
        Err(Error::Protocol("invalid upstream HTTP content length"))
    ));
}

#[tokio::test]
async fn blocked_upload_uses_the_write_clock_even_with_an_early_response() {
    for early in [true, false] {
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let clocks = Clocks {
            read: Duration::from_millis(600),
            write: Duration::from_millis(300),
            ..CLOCKS
        };
        let client = client(&listener, clocks);
        let (ready, wait_ready) = oneshot::channel();
        let (release, held) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (io, _) = listener.accept().await.unwrap();
            let mut io = BufReader::new(io);
            assert_eq!(request(&mut io).await, 24 << 20);
            assert!(io.buffer().len() < 24 << 20);
            if early {
                io.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 4\r\n\r\nnope")
                    .await
                    .unwrap();
            }
            ready.send(()).unwrap();
            held.await.unwrap();
        });
        let job = tokio::spawn(async move {
            let body = Bytes::from(vec![b'x'; 24 << 20]);
            assert!(matches!(
                client
                    .post(&HeaderMap::new(), &body, &TaskTracker::new())
                    .await,
                Err(Error::Timeout("HTTP write"))
            ));
        });
        timeout(WAIT, wait_ready).await.unwrap().unwrap();
        timeout(WAIT, job).await.unwrap().unwrap();
        release.send(()).unwrap();
        timeout(WAIT, peer).await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn waiting_for_headers_and_an_abandoned_body_release_the_pool() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = client(
        &listener,
        Clocks {
            read: Duration::from_millis(600),
            ..CLOCKS
        },
    );
    let peer = tokio::spawn(async move {
        let (io, _) = listener.accept().await.unwrap();
        let mut io = BufReader::new(io);
        assert_eq!(request(&mut io).await, 0);
        assert_eq!(io.read(&mut [0]).await.unwrap(), 0);
        let (io, _) = listener.accept().await.unwrap();
        let mut io = BufReader::new(io);
        assert_eq!(request(&mut io).await, 0);
        io.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody")
            .await
            .unwrap();
        assert_eq!(io.read(&mut [0]).await.unwrap(), 0);
        let (io, _) = listener.accept().await.unwrap();
        let mut io = BufReader::new(io);
        assert_eq!(request(&mut io).await, 0);
        io.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nnext")
            .await
            .unwrap();
    });
    let headers = HeaderMap::new();
    let empty = Bytes::new();
    let tracker = TaskTracker::new();
    assert!(matches!(
        client.post(&headers, &empty, &tracker).await,
        Err(Error::Timeout("HTTP read"))
    ));
    let mut first = client.post(&headers, &empty, &tracker).await.unwrap();
    let mut cancelled = Box::pin(client.post(&headers, &empty, &tracker));
    let mut waiting = pin!(client.post(&headers, &empty, &tracker));
    assert!(futures_util::poll!(&mut cancelled).is_pending());
    assert!(futures_util::poll!(&mut waiting).is_pending());
    drop(cancelled);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    assert_eq!(first.chunk().await.unwrap().unwrap(), "body");
    drop(first);
    assert_eq!(
        timeout(WAIT, waiting)
            .await
            .unwrap()
            .unwrap()
            .bytes()
            .await
            .unwrap(),
        "next"
    );
    timeout(WAIT, peer).await.unwrap().unwrap();
}

#[tokio::test]
async fn free_slots_are_granted_in_order_without_waiting_for_the_first_task_to_run() {
    let pool = Pool::new(Some(2));
    let one = pool.acquire().await;
    let two = pool.acquire().await;
    let mut first = Box::pin(pool.acquire());
    let mut second = Box::pin(pool.acquire());
    let mut third = Box::pin(pool.acquire());
    assert!(futures_util::poll!(&mut first).is_pending());
    assert!(futures_util::poll!(&mut second).is_pending());
    assert!(futures_util::poll!(&mut third).is_pending());
    drop(one);
    drop(two);
    let second = match futures_util::poll!(&mut second) {
        std::task::Poll::Ready(lease) => lease,
        std::task::Poll::Pending => panic!("the second grant depended on the first waiter running"),
    };
    assert!(futures_util::poll!(&mut third).is_pending());
    drop(first);
    assert!(futures_util::poll!(&mut third).is_ready());
    drop(second);
}

#[tokio::test]
async fn compressed_http_prefix_is_delivered_before_later_framing_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = client(&listener, CLOCKS);
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    let expected = b"data: {\"choices\":[]}\n\ndata: [DONE]\n\n";
    gzip.write_all(expected).unwrap();
    let compressed = gzip.finish().unwrap();
    let peer = tokio::spawn(async move {
        let (io, _) = listener.accept().await.unwrap();
        let mut io = BufReader::new(io);
        assert_eq!(request(&mut io).await, 0);
        let mut reply = format!("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n", compressed.len()).into_bytes();
        reply.extend_from_slice(&compressed);
        reply.extend_from_slice(b"\r\n1 ;invalid=chunk\r\n");
        io.write_all(&reply).await.unwrap();
        assert_eq!(io.read(&mut [0]).await.unwrap(), 0);
    });
    let mut response = client
        .post(&HeaderMap::new(), &Bytes::new(), &TaskTracker::new())
        .await
        .unwrap();
    assert_eq!(
        response.chunk().await.unwrap().unwrap(),
        expected.as_slice()
    );
    assert!(matches!(
        response.chunk().await,
        Err(Error::Protocol("invalid upstream HTTP chunk size"))
    ));
    drop(response);
    timeout(WAIT, peer).await.unwrap().unwrap();
}

#[tokio::test]
async fn a_failed_write_can_be_followed_by_a_readable_http_response() {
    let (writer, peer) = tokio::io::duplex(1);
    drop(peer);
    let reply = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 4\r\n\r\nnope";
    let mut io = tokio::io::join(reply.as_slice(), writer);
    assert!(
        !http1::upload(&mut io, WAIT, b"upstream head", b"upstream body")
            .await
            .unwrap()
    );
    let mut input = Input::default();
    let head = input.head(&mut io, WAIT).await.unwrap();
    assert_eq!(head.status, 401);
    let mut framing = head.body();
    assert_eq!(
        input
            .data(&mut io, WAIT, &mut framing)
            .await
            .unwrap()
            .unwrap(),
        "nope"
    );
    assert!(
        input
            .data(&mut io, WAIT, &mut framing)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_long_request_target_does_not_have_to_fit_in_the_dial_authority() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let path = format!("/{}", "p".repeat(65_534 - origin.len()));
    let endpoint = Url::parse(&format!("{origin}{path}")).unwrap();
    assert_eq!(endpoint.as_str().len(), 65_535);
    let client = Client::new(&endpoint, Some(1), CLOCKS).unwrap();
    let peer = tokio::spawn(async move {
        let (io, _) = listener.accept().await.unwrap();
        let mut io = BufReader::new(io);
        let mut line = String::new();
        io.read_line(&mut line).await.unwrap();
        assert_eq!(line, format!("POST {path} HTTP/1.1\r\n"));
        while line != "\r\n" {
            line.clear();
            assert_ne!(io.read_line(&mut line).await.unwrap(), 0);
        }
        io.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
    });
    let response = client
        .post(&HeaderMap::new(), &Bytes::new(), &TaskTracker::new())
        .await
        .unwrap();
    assert_eq!(response.head.status, 204);
    assert!(response.bytes().await.unwrap().is_empty());
    timeout(WAIT, peer).await.unwrap().unwrap();
}

#[tokio::test]
async fn configured_physical_pool_limits_keep_waiters_and_generations_independent() {
    for (max, keepalive) in [(1, 1), (23, 20), (100, 20), (2000, 20)] {
        let pool = Pool::new(Some(max));
        let replacement = Pool::new(Some(max));
        assert_eq!(pool.keepalive, keepalive);
        let mut held = Vec::new();
        for _ in 0..max {
            held.push(timeout(WAIT, pool.acquire()).await.unwrap());
        }
        assert_eq!(pool.state.lock().unwrap().entries.len(), held.len());
        let mut cancelled = Box::pin(pool.acquire());
        let mut waiting = pin!(pool.acquire());
        assert!(futures_util::poll!(&mut cancelled).is_pending());
        assert_eq!(pool.state.lock().unwrap().waiting.len(), 1);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        {
            let state = pool.state.lock().unwrap();
            assert_eq!(state.waiting.len(), 2);
            assert_eq!(state.entries.len(), held.len());
        }
        // This poll tests pool independence after the setup has used Tokio's task budget.
        let replacement_request = tokio::task::unconstrained(replacement.acquire());
        assert!(futures_util::poll!(pin!(replacement_request)).is_ready());
        drop(cancelled);
        assert_eq!(pool.state.lock().unwrap().waiting.len(), 1);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        drop(held.pop().unwrap());
        let acquired = timeout(WAIT, waiting).await.unwrap();
        let state = pool.state.lock().unwrap();
        assert!(state.waiting.is_empty());
        assert_eq!(state.entries.len(), held.len() + 1);
        drop(state);
        drop(acquired);
    }

    let wide = Pool::new(None);
    assert_eq!(wide.keepalive, 20);
    let mut held = Vec::new();
    for _ in 0..2001 {
        held.push(timeout(WAIT, wide.acquire()).await.unwrap());
    }
    assert_eq!(wide.state.lock().unwrap().entries.len(), held.len());
}
