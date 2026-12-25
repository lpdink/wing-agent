use std::{
    io,
    ops::Range,
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::flow::FrameFlow;

// uvloop reads one stream callback batch at a time before pausing for the app.
pub(super) const READ_CHUNK: usize = 256_000;

pub(super) struct ReceiveBatch<S> {
    stream: S,
    permit_read: bool,
    unrestricted: bool,
    scratch: Vec<u8>,
    unread: Range<usize>,
    flow: Option<FrameFlow>,
}

impl<S> ReceiveBatch<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            permit_read: true,
            unrestricted: false,
            scratch: Vec::new(),
            unread: 0..0,
            flow: None,
        }
    }

    pub fn upstream(stream: S) -> Self {
        Self {
            flow: Some(FrameFlow::default()),
            ..Self::new(stream)
        }
    }

    pub fn read_ahead(&self) -> bool {
        self.flow.is_some()
    }

    pub fn consume_message(&mut self) {
        if let Some(flow) = &mut self.flow {
            flow.consume_message();
        }
    }

    pub fn begin(&mut self, ahead: bool) -> bool {
        if !ahead && let Some(flow) = &mut self.flow {
            flow.consume_partial();
        }
        self.permit_read = self.flow.as_ref().is_none_or(FrameFlow::can_read);
        self.permit_read
    }

    pub fn read_completed(&self) -> bool {
        !self.permit_read
    }

    pub fn unrestricted(&mut self) {
        self.unrestricted = true;
    }

    fn copy_received(&mut self, buf: &mut ReadBuf<'_>) {
        let end = self.unread.start + self.unread.len().min(buf.remaining());
        buf.put_slice(&self.scratch[self.unread.start..end]);
        self.unread.start = end;
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ReceiveBatch<S> {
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
        if self.unrestricted {
            return Pin::new(&mut self.stream).poll_read(cx, buf);
        }
        if !self.permit_read {
            return Poll::Pending;
        }
        if buf.remaining() == READ_CHUNK {
            let start = buf.filled().len();
            let result = ready!(Pin::new(&mut self.stream).poll_read(cx, buf));
            if let Some(flow) = &mut self.flow {
                flow.observe(&buf.filled()[start..]);
            }
            self.permit_read = false;
            return Poll::Ready(result);
        }
        let this = &mut *self;
        this.scratch.resize(READ_CHUNK, 0);
        let mut chunk = ReadBuf::new(&mut this.scratch);
        let result = ready!(Pin::new(&mut this.stream).poll_read(cx, &mut chunk));
        if let Some(flow) = &mut this.flow {
            flow.observe(chunk.filled());
        }
        this.unread = 0..chunk.filled().len();
        this.copy_received(buf);
        this.permit_read = false;
        Poll::Ready(result)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ReceiveBatch<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
