use std::{
    io,
    pin::{Pin, pin},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::Instant,
};

use crate::boundary::CancellationToken;

#[derive(Default)]
pub(super) struct WriteGate {
    reading: AtomicBool,
    state: Mutex<WriteState>,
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

pub(super) struct GuardedIo<T> {
    pub(super) io: T,
    pub(super) gate: Arc<WriteGate>,
}

impl<T: AsyncRead + Unpin> AsyncRead for GuardedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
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
