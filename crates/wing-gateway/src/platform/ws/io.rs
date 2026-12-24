use std::{
    io,
    pin::{Pin, pin},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use futures_util::task::AtomicWaker;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Notify, oneshot},
    time::{Instant, sleep, timeout_at},
};

use crate::boundary::CancellationToken;

#[derive(Default)]
pub(super) struct WriteGate {
    reading: AtomicBool,
    state: Mutex<WriteState>,
    pub(super) progress: Arc<Progress>,
    pub(super) read_flow: Arc<ReadFlow>,
    pub(super) heartbeat: Heartbeat,
}

#[derive(Default)]
enum WriteState {
    #[default]
    Open,
    Remote {
        deadline: Instant,
        cancel: CancellationToken,
        closed: CancellationToken,
    },
    Sealed,
}

impl WriteGate {
    pub(super) async fn read<F: Future>(&self, read: F) -> F::Output {
        let mut read = pin!(read);
        std::future::poll_fn(|cx| {
            self.reading.store(true, Ordering::Relaxed);
            let result = read.as_mut().poll(cx);
            self.reading.store(false, Ordering::Relaxed);
            result
        })
        .await
    }

    pub(super) fn begin(
        &self,
        deadline: Instant,
        cancel: CancellationToken,
        closed: CancellationToken,
    ) {
        *self.state.lock().unwrap() = WriteState::Remote {
            deadline,
            cancel,
            closed,
        };
    }

    pub(super) fn finish(&self, written: bool) {
        *self.state.lock().unwrap() = if written {
            WriteState::Open
        } else {
            WriteState::Sealed
        };
    }

    fn write<T>(&self, write: impl FnOnce() -> Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        // Tungstenite can flush queued data in poll_next while handling Ping or Close.
        if self.reading.load(Ordering::Relaxed) {
            return Poll::Pending;
        }
        match &*self.state.lock().unwrap() {
            WriteState::Sealed => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
            WriteState::Remote { closed, .. } if closed.is_cancelled() => {
                Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
            }
            WriteState::Remote { cancel, .. } if cancel.is_cancelled() => {
                Poll::Ready(Err(io::ErrorKind::ConnectionAborted.into()))
            }
            WriteState::Remote { deadline, .. } if Instant::now() >= *deadline => {
                Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
            }
            _ => write(),
        }
    }
}

#[derive(Default)]
pub(super) struct ReadFlow {
    queued: AtomicUsize,
    closing: AtomicBool,
    resume: AtomicWaker,
}

impl ReadFlow {
    pub(super) fn pause(self: &Arc<Self>) -> QueuedRead {
        self.queued.fetch_add(1, Ordering::Relaxed);
        QueuedRead(self.clone())
    }

    pub(super) fn resume_for_close(&self) {
        self.closing.store(true, Ordering::Release);
        self.resume.wake();
    }

    fn ready(&self, cx: &Context<'_>) -> bool {
        let can_read =
            || self.closing.load(Ordering::Acquire) || self.queued.load(Ordering::Acquire) == 0;
        if can_read() {
            return true;
        }
        self.resume.register(cx.waker());
        can_read()
    }
}

pub(super) struct QueuedRead(Arc<ReadFlow>);

impl Drop for QueuedRead {
    fn drop(&mut self) {
        if self.0.queued.fetch_sub(1, Ordering::Release) == 1 {
            self.0.resume.wake();
        }
    }
}

#[derive(Default)]
pub(super) struct Heartbeat {
    queued: Notify,
    pending: Mutex<Option<HeartbeatPing>>,
}

struct HeartbeatPing {
    token: uuid::Uuid,
    pong: Option<oneshot::Sender<()>>,
}

impl Heartbeat {
    pub(super) async fn run(&self, interval: Duration, deadline: Duration) {
        let mut delay = interval;
        loop {
            sleep(delay).await;
            let sent = Instant::now();
            let (pong, wait) = oneshot::channel();
            *self.pending.lock().unwrap() = Some(HeartbeatPing {
                token: uuid::Uuid::new_v4(),
                pong: Some(pong),
            });
            // The ordered writer accepts the Ping here, even when the socket cannot flush.
            self.queued.notify_one();
            if !matches!(timeout_at(sent + deadline, wait).await, Ok(Ok(()))) {
                return;
            }
            delay = interval.saturating_sub(sent.elapsed());
        }
    }

    pub(super) async fn next_ping(&self) -> Option<uuid::Uuid> {
        self.queued.notified().await;
        self.pending.lock().unwrap().as_ref().map(|ping| ping.token)
    }

    pub(super) fn pong(&self, data: &[u8]) {
        if let Some(ping) = self
            .pending
            .lock()
            .unwrap()
            .as_mut()
            .filter(|ping| ping.token.as_bytes() == data)
            && let Some(pong) = ping.pong.take()
        {
            let _ = pong.send(());
        }
    }
}

#[derive(Default)]
pub(super) struct Progress {
    state: Mutex<ProgressState>,
}

#[derive(Default)]
struct ProgressState {
    pending: Option<(uuid::Uuid, oneshot::Sender<()>)>,
    unanswered: bool,
}

pub(super) struct Probe {
    expires: Instant,
    progress: Arc<Progress>,
    token: uuid::Uuid,
    pong: oneshot::Receiver<()>,
}

impl Progress {
    pub(super) fn probe(self: &Arc<Self>) -> Option<Probe> {
        let mut state = self.state.lock().unwrap();
        if state.unanswered || state.pending.is_some() {
            return None;
        }
        let token = uuid::Uuid::new_v4();
        let (send, pong) = oneshot::channel();
        state.pending = Some((token, send));
        Some(Probe {
            expires: Instant::now() + Duration::from_millis(160),
            progress: self.clone(),
            token,
            pong,
        })
    }

    pub(super) fn pong(&self, payload: &[u8]) {
        let mut state = self.state.lock().unwrap();
        if state
            .pending
            .as_ref()
            .is_some_and(|(token, _)| token.as_bytes() == payload)
            && let Some((_, sender)) = state.pending.take()
        {
            let _ = sender.send(());
        }
    }
}

impl Probe {
    pub(super) fn payload(&self) -> Vec<u8> {
        self.token.as_bytes().to_vec()
    }

    pub(super) async fn wait(mut self, fence_deadline: Instant) {
        if timeout_at(self.expires.min(fence_deadline), &mut self.pong)
            .await
            .is_err()
            && self.expires <= fence_deadline
        {
            self.progress.state.lock().unwrap().unanswered = true;
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let mut state = self.progress.state.lock().unwrap();
        if state
            .pending
            .as_ref()
            .is_some_and(|(token, _)| *token == self.token)
        {
            state.pending = None;
        }
    }
}

pub(super) struct GuardedIo<T> {
    pub(super) io: T,
    pub(super) gate: Arc<WriteGate>,
    pub(super) ingress: Option<super::ingress::Ingress>,
}

impl<T: AsyncRead + Unpin> AsyncRead for GuardedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // Pause transport reads while ASGI-equivalent messages are queued. Buffered frames can still be parsed.
        if !self.gate.read_flow.ready(cx) {
            return Poll::Pending;
        }
        let this = self.as_mut().get_mut();
        match &mut this.ingress {
            Some(ingress) => ingress.poll_read(cx, &mut this.io, buf),
            None => Pin::new(&mut this.io).poll_read(cx, buf),
        }
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for GuardedIo<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.gate
            .write(|| Pin::new(&mut this.io).poll_write(cx, bytes))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.gate.write(|| Pin::new(&mut this.io).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.gate.write(|| Pin::new(&mut this.io).poll_shutdown(cx))
    }
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt, poll};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::{
        WebSocketStream,
        tungstenite::{Error, Message, protocol::Role},
    };

    use super::*;

    #[tokio::test]
    async fn ping_cannot_flush_a_cancelled_partial_tool_frame() {
        let (io, mut peer) = tokio::io::duplex(32);
        let gate = Arc::new(WriteGate::default());
        let socket = WebSocketStream::from_raw_socket(
            GuardedIo {
                io,
                gate: gate.clone(),
                ingress: None,
            },
            Role::Server,
            None,
        )
        .await;
        let (mut writer, mut reader) = socket.split();
        let cancel = CancellationToken::new();
        gate.begin(
            Instant::now() + Duration::from_secs(10),
            cancel.clone(),
            CancellationToken::new(),
        );
        let mut send = pin!(writer.send(Message::text("x".repeat(128))));
        assert!(poll!(&mut send).is_pending());
        peer.write_all(&[0x89, 0x81, 0, 0, 0, 0, 42]).await.unwrap();
        assert_eq!(
            gate.read(reader.next()).await.unwrap().unwrap(),
            Message::Ping(vec![42].into())
        );
        cancel.cancel();
        peer.read_exact(&mut [0; 32]).await.unwrap();
        let mut auto_flush = pin!(gate.read(reader.next()));
        assert!(poll!(&mut auto_flush).is_pending());
        let mut next = [0];
        assert!(poll!(pin!(peer.read(&mut next))).is_pending());
        let Poll::Ready(Err(Error::Io(error))) = poll!(&mut send) else {
            panic!("expected cancelled write");
        };
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        gate.finish(false);
        assert!(poll!(&mut auto_flush).is_pending());
        assert!(poll!(pin!(peer.read(&mut next))).is_pending());
    }
}

#[cfg(test)]
#[tokio::test]
async fn progress_ignores_unrelated_and_replaced_tokens() {
    let progress = Arc::new(Progress::default());
    let first = progress.probe().unwrap();
    assert!(progress.probe().is_none());
    let stale = first.payload();
    drop(first);
    let mut current = progress.probe().unwrap();
    progress.pong(&stale);
    assert!(matches!(
        current.pong.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    progress.pong(&current.payload());
    assert!(current.pong.try_recv().is_ok());
    assert!(progress.probe().is_some());
}

#[cfg(test)]
#[tokio::test]
async fn closing_socket_reads_can_resume_while_a_queue_pause_is_still_held() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (transport, mut peer) = tokio::io::duplex(32);
    let gate = Arc::new(WriteGate::default());
    let paused = gate.read_flow.pause();
    let mut io = GuardedIo {
        io: transport,
        gate: gate.clone(),
        ingress: None,
    };
    peer.write_all(&[0x88, 0x80, 0, 0, 0, 0]).await.unwrap();
    let mut echo = [0; 6];
    let mut read = pin!(io.read_exact(&mut echo));
    assert!(futures_util::poll!(&mut read).is_pending());
    gate.read_flow.resume_for_close();
    assert_eq!(read.await.unwrap(), 6);
    assert_eq!(echo, [0x88, 0x80, 0, 0, 0, 0]);
    assert_eq!(gate.read_flow.queued.load(Ordering::Acquire), 1);
    drop(paused);
}
