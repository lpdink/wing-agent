//! `wing stop` — stop gateway daemon via HTTP.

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
    /// The gateway was running and is now gone.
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
            "Gateway shutdown initiated (could not confirm listener stopped within 5s)"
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
        Ok(Some(peer)) => peer,
        Ok(None) => return Ok(StopOutcome::ShutdownInitiated),
        Err(wing_api_client::ApiClientError::Transport(e)) if e.is_connect() => {
            return Ok(StopOutcome::NotRunning);
        }
        Err(e) => {
            anyhow::bail!("Failed to stop gateway: {e}");
        }
    };

    let confirmed = tokio::time::timeout(Duration::from_secs(5), async {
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
    .unwrap_or(false);

    if confirmed {
        Ok(StopOutcome::Stopped)
    } else {
        Ok(StopOutcome::ShutdownInitiated)
    }
}
