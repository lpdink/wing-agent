use std::{
    future::Future,
    io::{self, Cursor},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
};

use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncRead, ReadBuf};
use tokio_tungstenite::tungstenite::protocol::frame::{
    FrameHeader,
    coding::{Data, OpCode},
};
use tokio_util::{io::poll_read_buf, task::TaskTracker};
use zlib_rs::Inflate;

use super::{
    Registry,
    deflate::{Deflate, InflateFrame},
};

pub(super) const BLOCK: usize = 16 * 1024;

#[derive(Debug, thiserror::Error)]
pub(super) enum InputError {
    #[error("WebSocket input exceeds transport limits")]
    Size,
    #[error("invalid WebSocket frame or compressed payload")]
    Protocol,
    #[error("WebSocket decompression worker failed")]
    Worker(#[source] io::Error),
}

impl From<InputError> for io::Error {
    fn from(error: InputError) -> Self {
        let kind = match &error {
            InputError::Worker(cause) => cause.kind(),
            _ => io::ErrorKind::InvalidData,
        };
        io::Error::new(kind, error)
    }
}

type Decode = Pin<Box<dyn Future<Output = io::Result<(Inflate, Vec<u8>)>> + Send>>;

enum Stage {
    Header,
    Plain(usize),
    Compressed(FrameHeader, usize),
    Decoding(FrameHeader, Decode),
    Decoded(Bytes, Bytes),
}

pub(super) struct Ingress {
    input: BytesMut,
    stage: Stage,
    limit: usize,
    remaining: usize,
    continuation: bool,
    compressed: bool,
    deflate: Option<Deflate>,
    inflate: Option<Inflate>,
    registry: Arc<Registry>,
    upgrades: TaskTracker,
}

impl Ingress {
    pub(super) fn new(
        limit: usize,
        deflate: Option<Deflate>,
        registry: Arc<Registry>,
        upgrades: TaskTracker,
    ) -> Self {
        Self {
            input: BytesMut::new(),
            stage: Stage::Header,
            limit,
            remaining: limit,
            continuation: false,
            compressed: false,
            deflate,
            inflate: None,
            registry,
            upgrades,
        }
    }

    fn read_more(
        &mut self,
        cx: &mut Context<'_>,
        socket: &mut (impl AsyncRead + Unpin),
    ) -> Poll<io::Result<usize>> {
        if self.input.capacity() == self.input.len() {
            self.input.reserve(BLOCK);
        }
        poll_read_buf(Pin::new(socket), cx, &mut self.input)
    }

    pub(super) fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        socket: &mut (impl AsyncRead + Unpin),
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            match &mut self.stage {
                Stage::Header => {
                    if let Some((header, length, prefix)) =
                        read_header(&self.input, self.remaining)?
                    {
                        let control = matches!(header.opcode, OpCode::Control(_));
                        if header.rsv2 || header.rsv3 || (control && header.rsv1) {
                            return Poll::Ready(Err(InputError::Protocol.into()));
                        }
                        if control {
                            self.stage = Stage::Plain(prefix + 4 + length);
                            continue;
                        }
                        let continuing = header.opcode == OpCode::Data(Data::Continue);
                        if continuing != self.continuation
                            || (header.rsv1 && (continuing || self.deflate.is_none()))
                        {
                            return Poll::Ready(Err(InputError::Protocol.into()));
                        }
                        self.compressed = header.rsv1 || (continuing && self.compressed);
                        if self.compressed {
                            if self.input.len() < prefix + 4 {
                                if ready!(self.read_more(cx, socket))? == 0 {
                                    return Poll::Ready(Ok(()));
                                }
                                continue;
                            }
                            let mut header = header;
                            header.mask = Some(self.input[prefix..prefix + 4].try_into().unwrap());
                            self.input.advance(prefix + 4);
                            self.stage = Stage::Compressed(header, length);
                        } else {
                            self.account(&header, length);
                            self.stage = Stage::Plain(prefix + 4 + length);
                        }
                        continue;
                    }
                }
                Stage::Plain(left) => {
                    if !self.input.is_empty() {
                        let len = (*left).min(self.input.len()).min(out.remaining());
                        out.put_slice(&self.input[..len]);
                        self.input.advance(len);
                        *left -= len;
                        if *left == 0 {
                            self.stage = Stage::Header;
                        }
                        return Poll::Ready(Ok(()));
                    }
                }
                Stage::Compressed(header, len) if self.input.len() >= *len => {
                    let header = header.clone();
                    let bytes = self.input.split_to(*len);
                    self.start_inflate(header, bytes)?;
                    continue;
                }
                Stage::Compressed(_, _) => {}
                Stage::Decoding(header, job) => {
                    let (decoder, decoded) = ready!(job.as_mut().poll(cx))?;
                    let header = header.clone();
                    self.decoded(header, decoder, decoded)?;
                    continue;
                }
                Stage::Decoded(header, payload) => {
                    copy(header, out);
                    copy(payload, out);
                    if payload.is_empty() && header.is_empty() {
                        self.stage = Stage::Header;
                    }
                    return Poll::Ready(Ok(()));
                }
            }
            if ready!(self.read_more(cx, socket))? == 0 {
                return Poll::Ready(Ok(()));
            }
        }
    }

    fn start_inflate(&mut self, header: FrameHeader, bytes: BytesMut) -> io::Result<()> {
        let deflate = self.deflate.expect("RSV1 requires negotiated deflate");
        let decoder = self
            .inflate
            .take()
            .unwrap_or_else(|| Inflate::new(false, deflate.window));
        let small_input = bytes.len() < BLOCK;
        let mut job = InflateFrame::new(decoder, bytes, self.remaining);
        let mask = header.mask.expect("external frames are masked");
        let fin = header.is_final;
        if small_input {
            job.unmask(mask, fin);
            if job.step()? {
                let (decoder, payload) = job.into_parts();
                return self.decoded(header, decoder, payload);
            }
        }
        let tokens = (self.registry.cpu_job(), self.upgrades.token());
        let decode = move || {
            if !small_input {
                job.unmask(mask, fin);
            }
            job.finish()
        };
        #[cfg(not(test))]
        let work = crate::platform::blocking::spawn(tokens, decode);
        #[cfg(test)]
        let work = crate::platform::blocking::spawn_paused(
            tokens,
            decode,
            self.registry
                .connection_hooks
                .before_cpu_start
                .lock()
                .unwrap()
                .take(),
        );
        self.stage = Stage::Decoding(
            header,
            Box::pin(async move { work.await.map_err(InputError::Worker)? }),
        );
        Ok(())
    }

    fn decoded(
        &mut self,
        mut header: FrameHeader,
        decoder: Inflate,
        payload: Vec<u8>,
    ) -> io::Result<()> {
        if !header.is_final || !self.deflate.expect("inflate requires deflate").no_context {
            self.inflate = Some(decoder);
        }
        self.account(&header, payload.len());
        header.rsv1 = false;
        // Only this private normalized frame is unmasked. External headers are checked first.
        header.mask = None;
        let mut prefix = Vec::with_capacity(10);
        header
            .format(payload.len() as u64, &mut prefix)
            .map_err(io::Error::other)?;
        self.stage = Stage::Decoded(prefix.into(), payload.into());
        Ok(())
    }

    fn account(&mut self, header: &FrameHeader, length: usize) {
        self.continuation = !header.is_final;
        self.remaining = if self.continuation {
            self.remaining - length
        } else {
            self.limit
        };
    }
}

fn copy(from: &mut Bytes, to: &mut ReadBuf<'_>) {
    let n = from.len().min(to.remaining());
    to.put_slice(&from[..n]);
    from.advance(n);
}

fn read_header(input: &[u8], remaining: usize) -> io::Result<Option<(FrameHeader, usize, usize)>> {
    let [_, second, ..] = input else {
        return Ok(None);
    };
    if second & 0x80 == 0 {
        return Err(InputError::Protocol.into());
    }
    let prefix = match second & 0x7f {
        126 => 4,
        127 => 10,
        _ => 2,
    };
    let Some(length_header) = input.get(..prefix) else {
        return Ok(None);
    };
    // The length decision precedes even the mask. Parsing uses placeholders for those four bytes.
    let mut header = [0; 14];
    header[..prefix].copy_from_slice(length_header);
    let (frame, length) = FrameHeader::parse(&mut Cursor::new(&header[..prefix + 4]))
        .map_err(|_| InputError::Protocol)?
        .expect("complete frame header");
    if length > remaining as u64 {
        return Err(InputError::Size.into());
    }
    Ok(Some((frame, length as usize, prefix)))
}
