use std::{
    io::{self, IoSlice},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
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
pub(super) const WS_HEADER_COUNT: usize = 128;
const WS_LINE_BYTES: usize = 8192;
pub(super) const WS_HEADER_BYTES: usize = WS_LINE_BYTES * (WS_HEADER_COUNT + 1) + 2;

#[derive(Clone, Copy)]
pub(super) enum Rules {
    Http,
    WebSocket,
}

pub(super) struct TunnelStream {
    socket: TcpStream,
    arm: Arc<AtomicBool>,
    head: Head,
}

impl TunnelStream {
    pub fn new(socket: TcpStream, rules: Rules) -> (Self, Arc<AtomicBool>) {
        let arm = Arc::new(AtomicBool::new(true));
        (
            Self {
                socket,
                arm: arm.clone(),
                head: Head::new(rules),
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
            if matches!(self.rules, Rules::WebSocket) && self.line_bytes > WS_LINE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Fleet WebSocket handshake line exceeds 8192 bytes",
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
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}
