use std::{sync::Arc, time::Duration};

use futures_util::{
    FutureExt, SinkExt, StreamExt,
    stream::{FuturesUnordered, SplitSink, SplitStream},
};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, mpsc},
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
    io::{GuardedIo, WriteGate},
    queue::{Budget, Charge, Pending, Pressure, QueuedPayload, Receipt},
    registry::{
        Channels, Client, Close, Feed, Lease, PEER_CLOSE, SHUTDOWN, SLOW, Subscription,
        WRITE_FAILED, WRITE_TIMEOUT,
    },
    wire::{Inbound, Payload, coded_error_frame, decode, encode, error_frame},
};

type Socket = WebSocketStream<GuardedIo<TokioIo<hyper::upgrade::Upgraded>>>;
type InboundFrame = (Utf8Bytes, Charge);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
const SHUTDOWN_DRAIN: Duration = Duration::from_millis(500);
const PROGRESS_BURST_IDLE: Duration = Duration::from_millis(150);
const PROGRESS_BURST_BYTES: usize = 64 * 1024;
const PROGRESS_MAX_FRAME_BYTES: usize = 16 * 1024;
const PEER_MESSAGE: Close = Close::new(1002, "invalid WebSocket message");
const INPUT_LIMIT: Close = Close::new(1009, "WebSocket input exceeds transport limits");
const EVENT_LIMIT: Close = Close::new(1009, "WebSocket event exceeds transport limits");
const PROCESS_PRESSURE: Close = Close::new(1013, "gateway WebSocket output capacity exhausted");
const SUBSCRIPTION_FAILED: Close = Close::new(1011, "session subscription ended");

pub(super) async fn run(
    socket: Socket,
    state: Arc<Transport>,
    mut lease: Lease,
    channels: Channels,
    stop: CancellationToken,
    (cpu, gate): (TaskTracker, Arc<WriteGate>),
) {
    let client = &lease.client;
    let (mut sink, stream) = socket.split();
    let mut hello = Document::from_iter([
        ("type".into(), "connected".into()),
        ("client_id".into(), client.key.client_id.clone().into()),
    ]);
    if let Some(token) = &client.list_token {
        hello.insert("session_list_watch".into(), 1.into());
        hello.insert("session_list_token".into(), token.clone().into());
    }
    if client.send(Payload::Document(hello)).is_err() {
        close_socket(&mut sink, client.close_reason(), CLOSE_TIMEOUT).await;
        return;
    }
    if client.declared
        && let Some(hosts) = &state.dependencies.tool_hosts
    {
        let writer: Arc<dyn ToolHostWriter> = client.clone();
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

    let (incoming, requests) = mpsc::channel(state.limits.inbound_slots);
    let input_budget = Budget::with_shared(
        state.limits.inbound_slots,
        state.limits.inbound_bytes,
        Some(state.registry.input.clone()),
    );
    let control = Notify::new();
    let attached = lease.hosts.is_some();
    let shutdown = async {
        tokio::select! {
            () = client.closed.cancelled() => {},
            () = stop.cancelled() => client.stop(SHUTDOWN),
        }
        if let Some(hosts) = lease.hosts.take() {
            hosts.detach(&client.key.client_id, client.close_reason().reason);
        }
    };
    tokio::join!(
        shutdown,
        reader(
            stream,
            client,
            input_budget,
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
    budget: Arc<Budget>,
    incoming: mpsc::Sender<InboundFrame>,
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
            Some(Ok(Message::Text(text))) => match budget.reserve(text.len()) {
                Ok(charge) => {
                    if incoming.try_send((text, charge)).is_ok() {
                        continue;
                    }
                    Close::new(1013, "WebSocket input queue full")
                }
                Err(Pressure::Process) => Close::new(1013, "gateway WebSocket input queue full"),
                _ => Close::new(1013, "WebSocket input queue full"),
            },
            Some(Ok(Message::Ping(_))) => {
                control.notify_one();
                continue;
            }
            Some(Ok(Message::Pong(payload))) => {
                gate.progress.pong(&payload);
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
    mut outgoing: mpsc::Receiver<Pending>,
    (control, cpu, gate): (&Notify, &TaskTracker, &WriteGate),
) {
    let mut drain_until = None;
    let mut last_write = Instant::now();
    let mut burst_bytes = 0usize;
    loop {
        let entry = if let Some(deadline) = drain_until {
            if Instant::now() >= deadline {
                break;
            }
            match outgoing.try_recv() {
                Ok(entry) if entry.receipt.is_none() => Some(entry),
                Ok(_) => continue,
                Err(_) => break,
            }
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
                entry = outgoing.recv() => entry,
                () = control.notified() => {
                    let deadline = Instant::now() + state.limits.write_timeout;
                    if let Err(error) = during_write(client, None, deadline, sink.flush()).await {
                        if client.close_reason().code == SHUTDOWN.code { continue; }
                        client.stop(write_close(&error));
                        return;
                    }
                    continue;
                }
            }
        };
        let Some(Pending {
            payload,
            mut charge,
            mut receipt,
            delivery,
            queued,
        }) = entry
        else {
            client.stop(WRITE_FAILED);
            break;
        };
        let measure = payload.payload.is_counted_event();
        let preparation = prepare(
            client,
            state,
            payload,
            receipt.as_ref(),
            charge.priority(),
            cpu,
            drain_until.is_some(),
        );
        let frames = if let Some(deadline) = drain_until {
            match tokio::time::timeout_at(deadline, preparation).await {
                Ok(frames) => frames,
                Err(_) => break,
            }
        } else {
            preparation.await
        };
        let (frames, encoder, first_split) = match frames {
            Ok(frames) => frames,
            Err(error) => {
                if let Some(receipt) = &mut receipt {
                    receipt.finish(Err(error));
                    continue;
                }
                if drain_until.is_none() && client.close_reason().code == SHUTDOWN.code {
                    break;
                }
                if !client.closed.is_cancelled() {
                    tracing::warn!(kind = ?error.kind, "WebSocket event encoding failed");
                    if error.kind == ErrorKind::Overloaded {
                        if let Some(metrics) = state.metrics.as_deref() {
                            metrics.error(ErrorSignal::OversizedWsFrame);
                        }
                        client.stop(EVENT_LIMIT);
                    } else {
                        client.stop(WRITE_FAILED);
                    }
                }
                break;
            }
        };
        if let Some(receipt) = &mut receipt
            && let Err(error) = active(receipt)
        {
            receipt.finish(Err(error));
            continue;
        }
        let metrics = state.metrics.as_deref().filter(|_| measure);
        if let Some(metrics) = metrics
            && first_split
        {
            metrics.ws_event_chunked();
        }
        let bytes = frames.iter().map(|frame| frame.len()).sum();
        let expansion = match wire_charge(
            client,
            state,
            &mut charge,
            frames.len(),
            bytes,
            receipt.as_ref(),
        )
        .await
        {
            Ok(expansion) => expansion,
            Err(error) => {
                if let Some(receipt) = &mut receipt {
                    receipt.finish(Err(error));
                    continue;
                }
                if !client.closed.is_cancelled() {
                    client.stop(if Pressure::process(&error) {
                        PROCESS_PRESSURE
                    } else {
                        SLOW
                    });
                }
                break;
            }
        };
        let deadline = Instant::now() + state.limits.write_timeout;
        let deadline = receipt
            .as_ref()
            .map_or(deadline, |receipt| deadline.min(receipt.deadline));
        drop(encoder);
        if let Some(receipt) = &receipt {
            gate.begin(deadline, receipt.cancel.clone(), client.closed.clone());
        }
        let write = async {
            for frame in frames {
                let length = frame.len();
                sink.send(Message::Text(frame)).await?;
                if let Some(metrics) = metrics {
                    metrics.ws_frame_sent(length as u64);
                }
            }
            Ok(())
        };
        let result = if let Some(deadline) = drain_until {
            match tokio::time::timeout_at(deadline, write).await {
                Ok(result) => result.map_err(|_| Pressure::Closed.gateway()),
                Err(_) => Err(timed_out()),
            }
        } else {
            during_write(client, receipt.as_ref(), deadline, write).await
        };
        drop(charge);
        drop(expansion);
        let failed = result.is_err();
        if let Some(metrics) = metrics
            && !failed
        {
            metrics.ws_event_delivered(queued.elapsed());
        }
        if receipt.is_some() {
            gate.finish(!failed);
        }
        if let Err(error) = &result {
            client.stop(write_close(error));
        }
        let now = Instant::now();
        if now.duration_since(last_write) >= PROGRESS_BURST_IDLE {
            burst_bytes = 0;
        }
        if !failed {
            last_write = now;
            burst_bytes = burst_bytes.saturating_add(bytes);
        }
        if let Some(delivery) = delivery {
            let probe = if !failed
                && drain_until.is_none()
                && receipt.is_none()
                && burst_bytes >= PROGRESS_BURST_BYTES
                && bytes <= PROGRESS_MAX_FRAME_BYTES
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
            let _ = delivery.send(
                result
                    .as_ref()
                    .map(|_| probe)
                    .map_err(|error| GatewayError::new(error.kind, error.detail.clone())),
            );
        }
        if let Some(receipt) = &mut receipt {
            receipt.finish(result);
        }
        if failed {
            if receipt.is_none()
                && (client.close_reason().backlog() || client.close_reason().code == SHUTDOWN.code)
            {
                break;
            }
            // A failed tool write may have buffered data that must not be flushed later.
            return;
        }
    }
    drop(outgoing);
    let close = client.close_reason();
    let grace = if close.backlog() {
        Duration::from_secs(5).min(state.limits.write_timeout)
    } else {
        CLOSE_TIMEOUT
    };
    close_socket(&mut sink, close, grace).await;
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

async fn remote_cancel(receipt: Option<&Receipt>) {
    match receipt {
        Some(receipt) => receipt.cancel.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn remote_deadline(receipt: Option<&Receipt>) {
    match receipt {
        Some(receipt) => sleep_until(receipt.deadline).await,
        None => std::future::pending().await,
    }
}

fn write_close(error: &GatewayError) -> Close {
    if error.kind == ErrorKind::TimedOut {
        WRITE_TIMEOUT
    } else {
        WRITE_FAILED
    }
}

async fn during_write(
    client: &Client,
    receipt: Option<&Receipt>,
    deadline: Instant,
    write: impl Future<Output = std::result::Result<(), WsError>>,
) -> Result<()> {
    let mut write = std::pin::pin!(write);
    let result = tokio::select! {
        biased;
        () = client.closed.cancelled() => {
            if receipt.is_none() && client.close_reason().code == SHUTDOWN.code {
                tokio::time::timeout_at(deadline.min(Instant::now() + SHUTDOWN_DRAIN), &mut write).await.map_err(|_| timed_out())?
            } else {
                return Err(Pressure::Closed.gateway());
            }
        },
        () = remote_cancel(receipt) => return Err(cancelled()),
        () = sleep_until(deadline) => return Err(timed_out()),
        result = &mut write => result,
    };
    result.map_err(|error| match error {
        WsError::Io(error) if error.kind() == std::io::ErrorKind::TimedOut => timed_out(),
        WsError::Io(error)
            if error.kind() == std::io::ErrorKind::ConnectionAborted
                && receipt.is_some_and(|receipt| receipt.cancel.is_cancelled()) =>
        {
            cancelled()
        }
        _ => GatewayError::new(ErrorKind::Unavailable, "WebSocket socket write failed"),
    })
}

async fn wire_charge<'a>(
    client: &Client,
    state: &'a Transport,
    charge: &mut Charge,
    slots: usize,
    bytes: usize,
    receipt: Option<&Receipt>,
) -> Result<Option<tokio::sync::SemaphorePermit<'a>>> {
    match charge.resize(slots, bytes) {
        Ok(()) => return Ok(None),
        Err(Pressure::Process) => {}
        Err(error) => {
            client.stop(SLOW);
            return Err(error.gateway());
        }
    }
    // Hold the encoder permit while waiting: only bounded encoded batches can wait for expansion.
    let permit = tokio::select! {
        biased;
        () = client.closed.cancelled() => return Err(Pressure::Closed.gateway()),
        () = remote_cancel(receipt) => return Err(cancelled()),
        () = remote_deadline(receipt) => return Err(timed_out()),
        permit = state.registry.output.expand.acquire() => permit.expect("expansion semaphore stays open"),
    };
    match charge.resize(slots, bytes) {
        Ok(()) => Ok(None),
        Err(Pressure::Process) => {
            charge
                .resize_with_expansion(slots, bytes, &state.registry.output)
                .map_err(Pressure::gateway)?;
            Ok(Some(permit))
        }
        Err(error) => Err(error.gateway()),
    }
}

async fn encode_cancelled(client: &Client, ordinary: bool) {
    client.closed.cancelled().await;
    if ordinary && client.close_reason().code == SHUTDOWN.code {
        tokio::time::sleep(SHUTDOWN_DRAIN).await;
    }
}

async fn prepare(
    client: &Client,
    state: &Transport,
    payload: Arc<QueuedPayload>,
    receipt: Option<&Receipt>,
    priority: bool,
    cpu: &TaskTracker,
    draining: bool,
) -> Result<(Vec<Utf8Bytes>, OwnedSemaphorePermit, bool)> {
    let worker = if receipt.is_some() {
        &state.tool_encode
    } else if priority {
        &state.live_encode
    } else {
        &state.encode
    };
    let permit = tokio::select! {
        biased;
        () = encode_cancelled(client, receipt.is_none()), if !draining => return Err(GatewayError::new(ErrorKind::Unavailable, "WebSocket disconnected")),
        () = remote_cancel(receipt) => return Err(cancelled()),
        () = remote_deadline(receipt) => return Err(timed_out()),
        permit = worker.clone().acquire_owned() => permit.expect("encoder semaphore stays open"),
    };
    if let Some(receipt) = receipt {
        active(receipt)?;
    }
    let tokens = (state.registry.cpu_job(), cpu.token());
    let limits = state.limits;
    let single = receipt.is_some();
    let encode = tokio::task::spawn_blocking(move || {
        let _tokens = tokens;
        encode(
            &payload.payload,
            limits.frame_bytes,
            limits.outbound_bytes,
            single,
        )
        .map(|frames| {
            let first_split = payload.first_split(frames.len());
            (frames, permit, first_split)
        })
    });
    let result = tokio::select! {
        biased;
        result = encode => result,
        () = encode_cancelled(client, receipt.is_none()), if !draining => return Err(Pressure::Closed.gateway()),
    };
    result.map_err(|error| GatewayError::new(ErrorKind::Internal, error.to_string()))?
}

async fn application(
    mut requests: mpsc::Receiver<InboundFrame>,
    client: &Client,
    state: &Transport,
    attached: bool,
    cpu: &TaskTracker,
) {
    let tool_only = client.list_token.is_none();
    loop {
        let Some((text, _charge)) = (tokio::select! {
            biased;
            () = client.closed.cancelled() => return,
            frame = requests.recv() => frame,
        }) else {
            return;
        };
        let permit = tokio::select! {
            biased;
            () = client.closed.cancelled() => return,
            permit = state.decode.clone().acquire_owned() => permit.expect("decoder semaphore stays open"),
        };
        let tokens = (state.registry.cpu_job(), cpu.token());
        let decoded = tokio::task::spawn_blocking(move || {
            let _tokens = tokens;
            let _permit = permit;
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
        if let Some(reply) = reply
            && client.send(reply).is_err()
        {
            return;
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

async fn subscriptions(client: &Client, mut jobs: mpsc::Receiver<Subscription>) {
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
                        let request_id = event.request_id.clone();
                        let result = client.forward(cancel, Payload::Event(event));
                        if result.as_ref().is_err_and(Pressure::process) {
                            client.retire_session(cancel, session_id, request_id);
                            return;
                        }
                        result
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
                        if result.as_ref().is_err_and(Pressure::process) {
                            let _ = client.forward(cancel, list_reset(*generation, next_seq));
                            client.retire_list(*generation);
                            return;
                        }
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
