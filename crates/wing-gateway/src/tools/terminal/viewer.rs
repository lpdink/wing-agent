use std::{sync::Arc, time::Duration};

use bytes::{Bytes, BytesMut};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout, timeout_at},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Error as WebSocketError, Message,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};

use crate::boundary::CancellationToken;

use super::{
    process::Size,
    service::{Attachment, Close, Output, Terminals, Viewer},
};

type Socket = WebSocketStream<TokioIo<Upgraded>>;
type Writer = SplitSink<Socket, Message>;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const OUTPUT_WINDOW: Duration = Duration::from_millis(4);
const OUTPUT_CHUNK: usize = 64 * 1024;

pub(super) async fn serve(
    socket: Socket,
    terminals: Arc<Terminals>,
    id: String,
    size: Option<Size>,
    stop: CancellationToken,
) {
    let (mut send, mut receive) = socket.split();
    let attachment = match size {
        Some(size) => terminals.attach(&id, size),
        None if terminals.contains(&id) => Err(Close(4008, "invalid terminal size")),
        None => Err(Close(4004, "terminal not found")),
    };
    let Attachment {
        viewer,
        info,
        replay,
        truncated,
        mut output,
    } = match attachment {
        Ok(attachment) => attachment,
        Err(reason) => {
            close(&mut send, reason).await;
            return;
        }
    };
    let attached = json!({"type":"attached", "id":info.id, "cols":info.cols, "rows":info.rows,
        "pid":info.pid, "replayed":truncated});
    let prepared = tokio::select! {
        biased;
        reason = viewer.lease.closed() => Err(reason),
        () = stop.cancelled() => Err(Close(1001, "gateway shutting down")),
        result = timeout(WRITE_TIMEOUT, async {
            let replay = replay.await.map_err(|error| {
                tracing::error!(%error, "terminal replay failed");
                Close(1011, "terminal replay failed")
            })?;
            if !frame(&mut send, Message::Text(attached.to_string().into())).await
                || !frame(&mut send, Message::Binary(replay)).await
            {
                return Err(Close(1013, "slow consumer"));
            }
            Ok(())
        }) => result.unwrap_or(Err(Close(1013, "slow consumer"))),
    };
    if let Err(reason) = prepared {
        viewer.lease.close(reason);
        drop(viewer);
        close(&mut send, reason).await;
        return;
    }
    let mut peer_closed = false;
    let reason = tokio::select! {
        biased;
        reason = viewer.lease.closed() => reason,
        () = stop.cancelled() => Close(1001, "gateway shutting down"),
        result = receive_frames(&terminals, &viewer, &mut receive) => match result {
            Some(reason) => reason,
            None => { peer_closed = true; Close(1000, "") }
        },
        reason = async {
            let mut next = info.exit.map(Output::Exit);
            loop {
                let item = match next.take() { Some(item) => Some(item), None => output.recv().await };
                let sent = match item {
                    Some(Output::Data(data)) => {
                        let (data, following) = coalesce(data, &mut output).await;
                        next = following;
                        frame(&mut send, Message::Binary(data)).await
                    },
                    Some(Output::Exit(exit)) => {
                        let sent = frame(&mut send, Message::Text(json!({"type":"exit", "code":exit.code, "signal":exit.signal}).to_string().into())).await;
                        tracing::debug!(terminal_id = %id, ?exit, sent, "terminal viewer exit frame");
                        return if sent { Close(1000, "") } else { Close(1013, "slow consumer") };
                    }
                    None => {
                        tracing::error!(terminal_id = %id, "terminal viewer lost its output owner");
                        return Close(1011, "terminal output unavailable");
                    }
                };
                if !sent { return Close(1013, "slow consumer"); }
            }
        } => reason,
    };
    viewer.lease.close(reason);
    drop(viewer);
    if peer_closed {
        let _ = timeout(CLOSE_TIMEOUT, send.flush()).await;
    } else {
        close(&mut send, reason).await;
    }
}

async fn coalesce(first: Bytes, output: &mut mpsc::Receiver<Output>) -> (Bytes, Option<Output>) {
    if first.len() >= OUTPUT_CHUNK {
        return (first, None);
    }
    let deadline = Instant::now() + OUTPUT_WINDOW;
    let mut combined = BytesMut::from(first.as_ref());
    while combined.len() < OUTPUT_CHUNK {
        match timeout_at(deadline, output.recv()).await {
            Ok(Some(Output::Data(more))) => combined.extend_from_slice(&more),
            Ok(Some(exit @ Output::Exit(_))) => return (combined.freeze(), Some(exit)),
            _ => break,
        }
    }
    // A short burst is one WS message, so prompt fragments cannot strand a peer's close behind its receive queue.
    (combined.freeze(), None)
}

async fn frame(writer: &mut Writer, frame: Message) -> bool {
    matches!(timeout(WRITE_TIMEOUT, writer.send(frame)).await, Ok(Ok(())))
}

async fn close(writer: &mut Writer, Close(code, reason): Close) {
    let close = CloseFrame {
        code: CloseCode::from(code),
        reason: reason.into(),
    };
    let _ = timeout(CLOSE_TIMEOUT, writer.send(Message::Close(Some(close)))).await;
}

enum Incoming {
    Input(Bytes),
    Resize(Size),
    Ignore,
}

async fn next_input(
    terminals: &Terminals,
    receiver: &mut SplitStream<Socket>,
) -> std::result::Result<Option<Incoming>, Close> {
    let message = match receiver.next().await {
        Some(Ok(message)) => message,
        Some(Err(error)) => {
            tracing::debug!(%error, "terminal websocket receive failed");
            return Err(match error {
                WebSocketError::Capacity(_) => Close(1009, "terminal frame too large"),
                WebSocketError::Protocol(_) => Close(1002, "invalid terminal frame"),
                WebSocketError::Utf8(_) => Close(1007, "invalid terminal text"),
                _ => Close(1011, "terminal websocket receive failed"),
            });
        }
        None => return Ok(None),
    };
    match message {
        Message::Close(_) => Ok(None),
        Message::Binary(data) => Ok(Some(Incoming::Input(terminals.charge_input(data)?))),
        Message::Text(text) => {
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                return Ok(Some(Incoming::Ignore));
            };
            if value.get("type").and_then(Value::as_str) != Some("resize") {
                return Ok(Some(Incoming::Ignore));
            }
            let (Some(cols), Some(rows)) =
                (dimension(value.get("cols")), dimension(value.get("rows")))
            else {
                return Err(Close(4008, "invalid terminal size"));
            };
            Ok(Some(Incoming::Resize(Size { cols, rows })))
        }
        _ => Ok(Some(Incoming::Ignore)),
    }
}

async fn receive_frames(
    terminals: &Terminals,
    viewer: &Viewer,
    receiver: &mut SplitStream<Socket>,
) -> Option<Close> {
    let mut queued = None;
    loop {
        let message = match queued.take() {
            Some(message) => message,
            None => match next_input(terminals, receiver).await {
                Ok(Some(message)) => message,
                Ok(None) => return None,
                Err(reason) => return Some(reason),
            },
        };
        match message {
            Incoming::Resize(size) => viewer.resize(size),
            Incoming::Input(data) => {
                let write = timeout(WRITE_TIMEOUT, viewer.input(data));
                tokio::pin!(write);
                loop {
                    tokio::select! {
                        result = &mut write => {
                            if result.is_err() { return Some(Close(1013, "terminal input stalled")); }
                            break;
                        }
                        next = next_input(terminals, receiver), if queued.is_none() => {
                            match next {
                                Ok(Some(Incoming::Ignore)) => {},
                                Ok(Some(message)) => queued = Some(message),
                                Ok(None) => return None,
                                Err(reason) => return Some(reason),
                            }
                        }
                    }
                }
            }
            Incoming::Ignore => {}
        }
    }
}

pub(super) fn dimension(value: Option<&Value>) -> Option<u16> {
    value?
        .as_u64()
        .filter(|size| (1..=500).contains(size))
        .map(|size| size as u16)
}
