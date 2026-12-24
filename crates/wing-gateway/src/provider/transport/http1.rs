use std::{io, time::Duration};

use bytes::{Buf, Bytes, BytesMut};
use http::{HeaderValue, StatusCode};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

use super::http_client::Error;

// HTTPcore reads in 64 KiB batches. h11 bounds only an event that still needs data.
const READ_BYTES: usize = 64 * 1024;
const MAX_INCOMPLETE_EVENT: usize = 100 * 1024;

#[derive(Default)]
pub(super) struct Input(BytesMut);

impl Input {
    async fn read(
        &mut self,
        io: &mut (impl AsyncRead + Unpin),
        clock: Duration,
    ) -> Result<bool, Error> {
        self.0.reserve(READ_BYTES);
        let mut read = (&mut *io).take(READ_BYTES as u64);
        Ok(timeout(clock, read.read_buf(&mut self.0))
            .await
            .map_err(|_| Error::Timeout("HTTP read"))?
            .map_err(Error::Io)?
            != 0)
    }

    async fn sections(
        &mut self,
        io: &mut (impl AsyncRead + Unpin),
        clock: Duration,
        find_end: impl Fn(&[u8], usize) -> Option<usize>,
    ) -> Result<Bytes, Error> {
        let mut scanned = 0;
        loop {
            if let Some(length) = find_end(&self.0, scanned) {
                return Ok(self.0.split_to(length).freeze());
            }
            if self.0.len() > MAX_INCOMPLETE_EVENT {
                return Err(Error::Protocol("receive buffer too long"));
            }
            scanned = self.0.len().saturating_sub(2);
            if !self.read(io, clock).await? {
                return Err(Error::Protocol("upstream closed an incomplete HTTP event"));
            }
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) async fn head(
        &mut self,
        io: &mut (impl AsyncRead + Unpin),
        clock: Duration,
    ) -> Result<Head, Error> {
        loop {
            let bytes = self
                .sections(io, clock, |input, start| {
                    if input.first().is_some_and(|&byte| byte < b'!') {
                        Some(1)
                    } else {
                        block_end(input, start)
                    }
                })
                .await?;
            let mut headers =
                vec![httparse::EMPTY_HEADER; memchr::memchr_iter(b'\n', &bytes).count()];
            let mut head = httparse::Response::new(&mut headers);
            let parsed = httparse::ParserConfig::default()
                .allow_obsolete_multiline_headers_in_responses(true)
                .parse_response(&mut head, &bytes);
            if !matches!(parsed, Ok(httparse::Status::Complete(n)) if n == bytes.len()) {
                return Err(Error::Protocol("invalid upstream HTTP headers"));
            }
            let status = head
                .code
                .and_then(|code| StatusCode::from_u16(code).ok())
                .ok_or(Error::Protocol("invalid upstream HTTP status"))?;
            let framing = Framing::from_headers(head.headers)?;
            if status == StatusCode::SWITCHING_PROTOCOLS {
                return Err(Error::Protocol("unexpected upstream HTTP upgrade"));
            }
            if status.is_informational() {
                continue;
            }
            let mut result = Head {
                status,
                framing,
                request_id: None,
                x_request_id: None,
                keep_alive: head.version == Some(1),
                gzip: false,
            };
            let mut encoding_present = false;
            for header in head.headers {
                let name = header.name;
                let value = header.value;
                if name.eq_ignore_ascii_case("connection") {
                    result.keep_alive &= !value
                        .split(|byte| *byte == b',')
                        .any(|token| token.trim_ascii().eq_ignore_ascii_case(b"close"));
                } else if name.eq_ignore_ascii_case("content-encoding") && !encoding_present {
                    encoding_present = true;
                    result.gzip = value == b"gzip";
                } else if name.eq_ignore_ascii_case("request-id") && result.request_id.is_none() {
                    result.request_id = header_value(value);
                } else if name.eq_ignore_ascii_case("x-request-id") && result.x_request_id.is_none()
                {
                    result.x_request_id = header_value(value);
                }
            }
            return Ok(result);
        }
    }

    pub(super) async fn data(
        &mut self,
        io: &mut (impl AsyncRead + Unpin),
        clock: Duration,
        body: &mut Body,
    ) -> Result<Option<Bytes>, Error> {
        loop {
            match *body {
                Body::Length(0) => return Ok(None),
                Body::Length(ref mut remaining) | Body::ChunkData(ref mut remaining) => {
                    if self.0.is_empty() && !self.read(io, clock).await? {
                        return Err(Error::Protocol("incomplete upstream HTTP body"));
                    }
                    let count = (*remaining).min(self.0.len() as u128) as usize;
                    *remaining -= count as u128;
                    if matches!(body, Body::ChunkData(0)) {
                        *body = Body::ChunkEnd;
                    }
                    return Ok(Some(self.0.split_to(count).freeze()));
                }
                Body::Close => {
                    return if self.0.is_empty() && !self.read(io, clock).await? {
                        Ok(None)
                    } else {
                        Ok(Some(self.0.split().freeze()))
                    };
                }
                Body::ChunkEnd => {
                    for &expected in b"\r\n" {
                        if (self.0.is_empty() && !self.read(io, clock).await?)
                            || self.0[0] != expected
                        {
                            return Err(Error::Protocol("invalid upstream HTTP chunk terminator"));
                        }
                        self.0.advance(1);
                    }
                    *body = Body::ChunkSize;
                }
                Body::ChunkSize => {
                    let line = self
                        .sections(io, clock, |input, start| {
                            memchr::memmem::find(&input[start..], b"\r\n").map(|i| start + i + 2)
                        })
                        .await?;
                    let size = line[..line.len() - 2]
                        .split(|byte| *byte == b';')
                        .next()
                        .unwrap_or_default();
                    let size = size.trim_ascii_end();
                    if size.len() > 20 || !size.iter().all(u8::is_ascii_hexdigit) {
                        return Err(Error::Protocol("invalid upstream HTTP chunk size"));
                    }
                    let count = number(size, 16)
                        .ok_or(Error::Protocol("invalid upstream HTTP chunk size"))?;
                    if count != 0 {
                        *body = Body::ChunkData(count);
                        continue;
                    }
                    let trailers = self.sections(io, clock, block_end).await?;
                    let mut headers =
                        vec![httparse::EMPTY_HEADER; memchr::memchr_iter(b'\n', &trailers).count()];
                    let parsed = httparse::parse_headers(&trailers, &mut headers);
                    let Ok(httparse::Status::Complete((length, fields))) = parsed else {
                        return Err(Error::Protocol("invalid upstream HTTP trailers"));
                    };
                    if length != trailers.len() {
                        return Err(Error::Protocol("invalid upstream HTTP trailers"));
                    }
                    Framing::from_headers(fields)?;
                    *body = Body::Length(0);
                    return Ok(None);
                }
            }
        }
    }
}

fn block_end(input: &[u8], start: usize) -> Option<usize> {
    if input.starts_with(b"\n") {
        return Some(1);
    }
    if input.starts_with(b"\r\n") {
        return Some(2);
    }
    for offset in memchr::memchr_iter(b'\n', &input[start..]) {
        let index = start + offset;
        let rest = &input[index + 1..];
        if rest.starts_with(b"\n") {
            return Some(index + 2);
        }
        if rest.starts_with(b"\r\n") {
            return Some(index + 3);
        }
    }
    None
}

fn header_value(value: &[u8]) -> Option<HeaderValue> {
    if !value.contains(&b'\n') {
        return HeaderValue::from_bytes(value).ok();
    }
    let mut lines = value.split(|byte| *byte == b'\n');
    let mut normalized = lines.next()?.trim_ascii_end().to_vec();
    for line in lines {
        normalized.push(b' ');
        normalized.extend_from_slice(line.trim_ascii());
    }
    HeaderValue::from_bytes(&normalized).ok()
}

pub(super) struct Head {
    pub(super) status: StatusCode,
    framing: Framing,
    pub(super) request_id: Option<HeaderValue>,
    pub(super) x_request_id: Option<HeaderValue>,
    pub(super) keep_alive: bool,
    pub(super) gzip: bool,
}

impl Head {
    pub(super) fn body(&self) -> Body {
        if matches!(self.status.as_u16(), 204 | 304) {
            Body::Length(0)
        } else if self.framing.chunked {
            Body::ChunkSize
        } else {
            self.framing.length.map_or(Body::Close, Body::Length)
        }
    }
}

struct Framing {
    length: Option<u128>,
    chunked: bool,
}

impl Framing {
    fn from_headers(headers: &[httparse::Header<'_>]) -> Result<Self, Error> {
        let mut length = None;
        let mut chunked = false;
        for header in headers {
            if header.name.eq_ignore_ascii_case("content-length") {
                for value in header.value.split(|byte| *byte == b',') {
                    let value = value.trim_ascii();
                    if value.len() > 20
                        || !value.iter().all(u8::is_ascii_digit)
                        || length.is_some_and(|length| length != value)
                    {
                        return Err(Error::Protocol("invalid upstream HTTP content length"));
                    }
                    length = Some(value);
                }
            } else if header.name.eq_ignore_ascii_case("transfer-encoding") {
                if chunked || !header.value.eq_ignore_ascii_case(b"chunked") {
                    return Err(Error::Protocol("invalid upstream HTTP transfer encoding"));
                }
                chunked = true;
            }
        }
        let length = length
            .map(|value| {
                number(value, 10).ok_or(Error::Protocol("invalid upstream HTTP content length"))
            })
            .transpose()?;
        Ok(Self { length, chunked })
    }
}

fn number(value: &[u8], radix: u32) -> Option<u128> {
    u128::from_str_radix(std::str::from_utf8(value).ok()?, radix).ok()
}

pub(super) enum Body {
    Length(u128),
    ChunkSize,
    ChunkData(u128),
    ChunkEnd,
    Close,
}

pub(super) async fn write(
    io: &mut (impl AsyncWrite + Unpin),
    clock: Duration,
    data: &[u8],
) -> Result<(), Error> {
    timeout(clock, async {
        io.write_all(data).await?;
        io.flush().await
    })
    .await
    .map_err(|_| Error::Timeout("HTTP write"))?
    .map_err(|error: io::Error| Error::Io(error))
}
