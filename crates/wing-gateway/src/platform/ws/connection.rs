use std::{sync::Arc, time::Duration};

use futures_util::{
    FutureExt, SinkExt, StreamExt,
    stream::{FuturesUnordered, SplitSink, SplitStream},
};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::{
    sync::{Notify, mpsc},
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
        message::{InboundMessage, RequestContext},
        tools::ToolHostWriter,
    },
    services::ops::{ErrorSignal, Metrics},
};

use super::{
    Transport,
    io::{GuardedIo, QueuedRead, WriteGate},
    queue::{EventWrite, PendingBytes, Receipt, Write, disconnected},
    registry::{
        Channels, Client, Close, Feed, Lease, PEER_CLOSE, SEND_FAILED, SHUTDOWN, Subscription,
        WRITE_FAILED, WRITE_TIMEOUT,
    },
    wire::{
        HARD_FRAME_BYTES, Inbound, Payload, coded_error_frame, decode, direct_frame, error_frame,
    },
};

type Socket = WebSocketStream<GuardedIo<TokioIo<hyper::upgrade::Upgraded>>>;
type InboundFrame = (Utf8Bytes, PendingBytes, QueuedRead);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
const RECYCLE_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_DRAIN: Duration = Duration::from_millis(500);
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
    let (mut sink, stream) = socket.split();
    let mut hello = Document::from_iter([
        ("type".into(), "connected".into()),
        ("client_id".into(), client.key.client_id.clone().into()),
    ]);
    if let Some(token) = &client.list_token {
        hello.insert("session_list_watch".into(), 1.into());
        hello.insert("session_list_token".into(), token.clone().into());
    }
    if client.hello(hello).is_err() {
        close_socket(&mut sink, client.close_reason(), CLOSE_TIMEOUT).await;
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
                CLOSE_TIMEOUT,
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
    tokio::join!(
        shutdown,
        keepalive,
        reader(
            stream,
            client,
            &state.registry.input_bytes,
            incoming,
            &control,
            &gate,
            state.metrics.as_deref()
        ),
        writer(
            sink,
            client,
            &state,
            channels.writes,
            (&control, &cpu, &gate)
        ),
        application(requests, client, &state, attached, &cpu),
        subscriptions(client, channels.streams),
    );
    let close = client.close_reason();
    tracing::debug!(client_id = %client.key.client_id, code = close.code, reason = close.reason, "WebSocket closed");
}

async fn reader(
    mut stream: SplitStream<Socket>,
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
                let charge = PendingBytes::add(input_bytes, text.len());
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

async fn close_socket(sink: &mut SplitSink<Socket, Message>, close: Close, grace: Duration) {
    let _ = timeout(grace, async {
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
    })
    .await;
}

async fn writer(
    mut sink: SplitSink<Socket, Message>,
    client: &Client,
    state: &Transport,
    mut outgoing: mpsc::UnboundedReceiver<Write>,
    (control, cpu, gate): (&Notify, &TaskTracker, &WriteGate),
) {
    let mut initial = Vec::<EventWrite>::new().into_iter();
    let mut drain_until = None;
    let mut last_write = Instant::now();
    let mut burst_bytes = 0usize;
    loop {
        let entry = if let Some(deadline) = drain_until {
            if Instant::now() >= deadline {
                break;
            }
            initial
                .next()
                .map(Write::Event)
                .or_else(|| outgoing.try_recv().ok())
        } else {
            tokio::select! {
                biased;
                () = client.closed.cancelled() => {
                    if client.close_reason().code == SHUTDOWN.code {
                        drain_until = Some(Instant::now() + SHUTDOWN_DRAIN);
                        continue;
                    }
                    break;
                },
                Some(ping) = gate.heartbeat.next_ping() => {
                    let send = flush_frame(state.limits.write_timeout, sink.send(Message::Ping(ping.into())));
                    if let Err(error) = during_event_write(client, None, send).await {
                        client.stop(write_close(&error));
                        break;
                    }
                    continue;
                },
                () = control.notified() => {
                    let flush = flush_frame(state.limits.write_timeout, sink.flush());
                    if let Err(error) = during_event_write(client, None, flush).await {
                        client.stop(write_close(&error));
                        break;
                    }
                    continue;
                },
                entry = async {
                    if let Some(event) = initial.next() { Some(Write::Event(event)) }
                    else { outgoing.recv().await }
                } => entry
            }
        };
        let Some(entry) = entry else {
            client.stop(WRITE_FAILED);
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
            Write::Tool(document, mut receipt) => {
                if drain_until.is_none()
                    && !write_tool(&mut sink, client, state, document, &mut receipt, cpu, gate)
                        .await
                {
                    return;
                }
                continue;
            }
        };
        let metrics = state.metrics.as_deref().filter(|_| queued.is_some());
        if let Some(metrics) = metrics
            && frames.first_split()
        {
            metrics.ws_event_chunked();
        }
        let write = async {
            let mut complete = true;
            for frame in &frames.texts {
                let length = frame.len();
                if queued.is_some() && length > HARD_FRAME_BYTES {
                    if let Some(metrics) = metrics {
                        metrics.error(ErrorSignal::OversizedWsFrame);
                    }
                    tracing::warn!(%length, "Dropping oversized WebSocket output frame");
                    complete = false;
                    continue;
                }
                flush_frame(
                    state.limits.write_timeout,
                    sink.send(Message::Text(frame.clone())),
                )
                .await?;
                if let Some(metrics) = metrics {
                    metrics.ws_frame_sent(length as u64);
                }
            }
            Ok(complete)
        };
        let result = during_event_write(client, drain_until, write).await;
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
        if let Err(error) = &result {
            tracing::debug!(%error, "WebSocket event write failed");
            client.stop(write_close(error));
        }
        let now = Instant::now();
        if now.duration_since(last_write) >= PROGRESS_BURST_IDLE {
            burst_bytes = 0;
        }
        if complete {
            last_write = now;
            burst_bytes = burst_bytes.saturating_add(frames.bytes);
        }
        if let Some(delivery) = delivery {
            let probe = if complete
                && drain_until.is_none()
                && burst_bytes >= PROGRESS_BURST_BYTES
                && frames.bytes <= PROGRESS_MAX_FRAME_BYTES
                && !delivery.is_closed()
            {
                gate.progress.probe().filter(|probe| {
                    sink.feed(Message::Ping(probe.payload().into()))
                        .now_or_never()
                        .is_some_and(|feed| feed.is_ok())
                })
            } else {
                None
            };
            if probe.is_some() {
                // Flush the ordered Ping with the next write or on the control wake.
                control.notify_one();
            }
            let _ = delivery.send(result.map(|_| probe).and_then(|probe| {
                if complete {
                    Ok(probe)
                } else {
                    Err(GatewayError::new(
                        ErrorKind::Unavailable,
                        "WebSocket event had an oversized frame",
                    ))
                }
            }));
        }
        if client.closed.is_cancelled() && client.close_reason().code != SHUTDOWN.code {
            break;
        }
    }
    drop((initial, outgoing));
    let close = client.close_reason();
    let grace = if close.recycling() {
        RECYCLE_TIMEOUT
    } else {
        CLOSE_TIMEOUT
    };
    close_socket(&mut sink, close, grace).await;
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
    draining: Option<Instant>,
    write: impl Future<Output = Result<T>>,
) -> Result<T> {
    if let Some(deadline) = draining {
        return timeout_at(deadline, write).await.map_err(|_| timed_out())?;
    }
    let mut write = std::pin::pin!(write);
    tokio::select! {
        biased;
        () = client.closed.cancelled() => {
            if client.close_reason().code == SHUTDOWN.code {
                timeout(SHUTDOWN_DRAIN, &mut write).await.map_err(|_| timed_out())?
            } else {
                Err(disconnected())
            }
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
        ErrorKind::Overloaded | ErrorKind::Unavailable => 503,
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
