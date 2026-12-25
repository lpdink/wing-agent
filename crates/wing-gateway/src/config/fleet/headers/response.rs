use std::io;

use bytes::{Buf, Bytes, BytesMut};
use httparse::{ParserConfig, Response, Status};

use super::RequestMethod;

const MAX_INCOMPLETE_EVENT: usize = 100 * 1024;

#[derive(Clone, Copy)]
enum Phase {
    Head(RequestMethod),
    Raw,
    ChunkSize,
    Payload(u128),
    ChunkEnd,
    Trailers,
}

pub(super) struct ResponseWire {
    pub input: BytesMut,
    output: Bytes,
    phase: Phase,
    scanned: usize,
}

impl Default for ResponseWire {
    fn default() -> Self {
        Self {
            input: BytesMut::new(),
            output: Bytes::new(),
            phase: Phase::Raw,
            scanned: 0,
        }
    }
}

impl ResponseWire {
    pub fn begin(&mut self, method: RequestMethod) {
        self.phase = Phase::Head(method);
        self.scanned = 0;
    }

    pub fn next(&mut self, size: usize) -> io::Result<Bytes> {
        if self.output.is_empty() {
            self.output = self.extract()?;
        }
        Ok(self.output.split_to(self.output.len().min(size)))
    }

    pub fn eof(&self) -> io::Result<()> {
        match self.phase {
            Phase::Raw | Phase::Head(_) if self.input.is_empty() => Ok(()),
            _ => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete Fleet upstream HTTP event",
            )),
        }
    }

    fn extract(&mut self) -> io::Result<Bytes> {
        loop {
            match self.phase {
                Phase::Raw => return Ok(self.input.split().freeze()),
                Phase::Head(method) => {
                    let Some(block) = self.section(block_end)? else {
                        return Ok(Bytes::new());
                    };
                    self.phase = body_phase(&block, method);
                    return Ok(block);
                }
                Phase::ChunkSize => {
                    let Some(line) = self.section(|bytes, offset| {
                        memchr::memmem::find(&bytes[offset..], b"\r\n").map(|end| offset + end + 2)
                    })?
                    else {
                        return Ok(Bytes::new());
                    };
                    let size = chunk_size(&line[..line.len() - 2])?;
                    self.phase = if size == 0 {
                        Phase::Trailers
                    } else {
                        Phase::Payload(size)
                    };
                }
                Phase::Payload(left) => {
                    if self.input.is_empty() {
                        return Ok(Bytes::new());
                    }
                    let count = left.min(self.input.len() as u128) as usize;
                    self.phase = if left == count as u128 {
                        Phase::ChunkEnd
                    } else {
                        Phase::Payload(left - count as u128)
                    };
                    let mut chunk = BytesMut::from(format!("{count:x}\r\n").as_bytes());
                    chunk.extend_from_slice(&self.input.split_to(count));
                    chunk.extend_from_slice(b"\r\n");
                    return Ok(chunk.freeze());
                }
                Phase::ChunkEnd => {
                    if self.input.len() < 2 {
                        return Ok(Bytes::new());
                    }
                    if !self.input.starts_with(b"\r\n") {
                        return Err(invalid("invalid Fleet upstream HTTP chunk terminator"));
                    }
                    self.input.advance(2);
                    self.phase = Phase::ChunkSize;
                }
                Phase::Trailers => {
                    let Some(block) = self.section(block_end)? else {
                        return Ok(Bytes::new());
                    };
                    validate_trailers(&block)?;
                    self.phase = Phase::Raw;
                    // Fleet's HTTPX path forwards body bytes and discards trailers after h11 validation.
                    return Ok(Bytes::from_static(b"0\r\n\r\n"));
                }
            }
        }
    }

    fn section(
        &mut self,
        find: impl Fn(&[u8], usize) -> Option<usize>,
    ) -> io::Result<Option<Bytes>> {
        if let Some(end) = find(&self.input, self.scanned) {
            self.scanned = 0;
            return Ok(Some(self.input.split_to(end).freeze()));
        }
        if self.input.len() > MAX_INCOMPLETE_EVENT {
            return Err(invalid(
                "Fleet upstream HTTP event remained incomplete past 100 KiB",
            ));
        }
        self.scanned = self.input.len().saturating_sub(2);
        Ok(None)
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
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

fn complete_head<'a>(head: &mut Response<'_, 'a>, bytes: &'a [u8]) -> bool {
    matches!(ParserConfig::default().allow_obsolete_multiline_headers_in_responses(true)
        .parse_response(head, bytes), Ok(Status::Complete(end)) if end == bytes.len())
}

fn body_phase(block: &[u8], method: RequestMethod) -> Phase {
    let mut slots = vec![httparse::EMPTY_HEADER; memchr::memchr_iter(b'\n', block).count()];
    let mut head = Response::new(&mut slots);
    if !complete_head(&mut head, block) {
        // Hyper still validates and owns the response head sent downstream.
        return Phase::Raw;
    }
    let status = head.code.expect("parsed response status");
    if (100..200).contains(&status) && status != 101 {
        return Phase::Head(method);
    }
    if matches!(method, RequestMethod::Head)
        || matches!(status, 101 | 204 | 304)
        || matches!(method, RequestMethod::Connect) && (200..300).contains(&status)
    {
        return Phase::Raw;
    }
    let mut codings = head
        .headers
        .iter()
        .filter(|field| field.name.eq_ignore_ascii_case("transfer-encoding"));
    let chunked = codings
        .next()
        .is_some_and(|field| field.value.eq_ignore_ascii_case(b"chunked"))
        && codings.next().is_none();
    if chunked {
        Phase::ChunkSize
    } else {
        Phase::Raw
    }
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
    let bad = || invalid("invalid Fleet upstream HTTP trailers");
    let bytes = [b"HTTP/1.1 200 OK\r\n".as_slice(), block].concat();
    let mut slots = vec![httparse::EMPTY_HEADER; memchr::memchr_iter(b'\n', &bytes).count()];
    let mut head = Response::new(&mut slots);
    if !complete_head(&mut head, &bytes) {
        return Err(bad());
    }
    let mut length = None;
    let mut transfer = false;
    for field in head.headers {
        if field.name.eq_ignore_ascii_case("content-length") {
            for value in field
                .value
                .split(|&byte| byte == b',')
                .map(<[u8]>::trim_ascii)
            {
                if value.is_empty()
                    || value.len() > 20
                    || !value.iter().all(u8::is_ascii_digit)
                    || length.is_some_and(|previous| previous != value)
                {
                    return Err(bad());
                }
                length = Some(value);
            }
        } else if field.name.eq_ignore_ascii_case("transfer-encoding") {
            if transfer || !field.value.eq_ignore_ascii_case(b"chunked") {
                return Err(bad());
            }
            transfer = true;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(method: RequestMethod, parts: &[&[u8]]) -> io::Result<Vec<u8>> {
        let mut response = ResponseWire::default();
        response.begin(method);
        let mut normalized = Vec::new();
        for part in parts {
            response.input.extend_from_slice(part);
            loop {
                let out = response.next(5)?;
                if out.is_empty() {
                    break;
                }
                normalized.extend_from_slice(&out);
            }
        }
        response.eof()?;
        Ok(normalized)
    }

    const CHUNKED: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";

    #[test]
    fn verified_metadata_does_not_enter_the_hyper_chunk_decoder() {
        let extension = [b"3;".as_slice(), &vec![b'x'; 20_000], b"\r\nabc\r\n0\r\n"].concat();
        let trailer = [b"x:\r\n".repeat(32_769), b"\r\n".to_vec()].concat();
        let (first, rest) = trailer.split_at(48 * 1024);
        let (second, last) = rest.split_at(48 * 1024);
        let result = wire(
            RequestMethod::Other,
            &[CHUNKED, &extension, first, second, last],
        )
        .unwrap();
        assert_eq!(result, [CHUNKED, b"3\r\nabc\r\n0\r\n\r\n"].concat());

        let (first, rest) = trailer.split_at(64 * 1024);
        let (second, last) = rest.split_at(64 * 1024);
        let error = wire(
            RequestMethod::Other,
            &[CHUNKED, &extension, first, second, last],
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("remained incomplete"));
    }

    #[test]
    fn malformed_metadata_and_truncated_payload_are_errors() {
        for malformed in [
            b"1 ;ext\r\nx\r\n0\r\n\r\n".as_slice(),
            b"1\r\nxXX0\r\n\r\n",
            b"1\r\nx\r\n0\r\nContent-Length: 1, 2\r\n\r\n",
            b"1\r\nx\r\n0\r\nbad name: x\r\n\r\n",
        ] {
            assert_eq!(
                wire(RequestMethod::Other, &[CHUNKED, malformed])
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert_eq!(
            wire(RequestMethod::Other, &[CHUNKED, b"10000000000000000\r\nx"])
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(wire(RequestMethod::Head, &[CHUNKED]).unwrap(), CHUNKED);
    }
}
