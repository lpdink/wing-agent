use std::{
    future::Future,
    io::{self, IoSlice},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    task::{Context, Poll},
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    net::TcpStream,
};

mod response;

use response::ResponseWire;
// HTTPcore reads in batches of at most 64 KiB.
pub(super) const HTTP_READ_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy)]
pub(super) enum RequestMethod {
    Other = 1,
    Head,
    Connect,
}

// http::HeaderMap cannot represent more entries, including duplicate header names.
pub(super) const HTTP_HEADER_MAP_ENTRIES: usize = 1 << 15;

#[derive(Default)]
pub(super) struct UploadOrder {
    phase: AtomicU8,
    readable: futures_util::task::AtomicWaker,
}

impl UploadOrder {
    pub fn begin(&self) {
        self.phase.store(1, Ordering::Relaxed);
    }
    pub fn end_body(&self) {
        let _ = self
            .phase
            .compare_exchange(1, 2, Ordering::Relaxed, Ordering::Relaxed);
    }
    fn flushed(&self) {
        if self
            .phase
            .compare_exchange(2, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            self.readable.wake();
        }
    }
    fn poll_readable(&self, cx: &mut Context<'_>) -> Poll<()> {
        if self.phase.load(Ordering::Relaxed) == 0 {
            return Poll::Ready(());
        }
        self.readable.register(cx.waker());
        if self.phase.load(Ordering::Relaxed) == 0 {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

pub(super) struct TunnelStream {
    socket: TcpStream,
    arm: Arc<AtomicU8>,
    response: ResponseWire,
    pub upload: Arc<UploadOrder>,
}

impl TunnelStream {
    pub fn new(socket: TcpStream) -> (Self, Arc<AtomicU8>) {
        let arm = Arc::new(AtomicU8::new(0));
        (
            Self {
                socket,
                arm: arm.clone(),
                response: ResponseWire::default(),
                upload: Arc::default(),
            },
            arm,
        )
    }
}

impl AsyncRead for TunnelStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        std::task::ready!(self.upload.poll_readable(cx));
        let this = &mut *self;
        match this.arm.swap(0, Ordering::Relaxed) {
            0 => {}
            value if value == RequestMethod::Head as u8 => this.response.begin(RequestMethod::Head),
            value if value == RequestMethod::Connect as u8 => {
                this.response.begin(RequestMethod::Connect)
            }
            _ => this.response.begin(RequestMethod::Other),
        }
        loop {
            let ready = this.response.next(buf.remaining())?;
            if !ready.is_empty() {
                buf.put_slice(&ready);
                return Poll::Ready(Ok(()));
            }
            this.response.input.reserve(HTTP_READ_BYTES);
            let mut socket = (&mut this.socket).take(HTTP_READ_BYTES as u64);
            let read = std::pin::pin!(socket.read_buf(&mut this.response.input));
            if std::task::ready!(read.poll(cx))? == 0 {
                return Poll::Ready(this.response.eof());
            }
        }
    }
}

impl AsyncWrite for TunnelStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write(cx, bytes)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write_vectored(cx, bytes)
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        std::task::ready!(Pin::new(&mut self.socket).poll_flush(cx))?;
        self.upload.flushed();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}
