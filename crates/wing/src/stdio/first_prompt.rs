//! Admission of the first message read from stdin.

use std::future::Future;

use anyhow::{Error, Result, anyhow};

use crate::gateway::CloseReason;

pub(super) fn disconnect_error(reason: Option<&CloseReason>) -> Error {
    let reason = reason.map_or_else(
        || "connection unavailable".to_string(),
        |reason| reason.describe().replace(['\r', '\n'], " "),
    );
    anyhow!("first user message was not sent: event stream closed ({reason})")
}

pub(super) async fn wait(
    input: impl Future<Output = Result<String>>,
    closed: impl Future<Output = ()>,
    is_open: impl FnOnce() -> bool,
    disconnected: impl FnOnce() -> Error,
) -> Result<String> {
    let input = tokio::select! {
        biased;
        () = closed => return Err(disconnected()),
        input = input => input,
    };
    // The reader can record closure before the writer drops its request receiver.
    while_connected(is_open, disconnected, || input)?
}

pub(super) fn while_connected<T>(
    is_open: impl FnOnce() -> bool,
    disconnected: impl FnOnce() -> Error,
    proceed: impl FnOnce() -> T,
) -> Result<T> {
    if is_open() {
        Ok(proceed())
    } else {
        Err(disconnected())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::{pending, ready};
    use std::io;
    use std::time::Duration;

    use futures_util::SinkExt;
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

    use super::*;
    use crate::gateway::GatewayClient;
    use crate::protocol::WingEvent;

    const EOF: &str = "stdin reached EOF";

    fn inputs() -> [Result<String>; 3] {
        [
            Ok("A".into()),
            Err(io::Error::new(io::ErrorKind::InvalidData, "stdin read failed").into()),
            Err(anyhow!(EOF)),
        ]
    }

    #[tokio::test]
    async fn ready_disconnect_wins_over_each_input_outcome() {
        for input in inputs() {
            let error = wait(ready(input), ready(()), || true, || disconnect_error(None))
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("connection unavailable"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn known_close_wins_before_the_notification_arrives() {
        for input in inputs() {
            let open = Cell::new(true);
            let input = async {
                open.set(false);
                input
            };
            let error = wait(input, pending(), || open.get(), || anyhow!("closed"))
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "closed");
        }
    }

    #[tokio::test]
    async fn input_errors_are_preserved_if_the_connection_is_open() {
        let open = Cell::new(true);
        let read_error = io::Error::new(io::ErrorKind::InvalidData, "stdin read failed");
        let selected = wait(
            ready(Err(read_error.into())),
            pending(),
            || open.get(),
            || anyhow!("closed"),
        )
        .await
        .unwrap_err();
        open.set(false);
        let read_error = selected.downcast::<io::Error>().unwrap();
        assert_eq!(read_error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(read_error.to_string(), "stdin read failed");

        let selected = wait(
            ready(Err(anyhow!(EOF))),
            pending(),
            || true,
            || anyhow!("closed"),
        )
        .await
        .unwrap_err();
        assert_eq!(selected.to_string(), EOF);
    }

    #[tokio::test]
    async fn close_after_input_selection_prevents_starting_the_send() {
        let open = Cell::new(true);
        let prompt = wait(
            ready(Ok("A".into())),
            pending(),
            || open.get(),
            || anyhow!("closed"),
        )
        .await
        .unwrap();
        open.set(false);
        let sends = Cell::new(0);
        let result = while_connected(
            || open.get(),
            || anyhow!("closed"),
            || {
                sends.set(sends.get() + 1);
                prompt
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "closed");
        assert_eq!(sends.get(), 0);
    }

    #[tokio::test]
    async fn waiting_for_close_leaves_preceding_event_queued() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.send(Message::Text(
                r#"{"type":"connected","client_id":"first-prompt"}"#.into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                r#"{"type":"turn_started","session_id":"test","created_at":"2026-01-01T00:00:00+00:00","request_id":"prequeued"}"#.into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Close(Some(CloseFrame {
                code: CloseCode::Restart,
                reason: "test".into(),
            })))
            .await
            .unwrap();
        };
        let client = async {
            let mut gateway = GatewayClient::connect(&url, None).await.unwrap();
            let connection = gateway.request_sender();
            let error = wait(
                pending(),
                connection.closed(),
                || connection.is_open(),
                || disconnect_error(gateway.close_reason()),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("code=1012"), "{error}");
            assert!(matches!(
                gateway.recv_event().await,
                Some(WingEvent::TurnStarted { .. })
            ));
            assert!(gateway.recv_event().await.is_none());
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
    }
}
