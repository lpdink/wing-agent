use std::{sync::Arc, time::Duration};

use futures_util::{
    FutureExt, SinkExt, StreamExt,
    stream::{FuturesUnordered, SplitSink, SplitStream},
};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::{
    sync::{Notify, mpsc, oneshot},
    time::{Instant, sleep_until, timeout},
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
        message::{InboundMessage, RequestContext},
        tools::ToolHostWriter,
    },
    services::ops::{ErrorSignal, Metrics},
};

use super::{
    Transport,
    io::{GuardedIo, QueuedRead, WriteGate},
    queue::{EventWrite, PendingCount, Receipt, ToolWrite, Write, disconnected},
    registry::{
        Channels, Client, Close, Feed, Lease, PEER_CLOSE, SEND_FAILED, SHUTDOWN, Subscription,
        WRITE_FAILED, WRITE_TIMEOUT,
    },
    wire::{
        HARD_FRAME_BYTES, Inbound, Payload, coded_error_frame, decode, direct_frame, error_frame,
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
        close_socket(&mut sink, client.close_reason()).await;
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
    client.activate();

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
            tokio::select! {
                () = stop.cancelled() => {},
                _ = timeout(CLOSE_HANDSHAKE_TIMEOUT, gate.read(stream.next())) => {},
            }
        }
    };
    let send = async {
        let sent = Writer {
            sink,
            client,
            state: &state,
            control: &control,
            cpu: &cpu,
            gate: &gate,
            clean: true,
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
        application(requests, client, &state, attached, &cpu),
        subscriptions(client, channels.streams),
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
            Some(Err(WsError::Capacity(_))) => {
                if let Some(metrics) = metrics {
                    metrics.error(ErrorSignal::OversizedWsFrame);
                }
                INPUT_LIMIT
            }
            Some(Err(WsError::Utf8(_))) => Close::new(1007, "invalid UTF-8"),
            Some(Err(WsError::Io(_))) => PEER_CLOSE,
            _ => PEER_MESSAGE,
        };
        client.stop(close);
        return;
    }
}

async fn close_socket(sink: &mut SplitSink<Socket, Message>, close: Close) -> bool {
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
        matches!(timeout(RECYCLE_TIMEOUT, send).await, Ok(Ok(())))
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
    cpu: &'a TaskTracker,
    gate: &'a WriteGate,
    clean: bool,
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
        self.clean && close_socket(&mut self.sink, self.client.close_reason()).await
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
            .await?;
        self.gate.heartbeat.sent(token);
        Ok(())
    }

    async fn frame(&mut self, message: Option<Message>) -> Result<()> {
        let mut started = false;
        let write = async {
            started = true;
            let send = async {
                match message {
                    Some(message) => self.sink.send(message).await,
                    None => self.sink.flush().await,
                }
            };
            flush_frame(self.state.limits.write_timeout, send).await
        };
        let result = during_event_write(self.client, write).await;
        if let Err(error) = &result {
            tracing::debug!(%error, "WebSocket frame write failed");
            if started {
                // A control flush or Close would commit bytes left in the cancelled send.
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
            self.state,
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
    state: &Transport,
    document: Document,
    receipt: &mut Receipt,
    cpu: &TaskTracker,
    gate: &WriteGate,
) -> bool {
    let encode = async {
        active(receipt)?;
        let tokens = (state.registry.cpu_job(), cpu.token());
        tokio::task::spawn_blocking(move || {
            let _tokens = tokens;
            direct_frame(&document)
        })
        .await
        .map_err(|error| GatewayError::new(ErrorKind::Internal, error.to_string()))?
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
    gate.begin(
        receipt.deadline,
        receipt.cancel.clone(),
        client.closed.clone(),
    );
    let result = during_tool_write(client, receipt, async {
        sink.send(Message::Text(frame))
            .await
            .map_err(|error| match error {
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
    let written = result.is_ok();
    gate.finish(written);
    if let Err(error) = &result {
        client.stop(write_close(error));
    }
    receipt.finish(result);
    // A failed tool write may have buffered data that must not be flushed later.
    written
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

async fn during_event_write<T>(
    client: &Client,
    write: impl Future<Output = Result<T>>,
) -> Result<T> {
    let mut write = std::pin::pin!(write);
    tokio::select! {
        biased;
        () = client.closed.cancelled() => {
            if client.draining_deliveries() { write.await } else { Err(disconnected()) }
        },
        result = &mut write => result,
    }
}

async fn application(
    mut requests: mpsc::UnboundedReceiver<InboundFrame>,
    client: &Client,
    state: &Transport,
    attached: bool,
    cpu: &TaskTracker,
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
        let tokens = (state.registry.cpu_job(), cpu.token());
        let decoded = tokio::task::spawn_blocking(move || {
            let _tokens = tokens;
            decode(&text, tool_only)
        })
        .await;
        if client.closed.is_cancelled() {
            return;
        }
        let reply = match decoded {
            Err(error) => {
                tracing::warn!(%error, "WebSocket decoder task failed");
                client.stop(WRITE_FAILED);
                return;
            }
            Ok(Inbound::IntegerLimit) => {
                if let Some(metrics) = &state.metrics {
                    metrics.error(ErrorSignal::InvalidWsFrame);
                }
                client.stop(Close::new(
                    1006,
                    "WebSocket JSON integer conversion limit exceeded",
                ));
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
            let Ok(settled) = client.reply(reply) else {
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

async fn subscriptions(client: &Client, mut jobs: mpsc::UnboundedReceiver<Subscription>) {
    let mut active = FuturesUnordered::new();
    loop {
        tokio::select! {
            biased;
            () = client.closed.cancelled() => return,
            _ = active.next(), if !active.is_empty() => {},
            Some(job) = jobs.recv() => active.push(forward_subscription(client, job)),
        }
    }
}

async fn forward_subscription(client: &Client, mut job: Subscription) {
    let cancel = &job.cancel;
    loop {
        let result = match &mut job.feed {
            Feed::Session { session_id, events } => {
                let next = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    next = events.next() => next,
                };
                match next {
                    Some(Ok(event)) if event.kind == "llm_call_finished" => continue,
                    Some(Ok(mut event)) => {
                        if event.session_id.as_ref().is_some_and(|id| id != session_id) {
                            client.fail_subscription(cancel, SUBSCRIPTION_FAILED);
                            return;
                        }
                        if event.session_id.is_none() {
                            event.session_id = Some(session_id.clone());
                        }
                        client.forward(cancel, Payload::Event(event))
                    }
                    failed => {
                        if let Some(Err(error)) = failed {
                            tracing::warn!(kind = ?error.kind, %session_id, "WebSocket subscription failed");
                        }
                        client.fail_subscription(cancel, SUBSCRIPTION_FAILED);
                        return;
                    }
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
                    next = frames.next() => next,
                };
                match next {
                    Some(Ok(frame))
                        if list_kind(&frame, *generation, next_seq)
                            == Some("session_list_changed") =>
                    {
                        let result = client.forward(cancel, Payload::Document(frame));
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
                                let _ = client.forward(cancel, list_reset(*generation, next_seq));
                                client.retire_list(*generation);
                                return;
                            }
                        };
                        let _ = client.forward(cancel, Payload::Document(frame));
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
