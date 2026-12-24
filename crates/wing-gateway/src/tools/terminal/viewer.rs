use std::{io, sync::Arc};

use bytes::Bytes;
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Error as WebSocketError, Message,
        error::ProtocolError,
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
        initial_resize,
        mut output,
    } = match attachment {
        Ok(attachment) => attachment,
        Err(reason) => {
            close(&mut send, Some(reason), &stop).await;
            return;
        }
    };
    let attached = json!({"type":"attached", "id":info.id, "cols":info.cols, "rows":info.rows,
        "pid":info.pid, "replayed":truncated});
    let mut peer_closed = false;
    let reason = tokio::select! {
        biased;
        reason = viewer.lease.closed() => reason,
        () = stop.cancelled() => Close(1001, "gateway shutting down"),
        result = receive_frames(&viewer, &mut receive) => match result {
            Some(reason) => reason,
            None => { peer_closed = true; Close(1000, "") }
        },
        result = async {
            let replay = replay.await.map_err(|error| {
                tracing::error!(%error, "terminal replay failed");
                Close(1011, "terminal replay failed")
            })?;
            initial_resize.await
                .map_err(|error| resize_failure(io::Error::new(io::ErrorKind::BrokenPipe, error)))?
                .map_err(resize_failure)?;
            frame(&mut send, Message::Text(attached.to_string().into())).await?;
            frame(&mut send, Message::Binary(replay)).await?;
            viewer.redraw().await.map_err(resize_failure)?;
            viewer.sent();
            while let Some(item) = output.recv().await {
                match item {
                    Output::Data(data) => {
                        frame(&mut send, Message::Binary(data)).await?;
                        viewer.sent();
                    },
                    Output::Exit(exit) => {
                        let message = json!({"type":"exit", "code":exit.code, "signal":exit.signal});
                        frame(&mut send, Message::Text(message.to_string().into())).await?;
                        tracing::debug!(terminal_id = %id, ?exit, "terminal viewer exit frame");
                        break;
                    }
                }
            }
            Ok(())
        } => result.err().unwrap_or(Close(1000, "")),
    };
    let reason = viewer.lease.close(reason);
    tracing::debug!(terminal_id = %id, code = reason.0, reason = reason.1, "terminal viewer closed");
    drop(viewer);
    close(&mut send, (!peer_closed).then_some(reason), &stop).await;
}

async fn frame(writer: &mut Writer, frame: Message) -> std::result::Result<(), Close> {
    writer.send(frame).await.map_err(|error| {
        tracing::debug!(%error, "terminal websocket send failed");
        Close(1011, "terminal websocket send failed")
    })
}

async fn close(writer: &mut Writer, reason: Option<Close>, stop: &CancellationToken) {
    let write = async {
        match reason {
            Some(Close(code, reason)) => {
                writer
                    .send(Message::Close(Some(CloseFrame {
                        code: CloseCode::from(code),
                        reason: reason.into(),
                    })))
                    .await
            }
            // Tungstenite already queued the close reply while reading.
            None => writer.flush().await,
        }
    };
    tokio::select! {
        biased;
        _ = write => {},
        () = stop.cancelled() => {},
    }
}

enum Incoming {
    Input(Bytes),
    Resize(Size),
    InvalidResize,
    Ignore,
}

async fn next_input(
    receiver: &mut SplitStream<Socket>,
) -> std::result::Result<Option<Incoming>, Close> {
    let message = match receiver.next().await {
        Some(Ok(message)) => message,
        Some(Err(error)) => {
            tracing::debug!(%error, "terminal websocket receive failed");
            return Err(match error {
                WebSocketError::Io(_)
                | WebSocketError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => {
                    return Ok(None);
                }
                WebSocketError::Capacity(_) => Close(1009, "terminal frame too large"),
                WebSocketError::Protocol(_) => Close(1002, "invalid terminal frame"),
                WebSocketError::Utf8(_) => Close(1007, "invalid terminal text"),
                _ => Close(1011, "terminal websocket receive failed"),
            });
        }
        None => return Ok(None),
    };
    match message {
        Message::Close(_) => {
            // Flush tungstenite's protocol reply before the application consumes this disconnect.
            let _ = receiver.next().await;
            Ok(None)
        }
        Message::Binary(data) => Ok(Some(Incoming::Input(data))),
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
                return Ok(Some(Incoming::InvalidResize));
            };
            Ok(Some(Incoming::Resize(Size { cols, rows })))
        }
        _ => Ok(Some(Incoming::Ignore)),
    }
}

async fn receive_frames(viewer: &Viewer, receiver: &mut SplitStream<Socket>) -> Option<Close> {
    let mut queued = None;
    loop {
        let next = match queued.take() {
            Some(next) => next,
            None => next_input(receiver).await,
        };
        match next {
            Ok(Some(Incoming::Resize(size))) => {
                if let Err(error) = viewer.resize(size).await {
                    return Some(resize_failure(error));
                }
            }
            Ok(Some(Incoming::InvalidResize)) => return Some(Close(4008, "invalid terminal size")),
            Ok(Some(Incoming::Input(data))) => {
                let write = viewer.input(data);
                tokio::pin!(write);
                let result = loop {
                    tokio::select! {
                        result = &mut write => break result,
                        next = next_input(receiver), if queued.is_none() => {
                            if !matches!(next, Ok(Some(Incoming::Ignore))) {
                                queued = Some(next);
                            }
                        }
                    }
                };
                if let Err(error) = result {
                    tracing::warn!(%error, "terminal input failed");
                    return Some(Close(1011, "terminal input failed"));
                }
            }
            Ok(Some(Incoming::Ignore)) => {}
            Ok(None) => return None,
            Err(reason) => return Some(reason),
        }
    }
}

fn resize_failure(error: io::Error) -> Close {
    tracing::warn!(%error, "terminal resize failed");
    Close(1011, "terminal resize failed")
}

pub(super) fn dimension(value: Option<&Value>) -> Option<u16> {
    value?
        .as_u64()
        .filter(|size| (1..=500).contains(size))
        .map(|size| size as u16)
}
