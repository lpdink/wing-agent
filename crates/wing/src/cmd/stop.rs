//! `wing stop` — stop gateway daemon via HTTP.

use std::time::Duration;

use super::backend_config::read_backend_gateway_config;

/// The identity probe's own budget. `/api/health` answers from memory, so 2s is
/// plenty — and the client's 60s default would make `wing stop` hang for a full
/// minute on a black-hole address (WSL2 / containers drop the SYN).
const IDENTITY_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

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
    /// Shutdown was accepted but the process was still reachable after the
    /// poll window (a restart may therefore race the old process).
    ShutdownInitiated,
}

/// Stop the gateway daemon gracefully via HTTP shutdown endpoint.
///
/// Sends POST /api/shutdown, then polls /api/health until the gateway
/// is no longer reachable (up to 5 seconds).
pub async fn stop_gateway() -> anyhow::Result<()> {
    super::common::ignore_terminal_hangup();
    let config = read_backend_gateway_config();
    match stop_gateway_quiet(&config.host, config.port).await? {
        StopOutcome::Stopped => super::common::println_or_ignore(format_args!("Gateway stopped")),
        StopOutcome::NotRunning => {
            super::common::println_or_ignore(format_args!("Gateway is not running"))
        }
        StopOutcome::ShutdownInitiated => super::common::println_or_ignore(format_args!(
            "Gateway shutdown initiated (still reachable after 5s)"
        )),
    }
    Ok(())
}

/// The stop itself at an **explicit** endpoint, without the human-readable
/// lines (see [`StopOutcome`]).
///
/// The endpoint is a parameter because `wing restart --host/--port` must stop
/// the gateway it is about to start, not the one the config points at.
///
/// Before posting `/api/shutdown` it asks `/api/health` **who owns that
/// gateway**: a gateway that reads another `WING_HOME` is refused outright.
/// This is the one claiming point that never looked at health at all — it went
/// straight to the shutdown, which is how `wing stop` / `wing restart` under a
/// fresh `WING_HOME` killed the production gateway.
///
/// The probe is **fail-closed**: only "nothing is listening" counts as
/// [`StopOutcome::NotRunning`]; a gateway that cannot say which home it reads
/// (timeout, 5xx, a body this CLI cannot decode, an unknown `service`) is not
/// something to shut down blindly.
pub async fn stop_gateway_quiet(host: &str, port: u16) -> anyhow::Result<StopOutcome> {
    let http_base = format!("http://{host}:{port}");

    // Read API key from TUI config for authenticated shutdown.
    let api_key = crate::config::AppConfig::load()
        .api_key
        .filter(|k| !k.is_empty());

    let client = wing_api_client::GatewayClient::new(&http_base, api_key.as_deref())
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?;

    match tokio::time::timeout(IDENTITY_PROBE_TIMEOUT, client.health()).await {
        Ok(Ok(health)) if health.service == "wing-gateway" => {
            super::gateway_identity::ensure_own(&health, host, port)?;
        }
        Ok(Ok(health)) => {
            anyhow::bail!(
                "the service at {host}:{port} answers /api/health as {:?}, not \
                 wing-gateway — refusing to shut down something this CLI cannot identify",
                health.service
            );
        }
        // Nothing is listening: the answer `shutdown` would have given anyway,
        // one round trip earlier.
        Ok(Err(wing_api_client::ApiClientError::Transport(e))) if e.is_connect() => {
            return Ok(StopOutcome::NotRunning);
        }
        Ok(Err(e)) => {
            anyhow::bail!("failed to verify the gateway at {host}:{port}: {e}");
        }
        // No answer in time. Fail-closed: an unresponsive process is not
        // something to shut down on a guess — stop it by hand, then `wing start`.
        Err(_) => {
            anyhow::bail!(
                "the gateway at {host}:{port} did not answer /api/health within {}s — \
                 refusing to shut down a gateway this CLI cannot identify (an unresponsive \
                 process has to be stopped by hand)",
                IDENTITY_PROBE_TIMEOUT.as_secs()
            );
        }
    }

    // Send shutdown request.
    match client.shutdown().await {
        Ok(()) => {}
        Err(wing_api_client::ApiClientError::Transport(e)) if e.is_connect() => {
            // Connection refused — gateway is not running.
            return Ok(StopOutcome::NotRunning);
        }
        Err(e) => {
            anyhow::bail!("Failed to stop gateway: {e}");
        }
    }

    // Poll health endpoint until gateway is down (max 5 seconds).
    let poll_interval = Duration::from_millis(100);
    let timeout = Duration::from_secs(5);
    let deadline = std::time::Instant::now() + timeout;

    while std::time::Instant::now() < deadline {
        tokio::time::sleep(poll_interval).await;
        if client.health().await.is_err() {
            return Ok(StopOutcome::Stopped);
        }
    }

    Ok(StopOutcome::ShutdownInitiated)
}
