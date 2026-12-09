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
    /// The gateway was still reachable or held the data lock after the poll window.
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
            "Gateway shutdown initiated (still reachable after 5s or the data lock is held)"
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
    let http_base = format!("http://{host}:{port}");

    // Read API key from TUI config for authenticated shutdown.
    let api_key = crate::config::AppConfig::load()
        .api_key
        .filter(|k| !k.is_empty());

    let client = wing_api_client::GatewayClient::new(&http_base, api_key.as_deref())
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?;

    let mut reachable = match client.shutdown().await {
        Ok(()) => true,
        Err(wing_api_client::ApiClientError::Transport(e)) if e.is_connect() => false,
        Err(e) => anyhow::bail!("Failed to stop gateway: {e}"),
    };
    let outcome = if reachable {
        StopOutcome::Stopped
    } else {
        StopOutcome::NotRunning
    };

    let poll_interval = Duration::from_millis(100);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if !reachable && gateway_data_released()? {
            return Ok(outcome);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(StopOutcome::ShutdownInitiated);
        }
        tokio::time::sleep(poll_interval.min(remaining)).await;
        match tokio::time::timeout_at(deadline, client.health()).await {
            Ok(health) => reachable = health.is_ok(),
            Err(_) => return Ok(StopOutcome::ShutdownInitiated),
        }
    }
}

/// The native gateway locks the core directory until SQLite and the session
/// store have closed. A shared probe checks the same inode without creating a
/// file. A legacy gateway leaves this directory unlocked.
#[cfg(unix)]
fn gateway_data_released() -> std::io::Result<bool> {
    use std::fs::{File, TryLockError};
    use std::io::ErrorKind;

    let core = super::backend_config::wing_root().join("core");
    let directory = match File::open(core) {
        Ok(directory) => directory,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(err),
    };
    match directory.try_lock_shared() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

#[cfg(not(unix))]
fn gateway_data_released() -> std::io::Result<bool> {
    Ok(true)
}
