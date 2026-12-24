use std::{
    io::{self, IoSlice},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    task::{Context, Poll},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};

// HTTPcore tests the incomplete h11 event after each read of at most 64 KiB.
pub(super) const HTTP_READ_BYTES: usize = 64 * 1024;
const HTTP_INCOMPLETE_BYTES: usize = 100 * 1024;
// http::HeaderMap cannot represent more entries, including duplicate header names.
pub(super) const HTTP_HEADER_MAP_ENTRIES: usize = 1 << 15;
#[derive(Clone, Copy)]
pub(super) struct WsLimits {
    pub count: usize,
    pub line: usize,
    pub body: usize,
}

impl WsLimits {
    pub fn configured() -> io::Result<Self> {
        fn read(key: &str, default: usize) -> io::Result<usize> {
            match std::env::var(key) {
                Ok(value) => value.trim().parse().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("invalid {key}"))
                }),
                Err(std::env::VarError::NotPresent) => Ok(default),
                Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
            }
        }
        Ok(Self {
            count: read("WEBSOCKETS_MAX_NUM_HEADERS", 128)?,
            line: read("WEBSOCKETS_MAX_LINE_LENGTH", 8192)?,
            body: read("WEBSOCKETS_MAX_BODY_SIZE", 1_048_576)?,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum Rules {
    Http,
    WebSocket(WsLimits),
}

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
    arm: Arc<AtomicBool>,
    head: Head,
    pub upload: Arc<UploadOrder>,
}

impl TunnelStream {
    pub fn new(socket: TcpStream, rules: Rules) -> (Self, Arc<AtomicBool>) {
        let arm = Arc::new(AtomicBool::new(true));
        (
            Self {
                socket,
                arm: arm.clone(),
                head: Head::new(rules),
                upload: Arc::default(),
            },
            arm,
        )
    }
}

struct Head {
    rules: Rules,
    reading: bool,
    bytes: usize,
    line_bytes: usize,
    first: bool,
    status_prefix: [u8; 12],
    interim: bool,
    prev_cr: bool,
}

impl Head {
    fn new(rules: Rules) -> Self {
        Self {
            rules,
            reading: true,
            bytes: 0,
            line_bytes: 0,
            first: true,
            status_prefix: [0; 12],
            interim: false,
            prev_cr: false,
        }
    }

    fn read(&mut self, bytes: &[u8]) -> io::Result<()> {
        if !self.reading {
            return Ok(());
        }
        for &byte in bytes {
            if self.first
                && let Some(slot) = self.status_prefix.get_mut(self.line_bytes)
            {
                *slot = byte;
            }
            self.bytes += 1;
            self.line_bytes += 1;
            if let Rules::WebSocket(limits) = self.rules
                && self.line_bytes > limits.line
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Fleet WebSocket handshake line exceeds the websockets limit",
                ));
            }
            if byte == b'\n' {
                if self.first {
                    self.interim = matches!(self.rules, Rules::Http)
                        && self.status_prefix[9] == b'1'
                        && &self.status_prefix[9..] != b"101";
                    self.first = false;
                } else if self.line_bytes == if self.prev_cr { 2 } else { 1 } {
                    if self.interim {
                        *self = Self::new(self.rules);
                        continue;
                    }
                    self.reading = false;
                    return Ok(());
                }
                self.line_bytes = 0;
            }
            self.prev_cr = byte == b'\r';
        }
        if matches!(self.rules, Rules::Http) && self.bytes > HTTP_INCOMPLETE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Fleet upstream HTTP head remained incomplete past 100 KiB",
            ));
        }
        Ok(())
    }
}

impl AsyncRead for TunnelStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        std::task::ready!(self.upload.poll_readable(cx));
        if self.arm.swap(false, Ordering::Relaxed) {
            self.head = Head::new(self.head.rules);
        }
        let start = buf.filled().len();
        std::task::ready!(Pin::new(&mut self.socket).poll_read(cx, buf))?;
        Poll::Ready(self.head.read(&buf.filled()[start..]))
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
