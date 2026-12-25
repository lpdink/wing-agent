use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::Arc,
};

use bytes::Bytes;
use serde_json::{json, value::RawValue};
use tokio_tungstenite::tungstenite::{Error as WebSocketError, Message, error::ProtocolError};

use crate::boundary::CancellationToken;

use super::{
    process::Size,
    service::{Attachment, Close, Output, Terminals, Viewer},
    wire::{ReadEvent, Socket, Wire},
};

pub(super) async fn serve(
    socket: Socket,
    terminals: Arc<Terminals>,
    id: String,
    size: Option<Size>,
    stop: CancellationToken,
) {
    let wire = Wire::new(socket);
    let maintenance = wire.maintain();
    tokio::pin!(maintenance);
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
            wire.close(reason, &stop, maintenance.as_mut()).await;
            return;
        }
    };
    let attached = json!({"type":"attached", "id":info.id, "cols":info.cols, "rows":info.rows,
        "pid":info.pid, "replayed":truncated});
    let mut peer_closed = false;
    let reason = tokio::select! {
        biased;
        () = stop.cancelled() => Close(1012, ""),
        reason = viewer.lease.closed() => reason,
        result = receive_frames(&viewer, &wire) => match result {
            Some(reason) => reason,
            None => { peer_closed = true; Close(1000, "") }
        },
        result = async {
            let replay = replay.join().await.map_err(|error| {
                tracing::error!(%error, "terminal replay failed");
                Close(1011, "terminal replay failed")
            })?;
            initial_resize.await
                .map_err(|error| resize_failure(io::Error::new(io::ErrorKind::BrokenPipe, error)))?
                .map_err(resize_failure)?;
            frame(&wire, Message::Text(attached.to_string().into())).await?;
            frame(&wire, Message::Binary(replay)).await?;
            viewer.redraw().await.map_err(resize_failure)?;
            viewer.sent();
            while let Some(item) = output.recv().await {
                match item {
                    Output::Data(data) => {
                        frame(&wire, Message::Binary(data)).await?;
                        viewer.sent();
                    },
                    Output::Exit(exit) => {
                        let message = json!({"type":"exit", "code":exit.code, "signal":exit.signal});
                        frame(&wire, Message::Text(message.to_string().into())).await?;
                        tracing::debug!(terminal_id = %id, ?exit, "terminal viewer exit frame");
                        break;
                    }
                }
            }
            Ok(())
        } => result.err().unwrap_or(Close(1000, "")),
        () = &mut maintenance => unreachable!("transport maintenance reports disconnect through the reader"),
    };
    let reason = viewer.lease.close(reason);
    tracing::debug!(terminal_id = %id, code = reason.0, reason = reason.1, "terminal viewer closed");
    drop(viewer);
    if stop.is_cancelled() {
        wire.stop().await;
    } else if peer_closed {
        wire.reply_to_peer().await;
    } else {
        wire.close(reason, &stop, maintenance.as_mut()).await;
    }
}

async fn frame(wire: &Wire, frame: Message) -> std::result::Result<(), Close> {
    wire.send(frame).await.map_err(|error| {
        tracing::debug!(%error, "terminal websocket send failed");
        Close(1011, "terminal websocket send failed")
    })
}

enum Incoming {
    Input(Bytes),
    Resize(Size),
    InvalidResize,
    Ignore,
}

fn application_input(event: ReadEvent) -> std::result::Result<Option<Incoming>, Close> {
    let message = match event {
        Ok(Some(message)) => message,
        Err(error) => {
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
        Ok(None) => return Ok(None),
    };
    match message {
        Message::Close(_) => Ok(None),
        Message::Binary(data) => Ok(Some(Incoming::Input(data))),
        Message::Text(text) => {
            let Ok(fields) = serde_json::from_str::<HashMap<String, &RawValue>>(&text) else {
                return Ok(Some(Incoming::Ignore));
            };
            let kind = fields
                .get("type")
                .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok());
            if kind.as_deref() != Some("resize") {
                return Ok(Some(Incoming::Ignore));
            }
            let (Some(cols), Some(rows)) = (
                dimension(fields.get("cols").copied()),
                dimension(fields.get("rows").copied()),
            ) else {
                return Ok(Some(Incoming::InvalidResize));
            };
            Ok(Some(Incoming::Resize(Size { cols, rows })))
        }
        _ => Ok(Some(Incoming::Ignore)),
    }
}

async fn receive_frames(viewer: &Viewer, wire: &Wire) -> Option<Close> {
    let mut queued = VecDeque::new();
    loop {
        if queued.is_empty() {
            wire.receive(&mut queued).await;
        }
        let next = application_input(
            queued
                .pop_front()
                .expect("receive supplies a message or EOF"),
        );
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
                let result = tokio::select! {
                    result = &mut write => result,
                    () = wire.receive(&mut queued), if queued.is_empty() => write.await,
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

pub(super) fn dimension(value: Option<&RawValue>) -> Option<u16> {
    serde_json::from_str::<u16>(value?.get())
        .ok()
        .filter(|size| (1..=500).contains(size))
}
