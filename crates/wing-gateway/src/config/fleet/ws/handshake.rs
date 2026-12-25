use anyhow::{Context, ensure};
use axum::extract::Request;
use http::{HeaderValue, StatusCode, header};
use num_bigint::{BigInt, BigUint, Sign};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

use super::{Target, tokens, transport};

mod limits;

pub(crate) use limits::Limits as HandshakeLimits;
pub use limits::init_websocket_handshake_limits;
use limits::{Limits, permits};

pub(super) enum Join {
    Upgraded(BufReader<TcpStream>, Option<HeaderValue>),
    Rejected(StatusCode),
}

pub(super) async fn open(request: Request, target: &Target) -> anyhow::Result<Join> {
    let expect = derive_accept_key(request.headers()[header::SEC_WEBSOCKET_KEY].as_bytes());
    let offered = tokens(request.headers(), header::SEC_WEBSOCKET_PROTOCOL);
    let limits = Limits::configured()?;
    let mut stream = transport::dial(target.port, target.timeout).await?;
    let path = request
        .uri()
        .path_and_query()
        .context("missing Fleet WebSocket target")?;
    let mut request_bytes = format!("GET {path} HTTP/1.1\r\n").into_bytes();
    for (name, value) in request.headers() {
        request_bytes.extend_from_slice(name.as_str().as_bytes());
        request_bytes.extend_from_slice(b": ");
        request_bytes.extend_from_slice(value.as_bytes());
        request_bytes.extend_from_slice(b"\r\n");
    }
    request_bytes.extend_from_slice(b"\r\n");
    stream.write_all(&request_bytes).await?;

    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    read_line(&mut reader, &mut line, &limits.line).await?;
    let status = status_code(&line)?;
    let fields = read_headers(&mut reader, &mut line, limits).await?;
    if status != StatusCode::SWITCHING_PROTOCOLS {
        read_rejection(&mut reader, &mut line, limits, status, &fields).await?;
        return Ok(Join::Rejected(status));
    }
    let mut upgrades = fields.tokens(b"Upgrade");
    ensure!(
        upgrades
            .next()
            .is_some_and(|value| value.eq_ignore_ascii_case(b"websocket"))
            && upgrades.next().is_none()
            && fields.upgrade_connection()?
            && fields.single(b"Sec-WebSocket-Accept")? == Some(expect.as_bytes())
            && fields.get(b"Sec-WebSocket-Extensions").next().is_none(),
        "Invalid WebSocket response from Fleet upstream"
    );
    let protocol = fields.single(b"Sec-WebSocket-Protocol")?;
    if let Some(protocol) = protocol {
        ensure!(
            offered.into_iter().any(|name| name.as_bytes() == protocol),
            "Fleet upstream selected an unoffered WebSocket subprotocol"
        );
    }
    Ok(Join::Upgraded(
        reader,
        protocol.map(HeaderValue::from_bytes).transpose()?,
    ))
}

async fn read_line(
    reader: &mut BufReader<TcpStream>,
    line: &mut Vec<u8>,
    max: &BigInt,
) -> anyhow::Result<()> {
    line.clear();
    ensure!(
        permits(max, 0),
        "Fleet WebSocket HTTP line exceeds the websockets limit"
    );
    loop {
        let available = reader.fill_buf().await?;
        ensure!(
            !available.is_empty(),
            "incomplete Fleet WebSocket HTTP line"
        );
        let newline = available.iter().position(|&byte| byte == b'\n');
        let length = newline.map_or(available.len(), |end| end + 1);
        ensure!(
            line.len()
                .checked_add(length)
                .is_some_and(|size| permits(max, size)),
            "Fleet WebSocket HTTP line exceeds the websockets limit"
        );
        line.extend_from_slice(&available[..length]);
        reader.consume(length);
        if newline.is_some() {
            ensure!(
                line.ends_with(b"\r\n"),
                "invalid Fleet WebSocket HTTP line ending"
            );
            line.truncate(line.len() - 2);
            return Ok(());
        }
    }
}

fn status_code(line: &[u8]) -> anyhow::Result<StatusCode> {
    let line = line
        .strip_prefix(b"HTTP/1.1 ")
        .context("invalid Fleet WebSocket HTTP version")?;
    let (code, reason) =
        split_pair(line, b' ').context("invalid Fleet WebSocket HTTP status line")?;
    let code = StatusCode::from_bytes(code)?;
    ensure!(
        code.as_u16() < 600 && valid_value(reason),
        "invalid Fleet WebSocket HTTP status line"
    );
    Ok(code)
}

fn split_pair(bytes: &[u8], separator: u8) -> Option<(&[u8], &[u8])> {
    let index = bytes.iter().position(|&byte| byte == separator)?;
    Some((&bytes[..index], &bytes[index + 1..]))
}

fn valid_value(value: &[u8]) -> bool {
    value
        .iter()
        .all(|&byte| byte == b'\t' || (byte >= b' ' && byte != 127))
}

fn token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

fn trim_ows(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .position(|&byte| byte != b' ' && byte != b'\t')
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|&byte| byte != b' ' && byte != b'\t')
        .map_or(start, |end| end + 1);
    &value[start..end]
}

#[derive(Default)]
struct Fields(Vec<(Vec<u8>, Vec<u8>)>);

impl Fields {
    fn get<'a>(&'a self, name: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
        self.0
            .iter()
            .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_slice())
    }

    fn single<'a>(&'a self, name: &'a [u8]) -> anyhow::Result<Option<&'a [u8]>> {
        let mut values = self.get(name);
        let first = values.next();
        ensure!(
            values.next().is_none(),
            "Invalid WebSocket response from Fleet upstream: duplicate {}",
            String::from_utf8_lossy(name)
        );
        Ok(first)
    }

    fn tokens<'a>(&'a self, name: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
        self.get(name)
            .flat_map(|value| value.split(|&byte| byte == b','))
            .map(trim_ows)
            .filter(|token| !token.is_empty())
    }

    fn upgrade_connection(&self) -> anyhow::Result<bool> {
        self.tokens(b"Connection")
            .try_fold(false, |upgrade, token| {
                ensure!(
                    token.iter().copied().all(token_char),
                    "Invalid WebSocket Connection token from Fleet upstream"
                );
                Ok(upgrade || token.eq_ignore_ascii_case(b"upgrade"))
            })
    }
}

async fn read_headers(
    reader: &mut BufReader<TcpStream>,
    line: &mut Vec<u8>,
    limits: &Limits,
) -> anyhow::Result<Fields> {
    ensure!(
        limits.allows_count(0),
        "Fleet WebSocket headers exceed the websockets limit"
    );
    let mut fields = Fields::default();
    loop {
        read_line(reader, line, &limits.line).await?;
        if line.is_empty() {
            return Ok(fields);
        }
        ensure!(
            limits.allows_count(fields.0.len() + 1),
            "Fleet WebSocket headers exceed the websockets limit"
        );
        let (name, value) =
            split_pair(line, b':').context("invalid Fleet WebSocket HTTP header")?;
        ensure!(
            !name.is_empty() && name.iter().copied().all(token_char) && valid_value(value),
            "invalid Fleet WebSocket HTTP header"
        );
        fields.0.push((name.to_vec(), trim_ows(value).to_vec()));
    }
}

async fn discard(reader: &mut BufReader<TcpStream>, mut length: BigUint) -> anyhow::Result<()> {
    while length.bits() != 0 {
        let available = reader.fill_buf().await?;
        ensure!(
            !available.is_empty(),
            "incomplete Fleet WebSocket rejection body"
        );
        let len =
            usize::try_from(&length).map_or(available.len(), |count| count.min(available.len()));
        reader.consume(len);
        length -= len;
    }
    Ok(())
}

fn chunk_length(line: &[u8]) -> anyhow::Result<BigUint> {
    let value = line.split(|&byte| byte == b';').next().unwrap_or_default();
    ensure!(
        !value.is_empty() && value.iter().all(u8::is_ascii_hexdigit),
        "invalid Fleet WebSocket chunk size"
    );
    BigUint::parse_bytes(value, 16).context("invalid Fleet WebSocket chunk size")
}

async fn read_rejection(
    reader: &mut BufReader<TcpStream>,
    line: &mut Vec<u8>,
    limits: &Limits,
    status: StatusCode,
    fields: &Fields,
) -> anyhow::Result<()> {
    if status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
    {
        return Ok(());
    }
    if let Some(coding) = fields.single(b"Transfer-Encoding")? {
        ensure!(
            coding == b"chunked",
            "unsupported Fleet WebSocket transfer coding"
        );
        let mut remaining = limits.body.to_biguint();
        loop {
            read_line(reader, line, &limits.line).await?;
            let size = chunk_length(line)?;
            if size.bits() == 0 {
                read_headers(reader, line, limits).await?;
                return Ok(());
            }
            let budget = remaining
                .as_mut()
                .filter(|budget| size <= **budget)
                .context("Fleet WebSocket rejection body exceeds the websockets limit")?;
            *budget -= &size;
            discard(reader, size).await?;
            let mut end = [0; 2];
            reader.read_exact(&mut end).await?;
            ensure!(end == *b"\r\n", "invalid Fleet WebSocket chunk ending");
        }
    }
    ensure!(
        limits.body.sign() != Sign::Minus,
        "Fleet WebSocket rejection body exceeds the websockets limit"
    );
    let mut remaining = limits.body.magnitude().clone();
    if let Some(length) = fields.single(b"Content-Length")? {
        ensure!(
            !length.is_empty() && length.iter().all(u8::is_ascii_digit),
            "invalid Fleet WebSocket Content-Length"
        );
        let length =
            BigUint::parse_bytes(length, 10).context("invalid Fleet WebSocket Content-Length")?;
        ensure!(
            length <= remaining,
            "Fleet WebSocket rejection body exceeds the websockets limit"
        );
        return discard(reader, length).await;
    }
    loop {
        let len = reader.fill_buf().await?.len();
        if len == 0 {
            return Ok(());
        }
        ensure!(
            usize::try_from(&remaining).map_or(true, |budget| len <= budget),
            "Fleet WebSocket rejection body exceeds the websockets limit"
        );
        reader.consume(len);
        remaining -= len;
    }
}
