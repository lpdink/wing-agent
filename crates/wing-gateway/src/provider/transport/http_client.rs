use std::{
    io::{self, Write as _},
    mem::MaybeUninit,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_compression::tokio::bufread::GzipDecoder;
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use http::{HeaderMap, HeaderValue, Uri};
use hyper_util::client::{
    legacy::connect::{HttpConnector, proxy::SocksV5},
    proxy::matcher::{Intercept, Matcher},
};
use rustls::{ClientConfig, pki_types::ServerName};
use socket2::SockRef;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::{Mutex as AsyncMutex, Notify, oneshot},
    time::{Instant, timeout},
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_util::io::{ReaderStream, StreamReader};
use tower::ServiceExt;
use url::Url;

use super::http1::{self, Head, Input};

const KEEP_ALIVE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub(super) struct Clocks {
    pub(super) connect: Duration,
    pub(super) read: Duration,
    pub(super) write: Duration,
    pub(super) pool: Duration,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("upstream connection failed")]
    Connect,
    #[error("upstream {0} timed out")]
    Timeout(&'static str),
    #[error("upstream connection setup failed")]
    Setup(#[source] Box<Error>),
    #[error("upstream I/O failed")]
    Io(#[source] io::Error),
    #[error("{0}")]
    Protocol(&'static str),
}

impl Error {
    pub(super) fn before_request(&self) -> bool {
        matches!(
            self,
            Self::Connect | Self::Setup(_) | Self::Timeout("HTTP pool")
        )
    }

    pub(super) fn timeout_stage(&self) -> Option<&'static str> {
        match self {
            Self::Timeout(stage) => Some(stage),
            Self::Setup(error) => error.timeout_stage(),
            _ => None,
        }
    }
}

trait Socket: AsyncRead + AsyncWrite + Send + Unpin {
    fn tcp(&self) -> &TcpStream;
}

impl Socket for TcpStream {
    fn tcp(&self) -> &TcpStream {
        self
    }
}

impl<T: Socket> Socket for TlsStream<T> {
    fn tcp(&self) -> &TcpStream {
        self.get_ref().0.tcp()
    }
}

struct Connection {
    io: Box<dyn Socket>,
    input: Input,
}

impl Connection {
    fn reusable(&self) -> bool {
        self.input.is_empty()
            && SockRef::from(self.io.tcp())
                .peek(&mut [MaybeUninit::uninit()])
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
    }
}

struct Connector {
    dest: Uri,
    proxy: Option<Intercept>,
    tcp: HttpConnector,
    tls: TlsConnector,
    proxy_tls: TlsConnector,
    clocks: Clocks,
}

impl Connector {
    fn new(endpoint: &Url, clocks: Clocks) -> Result<Self, Error> {
        let dest = endpoint.as_str().parse().map_err(|_| Error::Connect)?;
        let proxy = Matcher::from_system().intercept(&dest);
        let crypto = rustls::crypto::CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
        let verifier =
            rustls_platform_verifier::Verifier::new(crypto.clone()).map_err(|_| Error::Connect)?;
        let mut config = ClientConfig::builder_with_provider(crypto)
            .with_safe_default_protocol_versions()
            .map_err(|_| Error::Connect)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        let proxy_tls = TlsConnector::from(Arc::new(config.clone()));
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tls = TlsConnector::from(Arc::new(config));
        let mut tcp = HttpConnector::new();
        tcp.enforce_http(false);
        tcp.set_nodelay(true);
        Ok(Self {
            dest,
            proxy,
            tcp,
            tls,
            proxy_tls,
            clocks,
        })
    }

    fn forward_proxy(&self) -> Option<&Intercept> {
        self.proxy.as_ref().filter(|proxy| {
            self.dest.scheme_str() == Some("http")
                && matches!(proxy.uri().scheme_str(), Some("http" | "https"))
        })
    }

    async fn open(&self, headers: &HeaderMap) -> Result<Connection, Error> {
        let mut input = Input::default();
        let secure = self.dest.scheme_str() == Some("https");
        let mut io = if let Some(proxy) = &self.proxy {
            match proxy.uri().scheme_str() {
                Some("socks5" | "socks5h") => {
                    let mut socks = SocksV5::new(proxy.uri().clone(), self.tcp.clone());
                    if let Some((user, password)) = proxy.raw_auth() {
                        socks = socks.with_auth(user.into(), password.into());
                    }
                    let stream = self.connecting(socks.oneshot(self.dest.clone())).await?;
                    Box::new(stream.into_inner()) as Box<dyn Socket>
                }
                Some("http" | "https") => {
                    let mut io = self.dial(proxy.uri(), Some(&self.proxy_tls)).await?;
                    if secure {
                        let authority = proxy_target(&self.dest)?;
                        let mut request = Vec::new();
                        write!(
                            request,
                            "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n"
                        )
                        .expect("write to Vec");
                        if let Some(agent) = headers.get(http::header::USER_AGENT) {
                            field(&mut request, "user-agent", agent);
                        }
                        if let Some(auth) = proxy.basic_auth() {
                            field(&mut request, "proxy-authorization", auth);
                        }
                        request.extend_from_slice(b"\r\n");
                        http1::write(&mut io, self.clocks.write, &request).await?;
                        let head = input.head(&mut io, self.clocks.read).await?;
                        if !head.status.is_success() || !input.is_empty() {
                            return Err(Error::Connect);
                        }
                    }
                    io
                }
                _ => return Err(Error::Connect),
            }
        } else {
            self.dial(&self.dest, None).await?
        };
        if secure {
            io = self.secure(&self.tls, &self.dest, io).await?;
        }
        Ok(Connection { io, input })
    }

    async fn dial(&self, dest: &Uri, tls: Option<&TlsConnector>) -> Result<Box<dyn Socket>, Error> {
        let tcp = self
            .connecting(self.tcp.clone().oneshot(dest.clone()))
            .await?;
        let io = Box::new(tcp.into_inner());
        if let Some(tls) = tls.filter(|_| dest.scheme_str() == Some("https")) {
            self.secure(tls, dest, io).await
        } else {
            Ok(io)
        }
    }

    async fn secure(
        &self,
        tls: &TlsConnector,
        dest: &Uri,
        io: Box<dyn Socket>,
    ) -> Result<Box<dyn Socket>, Error> {
        let host = dest.host().ok_or(Error::Connect)?;
        let name = ServerName::try_from(
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
        )
        .map_err(|_| Error::Connect)?;
        let stream = self.connecting(tls.connect(name, io)).await?;
        Ok(Box::new(stream))
    }

    async fn connecting<T, E>(
        &self,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Result<T, Error> {
        timeout(self.clocks.connect, operation)
            .await
            .map_err(|_| Error::Timeout("HTTP connect"))?
            .map_err(|_| Error::Connect)
    }
}

impl Socket for Box<dyn Socket> {
    fn tcp(&self) -> &TcpStream {
        (**self).tcp()
    }
}

fn proxy_target(dest: &Uri) -> Result<String, Error> {
    Ok(format!(
        "{}:{}",
        dest.host().ok_or(Error::Connect)?,
        dest.port_u16().unwrap_or(443)
    ))
}

fn field(request: &mut Vec<u8>, name: &str, value: &HeaderValue) {
    request.extend_from_slice(name.as_bytes());
    request.extend_from_slice(b": ");
    request.extend_from_slice(value.as_bytes());
    request.extend_from_slice(b"\r\n");
}

pub(super) struct Client {
    connector: Connector,
    pool: Pool,
}

impl Client {
    pub(super) fn new(endpoint: &Url, max: u64, clocks: Clocks) -> Result<Self, Error> {
        Ok(Self {
            connector: Connector::new(endpoint, clocks)?,
            pool: Pool::new(max),
        })
    }

    pub(super) async fn post(
        &self,
        headers: &HeaderMap,
        body: &Bytes,
    ) -> Result<Response<'_>, Error> {
        let clocks = self.connector.clocks;
        let mut lease = timeout(clocks.pool, self.pool.acquire())
            .await
            .map_err(|_| Error::Timeout("HTTP pool"))?;
        let mut conn = match lease.connection.take() {
            Some(conn) => conn,
            None => self
                .connector
                .open(headers)
                .await
                .map_err(|error| Error::Setup(Box::new(error)))?,
        };
        let proxy = self.connector.forward_proxy();
        let uri = &self.connector.dest;
        let path = uri.path_and_query().map_or("/", |path| path.as_str());
        let host = uri.authority().ok_or(Error::Connect)?;
        let mut request = Vec::new();
        if proxy.is_some() {
            write!(request, "POST {uri} HTTP/1.1\r\n").expect("write to Vec");
        } else {
            write!(request, "POST {path} HTTP/1.1\r\n").expect("write to Vec");
        }
        write!(
            request,
            "host: {host}\r\naccept: */*\r\naccept-encoding: gzip\r\ncontent-length: {}\r\n",
            body.len()
        )
        .expect("write to Vec");
        for (name, value) in headers {
            field(&mut request, name.as_str(), value);
        }
        if let Some(auth) = proxy.and_then(Intercept::basic_auth) {
            field(&mut request, "proxy-authorization", auth);
        }
        request.extend_from_slice(b"\r\n");
        let upload = async {
            http1::write(&mut conn.io, clocks.write, &request).await?;
            http1::write(&mut conn.io, clocks.write, body).await
        };
        let sent = match upload.await {
            Ok(()) => true,
            Err(Error::Io(_)) => false, // HTTPcore still attempts to read after an actual write failure.
            Err(error) => return Err(error),
        };
        let head = conn.input.head(&mut conn.io, clocks.read).await?;
        let mut framing = head.body();
        let has_body = !matches!(framing, http1::Body::Length(0));
        let keep = sent && head.keep_alive && !matches!(framing, http1::Body::Close);
        // A decoder may read ahead to the wire EOF while its consumer still owns the response.
        let (finished, reusable) = oneshot::channel();
        let wire = async_stream::try_stream! {
            while let Some(bytes) = conn.input.data(&mut conn.io, clocks.read, &mut framing).await? {
                yield bytes;
            }
            if keep {
                let _ = finished.send(conn);
            } else {
                drop(conn);
            }
        };
        let body: BodyStream<'_> = if head.gzip && has_body {
            let reader = StreamReader::new(wire.map(|chunk| chunk.map_err(io::Error::other)));
            let mut gzip = GzipDecoder::new(reader);
            gzip.multiple_members(true);
            Box::pin(ReaderStream::new(gzip).map(|chunk| chunk.map_err(decode_error)))
        } else {
            Box::pin(wire)
        };
        Ok(Response {
            head,
            body,
            reusable: Some((reusable, lease)),
        })
    }
}

fn decode_error(error: io::Error) -> Error {
    if error.get_ref().is_some_and(|source| source.is::<Error>()) {
        return *error
            .into_inner()
            .expect("wrapped HTTP error")
            .downcast::<Error>()
            .expect("HTTP error");
    }
    Error::Io(error)
}

type BodyStream<'a> = Pin<Box<dyn Stream<Item = Result<Bytes, Error>> + Send + 'a>>;

pub(super) struct Response<'a> {
    pub(super) head: Head,
    body: BodyStream<'a>,
    reusable: Option<(oneshot::Receiver<Connection>, Lease<'a>)>,
}

impl Response<'_> {
    pub(super) async fn chunk(&mut self) -> Result<Option<Bytes>, Error> {
        let chunk = self.body.next().await.transpose()?;
        if chunk.is_none()
            && let Some((mut socket, mut lease)) = self.reusable.take()
        {
            lease.connection = socket.try_recv().ok();
        }
        Ok(chunk)
    }

    pub(super) async fn bytes(mut self) -> Result<Bytes, Error> {
        let Some(first) = self.chunk().await? else {
            return Ok(Bytes::new());
        };
        let Some(second) = self.chunk().await? else {
            return Ok(first);
        };
        let mut bytes = BytesMut::from(first.as_ref());
        bytes.extend_from_slice(&second);
        while let Some(chunk) = self.chunk().await? {
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes.freeze())
    }
}

struct Pool {
    max: u64,
    keepalive: u64,
    entries: Mutex<Vec<Entry>>,
    first_waiter: AsyncMutex<()>,
    released: Notify,
}

struct Entry {
    id: Arc<()>,
    idle: Option<(Connection, Instant)>,
}

impl Pool {
    fn new(max: u64) -> Self {
        Self {
            max,
            keepalive: max.min(20),
            entries: Mutex::new(Vec::new()),
            first_waiter: AsyncMutex::new(()),
            released: Notify::new(),
        }
    }

    fn sweep(&self, entries: &mut Vec<Entry>) {
        let now = Instant::now();
        // HTTPcore counts all physical connections when deciding which idle sockets to evict.
        let mut physical = entries.len() as u64;
        entries.retain(|entry| {
            if let Some((connection, expires)) = &entry.idle
                && (physical > self.keepalive || now > *expires || !connection.reusable())
            {
                physical -= 1;
                return false;
            }
            true
        });
    }

    async fn acquire(&self) -> Lease<'_> {
        // The FIFO mutex spans only admission. Response completion uses the pool state directly.
        let _head = self.first_waiter.lock().await;
        loop {
            if let Some(lease) = self.take() {
                return lease;
            }
            self.released.notified().await;
        }
    }

    fn take(&self) -> Option<Lease<'_>> {
        let mut entries = self.entries.lock().expect("HTTP pool state");
        self.sweep(&mut entries);
        let (id, connection) =
            if let Some(entry) = entries.iter_mut().find(|entry| entry.idle.is_some()) {
                (entry.id.clone(), entry.idle.take().map(|(conn, _)| conn))
            } else {
                if entries.len() as u64 >= self.max {
                    return None;
                }
                let id = Arc::new(());
                entries.push(Entry {
                    id: id.clone(),
                    idle: None,
                });
                (id, None)
            };
        Some(Lease {
            pool: self,
            id,
            connection,
        })
    }
}

struct Lease<'a> {
    pool: &'a Pool,
    id: Arc<()>,
    connection: Option<Connection>,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut entries = self.pool.entries.lock().expect("HTTP pool state");
        let index = entries
            .iter()
            .position(|entry| Arc::ptr_eq(&entry.id, &self.id))
            .expect("reserved HTTP connection");
        if let Some(conn) = self.connection.take() {
            entries[index].idle = Some((conn, Instant::now() + KEEP_ALIVE));
        } else {
            entries.remove(index);
        }
        self.pool.sweep(&mut entries);
        self.pool.released.notify_one();
    }
}

#[cfg(test)]
mod tests;
