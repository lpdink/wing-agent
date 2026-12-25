use std::io;

use bytes::{Buf, Bytes, BytesMut};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use httparse::{ParserConfig, Response, Status};
use tokio::io::{AsyncRead, AsyncReadExt};

// HTTPcore reads up to 64 KiB and h11 checks only events still awaiting data.
const READ_BYTES: usize = 64 * 1024;
const MAX_INCOMPLETE_EVENT: usize = 100 * 1024;

#[derive(Clone, Copy)]
enum Body {
    Length(u128),
    Close,
    ChunkSize,
    Payload(u128),
    ChunkEnd,
    Trailers,
}

pub(in crate::config::fleet) struct Head {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub keep_alive: bool,
}

pub(in crate::config::fleet) struct ResponseWire {
    input: BytesMut,
    body: Body,
}

impl Default for ResponseWire {
    fn default() -> Self {
        Self {
            input: BytesMut::new(),
            body: Body::Length(0),
        }
    }
}

impl ResponseWire {
    pub fn is_complete(&self) -> bool {
        matches!(self.body, Body::Length(0))
    }

    pub fn buffered(&self) -> bool {
        !self.input.is_empty()
    }

    pub async fn head(
        &mut self,
        io: &mut (impl AsyncRead + Unpin),
        method: &Method,
    ) -> io::Result<Head> {
        loop {
            let block = self.section(io, block_end).await?;
            let (head, body) = parse_response(&block, |response| response_head(response, method))?;
            if head.status.is_informational() && head.status != StatusCode::SWITCHING_PROTOCOLS {
                continue;
            }
            self.body = body;
            return Ok(head);
        }
    }

    pub async fn data(&mut self, io: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Bytes>> {
        loop {
            match self.body {
                Body::Length(0) => return Ok(None),
                Body::Length(left) | Body::Payload(left) => {
                    if self.input.is_empty() && !self.read(io).await? {
                        return Err(incomplete());
                    }
                    let count = left.min(self.input.len() as u128) as usize;
                    let remaining = left - count as u128;
                    self.body = match self.body {
                        Body::Payload(_) if remaining == 0 => Body::ChunkEnd,
                        Body::Payload(_) => Body::Payload(remaining),
                        _ => Body::Length(remaining),
                    };
                    return Ok(Some(self.input.split_to(count).freeze()));
                }
                Body::Close => {
                    if self.input.is_empty() && !self.read(io).await? {
                        self.body = Body::Length(0);
                        return Ok(None);
                    }
                    return Ok(Some(self.input.split().freeze()));
                }
                Body::ChunkSize => {
                    let line = self
                        .section(io, |bytes, offset| {
                            memchr::memmem::find(&bytes[offset..], b"\r\n")
                                .map(|end| offset + end + 2)
                        })
                        .await?;
                    let size = chunk_size(&line[..line.len() - 2])?;
                    self.body = if size == 0 {
                        Body::Trailers
                    } else {
                        Body::Payload(size)
                    };
                }
                Body::ChunkEnd => {
                    while self.input.len() < 2 {
                        if !self.read(io).await? {
                            return Err(incomplete());
                        }
                    }
                    if !self.input.starts_with(b"\r\n") {
                        return Err(invalid("invalid Fleet upstream HTTP chunk terminator"));
                    }
                    self.input.advance(2);
                    self.body = Body::ChunkSize;
                }
                Body::Trailers => {
                    let block = self.section(io, block_end).await?;
                    validate_trailers(&block)?;
                    // Fleet's HTTPX path forwards body bytes after validating the trailer event.
                    self.body = Body::Length(0);
                    return Ok(None);
                }
            }
        }
    }

    async fn read(&mut self, io: &mut (impl AsyncRead + Unpin)) -> io::Result<bool> {
        self.input.reserve(READ_BYTES);
        Ok(io.take(READ_BYTES as u64).read_buf(&mut self.input).await? != 0)
    }

    async fn section(
        &mut self,
        io: &mut (impl AsyncRead + Unpin),
        find: impl Fn(&[u8], usize) -> Option<usize>,
    ) -> io::Result<Bytes> {
        let mut scanned = 0;
        loop {
            if let Some(end) = find(&self.input, scanned) {
                return Ok(self.input.split_to(end).freeze());
            }
            if self.input.len() > MAX_INCOMPLETE_EVENT {
                return Err(invalid(
                    "Fleet upstream HTTP event remained incomplete past 100 KiB",
                ));
            }
            scanned = self.input.len().saturating_sub(2);
            if !self.read(io).await? {
                return Err(incomplete());
            }
        }
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn incomplete() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "incomplete Fleet upstream HTTP event",
    )
}

fn block_end(bytes: &[u8], offset: usize) -> Option<usize> {
    if bytes.starts_with(b"\r\n") {
        return Some(2);
    }
    if bytes.starts_with(b"\n") {
        return Some(1);
    }
    memchr::memchr_iter(b'\n', &bytes[offset..]).find_map(|index| {
        let end = offset + index + 1;
        if bytes[end..].starts_with(b"\r\n") {
            Some(end + 2)
        } else if bytes[end..].starts_with(b"\n") {
            Some(end + 1)
        } else {
            None
        }
    })
}

fn parse_response<T>(
    bytes: &[u8],
    extract: impl FnOnce(&Response<'_, '_>) -> io::Result<T>,
) -> io::Result<T> {
    let mut slots = vec![httparse::EMPTY_HEADER; 32];
    let mut parser = ParserConfig::default();
    parser.allow_obsolete_multiline_headers_in_responses(true);
    loop {
        let mut response = Response::new(&mut slots);
        match parser.parse_response(&mut response, bytes) {
            Ok(Status::Complete(end)) if end == bytes.len() => return extract(&response),
            Err(httparse::Error::TooManyHeaders) => {
                slots.resize(slots.len() * 2, httparse::EMPTY_HEADER)
            }
            _ => return Err(invalid("invalid Fleet upstream HTTP header block")),
        }
    }
}

fn field_value(value: &[u8]) -> io::Result<HeaderValue> {
    if value.contains(&b'\n') {
        let mut lines = value.split(|&byte| byte == b'\n');
        let mut normalized = Vec::with_capacity(value.len());
        let first = lines.next().expect("header value contains a newline");
        normalized.extend_from_slice(first.strip_suffix(b"\r").unwrap_or(first));
        for line in lines {
            normalized.push(b' ');
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            normalized.extend_from_slice(line.trim_ascii_start());
        }
        HeaderValue::from_bytes(&normalized)
    } else {
        HeaderValue::from_bytes(value)
    }
    .map_err(|_| invalid("invalid Fleet upstream HTTP header value"))
}

fn response_head(response: &Response<'_, '_>, method: &Method) -> io::Result<(Head, Body)> {
    let status = response
        .code
        .and_then(|code| StatusCode::from_u16(code).ok())
        .ok_or_else(|| invalid("invalid Fleet upstream HTTP status"))?;
    let mut headers = HeaderMap::new();
    for field in response.headers.iter() {
        let name = HeaderName::from_bytes(field.name.as_bytes())
            .map_err(|_| invalid("invalid Fleet upstream HTTP header name"))?;
        headers
            .try_append(name, field_value(field.value)?)
            .map_err(|_| {
                invalid("Fleet upstream HTTP header names exceed HeaderMap representation")
            })?;
    }
    let (length, chunked) = framing(
        headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes())),
    )?;
    let length = if let Some(value) = length {
        let text = std::str::from_utf8(value).expect("validated decimal digits");
        let number = text.parse::<u128>().expect("at most 20 decimal digits");
        let lengths = headers.get_all(header::CONTENT_LENGTH);
        let mut lengths = lengths.iter();
        if chunked {
            headers.remove(header::CONTENT_LENGTH);
        } else if lengths
            .next()
            .is_some_and(|field| field.as_bytes() != value)
            || lengths.next().is_some()
        {
            let value = HeaderValue::from_bytes(value).expect("valid decimal length");
            headers.remove(header::CONTENT_LENGTH);
            headers
                .try_insert(header::CONTENT_LENGTH, value)
                .map_err(|_| {
                    invalid("Fleet upstream HTTP header names exceed HeaderMap representation")
                })?;
        }
        Some(number)
    } else {
        None
    };
    let has_token = |token: &[u8]| {
        headers
            .get_all(header::CONNECTION)
            .iter()
            .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
            .any(|value| value.trim_ascii().eq_ignore_ascii_case(token))
    };
    let upgrade = status == StatusCode::SWITCHING_PROTOCOLS
        || method == Method::CONNECT && status.is_success();
    let body = if upgrade
        || method == Method::HEAD
        || status.is_informational()
        || matches!(status.as_u16(), 204 | 304)
    {
        Body::Length(0)
    } else if chunked {
        Body::ChunkSize
    } else if let Some(length) = length {
        Body::Length(length)
    } else {
        Body::Close
    };
    let keep_alive = !upgrade
        && !matches!(body, Body::Close)
        && !has_token(b"close")
        && response.version == Some(1);
    Ok((
        Head {
            status,
            headers,
            keep_alive,
        },
        body,
    ))
}

fn framing<'a>(
    fields: impl Iterator<Item = (&'a str, &'a [u8])>,
) -> io::Result<(Option<&'a [u8]>, bool)> {
    let mut length = None;
    let mut chunked = false;
    for (name, value) in fields {
        if name.eq_ignore_ascii_case("content-length") {
            for value in value.split(|&byte| byte == b',').map(<[u8]>::trim_ascii) {
                if value.is_empty()
                    || value.len() > 20
                    || !value.iter().all(u8::is_ascii_digit)
                    || length.is_some_and(|previous| previous != value)
                {
                    return Err(invalid("invalid Fleet upstream HTTP content length"));
                }
                length = Some(value);
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !value.eq_ignore_ascii_case(b"chunked") {
                return Err(invalid("invalid Fleet upstream HTTP transfer encoding"));
            }
            chunked = true;
        }
    }
    Ok((length, chunked))
}

fn chunk_size(line: &[u8]) -> io::Result<u128> {
    let bad = || invalid("invalid Fleet upstream HTTP chunk size");
    let digits = match line.iter().position(|&byte| byte == b';') {
        Some(index) if !line[index..].contains(&b'\n') => &line[..index],
        _ => match line.iter().rposition(|&byte| !matches!(byte, b' ' | b'\t')) {
            Some(end) => &line[..=end],
            None => &[],
        },
    };
    if digits.is_empty() || digits.len() > 20 || !digits.iter().all(u8::is_ascii_hexdigit) {
        return Err(bad());
    }
    u128::from_str_radix(std::str::from_utf8(digits).map_err(|_| bad())?, 16).map_err(|_| bad())
}

fn validate_trailers(block: &[u8]) -> io::Result<()> {
    let bytes = [b"HTTP/1.1 200 OK\r\n".as_slice(), block].concat();
    parse_response(&bytes, |response| {
        framing(
            response
                .headers
                .iter()
                .map(|field| (field.name, field.value)),
        )?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::ReadBuf;

    use super::*;

    struct Batches<'a>(VecDeque<&'a [u8]>);

    impl AsyncRead for Batches<'_> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if let Some(batch) = self.0.front_mut() {
                let count = batch.len().min(buf.remaining());
                buf.put_slice(&batch[..count]);
                *batch = &batch[count..];
                if batch.is_empty() {
                    self.0.pop_front();
                }
            }
            Poll::Ready(Ok(()))
        }
    }

    async fn read(method: &Method, parts: &[&[u8]]) -> io::Result<Vec<u8>> {
        let mut io = Batches(parts.iter().copied().collect());
        let mut response = ResponseWire::default();
        response.head(&mut io, method).await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.data(&mut io).await? {
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    const CHUNKED: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";

    #[tokio::test]
    async fn verified_chunk_extensions_and_trailer_read_boundaries() {
        let extension = [b"3;".as_slice(), &vec![b'x'; 20_000], b"\r\nabc\r\n0\r\n"].concat();
        let trailer = [b"x:\r\n".repeat(32_769), b"\r\n".to_vec()].concat();
        let (first, rest) = trailer.split_at(48 * 1024);
        let (second, last) = rest.split_at(48 * 1024);
        assert_eq!(
            read(&Method::GET, &[CHUNKED, &extension, first, second, last])
                .await
                .unwrap(),
            b"abc"
        );

        let (first, rest) = trailer.split_at(READ_BYTES);
        let (second, last) = rest.split_at(READ_BYTES);
        let error = read(&Method::GET, &[CHUNKED, &extension, first, second, last])
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("remained incomplete"));
    }

    #[tokio::test]
    async fn malformed_metadata_and_truncated_payload_are_errors() {
        for malformed in [
            b"1 ;ext\r\nx\r\n0\r\n\r\n".as_slice(),
            b"1\r\nxXX0\r\n\r\n",
            b"1\r\nx\r\n0\r\nContent-Length: 1, 2\r\n\r\n",
            b"1\r\nx\r\n0\r\nbad name: x\r\n\r\n",
        ] {
            assert_eq!(
                read(&Method::GET, &[CHUNKED, malformed])
                    .await
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert_eq!(
            read(&Method::GET, &[CHUNKED, b"10000000000000000\r\nx"])
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(read(&Method::HEAD, &[CHUNKED]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn folded_values_preserve_whitespace_before_the_line_break() {
        let bytes = b"HTTP/1.1 200 OK\r\nX-Fold: aa  \r\n \tbb\t\t\n\t cc \t\r\n\r\n";
        let mut wire = ResponseWire::default();
        let head = wire
            .head(&mut Batches([bytes.as_slice()].into()), &Method::GET)
            .await
            .unwrap();
        assert_eq!(head.headers["x-fold"].as_bytes(), b"aa   bb\t\t cc");
    }

    #[tokio::test]
    async fn distinct_names_fail_at_the_map_with_a_completed_event() {
        let mut bytes = b"HTTP/1.1 200 OK\n".to_vec();
        let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
        bytes.extend_from_slice(b"Content-Length: 1, 1\n");
        for index in 0..24_575 {
            bytes.extend_from_slice(&[
                alphabet[index / (36 * 36)],
                alphabet[index / 36 % 36],
                alphabet[index % 36],
                b':',
                b'\n',
            ]);
        }
        let parts: Vec<_> = bytes
            .chunks(READ_BYTES)
            .chain([b"\nx".as_slice()])
            .collect();
        let mut wire = ResponseWire::default();
        let error = wire
            .head(&mut Batches(parts.into()), &Method::GET)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("remained incomplete"));

        let complete = [bytes.as_slice(), b"\nx"].concat();
        let mut wire = ResponseWire::default();
        let head = wire
            .head(
                &mut Batches(complete.chunks(READ_BYTES).collect()),
                &Method::GET,
            )
            .await
            .unwrap();
        assert_eq!(head.headers.keys_len(), 24_576);
        assert_eq!(head.headers[header::CONTENT_LENGTH], "1");
        assert_eq!(
            wire.data(&mut Batches(VecDeque::new()))
                .await
                .unwrap()
                .unwrap(),
            b"x"[..]
        );

        bytes.extend_from_slice(b"zzz:\n\nx");
        let mut wire = ResponseWire::default();
        let error = wire
            .head(
                &mut Batches(bytes.chunks(READ_BYTES).collect()),
                &Method::GET,
            )
            .await
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("exceed HeaderMap representation"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn many_repeated_rows_keep_the_actual_values_in_order() {
        let mut bytes = b"HTTP/1.1 103 Early Hints\r\nLink: </a>\r\n\r\nHTTP/1.1 200 OK\n".to_vec();
        for index in 0..32_768 {
            bytes.extend_from_slice(if index % 2 == 0 { b"x:a\n" } else { b"x:b\n" });
        }
        bytes.extend_from_slice(b"Content-Length: 1\n\nx");
        let parts: Vec<_> = bytes.chunks(48 * 1024).collect();
        let mut io = Batches(parts.into());
        let mut reader = ResponseWire::default();
        let head = reader.head(&mut io, &Method::GET).await.unwrap();
        assert_eq!(head.status, StatusCode::OK);
        assert_eq!(head.headers.keys_len(), 2);
        assert_eq!(head.headers.len(), 32_769);
        for (index, value) in head.headers.get_all("x").iter().enumerate() {
            assert_eq!(value, if index % 2 == 0 { "a" } else { "b" });
        }
        assert_eq!(reader.data(&mut io).await.unwrap().unwrap(), b"x"[..]);
        assert!(reader.is_complete());
    }
}
