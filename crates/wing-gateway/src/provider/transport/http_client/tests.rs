use std::pin::pin;

use flate2::{Compression, write::GzEncoder};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpSocket},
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
    Client::new(&url, 1, clocks).unwrap()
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
        let mut reply = format!("HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 200 OK\r\n{}Content-Encoding: gzip\r\nTransfer-Encoding: chunked\r\nx-request-id: wide\r\n\r\n{:x}\r\n", "x: y\r\n".repeat(200), compressed.len()).into_bytes();
        reply.extend_from_slice(&compressed);
        reply.extend_from_slice(b"\r\n0\r\n");
        reply.extend_from_slice(&b"x: y\r\n".repeat(200));
        reply.extend_from_slice(b"\r\n");
        io.write_all(&reply).await.unwrap();
        assert_eq!(request(&mut io).await, 0);
        io.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(io.read(&mut [0]).await.unwrap(), 0);
    });
    let response = client.post(&HeaderMap::new(), &Bytes::new()).await.unwrap();
    assert_eq!(response.head.x_request_id.as_ref().unwrap(), "wide");
    assert_eq!(response.bytes().await.unwrap(), "compressed body");
    let response = client.post(&HeaderMap::new(), &Bytes::new()).await.unwrap();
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
                client.post(&HeaderMap::new(), &body).await,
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
    assert!(matches!(
        client.post(&headers, &empty).await,
        Err(Error::Timeout("HTTP read"))
    ));
    let mut first = client.post(&headers, &empty).await.unwrap();
    let mut cancelled = Box::pin(client.post(&headers, &empty));
    let mut waiting = pin!(client.post(&headers, &empty));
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
