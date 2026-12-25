use std::{
    collections::VecDeque,
    io::{self, Write as _},
    mem::MaybeUninit,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use http::HeaderMap;
use socket2::SockRef;
use tokio::{
    sync::oneshot,
    time::{Instant, timeout},
};
use tokio_util::task::TaskTracker;
use url::Url;

use crate::platform::blocking;

use super::{
    connector::{Connector, Socket, field},
    encoding::Decoder,
    http1::{self, Head, Input},
};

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
    #[error("{0}")]
    Incomplete(&'static str),
    #[error("invalid upstream content encoding")]
    Decode(#[source] io::Error),
    #[error("upstream content decoding task failed")]
    DecodeWorker(#[source] io::Error),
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

pub(super) struct Connection {
    pub(super) io: Box<dyn Socket>,
    pub(super) input: Input,
}

impl Connection {
    fn reusable(&self) -> bool {
        self.input.is_empty()
            && SockRef::from(self.io.tcp())
                .peek(&mut [MaybeUninit::uninit()])
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
    }
}

pub(super) struct Client {
    connector: Connector,
    pool: Pool,
    pub(super) proxy_secrets: Vec<String>,
}

impl Client {
    pub(super) fn new(endpoint: &Url, max: Option<u64>, clocks: Clocks) -> Result<Self, Error> {
        let connector = Connector::new(endpoint, clocks)?;
        let proxy_secrets = connector.proxy_secrets();
        Ok(Self {
            connector,
            pool: Pool::new(max),
            proxy_secrets,
        })
    }

    pub(super) async fn post(
        &self,
        headers: &HeaderMap,
        body: &Bytes,
        tracker: &TaskTracker,
    ) -> Result<Response<'_>, Error> {
        let clocks = self.connector.clocks;
        let mut lease = timeout(clocks.pool, self.pool.acquire())
            .await
            .map_err(|_| Error::Timeout("HTTP pool"))?;
        let mut conn = match lease.connection.take() {
            Some(conn) => conn,
            None => self
                .connector
                .open(headers, tracker)
                .await
                .map_err(|error| Error::Setup(Box::new(error)))?,
        };
        let proxy = self.connector.forward_proxy();
        let uri = &self.connector.endpoint;
        let path = &uri[url::Position::BeforePath..];
        let host = &uri[url::Position::BeforeHost..url::Position::AfterPort];
        let mut request = Vec::new();
        if proxy.is_some() {
            write!(request, "POST {uri} HTTP/1.1\r\n").expect("write to Vec");
        } else {
            write!(request, "POST {path} HTTP/1.1\r\n").expect("write to Vec");
        }
        write!(
            request,
            "host: {host}\r\naccept: */*\r\naccept-encoding: gzip, deflate\r\ncontent-length: {}\r\n",
            body.len()
        )
        .expect("write to Vec");
        for (name, value) in headers {
            field(&mut request, name.as_str(), value);
        }
        if let Some(auth) = proxy.and_then(|proxy| proxy.basic_auth()) {
            field(&mut request, "proxy-authorization", auth);
        }
        request.extend_from_slice(b"\r\n");
        let sent = http1::upload(&mut conn.io, clocks.write, &request, body).await?;
        let head = conn.input.head(&mut conn.io, clocks.read).await?;
        let mut framing = head.body();
        let keep = sent && head.keep_alive && !matches!(framing, http1::Body::Close);
        // A decoder may read ahead to the wire EOF while its consumer still owns the response.
        let (finished, reusable) = oneshot::channel();
        let mut decoders: Vec<_> = head
            .codings
            .iter()
            .rev()
            .copied()
            .map(Decoder::new)
            .collect();
        let tracker = tracker.clone();
        let body = Box::pin(async_stream::try_stream! {
            let mut worker = blocking::Worker::default();
            loop {
                let bytes = conn.input.data(&mut conn.io, clocks.read, &mut framing).await?;
                let eof = bytes.is_none();
                let mut bytes = bytes.unwrap_or_default();
                if !decoders.is_empty() {
                    (decoders, bytes) = blocking::reuse(&mut worker, tracker.token(), move || {
                        for decoder in &mut decoders {
                            bytes = decoder.decode(bytes, eof)?;
                        }
                        Ok::<_, Error>((decoders, bytes))
                    }, None).await.map_err(Error::DecodeWorker)??;
                }
                if !bytes.is_empty() {
                    yield bytes;
                }
                if eof {
                    break;
                }
            }
            if keep {
                let _ = finished.send(conn);
            } else {
                drop(conn);
            }
        });
        Ok(Response {
            head,
            body,
            reusable: Some((reusable, lease)),
        })
    }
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
    max: Option<u64>,
    keepalive: u64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    entries: Vec<Entry>,
    waiting: VecDeque<(Arc<()>, oneshot::Sender<()>)>,
}

struct Entry {
    id: Arc<()>,
    slot: Slot,
}

type Idle = (Connection, Instant);

enum Slot {
    Active,
    Idle(Idle),
    Granted {
        request: Arc<()>,
        idle: Option<Idle>,
    },
}

impl Pool {
    fn new(max: Option<u64>) -> Self {
        Self {
            max,
            keepalive: max.map_or(20, |count| count.min(20)),
            state: Mutex::new(State::default()),
        }
    }

    fn assign(&self, state: &mut State) {
        let now = Instant::now();
        // HTTPcore counts all physical connections when deciding which idle sockets to evict.
        let mut physical = state.entries.len() as u64;
        state.entries.retain(|entry| {
            if let Slot::Idle((connection, expires)) = &entry.slot
                && (physical > self.keepalive || now > *expires || !connection.reusable())
            {
                physical -= 1;
                return false;
            }
            true
        });
        while !state.waiting.is_empty() {
            let index = if let Some(index) = state
                .entries
                .iter()
                .position(|entry| matches!(entry.slot, Slot::Idle(_)))
            {
                index
            } else if self
                .max
                .is_none_or(|max| (state.entries.len() as u64) < max)
            {
                state.entries.push(Entry {
                    id: Arc::new(()),
                    slot: Slot::Active,
                });
                state.entries.len() - 1
            } else {
                break;
            };
            let (request, waiter) = state.waiting.pop_front().expect("queued HTTP request");
            let idle = match std::mem::replace(&mut state.entries[index].slot, Slot::Active) {
                Slot::Idle(idle) => Some(idle),
                _ => None,
            };
            state.entries[index].slot = Slot::Granted { request, idle };
            let _ = waiter.send(());
        }
    }

    async fn acquire(&self) -> Lease<'_> {
        let request = Arc::new(());
        let (sender, receiver) = oneshot::channel();
        let mut queued = Waiting {
            pool: self,
            request: Some(request.clone()),
        };
        {
            let mut state = self.state.lock().expect("HTTP pool state");
            state.waiting.push_back((request, sender));
            self.assign(&mut state);
        }
        receiver.await.expect("assigned HTTP pool request");
        queued.take()
    }
}

struct Waiting<'a> {
    pool: &'a Pool,
    request: Option<Arc<()>>,
}

impl<'a> Waiting<'a> {
    fn take(&mut self) -> Lease<'a> {
        let request = self.request.take().expect("queued HTTP request");
        let mut state = self.pool.state.lock().expect("HTTP pool state");
        let entry = state
            .entries
            .iter_mut()
            .find(|entry| granted(entry, &request))
            .expect("granted HTTP request");
        let Slot::Granted { idle, .. } = std::mem::replace(&mut entry.slot, Slot::Active) else {
            unreachable!("selected grant")
        };
        Lease {
            id: entry.id.clone(),
            pool: self.pool,
            connection: idle.map(|(connection, _)| connection),
        }
    }
}

fn granted(entry: &Entry, request: &Arc<()>) -> bool {
    matches!(&entry.slot, Slot::Granted { request: assigned, .. } if Arc::ptr_eq(assigned, request))
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let Some(request) = self.request.take() else {
            return;
        };
        let mut state = self.pool.state.lock().expect("HTTP pool state");
        state
            .waiting
            .retain(|(queued, _)| !Arc::ptr_eq(queued, &request));
        if let Some(index) = state
            .entries
            .iter()
            .position(|entry| granted(entry, &request))
        {
            let slot = std::mem::replace(&mut state.entries[index].slot, Slot::Active);
            if let Slot::Granted {
                idle: Some(idle), ..
            } = slot
            {
                state.entries[index].slot = Slot::Idle(idle);
            } else {
                state.entries.remove(index);
            }
        }
        self.pool.assign(&mut state);
    }
}

struct Lease<'a> {
    pool: &'a Pool,
    id: Arc<()>,
    connection: Option<Connection>,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut state = self.pool.state.lock().expect("HTTP pool state");
        let index = state
            .entries
            .iter()
            .position(|entry| Arc::ptr_eq(&entry.id, &self.id))
            .expect("reserved HTTP connection");
        if let Some(conn) = self.connection.take() {
            state.entries[index].slot = Slot::Idle((conn, Instant::now() + KEEP_ALIVE));
        } else {
            state.entries.remove(index);
        }
        self.pool.assign(&mut state);
    }
}

#[cfg(test)]
mod tests;
