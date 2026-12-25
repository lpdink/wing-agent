#[cfg(test)]
use std::sync::Mutex;

use std::{future::poll_fn, pin::Pin, sync::Arc, time::Duration};

use futures_util::{
    FutureExt, SinkExt, Stream, StreamExt,
    stream::{FuturesUnordered, SplitSink, SplitStream},
};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::{
    sync::{Notify, mpsc, oneshot},
    time::{Instant, sleep_until, timeout, timeout_at},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Error as WsError, Message, Utf8Bytes,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};
use tokio_util::task::TaskTracker;

use crate::{
    boundary::{
        CancellationToken, Document, ErrorKind, GatewayError, Result,
        event::{PublicationTurn, SocketEvent},
        message::{InboundMessage, RequestContext},
        tools::ToolHostWriter,
    },
    platform::blocking::{self, Worker},
    services::ops::{ErrorSignal, Metrics},
};

use super::{
    Transport,
    ingress::InputError,
    io::{GuardedIo, QueuedRead, WriteGate},
    queue::{EventWrite, PendingCount, Receipt, ToolWrite, Write, disconnected},
    registry::{
        Channels, Client, Close, Feed, Lease, PEER_CLOSE, Registry, SEND_FAILED, SHUTDOWN,
        Subscription, WRITE_FAILED, WRITE_TIMEOUT,
    },
    wire::{
        Frames, HARD_FRAME_BYTES, Inbound, Payload, coded_error_frame, decode, direct_frame,
        encode, error_frame,
    },
};

type Socket = WebSocketStream<GuardedIo<TokioIo<hyper::upgrade::Upgraded>>>;
type InboundFrame = (Utf8Bytes, PendingCount, QueuedRead);
const RECYCLE_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const PROGRESS_BURST_IDLE: Duration = Duration::from_millis(150);
const PROGRESS_BURST_BYTES: usize = 64 * 1024;
const PROGRESS_MAX_FRAME_BYTES: usize = 16 * 1024;
const PEER_MESSAGE: Close = Close::new(1002, "invalid WebSocket message");
const INPUT_LIMIT: Close = Close::new(1009, "WebSocket input exceeds transport limits");
const SUBSCRIPTION_FAILED: Close = Close::new(1011, "session subscription ended");
const KEEPALIVE_FAILED: Close = Close::new(1011, "keepalive ping timeout");

#[cfg(test)]
#[derive(Default)]
pub(super) struct TestHooks {
    pub(super) before_cpu_start: TestHook,
    pub(super) before_event_encoding: TestHook,
    pub(super) before_tool_write: TestHook,
    pub(super) read_flow: Mutex<Option<oneshot::Sender<Arc<super::io::ReadFlow>>>>,
}

#[cfg(test)]
type TestHook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

#[cfg(test)]
fn run_hook(hook: &TestHook) {
    let action = hook.lock().unwrap().take();
    if let Some(action) = action {
        action();
    }
}

#[derive(Clone, Copy)]
struct Cpu<'a> {
    registry: &'a Registry,
    upgrades: &'a TaskTracker,
}

impl Cpu<'_> {
    async fn run<T: Send + 'static>(self, job: impl FnOnce() -> T + Send + 'static) -> Result<T> {
        self.run_on(None, job).await
    }

    async fn run_on<T: Send + 'static>(
        self,
        worker: Option<&mut Worker>,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        let tokens = (self.registry.cpu_job(), self.upgrades.token());
        #[cfg(test)]
        let before_start = self
            .registry
            .connection_hooks
            .before_cpu_start
            .lock()
            .unwrap()
            .take();
        #[cfg(not(test))]
        let before_start = None;
        let result = if let Some(worker) = worker {
            blocking::reuse(worker, tokens, job, before_start).await
        } else {
            #[cfg(not(test))]
            let work = blocking::spawn(tokens, job);
            #[cfg(test)]
            let work = blocking::spawn_paused(tokens, job, before_start);
            work.await
        };
        result.map_err(|error| GatewayError {
            kind: ErrorKind::Internal,
            detail: error.to_string(),
            source: Some(error.into()),
        })
    }

    async fn event(
        self,
        payload: Payload,
        limit: usize,
        cancel: &CancellationToken,
        worker: Option<&mut Worker>,
    ) -> Result<(Arc<Frames>, Option<String>)> {
        #[cfg(test)]
        let before_encode = self
            .registry
            .connection_hooks
            .before_event_encoding
            .lock()
            .unwrap()
            .take();
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(cancelled()),
            prepared = self.run_on(worker, move || {
                #[cfg(test)]
                if let Some(before_encode) = before_encode { before_encode(); }
                let delivery = payload.delivery_id().map(str::to_owned);
                encode(&payload, limit).map(|texts| (Frames::new(texts), delivery))
            }) => prepared?,
        }
    }
}

pub(super) async fn run(
    socket: Socket,
    state: Arc<Transport>,
    mut lease: Lease,
    channels: Channels,
    stop: CancellationToken,
    (cpu, gate): (TaskTracker, Arc<WriteGate>),
) {
    let client = lease.client.clone();
    let client = client.as_ref();
    let (mut sink, mut stream) = socket.split();
    let mut hello = Document::from_iter([
        ("type".into(), "connected".into()),
        ("client_id".into(), client.key.client_id.clone().into()),
    ]);
    if let Some(token) = &client.list_token {
        hello.insert("session_list_watch".into(), 1.into());
        hello.insert("session_list_token".into(), token.clone().into());
    }
    if client.hello(hello).is_err() {
        close_socket(&mut sink, client.close_reason(), None).await;
        return;
    }
    if client.declared
        && let Some(hosts) = &state.dependencies.tool_hosts
    {
        let writer: Arc<dyn ToolHostWriter> = lease.client.clone();
        if let Err(error) = hosts.attach(&client.key.client_id, writer) {
            tracing::warn!(kind = ?error.kind, "WebSocket tool host attachment failed");
            close_socket(
                &mut sink,
                Close::new(1011, "tool host attachment unavailable"),
                None,
            )
            .await;
            return;
        }
        let receives_events = if client.list_token.is_some() {
            "True"
        } else {
            "False"
        };
        tracing::info!(
            "attached tool host '{}' (receives_events={receives_events})",
            client.key.client_id.escape_debug()
        );
        lease.hosts = Some(hosts.clone());
    }
    #[cfg(test)]
    if let Some(flow) = state
        .registry
        .connection_hooks
        .read_flow
        .lock()
        .unwrap()
        .take()
    {
        let _ = flow.send(gate.read_flow.clone());
    }
    client.activate();

    let cpu = Cpu {
        registry: &state.registry,
        upgrades: &cpu,
    };
    let (incoming, requests) = mpsc::unbounded_channel();
    let control = Notify::new();
    let attached = lease.hosts.is_some();
    let shutdown = async {
        tokio::select! {
            () = client.closed.cancelled() => {},
            () = stop.cancelled() => client.stop(SHUTDOWN),
        }
        lease.detach();
    };
    let keepalive = async {
        tokio::select! {
            biased;
            () = client.closed.cancelled() => {},
            () = gate.heartbeat.run(state.limits.ping_interval, state.limits.ping_timeout) => client.stop(KEEPALIVE_FAILED),
        }
    };
    let (close_sent, await_close) = oneshot::channel();
    let receive = async {
        reader(
            &mut stream,
            client,
            &state.registry.input_bytes,
            incoming,
            &control,
            &gate,
            state.metrics.as_deref(),
        )
        .await;
        if matches!(await_close.await, Ok(true)) {
            gate.read_flow.resume_for_close();
            let echo = async {
                while let Some(Ok(frame)) = gate.read(stream.next()).await {
                    if matches!(frame, Message::Close(_)) {
                        break;
                    }
                }
            };
            tokio::select! {
                () = stop.cancelled() => {},
                _ = timeout(CLOSE_HANDSHAKE_TIMEOUT, echo) => {},
            }
        }
    };
    let send = async {
        let sent = Writer {
            sink,
            client,
            state: &state,
            control: &control,
            cpu,
            gate: &gate,
            clean: true,
            recycle_deadline: None,
        }
        .run(channels.writes, channels.tools)
        .await;
        let _ = close_sent.send(sent);
    };
    tokio::join!(
        shutdown,
        keepalive,
        receive,
        send,
        application(requests, client, &state, attached, cpu),
        subscriptions(client, channels.streams, cpu),
    );
    let close = client.close_reason();
    tracing::debug!(client_id = %client.key.client_id, code = close.code, reason = close.reason, "WebSocket closed");
}

async fn reader(
    stream: &mut SplitStream<Socket>,
    client: &Client,
    input_bytes: &Arc<std::sync::atomic::AtomicUsize>,
    incoming: mpsc::UnboundedSender<InboundFrame>,
    control: &Notify,
    gate: &WriteGate,
    metrics: Option<&Metrics>,
) {
    loop {
        let frame = tokio::select! {
            biased;
            () = client.closed.cancelled() => return,
            frame = gate.read(stream.next()) => frame,
        };
        let close = match frame {
            Some(Ok(Message::Text(text))) => {
                let charge = PendingCount::add(input_bytes, text.len());
                if incoming
                    .send((text, charge, gate.read_flow.pause()))
                    .is_err()
                {
                    return;
                }
                continue;
            }
            Some(Ok(Message::Ping(_))) => {
                control.notify_one();
                continue;
            }
            Some(Ok(Message::Pong(payload))) => {
                gate.progress.pong(&payload);
                gate.heartbeat.pong(&payload);
                continue;
            }
            Some(Ok(Message::Close(_)))
            | Some(Err(WsError::ConnectionClosed | WsError::AlreadyClosed))
            | None => PEER_CLOSE,
            Some(Ok(Message::Binary(_))) => Close::new(1003, "WebSocket text required"),
            Some(Err(WsError::Io(error))) => match error
                .get_ref()
                .and_then(|source| source.downcast_ref::<InputError>())
            {
                Some(InputError::Size) => oversized(metrics),
                Some(InputError::Protocol) => PEER_MESSAGE,
                Some(InputError::Worker(cause)) => {
                    tracing::warn!(%cause, "WebSocket decompression failed");
                    Close::new(1011, "WebSocket input processing failed")
                }
                None => PEER_CLOSE,
            },
            Some(Err(WsError::Capacity(_))) => oversized(metrics),
            Some(Err(WsError::Utf8(_))) => Close::new(1007, "invalid UTF-8"),
            _ => PEER_MESSAGE,
        };
        client.stop(close);
        return;
    }
}

fn oversized(metrics: Option<&Metrics>) -> Close {
    if let Some(metrics) = metrics {
        metrics.error(ErrorSignal::OversizedWsFrame);
    }
    INPUT_LIMIT
}

async fn close_socket(
    sink: &mut SplitSink<Socket, Message>,
    close: Close,
    deadline: Option<Instant>,
) -> bool {
    if close.code == 1006 {
        return false;
    }
    let send = async {
        if close.code == PEER_CLOSE.code {
            // Tungstenite queued the peer's close response during the read.
            sink.flush().await
        } else {
            sink.send(Message::Close(Some(CloseFrame {
                code: CloseCode::from(close.code),
                reason: close.reason.into(),
            })))
            .await
        }
    };
    if close.recycling() {
        let deadline = deadline.unwrap_or_else(|| Instant::now() + RECYCLE_TIMEOUT);
        matches!(timeout_at(deadline, send).await, Ok(Ok(())))
    } else {
        let _ = send.await;
        false
    }
}

struct Writer<'a> {
    sink: SplitSink<Socket, Message>,
    client: &'a Client,
    state: &'a Transport,
    control: &'a Notify,
    cpu: Cpu<'a>,
    gate: &'a WriteGate,
    clean: bool,
    recycle_deadline: Option<Instant>,
}

impl Writer<'_> {
    async fn run(
        mut self,
        mut outgoing: mpsc::UnboundedReceiver<Write>,
        mut tools: mpsc::UnboundedReceiver<ToolWrite>,
    ) -> bool {
        let mut initial = Vec::<EventWrite>::new().into_iter();
        let mut draining = false;
        let mut last_write = Instant::now();
        let mut burst_bytes = 0usize;
        loop {
            let entry = if draining {
                // A fenced write still needs its FIFO prefix after admissions stop.
                if !self.client.draining_deliveries() {
                    break;
                }
                initial
                    .next()
                    .map(Write::Event)
                    .or_else(|| outgoing.try_recv().ok())
            } else {
                tokio::select! {
                    biased;
                    () = self.client.closed.cancelled() => {
                        if self.client.draining_deliveries() {
                            draining = true;
                            tools.close();
                            while let Ok(pending) = tools.try_recv() { drop(pending); }
                            continue;
                        }
                        break;
                    },
                    Some(ping) = self.gate.heartbeat.next_ping() => {
                        if self.ping(ping).await.is_err() { break; }
                        continue;
                    },
                    () = self.control.notified() => {
                        if self.frame(None).await.is_err() { break; }
                        continue;
                    },
                    entry = async {
                        if let Some(event) = initial.next() { Some(Write::Event(event)) }
                        else { outgoing.recv().await }
                    } => entry,
                    Some(call) = tools.recv() => {
                        if self.tool(call).await.is_err() { break; }
                        continue;
                    },
                }
            };
            let Some(entry) = entry else {
                break;
            };
            let (frames, delivery, reply, queued, charge) = match entry {
                Write::Event(event) => (
                    event.frames,
                    event.delivery,
                    event.reply,
                    Some(event.queued),
                    Some(event.charge),
                ),
                Write::Initial(batch) => {
                    initial = batch.into_iter();
                    continue;
                }
                Write::Hello(frames) => (frames, None, None, None, None),
            };
            let metrics = self.state.metrics.as_deref().filter(|_| queued.is_some());
            if let Some(metrics) = metrics
                && frames.first_split()
            {
                metrics.ws_event_chunked();
            }
            let result = self
                .event(&frames.texts, queued.is_some(), metrics, &mut tools)
                .await;
            drop(charge);
            if let Some(reply) = reply {
                let _ = reply.send(());
            }
            let complete = matches!(result, Ok(true));
            if let Some(metrics) = metrics
                && let Some(queued) = queued
                && complete
            {
                metrics.ws_event_delivered(queued.elapsed());
            }
            let now = Instant::now();
            if now.duration_since(last_write) >= PROGRESS_BURST_IDLE {
                burst_bytes = 0;
            }
            if complete {
                last_write = now;
                burst_bytes = burst_bytes.saturating_add(frames.bytes);
            }
            let failed = result.is_err();
            if let Some((delivery, _pending)) = delivery {
                let probe = if complete
                    && !self.client.closed.is_cancelled()
                    && burst_bytes >= PROGRESS_BURST_BYTES
                    && frames.bytes <= PROGRESS_MAX_FRAME_BYTES
                    && !delivery.is_closed()
                {
                    self.gate.progress.probe().filter(|probe| {
                        self.sink
                            .feed(Message::Ping(probe.payload().into()))
                            .now_or_never()
                            .is_some_and(|feed| feed.is_ok())
                    })
                } else {
                    None
                };
                if probe.is_some() {
                    self.control.notify_one();
                }
                let written = match result {
                    Ok(true) => Ok(probe),
                    Ok(false) => Err(GatewayError::new(
                        ErrorKind::Unavailable,
                        "WebSocket event had an oversized frame",
                    )),
                    Err(error) => Err(error),
                };
                let _ = delivery.send(written);
            }
            if failed {
                break;
            }
        }
        drop((initial, outgoing, tools));
        self.clean
            && close_socket(
                &mut self.sink,
                self.client.close_reason(),
                self.recycle_deadline,
            )
            .await
    }

    async fn event(
        &mut self,
        texts: &[Utf8Bytes],
        counted: bool,
        metrics: Option<&Metrics>,
        tools: &mut mpsc::UnboundedReceiver<ToolWrite>,
    ) -> Result<bool> {
        let mut complete = true;
        for (index, frame) in texts.iter().enumerate() {
            if index != 0 {
                tokio::task::yield_now().await;
            }
            if counted && !self.client.closed.is_cancelled() {
                if let Some(Some(ping)) = self.gate.heartbeat.next_ping().now_or_never() {
                    self.ping(ping).await?;
                }
                if self.control.notified().now_or_never().is_some() {
                    self.frame(None).await?;
                }
                if let Ok(call) = tools.try_recv() {
                    self.tool(call).await?;
                }
            }
            let length = frame.len();
            if counted && length > HARD_FRAME_BYTES {
                if let Some(metrics) = metrics {
                    metrics.error(ErrorSignal::OversizedWsFrame);
                }
                tracing::warn!(%length, "Dropping oversized WebSocket output frame");
                complete = false;
                continue;
            }
            self.frame(Some(Message::Text(frame.clone()))).await?;
            if let Some(metrics) = metrics {
                metrics.ws_frame_sent(length as u64);
            }
        }
        Ok(complete)
    }

    async fn ping(&mut self, token: uuid::Uuid) -> Result<()> {
        self.frame(Some(Message::Ping(token.as_bytes().to_vec().into())))
            .await
    }

    async fn frame(&mut self, message: Option<Message>) -> Result<()> {
        let mut started = false;
        let result = {
            let send = async {
                match message {
                    Some(message) => self.sink.send(message).await,
                    None => self.sink.flush().await,
                }
            };
            let mut write = std::pin::pin!(flush_frame(self.state.limits.write_timeout, send));
            tokio::select! {
                biased;
                () = self.client.closed.cancelled() => {
                    if self.client.draining_deliveries() {
                        started = true;
                        write.await
                    } else if started && self.client.close_reason().backlog() {
                        // A started ordinary frame and the Close share the recycle deadline.
                        let deadline = Instant::now() + RECYCLE_TIMEOUT;
                        self.recycle_deadline = Some(deadline);
                        timeout_at(deadline, write).await.unwrap_or_else(|_| Err(timed_out()))
                    } else {
                        Err(disconnected())
                    }
                },
                result = poll_fn(|cx| {
                    started = true;
                    write.as_mut().poll(cx)
                }) => result,
            }
        };
        if let Err(error) = &result {
            tracing::debug!(%error, "WebSocket frame write failed");
            if started {
                // No further frame can safely follow a send that failed mid-frame.
                self.gate.finish(false);
                self.clean = false;
            }
            self.client.stop(write_close(error));
        }
        result
    }

    async fn tool(&mut self, ToolWrite(document, mut receipt): ToolWrite) -> Result<()> {
        if write_tool(
            &mut self.sink,
            self.client,
            document,
            &mut receipt,
            self.cpu,
            self.gate,
        )
        .await
        {
            Ok(())
        } else {
            self.clean = false;
            Err(disconnected())
        }
    }
}

async fn write_tool(
    sink: &mut SplitSink<Socket, Message>,
    client: &Client,
    document: Document,
    receipt: &mut Receipt,
    cpu: Cpu<'_>,
    gate: &WriteGate,
) -> bool {
    let encode = async {
        active(receipt)?;
        cpu.run(move || direct_frame(&document)).await?
    };
    let frame = match during_tool_write(client, receipt, encode).await {
        Ok(frame) => frame,
        Err(error) => {
            receipt.finish(Err(error));
            return true;
        }
    };
    if let Err(error) = active(receipt) {
        receipt.finish(Err(error));
        return true;
    }
    #[cfg(test)]
    run_hook(&cpu.registry.connection_hooks.before_tool_write);
    let mut queued = false;
    let mut socket_failed = false;
    let result = during_tool_write(client, receipt, async {
        if let Err(error) = sink.feed(Message::Text(frame)).await {
            socket_failed = true;
            return Err(socket_error(error));
        }
        queued = true;
        gate.begin(
            receipt.deadline,
            receipt.cancel.clone(),
            client.closed.clone(),
        );
        sink.flush().await.map_err(|error| match error {
            WsError::Io(error) if error.kind() == std::io::ErrorKind::TimedOut => timed_out(),
            WsError::Io(error)
                if error.kind() == std::io::ErrorKind::ConnectionAborted
                    && receipt.cancel.is_cancelled() =>
            {
                cancelled()
            }
            error => socket_error(error),
        })
    })
    .await;
    // Only a queued tool frame can leak through a later flush.
    let usable = result.is_ok() || (!queued && !socket_failed);
    if queued || socket_failed {
        gate.finish(usable);
    }
    if !usable && let Err(error) = &result {
        client.stop(write_close(error));
    }
    receipt.finish(result);
    usable
}

async fn flush_frame(
    timeout_duration: Duration,
    write: impl Future<Output = std::result::Result<(), WsError>>,
) -> Result<()> {
    timeout(timeout_duration, write)
        .await
        .map_err(|_| timed_out())?
        .map_err(socket_error)
}

fn socket_error(error: WsError) -> GatewayError {
    GatewayError {
        kind: ErrorKind::Unavailable,
        detail: "WebSocket socket write failed".into(),
        source: Some(error.into()),
    }
}

fn timed_out() -> GatewayError {
    GatewayError::new(ErrorKind::TimedOut, "WebSocket write deadline elapsed")
}

fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "WebSocket write cancelled")
}

fn active(receipt: &Receipt) -> Result<()> {
    if receipt.cancel.is_cancelled() {
        return Err(cancelled());
    }
    if Instant::now() >= receipt.deadline {
        return Err(timed_out());
    }
    Ok(())
}

fn write_close(error: &GatewayError) -> Close {
    if error.kind == ErrorKind::TimedOut {
        WRITE_TIMEOUT
    } else {
        SEND_FAILED
    }
}

async fn during_tool_write<T>(
    client: &Client,
    receipt: &Receipt,
    write: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        () = client.closed.cancelled() => Err(disconnected()),
        () = receipt.cancel.cancelled() => Err(cancelled()),
        () = sleep_until(receipt.deadline) => Err(timed_out()),
        result = write => result,
    }
}

async fn application(
    mut requests: mpsc::UnboundedReceiver<InboundFrame>,
    client: &Client,
    state: &Transport,
    attached: bool,
    cpu: Cpu<'_>,
) {
    let tool_only = client.list_token.is_none();
    loop {
        let Some((text, _charge, read_pause)) = (tokio::select! {
            biased;
            () = client.closed.cancelled() => return,
            frame = requests.recv() => frame,
        }) else {
            return;
        };
        drop(read_pause);
        let decoded = tokio::select! {
            biased;
            () = client.closed.cancelled() => return,
            result = cpu.run(move || decode(&text, tool_only)) => result,
        };
        if client.closed.is_cancelled() {
            return;
        }
        let reply = match decoded {
            Err(error) => {
                tracing::warn!(%error, "WebSocket decoder task failed");
                client.stop(WRITE_FAILED);
                return;
            }
            Ok(Inbound::RuntimeLimit(reason)) => {
                if let Some(metrics) = &state.metrics {
                    metrics.error(ErrorSignal::InvalidWsFrame);
                }
                client.stop(Close::new(1006, reason));
                return;
            }
            Ok(Inbound::Malformed) => {
                if let Some(metrics) = &state.metrics {
                    metrics.error(ErrorSignal::InvalidWsFrame);
                }
                tracing::warn!(client_id = %client.key.client_id, "Invalid WebSocket JSON");
                continue;
            }
            Ok(Inbound::Invalid(message)) => {
                if let Some(metrics) = &state.metrics {
                    metrics.error(ErrorSignal::InvalidWsFrame);
                }
                Some(error_frame(None, 500, message))
            }
            Ok(Inbound::ToolOnly) => Some(error_frame(
                None,
                500,
                "tool_runtime role cannot send user messages".into(),
            )),
            Ok(Inbound::ToolResult(result)) => match &state.dependencies.tool_hosts {
                Some(hosts) if attached => match hosts.complete(&client.key.client_id, result) {
                    Ok(()) => None,
                    Err(error)
                        if matches!(
                            error.kind,
                            ErrorKind::Forbidden
                                | ErrorKind::NotFound
                                | ErrorKind::TimedOut
                                | ErrorKind::Cancelled
                        ) =>
                    {
                        tracing::debug!(kind = ?error.kind, "Ignored unmatched WebSocket tool result");
                        None
                    }
                    Err(error) => Some(domain_error(None, error)),
                },
                None if client.declared => {
                    Some(error_frame(None, 503, "tool hosts unavailable".into()))
                }
                _ => None,
            },
            Ok(Inbound::Request {
                request,
                valid_content,
            }) => post(client, state, request, valid_content).await,
        };
        if let Some(reply) = reply {
            let (frames, delivery) = match cpu
                .event(reply, client.frame_bytes(), &client.closed, None)
                .await
            {
                Ok(prepared) => prepared,
                Err(error) => {
                    if !client.closed.is_cancelled() {
                        tracing::warn!(%error, "WebSocket request reply encoding failed");
                        client.stop(WRITE_FAILED);
                    }
                    return;
                }
            };
            let Ok(settled) = client.reply(frames, delivery.as_deref()) else {
                return;
            };
            tokio::select! {
                biased;
                () = client.closed.cancelled() => return,
                _ = settled => {},
            }
        }
    }
}

async fn post(
    client: &Client,
    state: &Transport,
    request: super::wire::ClientRequest,
    valid_content: bool,
) -> Option<Payload> {
    if !(1..=64).contains(&request.request_id.len())
        || !request
            .request_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        if let Some(metrics) = &state.metrics {
            metrics.error(ErrorSignal::InvalidWsFrame);
        }
        return Some(error_frame(
            None,
            400,
            "request_id must be 1–64 ASCII letters, digits, underscores or hyphens".into(),
        ));
    }
    let context = RequestContext {
        session_id: request.session_id,
        request_id: request.request_id,
        client_id: Some(client.key.client_id.clone()),
    };
    if !valid_content {
        return Some(error_frame(
            Some(&context),
            400,
            "message content contains invalid Unicode".into(),
        ));
    }
    let Some(sessions) = &state.dependencies.sessions else {
        return Some(error_frame(
            Some(&context),
            503,
            "session service unavailable".into(),
        ));
    };
    let inbound = InboundMessage {
        context: context.clone(),
        content: request.content,
        media: request.media.unwrap_or_default(),
        tool_call_id: request.tool_call_id,
        origin_session_id: request.origin_session_id,
        sender: None,
    };
    let cancel = client.closed.child_token();
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        reply = sessions.post(inbound, &cancel) => reply.err().map(|error| domain_error(Some(&context), error)),
    }
}

fn domain_error(context: Option<&RequestContext>, error: GatewayError) -> Payload {
    let status = match error.kind {
        ErrorKind::InvalidInput => 400,
        ErrorKind::Conflict => 409,
        _ => 500,
    };
    let code = error.code().filter(|_| status == 400);
    let detail = if matches!(
        error.kind,
        ErrorKind::Internal
            | ErrorKind::WriteUncertain
            | ErrorKind::HistoryChanged
            | ErrorKind::HistoryShrank
            | ErrorKind::HistoryTooLarge
    ) {
        "Internal Server Error".into()
    } else {
        error.detail
    };
    coded_error_frame(context, status, detail, code)
}

async fn subscriptions(
    client: &Client,
    mut jobs: mpsc::UnboundedReceiver<Subscription>,
    cpu: Cpu<'_>,
) {
    let ordered = tokio::sync::Mutex::new(());
    let mut active = FuturesUnordered::new();
    loop {
        tokio::select! {
            biased;
            () = client.closed.cancelled() => return,
            _ = active.next(), if !active.is_empty() => {},
            Some(job) = jobs.recv() => active.push(forward_subscription(client, job, cpu, &ordered)),
        }
    }
}

async fn forward_subscription(
    client: &Client,
    mut job: Subscription,
    cpu: Cpu<'_>,
    ordered: &tokio::sync::Mutex<()>,
) {
    let session = match &mut job.feed {
        Feed::Session {
            session_id,
            generation,
            ..
        } => Some((session_id.clone(), *generation)),
        Feed::List { .. } => None,
    };
    let cancel = &job.cancel;
    if let Feed::Session { initial, .. } = &mut job.feed {
        let start = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            start = initial => start.ok(),
        };
        if let Some((turn, batch)) = start
            && wait_for_turn(cancel, turn.as_ref()).await
            && batch.is_none_or(|batch| client.admit(cancel, batch).is_ok())
        {
            drop(turn);
            drive_subscription(client, job, cpu, ordered).await;
        }
    } else {
        drive_subscription(client, job, cpu, ordered).await;
    }
    if let Some((session_id, generation)) = session {
        client.retire_session(&session_id, generation);
    }
}

async fn wait_for_turn(cancel: &CancellationToken, turn: Option<&PublicationTurn>) -> bool {
    match turn {
        Some(turn) => tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            () = turn.ready() => true,
        },
        None => !cancel.is_cancelled(),
    }
}

async fn drive_subscription(
    client: &Client,
    mut job: Subscription,
    cpu: Cpu<'_>,
    ordered: &tokio::sync::Mutex<()>,
) {
    let cancel = &job.cancel;
    let mut worker = Worker::default();
    loop {
        let result = match &mut job.feed {
            Feed::Session {
                session_id, events, ..
            } => {
                let next = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    next = next_feed(events, &mut worker) => next,
                };
                match next {
                    Some(Ok(SocketEvent { event, .. })) if event.kind == "llm_call_finished" => {
                        continue;
                    }
                    Some(Ok(SocketEvent {
                        admitted: Some(admit),
                        turn,
                        ..
                    })) => {
                        worker = Worker::default();
                        if !wait_for_turn(cancel, turn.as_ref()).await {
                            return;
                        }
                        admit()
                    }
                    Some(Ok(SocketEvent {
                        mut event, turn, ..
                    })) => {
                        if event.session_id.as_ref().is_some_and(|id| id != session_id) {
                            client.fail_subscription(cancel, SUBSCRIPTION_FAILED);
                            return;
                        }
                        if event.session_id.is_none() {
                            event.session_id = Some(session_id.clone());
                        }
                        if let Some(turn) = turn {
                            forward_ordered(
                                client,
                                cancel,
                                Payload::Event(event),
                                cpu,
                                &mut worker,
                                turn,
                            )
                            .await
                        } else {
                            forward(
                                client,
                                cancel,
                                Payload::Event(event),
                                cpu,
                                ordered,
                                &mut worker,
                            )
                            .await
                        }
                    }
                    Some(Err(error)) => {
                        tracing::warn!(kind = ?error.kind, %session_id, "WebSocket subscription failed");
                        client.fail_subscription(cancel, SUBSCRIPTION_FAILED);
                        return;
                    }
                    None => return,
                }
            }
            Feed::List {
                generation,
                seq,
                frames,
            } => {
                let Some(next_seq) = seq.checked_add(1) else {
                    client.fail_subscription(cancel, SUBSCRIPTION_FAILED);
                    return;
                };
                let next = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    next = next_feed(frames, &mut worker) => next,
                };
                match next {
                    Some(Ok(frame))
                        if list_kind(&frame, *generation, next_seq)
                            == Some("session_list_changed") =>
                    {
                        let result = forward(
                            client,
                            cancel,
                            Payload::Document(frame),
                            cpu,
                            ordered,
                            &mut worker,
                        )
                        .await;
                        *seq = next_seq;
                        result
                    }
                    other => {
                        let frame = match other {
                            Some(Ok(frame))
                                if list_kind(&frame, *generation, next_seq)
                                    == Some("session_list_reset") =>
                            {
                                frame
                            }
                            _ => {
                                let _ = forward(
                                    client,
                                    cancel,
                                    list_reset(*generation, next_seq),
                                    cpu,
                                    ordered,
                                    &mut worker,
                                )
                                .await;
                                client.retire_list(*generation);
                                return;
                            }
                        };
                        let _ = forward(
                            client,
                            cancel,
                            Payload::Document(frame),
                            cpu,
                            ordered,
                            &mut worker,
                        )
                        .await;
                        client.retire_list(*generation);
                        return;
                    }
                }
            }
        };
        if result.is_err() {
            return;
        }
        tokio::task::yield_now().await;
    }
}

async fn next_feed<T>(
    stream: &mut (impl Stream<Item = T> + Unpin),
    worker: &mut Worker,
) -> Option<T> {
    poll_fn(|cx| {
        let next = Pin::new(&mut *stream).poll_next(cx);
        if next.is_pending() {
            // An idle feed retains no native worker while awaiting its producer.
            *worker = Worker::default();
        }
        next
    })
    .await
}

async fn forward_ordered(
    client: &Client,
    cancel: &CancellationToken,
    payload: Payload,
    cpu: Cpu<'_>,
    worker: &mut Worker,
    turn: PublicationTurn,
) -> Result<()> {
    let (frames, delivery) = prepare_event(client, cancel, payload, cpu, worker).await?;
    let admitted = client.reserve_event(cancel, frames, delivery.as_deref())?;
    let mut ready = std::pin::pin!(turn.ready());
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(cancelled()),
        () = poll_fn(|cx| {
            let polled = ready.as_mut().poll(cx);
            if polled.is_pending() {
                *worker = Worker::default();
            }
            polled
        }) => client.admit(cancel, admitted),
    }
}

async fn forward(
    client: &Client,
    cancel: &CancellationToken,
    payload: Payload,
    cpu: Cpu<'_>,
    ordered: &tokio::sync::Mutex<()>,
    worker: &mut Worker,
) -> Result<()> {
    // Preserve the order chosen by this connection's feed multiplexer across async encoding.
    let _order = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(cancelled()),
        order = ordered.lock() => order,
    };
    let (frames, delivery) = prepare_event(client, cancel, payload, cpu, worker).await?;
    client.forward(cancel, frames, delivery.as_deref())
}

async fn prepare_event(
    client: &Client,
    cancel: &CancellationToken,
    payload: Payload,
    cpu: Cpu<'_>,
    worker: &mut Worker,
) -> Result<(Arc<Frames>, Option<String>)> {
    cpu.event(payload, client.frame_bytes(), cancel, Some(worker))
        .await
        .inspect_err(|error| {
            if !cancel.is_cancelled() {
                tracing::warn!(%error, "WebSocket subscription encoding failed");
                client.fail_subscription(cancel, SUBSCRIPTION_FAILED);
            }
        })
}

fn list_reset(generation: u64, seq: u64) -> Payload {
    Payload::Document(Document::from_iter([
        ("type".into(), "session_list_reset".into()),
        ("generation".into(), json!(generation)),
        ("seq".into(), json!(seq)),
    ]))
}

fn list_kind(frame: &Document, generation: u64, seq: u64) -> Option<&str> {
    let read = |name| frame.get(name).and_then(serde_json::Value::as_u64);
    if read("generation") != Some(generation) || read("seq") != Some(seq) {
        return None;
    }
    frame.get("type").and_then(serde_json::Value::as_str)
}
