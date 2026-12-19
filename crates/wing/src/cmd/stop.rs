//! `wing stop` — stop gateway daemon via HTTP.

use std::net::SocketAddr;
use std::time::Duration;

use super::backend_config::read_backend_gateway_config;

/// What one stop attempt found.
///
/// [`stop_gateway`] maps each outcome to a human line; `wing restart` calls
/// [`stop_gateway_quiet`] directly — its stdout is either JSON or the
/// restart report, so it cannot inherit the stop messages — and passes it the
/// **same** endpoint it will start, so both halves act on one gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// The gateway listener was running and is no longer accepting connections.
    Stopped,
    /// Nothing was listening on the configured endpoint (already stopped).
    NotRunning,
    /// Shutdown was accepted but listener closure was not confirmed.
    ShutdownInitiated,
}

/// Stop the gateway daemon gracefully via HTTP shutdown endpoint.
///
/// Sends POST /api/shutdown, then confirms the response peer stopped
/// accepting connections (up to 5 seconds).
pub async fn stop_gateway() -> anyhow::Result<()> {
    super::common::ignore_terminal_hangup();
    let config = read_backend_gateway_config();
    match stop_gateway_quiet(&config.host, config.port).await? {
        StopOutcome::Stopped => super::common::println_or_ignore(format_args!("Gateway stopped")),
        StopOutcome::NotRunning => {
            super::common::println_or_ignore(format_args!("Gateway is not running"))
        }
        StopOutcome::ShutdownInitiated => super::common::println_or_ignore(format_args!(
            "Gateway shutdown initiated (could not confirm listener stopped)"
        )),
    }
    Ok(())
}

/// The stop itself at an **explicit** endpoint, without the human-readable
/// lines (see [`StopOutcome`]).
///
/// The endpoint is a parameter because `wing restart --host/--port` must stop
/// the gateway it is about to start, not the one the config points at.
pub async fn stop_gateway_quiet(host: &str, port: u16) -> anyhow::Result<StopOutcome> {
    let http_base = format!("http://{}", super::common::format_host_port(host, port));

    // Read API key from TUI config for authenticated shutdown.
    let api_key = crate::config::AppConfig::load()
        .api_key
        .filter(|k| !k.is_empty());

    let client = wing_api_client::GatewayClient::new(&http_base, api_key.as_deref())
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?;

    // Send shutdown request.
    let peer = match client.shutdown_with_peer().await {
        Ok(peer) => peer,
        Err(wing_api_client::ApiClientError::Transport(e)) if e.is_connect() => {
            return Ok(StopOutcome::NotRunning);
        }
        Err(e) => {
            anyhow::bail!("Failed to stop gateway: {e}");
        }
    };
    if let Some(outcome) = stop_outcome_without_peer(peer) {
        return Ok(outcome);
    }
    let peer = peer.expect("a missing peer has already returned a stop outcome");
    // A refused connection is the only positive closure signal. Other errors
    // remain unconfirmed because SYN drops do not prove the listener is gone.
    let confirmed = confirm_listener_closed(peer, Duration::from_secs(5)).await;

    if confirmed {
        Ok(StopOutcome::Stopped)
    } else {
        Ok(StopOutcome::ShutdownInitiated)
    }
}

fn stop_outcome_without_peer(peer: Option<SocketAddr>) -> Option<StopOutcome> {
    peer.is_none().then_some(StopOutcome::ShutdownInitiated)
}

async fn confirm_listener_closed(peer: SocketAddr, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, async {
        loop {
            match tokio::net::TcpStream::connect(peer).await {
                Ok(stream) => drop(stream),
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                    return true;
                }
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_shutdown_peer_cannot_confirm_stop() {
        assert_eq!(
            stop_outcome_without_peer(None),
            Some(StopOutcome::ShutdownInitiated)
        );
        assert_eq!(
            stop_outcome_without_peer(Some("127.0.0.1:1".parse().unwrap())),
            None
        );
    }

    #[tokio::test]
    async fn listener_confirmation_requires_connection_refused() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();
        assert!(!confirm_listener_closed(peer, Duration::from_millis(20)).await);
        drop(listener);
        assert!(confirm_listener_closed(peer, Duration::from_secs(1)).await);
    }
}
