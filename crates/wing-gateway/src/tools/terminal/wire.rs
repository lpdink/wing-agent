use std::{
    future::{Future, pending, poll_fn},
    pin::Pin,
    sync::Mutex,
    task::ready,
    time::Duration,
};

use bytes::Bytes;
use futures_util::{FutureExt, Sink, Stream};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use tokio::{
    io::AsyncWrite,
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

pub(super) type Socket = WebSocketStream<TokioIo<Upgraded>>;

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
}

impl Wire {
    pub fn new(socket: Socket) -> Self {
        Self {
            socket: Mutex::new(socket),
            probe: watch::Sender::new(None),
            disconnected: CancellationToken::new(),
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

    pub async fn receive(&self) -> Option<Result<Message, Error>> {
        loop {
            let next = poll_fn(|cx| Pin::new(&mut *self.socket.lock().unwrap()).poll_next(cx));
            let message = tokio::select! {
                biased;
                () = self.disconnected.cancelled() => return None,
                message = next => message,
            };
            match message {
                Some(Ok(Message::Pong(payload))) => {
                    self.probe.send_if_modified(|probe| {
                        let Some(probe) = probe else { return false };
                        if probe.answered || probe.payload != payload {
                            return false;
                        }
                        probe.answered = true;
                        true
                    });
                }
                Some(Ok(Message::Ping(_))) => {}
                message => return message,
            }
        }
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

    pub async fn keepalive(&self) {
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
        // Deliver the disconnect through the application reader after any current PTY input.
        pending().await
    }

    pub fn stop(&self) {
        // Gateway stop gets a write attempt but never waits for an unwritable peer.
        let _ = self.send(close_frame(SHUTDOWN)).now_or_never();
    }

    pub async fn close(
        &self,
        reason: Close,
        stop: &CancellationToken,
        mut keepalive: Pin<&mut impl Future<Output = ()>>,
    ) {
        let queued = tokio::select! {
            biased;
            () = stop.cancelled() => { self.stop(); return; }
            result = self.enqueue(close_frame(reason)) => result,
            () = self.wait_for_peer() => return,
            () = &mut keepalive => return,
        };
        if queued.is_ok() {
            let peer = async {
                self.wait_for_peer().await;
                Ok(())
            };
            let handshake = async { tokio::try_join!(self.flush(), peer) };
            tokio::select! {
                biased;
                () = stop.cancelled() => {},
                _ = timeout(CLOSE_TIMEOUT, handshake) => {},
            }
        }
    }

    async fn wait_for_peer(&self) {
        while let Some(Ok(message)) = self.receive().await {
            if matches!(message, Message::Close(_)) {
                let _ = self.flush().await;
                return;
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
