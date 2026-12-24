use std::{
    collections::VecDeque,
    future::{Future, pending, poll_fn},
    io::{self, IoSlice},
    ops::Range,
    pin::Pin,
    sync::Mutex,
    task::{Context, Poll, ready},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{Sink, Stream};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
    time::{Instant, sleep_until, timeout, timeout_at},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Error, Message, protocol::CloseFrame},
};
use uuid::Uuid;

use crate::boundary::CancellationToken;

use super::service::Close;

pub(super) type Socket = WebSocketStream<BatchIo<TokioIo<Upgraded>>>;
pub(super) type ReadEvent = Result<Option<Message>, Error>;

// uvloop 0.23's UV_STREAM_RECV_BUF_SIZE is a read chunk, not a WebSocket message limit.
pub(super) const READ_CHUNK: usize = 256_000;

pub(super) struct BatchIo<S> {
    stream: S,
    can_read: bool,
    scratch: Vec<u8>,
    unread: Range<usize>,
}

impl<S> BatchIo<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            can_read: false,
            scratch: Vec::new(),
            unread: 0..0,
        }
    }

    fn copy_received(&mut self, buf: &mut ReadBuf<'_>) {
        let end = self.unread.start + self.unread.len().min(buf.remaining());
        buf.put_slice(&self.scratch[self.unread.start..end]);
        self.unread.start = end;
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for BatchIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if !self.unread.is_empty() {
            self.copy_received(buf);
            return Poll::Ready(Ok(()));
        }
        if !self.can_read {
            return Poll::Pending;
        }
        let result = if buf.remaining() == READ_CHUNK {
            ready!(Pin::new(&mut self.stream).poll_read(cx, buf))
        } else {
            // Tungstenite may offer less spare capacity after splitting out a prior frame.
            let batch = &mut *self;
            batch.scratch.resize(READ_CHUNK, 0);
            let mut chunk = ReadBuf::new(&mut batch.scratch);
            let result = ready!(Pin::new(&mut batch.stream).poll_read(cx, &mut chunk));
            batch.unread = 0..chunk.filled().len();
            batch.copy_received(buf);
            result
        };
        self.can_read = false;
        Poll::Ready(result)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for BatchIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

// Uvicorn 0.55 SansIO uses the configured websocket defaults and its own close handshake timer.
const PING_INTERVAL: Duration = Duration::from_secs(20);
const PONG_TIMEOUT: Duration = Duration::from_secs(20);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN: Close = Close(1012, "");

struct Probe {
    payload: Bytes,
    answered: bool,
}

pub(super) struct Wire {
    // Read, write and keepalive share one owner task. The guard spans a poll, never a wait.
    socket: Mutex<Socket>,
    probe: watch::Sender<Option<Probe>>,
    disconnected: CancellationToken,
    peer_close: CancellationToken,
}

impl Wire {
    pub fn new(socket: Socket) -> Self {
        Self {
            socket: Mutex::new(socket),
            probe: watch::Sender::new(None),
            disconnected: CancellationToken::new(),
            peer_close: CancellationToken::new(),
        }
    }

    async fn enqueue(&self, message: Message) -> Result<(), Error> {
        let mut message = Some(message);
        poll_fn(|cx| {
            let mut socket = self.socket.lock().unwrap();
            let mut socket = Pin::new(&mut *socket);
            ready!(socket.as_mut().poll_ready(cx))?;
            socket.start_send(message.take().unwrap()).into()
        })
        .await
    }

    async fn flush(&self) -> Result<(), Error> {
        poll_fn(|cx| Pin::new(&mut *self.socket.lock().unwrap()).poll_flush(cx)).await
    }

    pub async fn send(&self, message: Message) -> Result<(), Error> {
        self.enqueue(message).await?;
        self.flush().await
    }

    pub async fn receive(&self, batch: &mut VecDeque<ReadEvent>) {
        debug_assert!(batch.is_empty());
        tokio::select! {
            biased;
            () = self.disconnected.cancelled() => batch.push_back(Ok(None)),
            () = poll_fn(|cx| self.poll_batch(cx, batch)) => {},
        }
    }

    fn poll_batch(&self, cx: &mut Context<'_>, batch: &mut VecDeque<ReadEvent>) -> Poll<()> {
        let mut socket = self.socket.lock().unwrap();
        socket.get_mut().can_read = true;
        loop {
            match Pin::new(&mut *socket).poll_next(cx) {
                Poll::Ready(Some(Ok(Message::Pong(payload)))) => self.pong(&payload),
                Poll::Ready(Some(Ok(Message::Ping(_)))) => {}
                Poll::Ready(Some(Ok(data @ (Message::Text(_) | Message::Binary(_))))) => {
                    batch.push_back(Ok(Some(data)));
                }
                Poll::Ready(event) => {
                    if matches!(event, Some(Ok(Message::Close(_)))) {
                        self.peer_close.cancel();
                    }
                    batch.push_back(event.transpose());
                    return Poll::Ready(());
                }
                // Drain frames already buffered by tungstenite before pausing the next socket read.
                Poll::Pending if !batch.is_empty() => return Poll::Ready(()),
                Poll::Pending if !socket.get_mut().can_read => {
                    socket.get_mut().can_read = true;
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn pong(&self, payload: &Bytes) {
        self.probe.send_if_modified(|probe| {
            let Some(probe) = probe else { return false };
            if probe.answered || probe.payload != *payload {
                return false;
            }
            probe.answered = true;
            true
        });
    }

    pub async fn reply_to_peer(&self) {
        // Tungstenite queues the peer's Close reply while reading. Shut down only after flushing it.
        let _ = self.flush().await;
        self.shutdown_write().await;
    }

    async fn shutdown_write(&self) {
        let _ =
            poll_fn(|cx| Pin::new(self.socket.lock().unwrap().get_mut()).poll_shutdown(cx)).await;
    }

    async fn ping(
        &self,
        payload: Bytes,
        probe: &mut watch::Receiver<Option<Probe>>,
    ) -> Result<(), Error> {
        self.enqueue(Message::Ping(payload)).await?;
        let pong = async {
            let _ = probe
                .wait_for(|probe| probe.as_ref().is_some_and(|probe| probe.answered))
                .await;
        };
        tokio::pin!(pong);
        tokio::select! {
            _ = &mut pong => {},
            result = self.flush() => {
                result?;
                pong.await;
            }
        }
        Ok(())
    }

    pub async fn maintain(&self) {
        tokio::select! {
            biased;
            () = self.peer_close.cancelled() => self.reply_to_peer().await,
            () = self.keepalive() => {},
        }
        // The app may still be finishing input after the socket's write half closes.
        pending().await
    }

    async fn keepalive(&self) {
        let mut probe = self.probe.subscribe();
        let mut next_ping = Instant::now() + PING_INTERVAL;
        loop {
            sleep_until(next_ping).await;
            let at = Instant::now();
            let payload = Bytes::copy_from_slice(&Uuid::new_v4().as_bytes()[..4]);
            self.probe.send_replace(Some(Probe {
                payload: payload.clone(),
                answered: false,
            }));
            // Count from the transport's Ping attempt, even if prior bytes are still flushing.
            let result = timeout_at(at + PONG_TIMEOUT, self.ping(payload, &mut probe)).await;
            self.probe.send_replace(None);
            match result {
                Ok(Ok(())) => next_ping = at + PING_INTERVAL,
                Ok(Err(error)) => {
                    tracing::debug!(%error, "terminal websocket keepalive send failed");
                    break;
                }
                Err(_) => {
                    let _ = self
                        .send(close_frame(Close(1011, "keepalive ping timeout")))
                        .await;
                    break;
                }
            }
        }
        self.shutdown_write().await;
        self.disconnected.cancel();
    }

    pub async fn stop(&self) {
        // Drain accepted wire bytes before 1012. The upgrade owner joins this task.
        let _ = self.enqueue(close_frame(SHUTDOWN)).await;
        self.reply_to_peer().await;
    }

    pub async fn close(
        &self,
        reason: Close,
        stop: &CancellationToken,
        mut maintenance: Pin<&mut impl Future<Output = ()>>,
    ) {
        let queued = tokio::select! {
            biased;
            () = stop.cancelled() => { self.stop().await; return; }
            result = self.enqueue(close_frame(reason)) => result,
            () = self.wait_for_peer() => return,
            () = &mut maintenance => return,
        };
        if queued.is_ok() {
            let peer = async {
                self.wait_for_peer().await;
                Ok(())
            };
            let handshake = async { tokio::try_join!(self.flush(), peer) };
            tokio::select! {
                biased;
                () = stop.cancelled() => self.reply_to_peer().await,
                _ = timeout(CLOSE_TIMEOUT, handshake) => {},
            }
        }
    }

    async fn wait_for_peer(&self) {
        let mut batch = VecDeque::new();
        loop {
            self.receive(&mut batch).await;
            match batch.back() {
                Some(Ok(Some(Message::Close(_)))) => {
                    let _ = self.flush().await;
                    return;
                }
                Some(Ok(Some(_))) => batch.clear(),
                _ => return,
            }
            tokio::task::yield_now().await;
        }
    }
}

fn close_frame(Close(code, reason): Close) -> Message {
    Message::Close(Some(CloseFrame {
        code: code.into(),
        reason: reason.into(),
    }))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    use super::BatchIo;

    #[tokio::test]
    async fn small_decoder_buffers_preserve_the_same_read_and_pause_the_next_one() {
        let (mut peer, stream) = duplex(64);
        let mut transport = BatchIo::new(stream);
        peer.write_all(b"first and rest").await.unwrap();
        transport.can_read = true;
        let mut first = [0; 5];
        transport.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"first");
        assert!(!transport.can_read);

        peer.write_all(b"next").await.unwrap();
        let mut rest = [0; 9];
        transport.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b" and rest");
        let mut next = [0; 4];
        {
            let mut waiting = std::pin::pin!(transport.read_exact(&mut next));
            assert!(futures_util::poll!(&mut waiting).is_pending());
        }
        transport.can_read = true;
        transport.read_exact(&mut next).await.unwrap();
        assert_eq!(&next, b"next");
    }
}
